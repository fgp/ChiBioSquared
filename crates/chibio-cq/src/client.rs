//! The blocking clients (design.md 3.2): [`CqClient`] with one connection
//! per thread, and [`CqListen`] for subscriptions.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::codec;
use crate::mono::MonoNs;
use crate::sock::{self, SendError};
use crate::wire::{
    self, Hello, HelloReply, MAX_MESSAGE, MAX_REQUEST_BODY, Message, MsgKind, Refusal, RefuseReason, ReplyHeader,
    RequestHeader, Status,
};

/// How long a caller waits for a reply past the request's deadline, for the
/// server's answer to travel back (as today's tarpc clients do).
pub const GRACE: Duration = Duration::from_millis(250);
/// Default connect timeout (for `safety` calls the call's deadline instead).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);

/// Why a message was not delivered. The server never saw it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum NotDelivered {
    /// The send buffer is full (`EAGAIN`, `ENOBUFS`): the server is stuck or
    /// overloaded. The connection stays.
    Busy,
    /// Larger than [`MAX_MESSAGE`] (or the socket's send buffer).
    TooLarge,
    /// No kernel memory (`ENOMEM`).
    NoMemory,
}

/// The result of a failed call.
#[derive(Debug, thiserror::Error)]
pub enum CqError {
    /// Not delivered; the server never saw the request.
    #[error("not delivered: {0:?}")]
    NotDelivered(NotDelivered),
    /// No reply by the deadline plus [`GRACE`] (or the connect timed out).
    /// The outcome is unknown. The connection stays; a late reply is
    /// discarded by its id.
    #[error("timed out; outcome unknown")]
    Timeout,
    /// The connection failed or ended (connect failed, end of file, reset).
    /// The outcome is unknown; the next call reconnects.
    #[error("unavailable: {0}")]
    Unavailable(String),
    /// The queue refused the request (it did not run, unless the reason is
    /// `Dropped`).
    #[error("refused: {0}")]
    Refused(Refusal),
    /// The method's domain error (its encoded body).
    #[error("domain error ({} bytes)", .0.len())]
    Domain(Vec<u8>),
}

impl CqError {
    fn unavailable(what: impl std::fmt::Display) -> CqError {
        CqError::Unavailable(what.to_string())
    }
}

/// What a client tells the server in its hello, and its socket settings.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// The service expected at the socket (e.g. `hal`).
    pub service: String,
    /// This client's name, for the server's logs.
    pub client_name: String,
    /// This build's version; must equal the server's.
    pub build_version: String,
    /// How long a connect may wait for a full backlog (default
    /// [`CONNECT_TIMEOUT`]).
    pub connect_timeout: Duration,
    /// `SO_SNDBUF` of the connection (default [`sock::CALL_BUFFER`]).
    pub send_buffer: usize,
    /// This process's instance id, sent in the hello (default
    /// [`process_instance`]).
    pub instance_id: u64,
}

/// This process's instance id: random, chosen once per process start, sent
/// in every client's hello.
pub fn process_instance() -> u64 {
    static ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *ID.get_or_init(crate::server::random_u64)
}

impl ClientOptions {
    /// Options with the default connect timeout and a call connection's
    /// buffer.
    pub fn new(service: impl Into<String>, client_name: impl Into<String>, build_version: impl Into<String>) -> Self {
        ClientOptions {
            service: service.into(),
            client_name: client_name.into(),
            build_version: build_version.into(),
            connect_timeout: CONNECT_TIMEOUT,
            send_buffer: sock::CALL_BUFFER,
            instance_id: process_instance(),
        }
    }

    /// The encoded hello message, for tools that speak the wire format
    /// directly.
    pub fn hello_message(&self) -> Vec<u8> {
        let hello = Hello {
            service: self.service.clone(),
            version: self.build_version.clone(),
            client: self.client_name.clone(),
            instance_id: self.instance_id,
        };
        let body = codec::encode(&hello).expect("hello encodes");
        wire::encode_request(&request_header(MsgKind::Hello, 0, 0, 0), &body)
    }
}

pub(crate) fn request_header(kind: MsgKind, command: u16, request_id: u64, deadline: i64) -> RequestHeader {
    RequestHeader { kind, flags: 0, command, sender: std::process::id(), request_id, deadline }
}

pub(crate) fn not_delivered(e: SendError) -> CqError {
    match e {
        SendError::Busy => CqError::NotDelivered(NotDelivered::Busy),
        SendError::NoMemory => CqError::NotDelivered(NotDelivered::NoMemory),
        SendError::TooLarge => CqError::NotDelivered(NotDelivered::TooLarge),
        SendError::PeerGone => CqError::unavailable("connection closed by the server"),
        SendError::Other(e) => CqError::unavailable(e),
    }
}

/// Connects and sends the hello. The client doesn't wait for the hello's
/// answer: it sends its first request right behind it, so a request to a
/// stalled server waits in the socket buffer instead of failing.
pub(crate) fn open(path: &Path, opts: &ClientOptions, timeout: Duration) -> Result<OwnedFd, CqError> {
    let fd = sock::connect(path, timeout, opts.send_buffer).map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut => CqError::Timeout,
        _ => CqError::unavailable(format_args!("connect {}: {e}", path.display())),
    })?;
    sock::send(fd.as_fd(), &opts.hello_message()).map_err(not_delivered)?;
    Ok(fd)
}

/// The error for a send that found the connection closed. If the server
/// refused our hello and closed, its reason is still queued for us: report
/// that instead of a bare "closed".
fn failed_send(conn: &ThreadConn, e: SendError) -> CqError {
    if matches!(e, SendError::PeerGone) {
        if let Some(refusal) = queued_hello_refusal(conn.fd.as_fd()) {
            return refusal;
        }
    }
    not_delivered(e)
}

fn queued_hello_refusal(fd: std::os::fd::BorrowedFd<'_>) -> Option<CqError> {
    RECV_BUF.with(|buf| {
        let mut buf = buf.borrow_mut();
        loop {
            match sock::recv(fd, &mut buf) {
                Ok(0) => return None,
                Ok(n) => {
                    if let Ok(Message::Reply(h, body)) = wire::parse(&buf[..n]) {
                        if h.request_id == 0 && h.status == Status::Refused {
                            return Some(CqError::Refused(decode_refusal(body)));
                        }
                    }
                }
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(_) => return None,
            }
        }
    })
}

pub(crate) fn decode_refusal(body: &[u8]) -> Refusal {
    codec::decode(body).unwrap_or_else(|e| Refusal {
        reason: RefuseReason::ProtocolError,
        detail: format!("undecodable refusal: {e}"),
    })
}

/// The answer to a hello: the server's instance id, or the refusal (the
/// server then closes the connection).
pub(crate) fn hello_answer(h: &ReplyHeader, body: &[u8]) -> Result<u64, CqError> {
    match h.status {
        Status::Ok => codec::decode::<HelloReply>(body)
            .map(|r| r.instance_id)
            .map_err(|e| CqError::unavailable(format_args!("bad hello answer: {e}"))),
        _ => Err(CqError::Refused(decode_refusal(body))),
    }
}

/// The result of a reply with the given status.
pub(crate) fn reply_result(status: Status, body: &[u8]) -> Result<Vec<u8>, CqError> {
    match status {
        Status::Ok => Ok(body.to_vec()),
        Status::DomainError => Err(CqError::Domain(body.to_vec())),
        Status::Refused => Err(CqError::Refused(decode_refusal(body))),
    }
}

// ---------------------------------------------------------------------
// CqClient

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// One thread's connection of one client.
struct ThreadConn {
    fd: OwnedFd,
    /// Unusable (end of file, reset, protocol error, refused hello): the
    /// next call reconnects.
    broken: bool,
}

/// A split call ([`CqClient::start`]) not collected yet. Its entry lives
/// as long as its [`SplitCall`] handle and until its outcome was given:
/// collecting the outcome or dropping the handle removes it.
enum Split {
    /// No reply yet; given up at `until` (the deadline plus [`GRACE`]),
    /// or never (`None`, [`CqClient::start_awaiting`]).
    Waiting { until: Option<MonoNs> },
    /// The reply (or the connection's end) arrived.
    Done(Result<Vec<u8>, CqError>),
}

/// One thread's side of one client: its connection and its split calls.
#[derive(Default)]
struct ThreadClient {
    conn: Option<ThreadConn>,
    /// The last request id. Per thread and client, across reconnects, so a
    /// reply on a later connection is never taken for an earlier call's.
    last_id: u64,
    /// Split calls by request id (docs/datasink.md, review M1): one entry
    /// per live, uncollected [`SplitCall`].
    split: HashMap<u64, Split>,
}

/// The handle of a split call ([`CqClient::start`]): collect its outcome
/// with [`CqClient::try_reply`] on the thread that started it. Dropping
/// it abandons the call: the client forgets it (a reply that comes later
/// is discarded), so a call given up, or one whose outcome is never
/// collected, leaves nothing behind. Dropped on another thread it
/// changes nothing there (a split call belongs to its thread's
/// connection); the entry then goes with the thread or the client.
#[derive(Debug)]
#[must_use = "dropping the handle abandons the call"]
pub struct SplitCall {
    client: u64,
    id: u64,
    thread: u64,
}

static NEXT_THREAD: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static THREAD: u64 = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
}

/// The calling thread's number (`None` while it exits).
fn this_thread() -> Option<u64> {
    THREAD.try_with(|t| *t).ok()
}

impl SplitCall {
    /// The call's request id (for logs).
    pub fn id(&self) -> u64 {
        self.id
    }

    fn mine(&self, client: u64) -> bool {
        self.client == client && this_thread() == Some(self.thread)
    }
}

impl Drop for SplitCall {
    fn drop(&mut self) {
        if this_thread() != Some(self.thread) {
            return;
        }
        let _ = CONNS.try_with(|c| {
            // Never dropped while the map is borrowed (only the client's
            // own methods borrow it, and they drop no handle).
            if let Ok(mut c) = c.try_borrow_mut() {
                if let Some(tc) = c.get_mut(&self.client) {
                    tc.split.remove(&self.id);
                }
            }
        });
    }
}

impl ThreadClient {
    /// Drops the connection: every split call still waiting on it fails
    /// (outcome unknown; kept until collected or its handle is dropped).
    fn drop_conn(&mut self, why: &str) {
        self.conn = None;
        for s in self.split.values_mut() {
            if matches!(s, Split::Waiting { .. }) {
                *s = Split::Done(Err(CqError::unavailable(why)));
            }
        }
    }
}

/// A reply that is not the one a blocking call waits for: kept for a split
/// call that waits for it, else a late reply (of a call that timed out,
/// or a split call abandoned or already collected), discarded. Returns
/// whether it was kept.
fn keep_split(split: &mut HashMap<u64, Split>, h: &ReplyHeader, body: &[u8]) -> bool {
    match split.get_mut(&h.request_id) {
        Some(s @ Split::Waiting { .. }) => {
            *s = Split::Done(reply_result(h.status, body));
            true
        }
        _ => false,
    }
}

thread_local! {
    // Keyed by client id: a client created later never sees a connection
    // (or an unread reply) of an earlier one. Closed when the thread exits.
    static CONNS: RefCell<HashMap<u64, ThreadClient>> = RefCell::new(HashMap::new());
}

thread_local! {
    static RECV_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0; MAX_MESSAGE + 1]);
}

/// A blocking client with one connection per thread.
///
/// Each thread that calls gets its own connection, made at its first call
/// and closed when the thread exits, so there is no lock, no receiver
/// thread and no hand-off: a call is `send`, then `poll` and `recv` on the
/// caller's thread. Replies carry their request's id, so a thread may have
/// several calls outstanding on its connection: blocking calls
/// ([`call`](Self::call)) one at a time, and any number of split calls
/// ([`start`](Self::start), [`try_reply`](Self::try_reply)), whose replies
/// are kept while a blocking call waits for its own. A reply never belongs
/// to another thread. Share it with `Arc`.
///
/// Dropping the client closes the calling thread's connection; other
/// threads' connections close when those threads exit.
#[derive(Debug)]
pub struct CqClient {
    id: u64,
    path: PathBuf,
    opts: ClientOptions,
    last_instance: AtomicU64,
}

impl CqClient {
    /// A client of the server at `path`. Doesn't connect yet.
    pub fn new(path: impl Into<PathBuf>, opts: ClientOptions) -> CqClient {
        CqClient { id: NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed), path: path.into(), opts, last_instance: AtomicU64::new(0) }
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The server instance id from the most recent hello answer on any
    /// thread; a change means the server restarted.
    pub fn instance_id(&self) -> Option<u64> {
        Some(self.last_instance.load(Ordering::Relaxed)).filter(|&i| i != 0)
    }

    /// The calling thread's connection, for a loop that waits for its
    /// replies (`POLLIN`) together with other things; `None` before the
    /// first call and after the connection was dropped. A call that finds
    /// the connection dead replaces it: ask again after every call rather
    /// than keeping the number.
    pub fn conn_fd(&self) -> Option<RawFd> {
        CONNS
            .try_with(|c| c.borrow().get(&self.id).and_then(|tc| tc.conn.as_ref()).map(|c| c.fd.as_raw_fd()))
            .ok()
            .flatten()
    }

    /// Calls `command` with `body`. The server drops the request if it is a
    /// `read` or `mutate` method and `deadline` passes before it runs; the
    /// caller waits until `deadline` plus [`GRACE`].
    pub fn call(&self, command: u16, body: &[u8], deadline: MonoNs) -> Result<Vec<u8>, CqError> {
        self.call_inner(command, body, deadline, false)
    }

    /// Like [`CqClient::call`], for a `safety` method (a switch-off): a new
    /// connection may take until the deadline to connect, instead of
    /// [`CONNECT_TIMEOUT`], so it isn't lost to a slow accept.
    pub fn call_safety(&self, command: u16, body: &[u8], deadline: MonoNs) -> Result<Vec<u8>, CqError> {
        self.call_inner(command, body, deadline, true)
    }

    /// The first half of a split call (docs/datasink.md, review M1): sends
    /// the request on this thread's connection and returns its handle
    /// without waiting for the reply. Collect the reply with
    /// [`try_reply`](Self::try_reply), on this thread. Other calls may go
    /// out on the connection meanwhile (blocking ones included); the reply
    /// is kept for this call until it is collected or the handle is
    /// dropped (the call abandoned).
    pub fn start(&self, command: u16, body: &[u8], deadline: MonoNs) -> Result<SplitCall, CqError> {
        self.start_inner(command, body, deadline, Some(deadline.saturating_add(GRACE)))
    }

    /// Like [`start`](Self::start), but the caller does not give up at the
    /// deadline: the server still drops the request if `deadline` passes
    /// before it runs (and answers so), and the call ends only with the
    /// server's answer, however late it comes, or with the connection's
    /// end (a reconnect included; `Unavailable`). For a request whose late
    /// answer must not be taken for "not done" (a timed action's start:
    /// the deadline is the server's alone).
    pub fn start_awaiting(&self, command: u16, body: &[u8], deadline: MonoNs) -> Result<SplitCall, CqError> {
        self.start_inner(command, body, deadline, None)
    }

    fn start_inner(&self, command: u16, body: &[u8], deadline: MonoNs, until: Option<MonoNs>) -> Result<SplitCall, CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let thread = this_thread().ok_or_else(|| CqError::unavailable("thread is exiting"))?;
        self.with_conns(|tc| {
            let id = self.send_on(tc, self.opts.connect_timeout, |id| {
                wire::encode_request(&request_header(MsgKind::Request, command, id, deadline.as_nanos()), body)
            })?;
            tc.split.insert(id, Split::Waiting { until });
            Ok(SplitCall { client: self.id, id, thread })
        })
    }

    /// The second half of a split call: reads, without waiting, what the
    /// server has queued for this thread's connection, then gives the
    /// outcome of `call`: `None` while its reply is still out; else the
    /// result, as [`call`](Self::call) would have returned it (`Timeout`
    /// once its deadline plus [`GRACE`] passed without a reply, unless
    /// started with [`start_awaiting`](Self::start_awaiting); a reply
    /// after that is discarded). Each call's outcome is given once (the
    /// client then forgets the call); a call already collected, or one
    /// of another client or thread, gives `Unavailable`.
    pub fn try_reply(&self, call: &SplitCall) -> Option<Result<Vec<u8>, CqError>> {
        let id = call.id;
        if !call.mine(self.id) {
            return Some(Err(CqError::unavailable(format_args!("call {id} is not this client's on this thread"))));
        }
        let r = self.with_conns(|tc| {
            self.read_queued(tc);
            Ok(match tc.split.get(&id) {
                None => Some(Err(CqError::unavailable(format_args!("no outstanding call {id}")))),
                Some(Split::Waiting { until: Some(until) }) if until.remaining().is_zero() => {
                    tc.split.remove(&id);
                    Some(Err(CqError::Timeout))
                }
                Some(Split::Waiting { .. }) => None,
                Some(Split::Done(_)) => match tc.split.remove(&id) {
                    Some(Split::Done(r)) => Some(r),
                    _ => unreachable!("just matched"),
                },
            })
        });
        r.unwrap_or_else(|e| Some(Err(e)))
    }

    /// Drops the calling thread's connection, as a lost one: what the
    /// server has already queued for it is read first (a reply that is
    /// there is kept), then every split call still waiting on it ends with
    /// `Unavailable` (outcome unknown; given at its next
    /// [`try_reply`](Self::try_reply), forgotten with its handle), and
    /// nothing more is read from it,
    /// so no late reply of the old connection is ever taken; the next call
    /// connects anew. For a caller that found the server hung (the
    /// reactor's adapters, docs/design.md 6.5).
    pub fn drop_connection(&self, why: &str) {
        let _ = self.with_conns(|tc| {
            self.read_queued(tc);
            if tc.conn.is_some() {
                tc.drop_conn(why);
            }
            Ok(())
        });
    }

    /// How many split calls the calling thread has for this client that
    /// were neither collected nor abandoned (their handles live): for
    /// tests and diagnostics.
    pub fn split_calls_out(&self) -> usize {
        CONNS.try_with(|c| c.borrow().get(&self.id).map_or(0, |tc| tc.split.len())).unwrap_or(0)
    }

    /// Sends a one-way message. `NotDelivered(Busy)` if the send buffer is
    /// full.
    pub fn send_oneway(&self, command: u16, body: &[u8]) -> Result<(), CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let msg = wire::encode_request(&request_header(MsgKind::OneWay, command, 0, 0), body);
        self.with_conns(|tc| {
            self.send_on(tc, self.opts.connect_timeout, |_| msg.clone())?;
            self.read_queued(tc);
            Ok(())
        })
    }

    /// Reads, without waiting, what the server has queued for us on this
    /// thread's connection. A connection that only carries one-way messages
    /// never waits for a reply, so this is where it learns the hello's
    /// answer: [`instance_id`](Self::instance_id) then shows a server
    /// restart to a sender that only sends one-way messages (it must send
    /// its whole state again). Replies to split calls are kept; late
    /// replies to calls that timed out are dropped; an end of file drops
    /// the connection (the next send reconnects).
    fn read_queued(&self, tc: &mut ThreadClient) {
        let Some(conn) = &tc.conn else { return };
        let split = &mut tc.split;
        let gone = RECV_BUF.with(|buf| {
            let mut buf = buf.borrow_mut();
            loop {
                let n = match sock::recv(conn.fd.as_fd(), &mut buf) {
                    Ok(0) => return Some("connection closed by the server"),
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return None,
                    Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                    Err(_) => return Some("connection failed"),
                };
                match wire::parse(&buf[..n]) {
                    Ok(Message::Reply(h, body)) if h.request_id == 0 => match hello_answer(&h, body) {
                        Ok(instance) => self.note_instance(instance),
                        Err(_) => return Some("hello refused"),
                    },
                    Ok(Message::Reply(h, body)) if h.kind == MsgKind::Reply => {
                        if !keep_split(split, &h, body) {
                            tracing::debug!(late = h.request_id, "late reply discarded");
                        }
                    }
                    Ok(_) => tracing::debug!("unexpected message on a client connection discarded"),
                    Err(_) => return Some("protocol error"),
                }
            }
        });
        if let Some(why) = gone {
            tc.drop_conn(why);
        }
    }

    fn with_conns<T>(&self, f: impl FnOnce(&mut ThreadClient) -> Result<T, CqError>) -> Result<T, CqError> {
        CONNS
            .try_with(|conns| f(conns.borrow_mut().entry(self.id).or_default()))
            .unwrap_or_else(|_| Err(CqError::unavailable("thread is exiting")))
    }

    /// Sends the message built by `build` (given the new request id) on
    /// this thread's connection, connecting if needed. If a reused
    /// connection turns out to be dead (`EPIPE` and friends), the message
    /// was provably not delivered: reconnect once and send again. Returns
    /// the request id.
    fn send_on(&self, tc: &mut ThreadClient, connect_timeout: Duration, build: impl Fn(u64) -> Vec<u8>) -> Result<u64, CqError> {
        let reused = tc.conn.is_some();
        if !reused {
            tc.conn = Some(self.connect(connect_timeout)?);
        }
        tc.last_id += 1;
        let id = tc.last_id;
        let conn = tc.conn.as_ref().expect("connected above");
        match sock::send(conn.fd.as_fd(), &build(id)) {
            Ok(()) => Ok(id),
            Err(SendError::PeerGone) if reused => {
                tc.drop_conn("connection closed by the server");
                let fresh = self.connect(connect_timeout)?;
                tc.last_id += 1;
                let id = tc.last_id;
                match sock::send(fresh.fd.as_fd(), &build(id)) {
                    Ok(()) => {
                        tc.conn = Some(fresh);
                        Ok(id)
                    }
                    Err(e) => Err(failed_send(&fresh, e)),
                }
            }
            Err(e @ (SendError::PeerGone | SendError::Other(_))) => {
                let err = failed_send(conn, e);
                tc.drop_conn("connection failed");
                Err(err)
            }
            Err(e) => Err(not_delivered(e)),
        }
    }

    fn connect(&self, timeout: Duration) -> Result<ThreadConn, CqError> {
        Ok(ThreadConn { fd: open(&self.path, &self.opts, timeout)?, broken: false })
    }

    fn call_inner(&self, command: u16, body: &[u8], deadline: MonoNs, safety: bool) -> Result<Vec<u8>, CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let connect_timeout = if safety { deadline.remaining() } else { self.opts.connect_timeout };
        self.with_conns(|tc| {
            let id = self.send_on(tc, connect_timeout, |id| {
                let h = request_header(MsgKind::Request, command, id, deadline.as_nanos());
                wire::encode_request(&h, body)
            })?;
            let conn = tc.conn.as_mut().expect("connection was just used");
            let until = deadline.saturating_add(GRACE);
            let r = RECV_BUF.with(|buf| self.wait_reply(conn, &mut tc.split, id, until, &mut buf.borrow_mut()));
            if r.is_err() && conn.broken {
                tc.drop_conn("connection failed");
            }
            r
        })
    }

    fn wait_reply(
        &self,
        conn: &mut ThreadConn,
        split: &mut HashMap<u64, Split>,
        id: u64,
        until: MonoNs,
        buf: &mut [u8],
    ) -> Result<Vec<u8>, CqError> {
        let r = self.wait_reply_inner(conn, split, id, until, buf);
        if let Err(CqError::Unavailable(_)) = r {
            conn.broken = true;
        }
        r
    }

    fn wait_reply_inner(
        &self,
        conn: &mut ThreadConn,
        split: &mut HashMap<u64, Split>,
        id: u64,
        until: MonoNs,
        buf: &mut [u8],
    ) -> Result<Vec<u8>, CqError> {
        loop {
            let left = until.remaining();
            if left.is_zero() {
                return Err(CqError::Timeout);
            }
            if !sock::poll_readable(conn.fd.as_fd(), left).map_err(CqError::unavailable)? {
                continue;
            }
            let n = match sock::recv(conn.fd.as_fd(), buf) {
                Ok(0) => return Err(CqError::unavailable("connection closed by the server")),
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                // The server closed with our requests unread. The error is
                // reported once, possibly before messages still queued for
                // us (a refused hello's reason); end of file follows them.
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(e) => return Err(CqError::unavailable(e)),
            };
            let (h, body) = match wire::parse(&buf[..n]) {
                Ok(Message::Reply(h, body)) if h.kind == MsgKind::Reply => (h, body),
                Ok(other) => return Err(CqError::unavailable(format_args!("protocol error: unexpected {other:?}"))),
                Err(e) => return Err(CqError::unavailable(format_args!("protocol error: {e}"))),
            };
            if h.request_id == 0 {
                match hello_answer(&h, body) {
                    Ok(instance) => self.note_instance(instance),
                    Err(e) => {
                        conn.broken = true;
                        return Err(e);
                    }
                }
                continue;
            }
            if h.request_id == id {
                return reply_result(h.status, body);
            }
            if keep_split(split, &h, body) {
                continue;
            }
            if h.request_id < id {
                tracing::debug!(late = h.request_id, current = id, "late reply discarded");
                continue;
            }
            return Err(CqError::unavailable(format_args!("protocol error: reply to unknown request {}", h.request_id)));
        }
    }

    fn note_instance(&self, instance: u64) {
        let old = self.last_instance.swap(instance, Ordering::Relaxed);
        if old != 0 && old != instance {
            tracing::info!(path = %self.path.display(), "server restarted (new instance id)");
        }
    }
}

impl Drop for CqClient {
    fn drop(&mut self) {
        let _ = CONNS.try_with(|c| c.borrow_mut().remove(&self.id));
    }
}

// ---------------------------------------------------------------------
// CqListen

/// A subscription: sends one `listen` command (a one-way message), then
/// only receives stream items until the server closes it or it is
/// dropped. Blocking; owned by one thread.
#[derive(Debug)]
pub struct CqListen {
    fd: OwnedFd,
    buf: Vec<u8>,
    instance_id: Option<u64>,
}

impl CqListen {
    /// Connects to `path` and sends `command` with `body` as the listen
    /// command.
    pub fn connect(path: &Path, opts: &ClientOptions, command: u16, body: &[u8]) -> Result<CqListen, CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let fd = open(path, opts, opts.connect_timeout)?;
        let msg = wire::encode_request(&request_header(MsgKind::OneWay, command, 0, 0), body);
        sock::send(fd.as_fd(), &msg).map_err(not_delivered)?;
        Ok(CqListen { fd, buf: vec![0; MAX_MESSAGE + 1], instance_id: None })
    }

    /// The server's instance id, once its hello answer arrived.
    pub fn instance_id(&self) -> Option<u64> {
        self.instance_id
    }

    /// The next item: `Ok(None)` if none arrived within `timeout`;
    /// `Err(Unavailable)` once the subscription ended (the server closed
    /// it, e.g. because this listener was too slow; catch up from the
    /// database and subscribe again).
    pub fn next(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>, CqError> {
        let until = MonoNs::after(timeout);
        loop {
            match sock::recv(self.fd.as_fd(), &mut self.buf) {
                Ok(0) => return Err(CqError::unavailable("subscription closed by the server")),
                Ok(n) => match wire::parse(&self.buf[..n]) {
                    Ok(Message::Reply(h, body)) if h.kind == MsgKind::StreamItem => return Ok(Some(body.to_vec())),
                    Ok(Message::Reply(h, body)) if h.request_id == 0 => {
                        self.instance_id = Some(hello_answer(&h, body)?);
                    }
                    Ok(other) => return Err(CqError::unavailable(format_args!("protocol error: unexpected {other:?}"))),
                    Err(e) => return Err(CqError::unavailable(format_args!("protocol error: {e}"))),
                },
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = until.remaining();
                    if left.is_zero() {
                        return Ok(None);
                    }
                    sock::poll_readable(self.fd.as_fd(), left).map_err(CqError::unavailable)?;
                }
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(e) => return Err(CqError::unavailable(e)),
            }
        }
    }
}
