//! A test service, a harness around a server in a temp dir, and a raw
//! client that speaks the wire format directly.
#![allow(dead_code)]

use std::os::fd::{AsFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chibio_cq::sock::{self, SendError};
use chibio_cq::wire::{self, Message, MsgKind, ReplyHeader, RequestHeader};
use chibio_cq::{
    Class, ClientOptions, CqClient, MAX_MESSAGE, MethodKind, MethodSpec, Request, Responder, Server, ServerBuilder,
    Service, StreamSink,
};

pub const SERVICE: &str = "test";
pub const VERSION: &str = "v1";

/// Command ids of the test service.
pub mod cmd {
    /// Inline, read: echoes the body.
    pub const ECHO: u16 = 1;
    /// Inline, mutate: records the body, echoes it.
    pub const MUTATE: u16 = 2;
    /// Inline, safety: records the body.
    pub const SAFETY_OFF: u16 = 3;
    /// Inline: domain error with the body.
    pub const DOMAIN_ERR: u16 = 4;
    /// Inline, read: replies with as many bytes as the body (u32 LE) says.
    pub const BIG_REPLY: u16 = 5;
    /// Inline, always: blocks the dispatcher until the gate is released.
    pub const STALL: u16 = 6;
    /// One-way: records the body.
    pub const RECORD: u16 = 7;
    /// Lane "slow", always: sleeps body (u32 LE) ms, then replies.
    pub const LANE_SLOW: u16 = 8;
    /// Lane "slow", mutate: records the body.
    pub const LANE_RECORD: u16 = 9;
    /// Listen: keeps the sink.
    pub const LISTEN: u16 = 10;
    /// Inline: drops the responder.
    pub const DROP: u16 = 11;
    /// Deferred: a worker thread echoes the body.
    pub const DEFERRED: u16 = 12;
    /// Inline: sleeps 20 ms, then echoes.
    pub const SLOW_INLINE: u16 = 13;
    /// Inline: panics.
    pub const PANIC: u16 = 14;
    /// Inline, mutate: records the number of RECORD messages seen so far.
    pub const COUNT_RECORDS: u16 = 15;
}

#[derive(Default)]
struct GateState {
    entered: usize,
    released: bool,
}

/// Blocks the dispatcher in a STALL handler until released.
#[derive(Default)]
pub struct Gate {
    s: Mutex<GateState>,
    cv: Condvar,
}

pub struct TestService {
    records: Mutex<Vec<(u16, Vec<u8>)>>,
    records_cv: Condvar,
    pub gate: Gate,
    pub sinks: Mutex<Vec<StreamSink>>,
    worker: Mutex<mpsc::Sender<(Request, Responder)>>,
}

impl TestService {
    pub fn new() -> Arc<TestService> {
        let (tx, rx) = mpsc::channel::<(Request, Responder)>();
        // The "thread that already exists" of a Deferred method.
        std::thread::Builder::new()
            .name("test-worker".into())
            .spawn(move || {
                for (req, r) in rx {
                    r.ok(&req.body);
                }
            })
            .unwrap();
        Arc::new(TestService {
            records: Mutex::new(Vec::new()),
            records_cv: Condvar::new(),
            gate: Gate::default(),
            sinks: Mutex::new(Vec::new()),
            worker: Mutex::new(tx),
        })
    }

    fn record(&self, command: u16, body: Vec<u8>) {
        self.records.lock().unwrap().push((command, body));
        self.records_cv.notify_all();
    }

    pub fn clear_records(&self) {
        self.records.lock().unwrap().clear();
    }

    pub fn records(&self) -> Vec<(u16, Vec<u8>)> {
        self.records.lock().unwrap().clone()
    }

    /// Waits until at least `n` records exist (or panics after `timeout`).
    pub fn wait_records(&self, n: usize, timeout: Duration) -> Vec<(u16, Vec<u8>)> {
        let until = Instant::now() + timeout;
        let mut r = self.records.lock().unwrap();
        while r.len() < n {
            let left = until.saturating_duration_since(Instant::now());
            assert!(!left.is_zero(), "only {} of {n} records after {timeout:?}", r.len());
            r = self.records_cv.wait_timeout(r, left).unwrap().0;
        }
        r.clone()
    }

    /// Waits until a STALL handler blocks the dispatcher.
    pub fn wait_stalled(&self) {
        let until = Instant::now() + Duration::from_secs(5);
        let mut s = self.gate.s.lock().unwrap();
        while s.entered == 0 {
            assert!(Instant::now() < until, "dispatcher never stalled");
            s = self.gate.cv.wait_timeout(s, Duration::from_millis(10)).unwrap().0;
        }
    }

    pub fn release(&self) {
        self.gate.s.lock().unwrap().released = true;
        self.gate.cv.notify_all();
    }
}

fn u32_body(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

impl Service for TestService {
    fn spec(&self, command: u16, _body: &[u8]) -> Option<MethodSpec> {
        use Class::*;
        use MethodKind::*;
        let (class, kind) = match command {
            cmd::ECHO | cmd::BIG_REPLY | cmd::DOMAIN_ERR | cmd::DROP | cmd::PANIC | cmd::SLOW_INLINE => (Inline, Read),
            cmd::MUTATE | cmd::COUNT_RECORDS => (Inline, Mutate),
            cmd::SAFETY_OFF => (Inline, Safety),
            cmd::STALL => (Inline, Always),
            cmd::RECORD => (OneWay, Always),
            cmd::LANE_SLOW => (Lane("slow"), Always),
            cmd::LANE_RECORD => (Lane("slow"), Mutate),
            cmd::LISTEN => (Listen, Always),
            cmd::DEFERRED => (Deferred, Read),
            _ => return None,
        };
        Some(MethodSpec { class, kind })
    }

    fn handle(&self, req: Request, r: Responder) {
        match req.command {
            cmd::ECHO => r.ok(&req.body),
            cmd::MUTATE | cmd::SAFETY_OFF | cmd::LANE_RECORD => {
                self.record(req.command, req.body.clone());
                r.ok(&req.body);
            }
            cmd::DOMAIN_ERR => r.err(&req.body),
            cmd::BIG_REPLY => r.ok(&vec![7u8; u32_body(&req.body) as usize]),
            cmd::STALL => {
                let mut s = self.gate.s.lock().unwrap();
                s.entered += 1;
                self.gate.cv.notify_all();
                while !s.released {
                    s = self.gate.cv.wait(s).unwrap();
                }
                drop(s);
                r.ok(b"");
            }
            cmd::LANE_SLOW => {
                std::thread::sleep(Duration::from_millis(u64::from(u32_body(&req.body))));
                r.ok(b"slept");
            }
            cmd::DROP => drop(r),
            cmd::DEFERRED => self.worker.lock().unwrap().send((req, r)).unwrap(),
            cmd::SLOW_INLINE => {
                // Longer than `SLOW_HANDLER` (50 ms).
                std::thread::sleep(Duration::from_millis(80));
                r.ok(&req.body);
            }
            cmd::PANIC => panic!("test handler panics"),
            cmd::COUNT_RECORDS => {
                let n = self.records.lock().unwrap().iter().filter(|(c, _)| *c == cmd::RECORD).count();
                self.record(req.command, (n as u32).to_le_bytes().to_vec());
                r.ok(b"");
            }
            other => unreachable!("command {other}"),
        }
    }

    fn handle_oneway(&self, req: Request) {
        self.record(req.command, req.body);
    }

    fn listen(&self, _req: Request, sink: StreamSink) {
        self.sinks.lock().unwrap().push(sink);
    }
}

pub fn ms(v: u32) -> Vec<u8> {
    v.to_le_bytes().to_vec()
}

pub fn opts(name: &str) -> ClientOptions {
    ClientOptions::new(SERVICE, name, VERSION)
}

/// A server of the test service in a temp dir.
pub struct Harness {
    pub dir: tempfile::TempDir,
    pub svc: Arc<TestService>,
    pub server: Option<Server>,
}

impl Harness {
    pub fn new() -> Harness {
        Harness::with(|b, _| b)
    }

    /// With extra builder settings (listener and lane "slow" are set; the
    /// closure gets the temp dir).
    pub fn with(f: impl FnOnce(ServerBuilder, &Path) -> ServerBuilder) -> Harness {
        let dir = tempfile::tempdir().unwrap();
        let svc = TestService::new();
        let b = Server::builder(SERVICE, VERSION).listener(dir.path().join("test.sock")).lane("slow");
        let server = f(b, dir.path()).start(svc.clone()).unwrap();
        Harness { dir, svc, server: Some(server) }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().join("test.sock")
    }

    pub fn ext_path(&self) -> PathBuf {
        self.dir.path().join("test.ext.sock")
    }

    pub fn server(&self) -> &Server {
        self.server.as_ref().unwrap()
    }

    pub fn client(&self) -> CqClient {
        CqClient::new(self.path(), opts("test-client"))
    }

    /// Restarts the server on the same path (new instance id).
    pub fn restart(&mut self) {
        self.server.take().unwrap().shutdown();
        self.svc = TestService::new();
        let s = Server::builder(SERVICE, VERSION).listener(self.path()).lane("slow").start(self.svc.clone()).unwrap();
        self.server = Some(s);
    }

    /// Blocks the dispatcher in a STALL call from a helper thread; returns
    /// once it is blocked. Release with `svc.release()`.
    pub fn stall(&self) -> std::thread::JoinHandle<()> {
        let c = self.client();
        let t = std::thread::spawn(move || {
            c.call(cmd::STALL, b"", chibio_cq::MonoNs::after(Duration::from_secs(30))).unwrap();
        });
        self.svc.wait_stalled();
        t
    }

    /// Waits until the server has `n` open connections.
    pub fn wait_connections(&self, n: usize) {
        wait_until(Duration::from_secs(5), || self.server().stats().connections == n, || {
            format!("connections = {}, want {n}", self.server().stats().connections)
        });
    }
}

pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool, msg: impl Fn() -> String) {
    let until = Instant::now() + timeout;
    while !cond() {
        assert!(Instant::now() < until, "timed out: {}", msg());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// What a raw receive got.
#[derive(Debug)]
pub enum RawRecv {
    Msg(ReplyHeader, Vec<u8>),
    Eof,
    Timeout,
}

/// A client speaking the wire format directly: many requests in flight,
/// replies unread, and so on.
pub struct Raw {
    pub fd: OwnedFd,
    buf: Vec<u8>,
}

impl Raw {
    /// Connects and sends a hello.
    pub fn connect(path: &Path, send_buffer: usize) -> Raw {
        let fd = sock::connect(path, Duration::from_secs(1), send_buffer).unwrap();
        let raw = Raw { fd, buf: vec![0; MAX_MESSAGE + 1] };
        sock::send(raw.fd.as_fd(), &opts("raw").hello_message()).unwrap();
        raw
    }

    /// A connected socket without a hello.
    pub fn from_fd(fd: OwnedFd) -> Raw {
        Raw { fd, buf: vec![0; MAX_MESSAGE + 1] }
    }

    pub fn send(&self, kind: MsgKind, command: u16, request_id: u64, deadline: i64, body: &[u8]) -> Result<(), SendError> {
        let h = RequestHeader { kind, flags: 0, command, sender: std::process::id(), request_id, deadline };
        sock::send(self.fd.as_fd(), &wire::encode_request(&h, body))
    }

    pub fn recv(&mut self, timeout: Duration) -> RawRecv {
        let until = Instant::now() + timeout;
        loop {
            match sock::recv(self.fd.as_fd(), &mut self.buf) {
                Ok(0) => return RawRecv::Eof,
                Ok(n) => match wire::parse(&self.buf[..n]).unwrap() {
                    Message::Reply(h, b) => return RawRecv::Msg(h, b.to_vec()),
                    other => panic!("unexpected {other:?}"),
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let left = until.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return RawRecv::Timeout;
                    }
                    sock::poll_readable(self.fd.as_fd(), left).unwrap();
                }
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(e) => panic!("recv: {e}"),
            }
        }
    }

    /// Receives the next reply that isn't the hello's answer.
    pub fn recv_reply(&mut self, timeout: Duration) -> RawRecv {
        loop {
            match self.recv(timeout) {
                RawRecv::Msg(h, _) if h.request_id == 0 && h.kind == MsgKind::Reply => continue,
                other => return other,
            }
        }
    }
}
