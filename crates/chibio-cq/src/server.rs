//! The server side (design.md 3.2): dispatchers, lanes, responders and
//! stream sinks.
//!
//! One dispatcher thread per listener reads requests from all of its
//! connections with `epoll`, checks the hello and the deadline, and
//! dispatches each request by its method's [`Class`]. No thread is ever
//! created to answer a request: the dispatcher answers it, hands its
//! [`Responder`] to a thread that already exists, or queues it on a lane
//! (one long-lived thread with a FIFO queue).

use std::collections::{HashMap, VecDeque};
use std::io;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::codec;
use crate::mono::MonoNs;
use crate::rt::Sched;
use crate::sock::{self, SendError};
use crate::wire::{
    self, Hello, HelloReply, MAX_MESSAGE, Message, MsgKind, REPLY_HEADER, Refusal, RefuseReason, ReplyHeader,
    RequestHeader, Status,
};

/// Messages read from one connection per wake-up before the dispatcher
/// turns to the next, so that one busy client can't starve the others.
pub const READ_BATCH: usize = 16;
/// A handler run on the dispatcher thread that takes longer than this is
/// counted ([`ServerStats::slow_handlers`]) and logged: the first at once,
/// later ones in a summary per method at most once per
/// [`SLOW_LOG_INTERVAL`]. On the device (single core) normal jitter reaches
/// about 30 ms in steady state and 47 ms at start-up (journal, 48 h to
/// 2026-12-18: the datalogger's `checkpoint` p50 10 ms, p99 24 ms; 5 ms
/// logged about once a minute); 50 ms is above that and still catches
/// real stalls (the device-sim soak's 124–198 ms).
pub const SLOW_HANDLER: Duration = Duration::from_millis(50);
/// How often a dispatcher logs its summary of slow handlers at most.
pub const SLOW_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// The most messages a [`Drain`] reads from one connection: what is queued
/// on it, bounded, so a sender that keeps sending can't hold the drain.
pub const DRAIN_LIMIT: usize = 4096;

/// Work a service asks of its dispatcher before it reads on (the
/// datalogger's commit checkpoints, a reconnecting sender, `flush`): first
/// accept the connections waiting on the listener and read every
/// connection that hasn't passed its hello to its current end (a client
/// whose `connect` returned before the drain has sent its hello and what
/// followed, but the dispatcher may not have seen it yet: the service
/// learns of it, and of its messages, only so); then read each connection
/// in `conns` to its current end (what is queued on it, at most
/// [`DRAIN_LIMIT`] messages), dispatching every message as usual; with
/// `close`, then close it ([`Service::connection_closed`]); then run
/// `then`, on the dispatcher.
///
/// A connection that is being read already (the drain was asked for by
/// one of its own messages, or by a drain inside such a read) is skipped:
/// it is never read past the message being dispatched. In a drain with
/// `close` such a connection is closed once its read in progress is done,
/// and `then` waits until it is closed; if the drain came from a hello,
/// that new connection is not read before `then` ran. So a restarted
/// sender's new state never comes before the end of its old one.
pub struct Drain {
    /// The connections to read.
    pub conns: Vec<ConnId>,
    /// Close each one after reading it.
    pub close: bool,
    /// Runs after the connections were read.
    pub then: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for Drain {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Drain").field("conns", &self.conns).field("close", &self.close).finish()
    }
}

/// Who answers a method (design.md 3.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Class {
    /// The dispatcher runs the handler and it replies at once. Leaf locks
    /// only; no cq calls; no waiting.
    Inline,
    /// The dispatcher runs the handler, which validates and hands the
    /// [`Responder`] to a thread that already exists; that thread replies.
    Deferred,
    /// The request is queued on the named lane; its thread runs the handler.
    Lane(&'static str),
    /// A one-way message: the dispatcher runs
    /// [`Service::handle_oneway`]; there is no reply.
    OneWay,
    /// A subscription: the dispatcher runs [`Service::listen`] with a
    /// [`StreamSink`]; there is no reply.
    Listen,
}

/// How a method treats its deadline (design.md §3.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum MethodKind {
    /// Reads state; dropped when expired.
    Read,
    /// Changes state; dropped when expired, so a switch-on never runs
    /// after its caller gave up.
    Mutate,
    /// Never expired.
    Always,
    /// A switch-off: never expired.
    Safety,
}

/// Identifies one accepted connection of a [`Server`], unique across all of
/// its listeners for the server's life (never reused). A service uses it to
/// tie state to a connection (a subscription, a reactor's link) and drop it
/// in [`Service::connection_closed`].
pub type ConnId = u64;

/// A method's class and deadline kind, as the service declares them.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct MethodSpec {
    /// Who answers.
    pub class: Class,
    /// How the deadline is treated.
    pub kind: MethodKind,
}

/// One received request or one-way message.
#[derive(Debug)]
pub struct Request {
    /// The method id.
    pub command: u16,
    /// The connection it came on.
    pub conn: ConnId,
    /// The client's request id (0 for one-way messages).
    pub request_id: u64,
    /// The sender's pid, as the client wrote it.
    pub sender: u32,
    /// The absolute deadline, if any.
    pub deadline: Option<MonoNs>,
    /// The method's deadline kind, from [`Service::spec`].
    pub kind: MethodKind,
    /// The client's name from its hello, for logs.
    pub client: Arc<str>,
    /// The body (MessagePack, by convention).
    pub body: Vec<u8>,
}

impl Request {
    /// Whether the request may no longer run: a `Read` or `Mutate` request
    /// whose deadline has passed. `Always` and `Safety` never expire.
    pub fn is_expired(&self) -> bool {
        matches!(self.kind, MethodKind::Read | MethodKind::Mutate) && self.deadline.is_some_and(MonoNs::has_passed)
    }
}

/// A service served by a [`Server`].
pub trait Service: Send + Sync + 'static {
    /// The class and deadline kind of `command`, or `None` if the service
    /// has no such command. The kind may depend on the body (e.g.
    /// `set_outputs` with all levels 0 is `Safety`). Runs on the
    /// dispatcher: must be quick.
    fn spec(&self, command: u16, body: &[u8]) -> Option<MethodSpec>;

    /// Handles an `Inline`, `Deferred` or `Lane` request. Runs on the
    /// dispatcher (`Inline`, `Deferred`) or on the lane's thread (`Lane`).
    fn handle(&self, req: Request, responder: Responder);

    /// Handles a `OneWay` message, on the dispatcher.
    fn handle_oneway(&self, req: Request) {
        tracing::warn!(command = req.command, "one-way message for a service that takes none; dropped");
    }

    /// Asked by the dispatcher right after every
    /// [`handle_oneway`](Self::handle_oneway): a [`Drain`] to do before it
    /// reads the next message. By default none.
    fn after_oneway(&self) -> Option<Drain> {
        None
    }

    /// A connection passed its hello (`client`: its name, `instance_id`:
    /// the client process's instance). On the dispatcher, before anything
    /// else is read from it; a returned [`Drain`] is done first. Must be
    /// quick. By default nothing.
    fn connection_opened(&self, conn: ConnId, client: &str, instance_id: u64) -> Option<Drain> {
        let _ = (conn, client, instance_id);
        None
    }

    /// Starts a subscription (`Listen`), on the dispatcher. Keep the sink
    /// and push items to it from any thread.
    fn listen(&self, req: Request, sink: StreamSink) {
        tracing::warn!(command = req.command, "listen for a service without subscriptions; closed");
        sink.close();
    }

    /// The connection `conn` is gone. Called once per connection that
    /// passed its hello, on the dispatcher, when it removes the connection
    /// (end of file, an error, a shutdown by a [`Responder`] or
    /// [`StreamSink`], the server's stop), after everything read from it
    /// was dispatched. Requests queued on lanes or handed to other threads
    /// may still be running. Must be quick, like an `Inline` handler.
    fn connection_closed(&self, conn: ConnId) {
        let _ = conn;
    }

    /// The name of method `command`, for logs. By default none.
    fn method_name(&self, command: u16) -> Option<&'static str> {
        let _ = command;
        None
    }
}

/// Counters for tests and health checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerStats {
    /// Connections open now, on all listeners.
    pub connections: usize,
    /// Connections accepted since the start.
    pub accepted: u64,
    /// Handlers on a dispatcher thread that took longer than
    /// [`SLOW_HANDLER`].
    pub slow_handlers: u64,
}

// ---------------------------------------------------------------------
// Connections, responders, sinks

/// Wakes a dispatcher from another thread: to run posted jobs, or to stop.
struct Waker {
    efd: OwnedFd,
    jobs: Mutex<Vec<Job>>,
    stop: AtomicBool,
}

/// Run once when a watched fd hangs up.
type OnHangup = Box<dyn FnOnce() + Send>;

/// Work posted to a dispatcher from another thread ([`Poster`]).
enum Job {
    /// Read every connection, the waiting ones included, to its current
    /// end (a [`Drain`] of all), then run the closure.
    DrainAll(Box<dyn FnOnce() + Send>),
    /// Watch `fd` for a hang-up (`EPOLLRDHUP`); run the closure once when it
    /// comes, then close the fd.
    Watch(OwnedFd, OnHangup),
}

impl Waker {
    fn new() -> io::Result<Waker> {
        // SAFETY: plain eventfd(2); on success we own the fd.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Waker {
            efd: unsafe { OwnedFd::from_raw_fd(fd) },
            jobs: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        })
    }

    fn wake(&self) {
        let one: u64 = 1;
        // SAFETY: write 8 bytes from a live u64. A full counter (EAGAIN)
        // still leaves the eventfd readable, which is all we need.
        unsafe { libc::write(self.efd.as_raw_fd(), (&one as *const u64).cast(), 8) };
    }

    fn drain(&self) {
        let mut v: u64 = 0;
        // SAFETY: read 8 bytes into a live u64.
        unsafe { libc::read(self.efd.as_raw_fd(), (&mut v as *mut u64).cast(), 8) };
    }
}

/// One accepted connection. It owns the fd, so a reply can never reach a
/// later connection that reused the fd number; the fd closes when the
/// dispatcher and the last [`Responder`] and [`StreamSink`] let go.
struct Conn {
    fd: OwnedFd,
    id: u64,
    pid: u32,
    shut: AtomicBool,
}

impl Conn {
    fn is_shut(&self) -> bool {
        self.shut.load(Ordering::Acquire)
    }

    fn send(&self, msg: &[u8]) -> Result<(), SendError> {
        if self.is_shut() {
            return Err(SendError::PeerGone);
        }
        sock::send(self.fd.as_fd(), msg)
    }

    /// Shuts the connection down from any thread: the client sees end of
    /// file. Takes no lock: `shutdown(2)` makes the fd report a hang-up
    /// in the dispatcher's `epoll`, and the dispatcher removes a shut
    /// connection when it sees that event.
    fn shut_down(&self) {
        if !self.shut.swap(true, Ordering::AcqRel) {
            sock::shutdown(self.fd.as_fd());
        }
    }
}

fn refusal_body(reason: RefuseReason, detail: &str) -> Vec<u8> {
    codec::encode(&Refusal { reason, detail: detail.to_owned() }).expect("a refusal always encodes")
}

/// Sends a reply. On a full buffer (`EAGAIN`, `ENOBUFS`, `ENOMEM`) the
/// connection is shut down: the client's waiter sees end of file
/// ("outcome unknown") and reconnects. A closed connection drops it. A
/// reply larger than [`MAX_MESSAGE`] (it should never happen) shuts the
/// connection down too, logged: the caller sees a lost connection.
fn send_reply(conn: &Conn, kind: MsgKind, status: Status, command: u16, request_id: u64, body: &[u8]) {
    if REPLY_HEADER + body.len() > MAX_MESSAGE {
        tracing::error!(conn = conn.id, command, len = body.len(), "reply larger than the maximum; closing the connection");
        conn.shut_down();
        return;
    }
    let h = ReplyHeader { kind, status, command, sender: conn.pid, request_id };
    match conn.send(&wire::encode_reply(&h, body)) {
        Ok(()) => {}
        Err(SendError::PeerGone) => {
            tracing::debug!(conn = conn.id, command, "reply to a closed connection dropped");
        }
        Err(e) => {
            tracing::warn!(conn = conn.id, command, "cannot send reply ({e}); closing the connection");
            conn.shut_down();
        }
    }
}

/// The right to answer one request, from any thread. It holds the
/// connection (never a raw fd number) and the request id.
///
/// Dropped without an answer, it refuses with
/// [`RefuseReason::Dropped`] (outcome unknown to the client). Answers to a
/// connection that has closed are dropped silently.
pub struct Responder {
    conn: Arc<Conn>,
    command: u16,
    request_id: u64,
    answered: bool,
}

impl Responder {
    fn new(conn: Arc<Conn>, command: u16, request_id: u64) -> Responder {
        Responder { conn, command, request_id, answered: false }
    }

    /// The method id of the request.
    pub fn command(&self) -> u16 {
        self.command
    }

    /// The request id.
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Whether the connection is gone (the answer would be dropped).
    pub fn is_closed(&self) -> bool {
        self.conn.is_shut()
    }

    fn reply(mut self, status: Status, body: &[u8]) {
        self.answered = true;
        send_reply(&self.conn, MsgKind::Reply, status, self.command, self.request_id, body);
    }

    /// Answers with the method's result.
    pub fn ok(self, body: &[u8]) {
        self.reply(Status::Ok, body);
    }

    /// Answers with the method's domain error.
    pub fn err(self, body: &[u8]) {
        self.reply(Status::DomainError, body);
    }

    /// Refuses the request.
    pub fn refuse(self, reason: RefuseReason) {
        self.refuse_with(reason, "");
    }

    /// Refuses the request, with a detail for the client's logs.
    pub fn refuse_with(self, reason: RefuseReason, detail: &str) {
        self.reply(Status::Refused, &refusal_body(reason, detail));
    }
}

impl Drop for Responder {
    fn drop(&mut self) {
        if !self.answered {
            self.answered = true;
            send_reply(
                &self.conn,
                MsgKind::Reply,
                Status::Refused,
                self.command,
                self.request_id,
                &refusal_body(RefuseReason::Dropped, "the handler dropped the request"),
            );
        }
    }
}

impl std::fmt::Debug for Responder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Responder").field("conn", &self.conn.id).field("command", &self.command).field("request_id", &self.request_id).finish()
    }
}

/// Why a stream item wasn't sent.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum StreamError {
    /// The subscription is over: the subscriber closed it, or was too slow
    /// and was disconnected. Drop the sink.
    #[error("subscription closed")]
    Closed,
    /// The item is larger than the maximum; it was not sent, the
    /// subscription stays.
    #[error("stream item too large")]
    TooLarge,
}

/// The sending end of a subscription. Cheap to clone; `Send`; usable from
/// any thread.
#[derive(Clone)]
pub struct StreamSink {
    conn: Arc<Conn>,
    command: u16,
    seq: Arc<AtomicU64>,
}

impl StreamSink {
    /// Pushes one item. On a full buffer the subscriber is too slow: the
    /// connection is closed (it catches up from the database) and the
    /// result is [`StreamError::Closed`].
    pub fn push(&self, body: &[u8]) -> Result<(), StreamError> {
        if REPLY_HEADER + body.len() > MAX_MESSAGE {
            return Err(StreamError::TooLarge);
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let h = ReplyHeader { kind: MsgKind::StreamItem, status: Status::Ok, command: self.command, sender: self.conn.pid, request_id: seq };
        match self.conn.send(&wire::encode_reply(&h, body)) {
            Ok(()) => Ok(()),
            Err(SendError::TooLarge) => Err(StreamError::TooLarge),
            Err(SendError::PeerGone) => Err(StreamError::Closed),
            Err(e) => {
                tracing::warn!(conn = self.conn.id, "subscriber too slow ({e}); disconnecting it");
                self.conn.shut_down();
                Err(StreamError::Closed)
            }
        }
    }

    /// Pushes one item of a stream's start (design.md 7.7): on a full
    /// buffer it sleeps `retry` and sends again, and closes the
    /// subscription only after `give_up` without progress.
    pub fn push_retrying(&self, body: &[u8], retry: std::time::Duration, give_up: std::time::Duration) -> Result<(), StreamError> {
        if REPLY_HEADER + body.len() > MAX_MESSAGE {
            return Err(StreamError::TooLarge);
        }
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let h = ReplyHeader { kind: MsgKind::StreamItem, status: Status::Ok, command: self.command, sender: self.conn.pid, request_id: seq };
        let msg = wire::encode_reply(&h, body);
        let since = std::time::Instant::now();
        loop {
            if self.conn.is_shut() {
                return Err(StreamError::Closed);
            }
            match self.conn.send(&msg) {
                Ok(()) => return Ok(()),
                Err(SendError::TooLarge) => return Err(StreamError::TooLarge),
                Err(SendError::PeerGone) => return Err(StreamError::Closed),
                Err(e) if since.elapsed() >= give_up => {
                    tracing::warn!(conn = self.conn.id, "subscriber made no progress for {give_up:?} ({e}); disconnecting it");
                    self.conn.shut_down();
                    return Err(StreamError::Closed);
                }
                Err(_) => std::thread::sleep(retry),
            }
        }
    }

    /// Whether the subscription is over.
    pub fn is_closed(&self) -> bool {
        self.conn.is_shut()
    }

    /// Ends the subscription: the subscriber sees end of file.
    pub fn close(&self) {
        self.conn.shut_down();
    }
}

impl std::fmt::Debug for StreamSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamSink").field("conn", &self.conn.id).field("command", &self.command).finish()
    }
}

// ---------------------------------------------------------------------
// Lanes

struct LaneQueue {
    items: VecDeque<(Request, Responder)>,
    stop: bool,
}

struct Lane {
    queue: Mutex<LaneQueue>,
    cv: Condvar,
}

impl Lane {
    fn push(&self, req: Request, responder: Responder) {
        let mut q = self.queue.lock().unwrap();
        if q.stop {
            drop(q);
            responder.refuse(RefuseReason::ShuttingDown);
            return;
        }
        q.items.push_back((req, responder));
        self.cv.notify_one();
    }

    fn run(&self, name: &str, service: &dyn Service) {
        loop {
            let (req, responder) = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if q.stop {
                        let rest = std::mem::take(&mut q.items);
                        drop(q);
                        for (_, r) in rest {
                            r.refuse(RefuseReason::ShuttingDown);
                        }
                        return;
                    }
                    if let Some(item) = q.items.pop_front() {
                        break item;
                    }
                    q = self.cv.wait(q).unwrap();
                }
            };
            // The request may have waited behind slow work: check again.
            if req.is_expired() {
                tracing::debug!(lane = name, command = req.command, "expired while queued on the lane; not run");
                responder.refuse(RefuseReason::Expired);
                continue;
            }
            let command = req.command;
            if catch_unwind(AssertUnwindSafe(|| service.handle(req, responder))).is_err() {
                tracing::error!(lane = name, command, "handler panicked");
            }
        }
    }

    fn stop(&self) {
        self.queue.lock().unwrap().stop = true;
        self.cv.notify_all();
    }
}

// ---------------------------------------------------------------------
// The dispatcher

struct Shared {
    service: Arc<dyn Service>,
    service_name: String,
    version: String,
    instance_id: u64,
    pid: u32,
    lanes: HashMap<&'static str, Arc<Lane>>,
    /// The scheduling of the lanes' threads (default normal).
    lane_sched: HashMap<&'static str, Sched>,
    stream_buffer: usize,
    connections: AtomicUsize,
    accepted: AtomicU64,
    slow_handlers: AtomicU64,
    /// The next [`ConnId`], shared by the listeners so ids are unique
    /// across them. Starts above the two `epoll` tokens below, since a
    /// connection's id is also its token.
    next_conn: AtomicU64,
}

const TOKEN_LISTENER: u64 = 0;
const TOKEN_WAKER: u64 = 1;

struct ConnState {
    conn: Arc<Conn>,
    /// The client's name, once its hello was accepted.
    client: Option<Arc<str>>,
    peer_pid: Option<u32>,
}

struct Dispatcher {
    shared: Arc<Shared>,
    label: &'static str,
    epfd: OwnedFd,
    listener: OwnedFd,
    waker: Arc<Waker>,
    reply_buffer: usize,
    conns: HashMap<ConnId, ConnState>,
    buf: Vec<u8>,
    /// Hang-up watches ([`Job::Watch`]) by token.
    watches: HashMap<u64, (OwnedFd, OnHangup)>,
    /// Connections being read now, outermost first (nested drains skip
    /// them).
    reading: Vec<ConnId>,
    /// Connections closed once their read in progress is done (skipped by a
    /// closing drain).
    close_after_read: Vec<ConnId>,
    /// New connections not read until their hello's drain is done.
    blocked: Vec<ConnId>,
    /// Closing drains waiting for skipped connections to be closed.
    deferred: Vec<Deferred>,
    /// Slow handlers not yet logged.
    slow: std::cell::RefCell<SlowLog>,
}

/// The rest of a closing [`Drain`] whose connections were being read.
struct Deferred {
    /// Not closed yet.
    waiting: Vec<ConnId>,
    then: Option<Box<dyn FnOnce() + Send>>,
    /// The connection whose hello asked for the drain: read again after
    /// `then`.
    origin: Option<ConnId>,
}

/// Slow handlers on one dispatcher, summarised per method.
#[derive(Default)]
struct SlowLog {
    /// When the last line was logged.
    last: Option<Instant>,
    /// Since then: count and longest per command.
    pending: std::collections::BTreeMap<u16, (u64, Duration)>,
}

/// The outcome of one message: keep the connection or close it.
enum Next {
    Keep,
    Close,
}

fn epoll_add(epfd: &OwnedFd, fd: i32, events: u32, token: u64) -> io::Result<()> {
    let mut ev = libc::epoll_event { events, u64: token };
    // SAFETY: epoll_ctl with a live event.
    if unsafe { libc::epoll_ctl(epfd.as_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

impl Dispatcher {
    fn new(shared: Arc<Shared>, label: &'static str, listener: OwnedFd, reply_buffer: usize) -> io::Result<Dispatcher> {
        // SAFETY: plain epoll_create1; on success we own the fd.
        let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let epfd = unsafe { OwnedFd::from_raw_fd(fd) };
        let waker = Arc::new(Waker::new()?);
        epoll_add(&epfd, listener.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_LISTENER)?;
        epoll_add(&epfd, waker.efd.as_raw_fd(), libc::EPOLLIN as u32, TOKEN_WAKER)?;
        Ok(Dispatcher {
            shared,
            label,
            epfd,
            listener,
            waker,
            reply_buffer,
            conns: HashMap::new(),
            buf: vec![0; MAX_MESSAGE + 1],
            watches: HashMap::new(),
            reading: Vec::new(),
            close_after_read: Vec::new(),
            blocked: Vec::new(),
            deferred: Vec::new(),
            slow: Default::default(),
        })
    }

    fn run(mut self) {
        let mut events = vec![libc::epoll_event { events: 0, u64: 0 }; 64];
        loop {
            self.log_slow(false);
            // SAFETY: epoll_wait into a live buffer of `events.len()` entries.
            let n = unsafe { libc::epoll_wait(self.epfd.as_raw_fd(), events.as_mut_ptr(), events.len() as i32, -1) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                tracing::error!(dispatcher = self.label, "epoll_wait: {e}; dispatcher stops");
                self.close_all();
                return;
            }
            // Level-triggered: a connection with more than READ_BATCH
            // messages queued is reported again in the next round, after
            // the others.
            for ev in &events[..n as usize] {
                let token = ev.u64;
                match token {
                    TOKEN_LISTENER => self.accept_all(),
                    TOKEN_WAKER => {
                        self.waker.drain();
                        if self.waker.stop.load(Ordering::Acquire) {
                            self.close_all();
                            return;
                        }
                        let jobs = std::mem::take(&mut *self.waker.jobs.lock().unwrap());
                        for job in jobs {
                            self.run_job(job);
                        }
                    }
                    id if self.watches.contains_key(&id) => {
                        let (fd, f) = self.watches.remove(&id).expect("checked");
                        // SAFETY: EPOLL_CTL_DEL of an fd we still hold.
                        unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_DEL, fd.as_raw_fd(), std::ptr::null_mut()) };
                        drop(fd);
                        if catch_unwind(AssertUnwindSafe(f)).is_err() {
                            tracing::error!(dispatcher = self.label, "hang-up watch panicked");
                        }
                    }
                    // Shut down by a responder or a sink (`Conn::shut_down`):
                    // its hang-up; removed without reading further.
                    id if self.conns.get(&id).is_some_and(|c| c.conn.is_shut()) => self.remove(id),
                    id => self.read_conn(id),
                }
            }
        }
    }

    fn run_job(&mut self, job: Job) {
        match job {
            Job::DrainAll(then) => {
                // The waiting and the fresh connections are read by the
                // drain itself.
                let conns: Vec<ConnId> = self.conns.iter().filter(|(_, c)| c.client.is_some()).map(|(&id, _)| id).collect();
                self.run_drain(Drain { conns, close: false, then: Some(then) }, None);
            }
            Job::Watch(fd, f) => {
                let token = self.shared.next_conn.fetch_add(1, Ordering::Relaxed);
                match epoll_add(&self.epfd, fd.as_raw_fd(), libc::EPOLLRDHUP as u32, token) {
                    Ok(()) => {
                        self.watches.insert(token, (fd, f));
                    }
                    Err(e) => {
                        tracing::warn!(dispatcher = self.label, "epoll_ctl for a hang-up watch: {e}; firing it now");
                        f();
                    }
                }
            }
        }
    }

    /// Does a [`Drain`]: accepts the waiting connections and reads the
    /// ones without a hello, then reads each connection of `conns` to its
    /// current end (at most [`DRAIN_LIMIT`] messages), closes it if asked,
    /// then runs `then`. `origin`: the connection whose hello asked for it.
    fn run_drain(&mut self, d: Drain, origin: Option<ConnId>) {
        self.accept_all();
        let fresh: Vec<ConnId> = self.conns.iter().filter(|(_, c)| c.client.is_none()).map(|(&id, _)| id).collect();
        for id in fresh {
            self.drain_one(id);
        }
        let mut skipped = Vec::new();
        for id in d.conns {
            if self.drain_one(id) {
                if d.close {
                    self.remove(id);
                }
            } else if d.close && self.conns.contains_key(&id) {
                // Being read further out: closed when that read is done.
                self.close_after_read.push(id);
                skipped.push(id);
            }
        }
        if skipped.is_empty() {
            self.run_then(d.then);
        } else {
            if let Some(o) = origin {
                self.blocked.push(o);
            }
            self.deferred.push(Deferred { waiting: skipped, then: d.then, origin });
        }
    }

    fn run_then(&self, then: Option<Box<dyn FnOnce() + Send>>) {
        if let Some(f) = then {
            if catch_unwind(AssertUnwindSafe(f)).is_err() {
                tracing::error!(dispatcher = self.label, "a drain's continuation panicked");
            }
        }
    }

    /// Reads `id` to its current end, unless it is being read already or
    /// waits for its hello's drain (then `false`).
    fn drain_one(&mut self, id: ConnId) -> bool {
        if self.reading.contains(&id) || self.blocked.contains(&id) {
            return false;
        }
        self.read_some(id, DRAIN_LIMIT);
        true
    }

    fn accept_all(&mut self) {
        loop {
            match sock::accept(self.listener.as_fd()) {
                Ok(Some(fd)) => {
                    if let Err(e) = sock::set_send_buffer(fd.as_fd(), self.reply_buffer) {
                        tracing::warn!(dispatcher = self.label, "cannot set the send buffer: {e}");
                    }
                    let id = self.shared.next_conn.fetch_add(1, Ordering::Relaxed);
                    let peer_pid = sock::peer_pid(fd.as_fd());
                    let events = (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
                    if let Err(e) = epoll_add(&self.epfd, fd.as_raw_fd(), events, id) {
                        tracing::error!(dispatcher = self.label, "epoll_ctl: {e}; connection dropped");
                        continue;
                    }
                    let conn = Arc::new(Conn {
                        fd,
                        id,
                        pid: self.shared.pid,
                        shut: AtomicBool::new(false),
                    });
                    self.conns.insert(id, ConnState { conn, client: None, peer_pid });
                    self.shared.connections.fetch_add(1, Ordering::Relaxed);
                    self.shared.accepted.fetch_add(1, Ordering::Relaxed);
                }
                Ok(None) => return,
                Err(e) => {
                    // Typically EMFILE. The listener stays readable, so
                    // don't spin on it.
                    tracing::error!(dispatcher = self.label, "accept: {e}");
                    std::thread::sleep(Duration::from_millis(10));
                    return;
                }
            }
        }
    }

    /// Removes a connection: out of `epoll` at once (a level-triggered
    /// hang-up would spin the loop otherwise), shut down so the client
    /// sees end of file. The fd closes when the last responder lets go.
    ///
    /// Every path that closes a connection comes through here, after the
    /// reads that preceded it, so this is where the service learns of it
    /// ([`Service::connection_closed`]), for connections that passed their
    /// hello (the service never saw the others).
    fn remove(&mut self, id: ConnId) {
        let Some(st) = self.conns.remove(&id) else { return };
        st.conn.shut.store(true, Ordering::Release);
        sock::shutdown(st.conn.fd.as_fd());
        // SAFETY: EPOLL_CTL_DEL of an fd we still hold.
        unsafe { libc::epoll_ctl(self.epfd.as_raw_fd(), libc::EPOLL_CTL_DEL, st.conn.fd.as_raw_fd(), std::ptr::null_mut()) };
        self.shared.connections.fetch_sub(1, Ordering::Relaxed);
        self.close_after_read.retain(|&x| x != id);
        self.blocked.retain(|&x| x != id);
        if st.client.is_some() {
            let service = &*self.shared.service;
            if catch_unwind(AssertUnwindSafe(|| service.connection_closed(id))).is_err() {
                tracing::error!(dispatcher = self.label, conn = id, "Service::connection_closed panicked");
            }
        }
        // Closing drains that waited for it.
        let mut ready = Vec::new();
        let mut i = 0;
        while i < self.deferred.len() {
            self.deferred[i].waiting.retain(|&x| x != id);
            if self.deferred[i].waiting.is_empty() {
                ready.push(self.deferred.remove(i));
            } else {
                i += 1;
            }
        }
        for d in ready {
            if let Some(o) = d.origin {
                self.blocked.retain(|&x| x != o);
            }
            self.run_then(d.then);
        }
    }

    fn close_all(&mut self) {
        self.log_slow(true);
        let ids: Vec<u64> = self.conns.keys().copied().collect();
        for id in ids {
            self.remove(id);
        }
    }

    /// Reads up to READ_BATCH messages. At end of file everything queued
    /// has been read and dispatched (a client that sent and went away has
    /// still delivered its requests): only then is the connection closed.
    fn read_conn(&mut self, id: u64) {
        self.read_some(id, READ_BATCH);
    }

    /// Reads up to `max` messages from `id`, until nothing is queued; at end
    /// of file the connection is removed. Not while it waits for its
    /// hello's drain; closed afterwards if a closing drain skipped it.
    fn read_some(&mut self, id: u64, max: usize) {
        if self.blocked.contains(&id) {
            return;
        }
        self.reading.push(id);
        self.read_some_inner(id, max);
        let close = self.close_after_read.contains(&id);
        if close {
            // A closing drain skipped it: to its current end, then closed.
            self.read_some_inner(id, DRAIN_LIMIT);
        }
        if let Some(i) = self.reading.iter().rposition(|&x| x == id) {
            self.reading.remove(i);
        }
        if close {
            self.remove(id);
        }
    }

    fn read_some_inner(&mut self, id: u64, max: usize) {
        for _ in 0..max {
            if self.blocked.contains(&id) {
                // Its hello's drain waits for an older connection.
                return;
            }
            let Some(st) = self.conns.get(&id) else { return };
            if st.conn.is_shut() {
                self.remove(id);
                return;
            }
            let conn = st.conn.clone();
            match sock::recv(conn.fd.as_fd(), &mut self.buf) {
                Ok(0) => {
                    self.remove(id);
                    return;
                }
                Ok(n) => {
                    if let Next::Close = self.on_message(id, &conn, n) {
                        self.remove(id);
                        return;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                // The client closed with our replies unread. Its queued
                // requests may still follow; the error is reported once.
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(e) => {
                    tracing::debug!(dispatcher = self.label, conn = id, "recv: {e}; closing");
                    self.remove(id);
                    return;
                }
            }
        }
    }

    fn on_message(&mut self, id: u64, conn: &Arc<Conn>, n: usize) -> Next {
        let (h, body) = match wire::parse(&self.buf[..n]) {
            Ok(Message::Request(h, body)) => (h, body.to_vec()),
            Ok(Message::Reply(h, _)) => {
                tracing::warn!(dispatcher = self.label, conn = id, "protocol error: a client sent a {:?}; closing", h.kind);
                return Next::Close;
            }
            Err(e) => {
                tracing::warn!(dispatcher = self.label, conn = id, "protocol error: {e}; closing");
                return Next::Close;
            }
        };
        let st = self.conns.get_mut(&id).expect("connection is registered");
        let Some(client) = st.client.clone() else {
            return self.on_hello(id, conn, &h, &body);
        };
        if h.kind == MsgKind::Hello {
            tracing::warn!(dispatcher = self.label, %client, "protocol error: second hello; closing");
            return Next::Close;
        }
        self.dispatch(conn, client, h, body);
        Next::Keep
    }

    fn on_hello(&mut self, id: u64, conn: &Arc<Conn>, h: &RequestHeader, body: &[u8]) -> Next {
        if h.kind != MsgKind::Hello {
            tracing::warn!(dispatcher = self.label, conn = id, "protocol error: first message is a {:?}, not a hello; closing", h.kind);
            return Next::Close;
        }
        let hello: Hello = match codec::decode(body) {
            Ok(hello) => hello,
            Err(e) => {
                tracing::warn!(dispatcher = self.label, conn = id, "protocol error: bad hello ({e}); closing");
                return Next::Close;
            }
        };
        let shared = &self.shared;
        if hello.service != shared.service_name || hello.version != shared.version {
            let detail = format!(
                "hello mismatch: client {:?} wants service {:?} version {:?}; this is {:?} version {:?}",
                hello.client, hello.service, hello.version, shared.service_name, shared.version
            );
            tracing::error!(dispatcher = self.label, "{detail}; closing");
            let body = refusal_body(RefuseReason::ProtocolError, &detail);
            send_reply(conn, MsgKind::Reply, Status::Refused, 0, 0, &body);
            return Next::Close;
        }
        let st = self.conns.get_mut(&id).expect("connection is registered");
        if st.peer_pid.is_some_and(|p| p != h.sender) {
            // A socket inherited across fork: harmless, but worth a note.
            tracing::debug!(client = hello.client, sender = h.sender, peer = ?st.peer_pid, "hello's sender differs from SO_PEERCRED");
        }
        st.client = Some(hello.client.as_str().into());
        let reply = HelloReply { version: shared.version.clone(), instance_id: shared.instance_id };
        send_reply(conn, MsgKind::Reply, Status::Ok, 0, 0, &codec::encode(&reply).expect("hello reply encodes"));
        let service = shared.service.clone();
        let opened = catch_unwind(AssertUnwindSafe(|| service.connection_opened(id, &hello.client, hello.instance_id)));
        match opened {
            Ok(Some(d)) => self.run_drain(d, Some(id)),
            Ok(None) => {}
            Err(_) => tracing::error!(dispatcher = self.label, "Service::connection_opened panicked"),
        }
        Next::Keep
    }

    fn dispatch(&mut self, conn: &Arc<Conn>, client: Arc<str>, h: RequestHeader, body: Vec<u8>) {
        let shared = self.shared.clone();
        let is_call = h.kind == MsgKind::Request;
        let responder = || Responder::new(conn.clone(), h.command, h.request_id);
        let spec = match catch_unwind(AssertUnwindSafe(|| shared.service.spec(h.command, &body))) {
            Ok(spec) => spec,
            Err(_) => {
                tracing::error!(command = h.command, "Service::spec panicked");
                None
            }
        };
        let Some(spec) = spec else {
            if is_call {
                responder().refuse_with(RefuseReason::UnknownCommand, &format!("command {}", h.command));
            } else {
                tracing::warn!(%client, command = h.command, "one-way message with an unknown command; dropped");
            }
            return;
        };
        if matches!(spec.class, Class::OneWay | Class::Listen) == is_call {
            if is_call {
                responder().refuse_with(RefuseReason::ProtocolError, &format!("command {} is one-way", h.command));
            } else {
                tracing::warn!(%client, command = h.command, "one-way message for a call; dropped");
            }
            return;
        }
        let req = Request {
            command: h.command,
            conn: conn.id,
            request_id: h.request_id,
            sender: h.sender,
            deadline: (h.deadline != 0).then_some(MonoNs::from_nanos(h.deadline)),
            kind: spec.kind,
            client,
            body,
        };
        if req.is_expired() {
            tracing::debug!(client = %req.client, command = req.command, "expired before dispatch; not run");
            if is_call {
                responder().refuse(RefuseReason::Expired);
            }
            return;
        }
        let service = &*shared.service;
        match spec.class {
            Class::Inline | Class::Deferred => {
                let r = responder();
                self.timed(h.command, || service.handle(req, r));
            }
            Class::Lane(name) => match shared.lanes.get(name) {
                Some(lane) => lane.push(req, responder()),
                None => {
                    tracing::error!(command = h.command, lane = name, "no such lane");
                    responder().refuse_with(RefuseReason::ProtocolError, &format!("server has no lane {name:?}"));
                }
            },
            Class::OneWay => {
                self.timed(h.command, || service.handle_oneway(req));
                if let Some(d) = service.after_oneway() {
                    self.run_drain(d, None);
                }
            }
            Class::Listen => {
                if let Err(e) = sock::set_send_buffer(conn.fd.as_fd(), shared.stream_buffer) {
                    tracing::warn!("cannot set the stream buffer: {e}");
                }
                let sink = StreamSink { conn: conn.clone(), command: h.command, seq: Arc::new(AtomicU64::new(0)) };
                self.timed(h.command, || service.listen(req, sink));
            }
        }
    }

    /// Runs a handler on the dispatcher. A panic is logged (the responder
    /// then refuses with `Dropped`); a slow handler is logged and counted.
    fn timed(&self, command: u16, f: impl FnOnce()) {
        let start = Instant::now();
        if catch_unwind(AssertUnwindSafe(f)).is_err() {
            tracing::error!(dispatcher = self.label, command, "handler panicked");
        }
        let took = start.elapsed();
        if took > SLOW_HANDLER {
            self.shared.slow_handlers.fetch_add(1, Ordering::Relaxed);
            {
                let mut s = self.slow.borrow_mut();
                let e = s.pending.entry(command).or_default();
                *e = (e.0 + 1, e.1.max(took));
            }
            self.log_slow(false);
        }
    }

    /// Logs the slow handlers not yet logged: at once if nothing was logged
    /// for [`SLOW_LOG_INTERVAL`] (or with `now`), else later. Every slow
    /// handler is counted; on a loaded single core preemption alone makes
    /// many of them (soak, 2026-12-16), so they are summarised.
    fn log_slow(&self, now: bool) {
        let mut s = self.slow.borrow_mut();
        if s.pending.is_empty() || !(now || s.last.is_none_or(|t| t.elapsed() >= SLOW_LOG_INTERVAL)) {
            return;
        }
        let since = s.last.map(|t| t.elapsed());
        s.last = Some(Instant::now());
        let list: Vec<String> = std::mem::take(&mut s.pending)
            .into_iter()
            .map(|(c, (n, max))| {
                let name = self.shared.service.method_name(c).map_or_else(|| format!("#{c}"), str::to_owned);
                format!("{name} {n}x (max {max:?})")
            })
            .collect();
        drop(s);
        match since {
            None => tracing::warn!(dispatcher = self.label, "handler on the dispatcher took longer than {SLOW_HANDLER:?}: {}", list.join(", ")),
            Some(d) => tracing::warn!(
                dispatcher = self.label,
                "handlers on the dispatcher that took longer than {SLOW_HANDLER:?} in the last {:.0} s: {}",
                d.as_secs_f64(),
                list.join(", ")
            ),
        }
    }
}

// ---------------------------------------------------------------------
// The server

/// Builds a [`Server`].
#[derive(Debug)]
pub struct ServerBuilder {
    service_name: String,
    version: String,
    stack: Option<PathBuf>,
    ext: Option<PathBuf>,
    lanes: Vec<&'static str>,
    stack_buffer: usize,
    ext_buffer: usize,
    stream_buffer: usize,
    dispatch_sched: Sched,
    lane_sched: HashMap<&'static str, Sched>,
}

impl ServerBuilder {
    /// The stack's listener (`<name>.sock`), served by `cq-dispatch`.
    pub fn listener(mut self, path: impl Into<PathBuf>) -> Self {
        self.stack = Some(path.into());
        self
    }

    /// The external listener (`<name>.ext.sock`, for the RPC service),
    /// served by `cq-dispatch-ext`.
    pub fn ext_listener(mut self, path: impl Into<PathBuf>) -> Self {
        self.ext = Some(path.into());
        self
    }

    /// Adds a lane: one thread `cq-lane-<name>` with a FIFO queue.
    pub fn lane(mut self, name: &'static str) -> Self {
        self.lanes.push(name);
        self
    }

    /// The scheduling of the dispatchers, `cq-dispatch` and
    /// `cq-dispatch-ext` alike (default normal): a real-time process runs
    /// both at its priority, so an outside request never holds a lock that
    /// a real-time thread waits for while it is preempted. Set by the
    /// thread itself ([`crate::rt`]).
    pub fn dispatcher_sched(mut self, s: Sched) -> Self {
        self.dispatch_sched = s;
        self
    }

    /// The scheduling of lane `name`'s thread (default normal).
    pub fn lane_sched(mut self, name: &'static str, s: Sched) -> Self {
        self.lane_sched.insert(name, s);
        self
    }

    /// Send buffer of connections on the stack's listener (default
    /// [`sock::CALL_BUFFER`]: call connections).
    pub fn reply_buffer(mut self, bytes: usize) -> Self {
        self.stack_buffer = bytes;
        self
    }

    /// Send buffer of a connection once it subscribes (default
    /// [`sock::STREAM_BUFFER`]).
    pub fn stream_buffer(mut self, bytes: usize) -> Self {
        self.stream_buffer = bytes;
        self
    }

    /// Binds the listeners, starts the lanes and the dispatchers.
    pub fn start<S: Service>(self, service: Arc<S>) -> io::Result<Server> {
        let mut bound = Vec::new();
        let mut paths = Vec::new();
        for (path, label, buffer) in [
            (&self.stack, "cq-dispatch", self.stack_buffer),
            (&self.ext, "cq-dispatch-ext", self.ext_buffer),
        ] {
            if let Some(path) = path {
                let fd = match sock::bind(path) {
                    Ok(fd) => fd,
                    Err(e) => {
                        remove_files(&paths);
                        return Err(e);
                    }
                };
                paths.push(path.clone());
                bound.push((fd, label, buffer));
            }
        }
        if bound.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a server needs at least one listener"));
        }
        let lanes: HashMap<&'static str, Arc<Lane>> = self
            .lanes
            .iter()
            .map(|&n| (n, Arc::new(Lane { queue: Mutex::new(LaneQueue { items: VecDeque::new(), stop: false }), cv: Condvar::new() })))
            .collect();
        let shared = Arc::new(Shared {
            service,
            service_name: self.service_name,
            version: self.version,
            instance_id: random_u64(),
            pid: std::process::id(),
            lanes,
            lane_sched: self.lane_sched,
            stream_buffer: self.stream_buffer,
            connections: AtomicUsize::new(0),
            accepted: AtomicU64::new(0),
            slow_handlers: AtomicU64::new(0),
            next_conn: AtomicU64::new(TOKEN_WAKER + 1),
        });
        let mut server = Server { shared: shared.clone(), dispatchers: Vec::new(), lane_threads: Vec::new(), paths, stopped: false };
        for (&name, lane) in &shared.lanes {
            let lane = lane.clone();
            let sh = shared.clone();
            let sched = shared.lane_sched.get(name).copied().unwrap_or(crate::rt::NORMAL);
            let t = std::thread::Builder::new().name(format!("cq-lane-{name}")).spawn(move || {
                crate::rt::set_current(&format!("cq-lane-{name}"), sched);
                lane.run(name, &*sh.service)
            })?;
            server.lane_threads.push(t);
        }
        for (fd, label, buffer) in bound {
            let d = Dispatcher::new(shared.clone(), label, fd, buffer)?;
            let waker = d.waker.clone();
            let sched = self.dispatch_sched;
            let t = std::thread::Builder::new().name(label.to_owned()).spawn(move || {
                crate::rt::set_current(label, sched);
                d.run()
            })?;
            server.dispatchers.push((t, waker));
        }
        Ok(server)
    }
}

pub(crate) fn random_u64() -> u64 {
    let mut v: u64 = 0;
    // SAFETY: getrandom into a live u64.
    let n = unsafe { libc::getrandom((&mut v as *mut u64).cast(), 8, 0) };
    if n == 8 {
        return v;
    }
    // No entropy yet (very early boot): unique enough for restarts.
    (MonoNs::now().as_nanos() as u64) ^ (u64::from(std::process::id()) << 32)
}

fn remove_files(paths: &[PathBuf]) {
    for p in paths {
        let _ = std::fs::remove_file(p);
    }
}

/// Posts work to a dispatcher from any thread ([`Server::poster`]). Cheap
/// to clone. Work posted after the server stopped is dropped.
#[derive(Clone)]
pub struct Poster {
    waker: Arc<Waker>,
}

impl Poster {
    fn post(&self, job: Job) {
        self.waker.jobs.lock().unwrap().push(job);
        self.waker.wake();
    }

    /// Reads every connection to its current end (as a [`Drain`]), then
    /// runs `then` on the dispatcher.
    pub fn drain_all(&self, then: Box<dyn FnOnce() + Send>) {
        self.post(Job::DrainAll(then));
    }

    /// Watches `fd` (a socket of this process, typically a dup of a client
    /// connection) for a hang-up of its peer: `on_hangup` runs once on the
    /// dispatcher when it comes, then `fd` is closed. Nothing else is read
    /// from it.
    pub fn watch_hangup(&self, fd: OwnedFd, on_hangup: Box<dyn FnOnce() + Send>) {
        self.post(Job::Watch(fd, on_hangup));
    }
}

impl std::fmt::Debug for Poster {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Poster").finish_non_exhaustive()
    }
}

/// A running command-queue server.
///
/// Dropping it (or [`Server::shutdown`]) stops accepting, shuts every
/// connection down, stops the lanes (queued requests are refused with
/// `ShuttingDown`), joins the threads and removes the socket files.
/// Answers from `Deferred` jobs after that are dropped.
pub struct Server {
    shared: Arc<Shared>,
    dispatchers: Vec<(JoinHandle<()>, Arc<Waker>)>,
    lane_threads: Vec<JoinHandle<()>>,
    paths: Vec<PathBuf>,
    stopped: bool,
}

impl Server {
    /// Starts building a server for `service_name`, built as
    /// `build_version` (clients with another service name or version are
    /// refused at their hello).
    pub fn builder(service_name: impl Into<String>, build_version: impl Into<String>) -> ServerBuilder {
        ServerBuilder {
            service_name: service_name.into(),
            version: build_version.into(),
            stack: None,
            ext: None,
            lanes: Vec::new(),
            stack_buffer: sock::CALL_BUFFER,
            ext_buffer: sock::STREAM_BUFFER,
            stream_buffer: sock::STREAM_BUFFER,
            dispatch_sched: crate::rt::NORMAL,
            lane_sched: HashMap::new(),
        }
    }

    /// The random id of this server instance, sent in every hello answer.
    pub fn instance_id(&self) -> u64 {
        self.shared.instance_id
    }

    /// The socket paths served.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    /// A handle to post work to the stack listener's dispatcher
    /// (`cq-dispatch`; the first listener if there is no stack listener).
    pub fn poster(&self) -> Poster {
        Poster { waker: self.dispatchers[0].1.clone() }
    }

    /// Current counters.
    pub fn stats(&self) -> ServerStats {
        ServerStats {
            connections: self.shared.connections.load(Ordering::Relaxed),
            accepted: self.shared.accepted.load(Ordering::Relaxed),
            slow_handlers: self.shared.slow_handlers.load(Ordering::Relaxed),
        }
    }

    /// Stops the server and waits for its threads. A lane busy with a slow
    /// handler is waited for.
    pub fn shutdown(mut self) {
        self.stop();
    }

    fn stop(&mut self) {
        if std::mem::replace(&mut self.stopped, true) {
            return;
        }
        for (_, waker) in &self.dispatchers {
            waker.stop.store(true, Ordering::Release);
            waker.wake();
        }
        for (t, _) in self.dispatchers.drain(..) {
            let _ = t.join();
        }
        for lane in self.shared.lanes.values() {
            lane.stop();
        }
        for t in self.lane_threads.drain(..) {
            let _ = t.join();
        }
        remove_files(&self.paths);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

impl std::fmt::Debug for Server {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").field("service", &self.shared.service_name).field("paths", &self.paths).finish()
    }
}
