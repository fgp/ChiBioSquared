//! The blocking clients (design.md 3.2): [`CqClient`] with one connection
//! per thread, and [`CqListen`] for subscriptions.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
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
    last_id: u64,
    /// Unusable (end of file, reset, protocol error, refused hello): the
    /// next call reconnects.
    broken: bool,
}

thread_local! {
    // Keyed by client id: a client created later never sees a connection
    // (or an unread reply) of an earlier one. Closed when the thread exits.
    static CONNS: RefCell<HashMap<u64, ThreadConn>> = RefCell::new(HashMap::new());
}

thread_local! {
    static RECV_BUF: RefCell<Vec<u8>> = RefCell::new(vec![0; MAX_MESSAGE + 1]);
}

/// A blocking client with one connection per thread.
///
/// Each thread that calls gets its own connection, made at its first call
/// and closed when the thread exits, so there is no lock, no receiver
/// thread and no hand-off: a call is `send`, then `poll` and `recv` on the
/// caller's thread. A thread has at most one call outstanding, so a reply
/// never belongs to another caller. Share it with `Arc`.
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

    /// Sends a one-way message. `NotDelivered(Busy)` if the send buffer is
    /// full.
    pub fn send_oneway(&self, command: u16, body: &[u8]) -> Result<(), CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let msg = wire::encode_request(&request_header(MsgKind::OneWay, command, 0, 0), body);
        self.with_conns(|conns| {
            self.send_on(conns, self.opts.connect_timeout, |_| msg.clone())?;
            self.read_queued(conns);
            Ok(())
        })
    }

    /// Reads, without waiting, what the server has queued for us on this
    /// thread's connection. A connection that only carries one-way messages
    /// never waits for a reply, so this is where it learns the hello's
    /// answer: [`instance_id`](Self::instance_id) then shows a server
    /// restart to a sender that only sends one-way messages (it must send
    /// its whole state again). Late replies to calls that timed out are
    /// dropped; an end of file drops the connection (the next send
    /// reconnects).
    fn read_queued(&self, conns: &mut HashMap<u64, ThreadConn>) {
        let Some(conn) = conns.get_mut(&self.id) else { return };
        let gone = RECV_BUF.with(|buf| {
            let mut buf = buf.borrow_mut();
            loop {
                let n = match sock::recv(conn.fd.as_fd(), &mut buf) {
                    Ok(0) => return true,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
                    Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                    Err(_) => return true,
                };
                match wire::parse(&buf[..n]) {
                    Ok(Message::Reply(h, body)) if h.request_id == 0 => match hello_answer(&h, body) {
                        Ok(instance) => self.note_instance(instance),
                        Err(_) => return true,
                    },
                    Ok(_) => tracing::debug!("late message on a one-way connection discarded"),
                    Err(_) => return true,
                }
            }
        });
        if gone {
            conns.remove(&self.id);
        }
    }

    fn with_conns<T>(&self, f: impl FnOnce(&mut HashMap<u64, ThreadConn>) -> Result<T, CqError>) -> Result<T, CqError> {
        CONNS
            .try_with(|conns| f(&mut conns.borrow_mut()))
            .unwrap_or_else(|_| Err(CqError::unavailable("thread is exiting")))
    }

    /// Sends the message built by `build` (given the new request id) on
    /// this thread's connection, connecting if needed. If a reused
    /// connection turns out to be dead (`EPIPE` and friends), the message
    /// was provably not delivered: reconnect once and send again. Returns
    /// the request id.
    fn send_on(
        &self,
        conns: &mut HashMap<u64, ThreadConn>,
        connect_timeout: Duration,
        build: impl Fn(u64) -> Vec<u8>,
    ) -> Result<u64, CqError> {
        let send = |conn: &mut ThreadConn| {
            conn.last_id += 1;
            sock::send(conn.fd.as_fd(), &build(conn.last_id)).map(|()| conn.last_id)
        };
        let reused = conns.contains_key(&self.id);
        if !reused {
            conns.insert(self.id, self.connect(connect_timeout)?);
        }
        let conn = conns.get_mut(&self.id).expect("just inserted");
        match send(conn) {
            Ok(id) => Ok(id),
            Err(SendError::PeerGone) if reused => {
                conns.remove(&self.id);
                let mut fresh = self.connect(connect_timeout)?;
                match send(&mut fresh) {
                    Ok(id) => {
                        conns.insert(self.id, fresh);
                        Ok(id)
                    }
                    Err(e) => Err(failed_send(&fresh, e)),
                }
            }
            Err(e @ (SendError::PeerGone | SendError::Other(_))) => {
                let conn = conns.remove(&self.id).expect("present");
                Err(failed_send(&conn, e))
            }
            Err(e) => Err(not_delivered(e)),
        }
    }

    fn connect(&self, timeout: Duration) -> Result<ThreadConn, CqError> {
        Ok(ThreadConn { fd: open(&self.path, &self.opts, timeout)?, last_id: 0, broken: false })
    }

    fn call_inner(&self, command: u16, body: &[u8], deadline: MonoNs, safety: bool) -> Result<Vec<u8>, CqError> {
        if body.len() > MAX_REQUEST_BODY {
            return Err(CqError::NotDelivered(NotDelivered::TooLarge));
        }
        let connect_timeout = if safety { deadline.remaining() } else { self.opts.connect_timeout };
        self.with_conns(|conns| {
            let id = self.send_on(conns, connect_timeout, |id| {
                let h = request_header(MsgKind::Request, command, id, deadline.as_nanos());
                wire::encode_request(&h, body)
            })?;
            let conn = conns.get_mut(&self.id).expect("connection was just used");
            let until = deadline.saturating_add(GRACE);
            let r = RECV_BUF.with(|buf| self.wait_reply(conn, id, until, &mut buf.borrow_mut()));
            if r.is_err() && conn.broken {
                conns.remove(&self.id);
            }
            r
        })
    }

    fn wait_reply(&self, conn: &mut ThreadConn, id: u64, until: MonoNs, buf: &mut [u8]) -> Result<Vec<u8>, CqError> {
        let r = self.wait_reply_inner(conn, id, until, buf);
        if let Err(CqError::Unavailable(_)) = r {
            conn.broken = true;
        }
        r
    }

    fn wait_reply_inner(&self, conn: &mut ThreadConn, id: u64, until: MonoNs, buf: &mut [u8]) -> Result<Vec<u8>, CqError> {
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
            if h.request_id < id {
                tracing::debug!(late = h.request_id, current = id, "late reply discarded");
                continue;
            }
            if h.request_id > id {
                return Err(CqError::unavailable(format_args!("protocol error: reply to unknown request {}", h.request_id)));
            }
            return reply_result(h.status, body);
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
