//! For the data sink's tests: a fake loop on virtual time (the sink's
//! one-shot timers) and a fake datalogger (a raw `SOCK_SEQPACKET`
//! listener that decodes what the sinks send, reads only when told to, and
//! can die and come back on the same path).
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use chibio_api::stream::{ClearPattern, Entry, EventRecord};
use chibio_cq::services::datalogger::{checkpoint, clear, event, value};
use chibio_cq::sock;
use chibio_cq::wire::{self, Hello, HelloReply, MAX_MESSAGE, Message, MsgKind, ReplyHeader, Status};

// ---------------------------------------------------------------------------
// The loop
// ---------------------------------------------------------------------------

type Timer = (Duration, u64, Box<dyn FnOnce()>);

#[derive(Default)]
struct LoopState {
    now: Duration,
    seq: u64,
    timers: Vec<Timer>,
}

/// One-shot timers on virtual time, run by [`advance`](Self::advance).
#[derive(Clone, Default)]
pub struct FakeLoop {
    st: Rc<RefCell<LoopState>>,
}

impl FakeLoop {
    pub fn new() -> FakeLoop {
        FakeLoop::default()
    }

    /// The `schedule` callback for a sink.
    pub fn schedule(&self) -> impl Fn(Duration, Box<dyn FnOnce()>) + 'static {
        let st = self.st.clone();
        move |d, f| {
            let mut s = st.borrow_mut();
            s.seq += 1;
            let (at, seq) = (s.now + d, s.seq);
            s.timers.push((at, seq, f));
        }
    }

    /// Timers not run yet.
    pub fn pending(&self) -> usize {
        self.st.borrow().timers.len()
    }

    pub fn now(&self) -> Duration {
        self.st.borrow().now
    }

    /// Moves time on by `d`, running every timer due on the way, in order.
    pub fn advance(&self, d: Duration) {
        let end = self.st.borrow().now + d;
        loop {
            let next = {
                let mut s = self.st.borrow_mut();
                let i = s.timers.iter().enumerate().filter(|(_, t)| t.0 <= end).min_by_key(|(_, t)| (t.0, t.1)).map(|(i, _)| i);
                i.map(|i| {
                    let t = s.timers.remove(i);
                    s.now = t.0;
                    t.2
                })
            };
            match next {
                Some(f) => f(),
                None => break,
            }
        }
        self.st.borrow_mut().now = end;
    }
}

// ---------------------------------------------------------------------------
// The datalogger
// ---------------------------------------------------------------------------

/// A message a sink sent (after its hello).
#[derive(Clone, Debug, PartialEq)]
pub enum Msg {
    Values(Vec<Entry>),
    Events(Vec<EventRecord>),
    Checkpoint { stamp: u64, dropped: u64 },
    Clear { pattern: ClearPattern, stamp: u64 },
}

/// `V`, `E`, `C` per message.
pub fn kinds(msgs: &[Msg]) -> String {
    msgs.iter()
        .map(|m| match m {
            Msg::Values(_) => 'V',
            Msg::Events(_) => 'E',
            Msg::Checkpoint { .. } => 'C',
            Msg::Clear { .. } => 'X',
        })
        .collect()
}

/// What a connection's messages give, as the datalogger applies them:
/// values at the next checkpoint, events as they come.
#[derive(Clone, Debug, Default)]
pub struct Model {
    pub staged: BTreeMap<String, Entry>,
    pub committed: BTreeMap<String, Entry>,
    pub events: Vec<EventRecord>,
    /// The clears since the last checkpoint.
    pub clears: Vec<(ClearPattern, u64)>,
    /// The clears applied at checkpoints, in order.
    pub cleared: Vec<(ClearPattern, u64)>,
    /// (stamp, dropped) of each checkpoint.
    pub checkpoints: Vec<(u64, u64)>,
    /// Value messages.
    pub values: usize,
    pub msgs: usize,
}

impl Model {
    pub fn apply(&mut self, m: &Msg) {
        self.msgs += 1;
        match m {
            Msg::Values(v) => {
                self.values += 1;
                for e in v {
                    self.staged.insert(e.key.clone(), e.clone());
                }
            }
            Msg::Events(es) => self.events.extend(es.iter().cloned()),
            Msg::Clear { pattern, stamp } => self.clears.push((pattern.clone(), *stamp)),
            Msg::Checkpoint { stamp, dropped } => {
                self.checkpoints.push((*stamp, *dropped));
                // Clears first, then the values (as the datalogger).
                for (p, s) in std::mem::take(&mut self.clears) {
                    self.committed.retain(|k, e| !(p.matches(k) && e.stamp <= s));
                    self.cleared.push((p, s));
                }
                let staged = std::mem::take(&mut self.staged);
                self.committed.extend(staged);
            }
        }
    }

    pub fn from(msgs: &[Msg]) -> Model {
        let mut m = Model::default();
        for x in msgs {
            m.apply(x);
        }
        m
    }
}

/// Decodes one message: `Err(name)` for a hello.
pub fn decode(buf: &[u8]) -> Result<Msg, String> {
    let Ok(Message::Request(h, body)) = wire::parse(buf) else { panic!("not a request") };
    if h.kind == MsgKind::Hello {
        let hello: Hello = chibio_cq::decode(body).unwrap();
        return Err(hello.client);
    }
    Ok(match h.command {
        c if c == value::ID => Msg::Values(chibio_cq::decode::<value::Request>(body).unwrap().batch.entries),
        c if c == event::ID => Msg::Events(chibio_cq::decode::<event::Request>(body).unwrap().batch.records),
        c if c == checkpoint::ID => {
            let r: checkpoint::Request = chibio_cq::decode(body).unwrap();
            Msg::Checkpoint { stamp: r.stamp, dropped: r.dropped }
        }
        c if c == clear::ID => {
            let r: clear::Request = chibio_cq::decode(body).unwrap();
            Msg::Clear { pattern: r.pattern, stamp: r.stamp }
        }
        other => panic!("command {other}"),
    })
}

pub struct FConn {
    pub fd: OwnedFd,
    pub name: Option<String>,
    pub eof: bool,
}

/// Reads one message from `fd` without waiting: `Ok(None)` nothing queued,
/// `Err(())` end of file.
pub fn recv_one(fd: std::os::fd::BorrowedFd<'_>, buf: &mut [u8]) -> Result<Option<usize>, ()> {
    match sock::recv(fd, buf) {
        Ok(0) => Err(()),
        Ok(n) => Ok(Some(n)),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
        Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => Err(()),
        Err(e) => panic!("recv: {e}"),
    }
}

/// The answer a datalogger gives a hello.
pub fn hello_reply() -> Vec<u8> {
    let h = ReplyHeader { kind: MsgKind::Reply, status: Status::Ok, command: 0, sender: std::process::id(), request_id: 0 };
    let body = chibio_cq::encode(&HelloReply { version: "test".into(), instance_id: 7 }).unwrap();
    wire::encode_reply(&h, &body)
}

/// A fake datalogger in a temp dir.
pub struct FakeLogger {
    dir: tempfile::TempDir,
    backlog: Option<i32>,
    listener: RefCell<Option<OwnedFd>>,
    pub conns: RefCell<Vec<FConn>>,
}

fn bind_with_backlog(path: &std::path::Path, backlog: i32) -> OwnedFd {
    use std::os::unix::ffi::OsStrExt;
    unsafe {
        let fd = libc::socket(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0);
        assert!(fd >= 0);
        let fd = OwnedFd::from_raw_fd(fd);
        let mut addr: libc::sockaddr_un = std::mem::zeroed();
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in addr.sun_path.iter_mut().zip(path.as_os_str().as_bytes()) {
            *d = *s as libc::c_char;
        }
        let len = (std::mem::size_of::<libc::sa_family_t>() + path.as_os_str().len() + 1) as libc::socklen_t;
        assert_eq!(libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len), 0);
        assert_eq!(libc::listen(fd.as_raw_fd(), backlog), 0);
        fd
    }
}

impl FakeLogger {
    pub fn new() -> FakeLogger {
        FakeLogger::make(None)
    }

    /// With a listen backlog of `n` (to fill it).
    pub fn with_backlog(n: i32) -> FakeLogger {
        FakeLogger::make(Some(n))
    }

    fn make(backlog: Option<i32>) -> FakeLogger {
        let lg = FakeLogger { dir: tempfile::tempdir().unwrap(), backlog, listener: RefCell::new(None), conns: RefCell::new(Vec::new()) };
        lg.restart();
        lg
    }

    pub fn path(&self) -> PathBuf {
        self.dir.path().join("datalogger.sock")
    }

    /// Dies: every connection and the listener close, the socket file goes.
    pub fn kill(&self) {
        self.conns.borrow_mut().clear();
        *self.listener.borrow_mut() = None;
        let _ = std::fs::remove_file(self.path());
    }

    /// Comes back on the same path (after [`kill`](Self::kill)).
    pub fn restart(&self) {
        let fd = match self.backlog {
            None => sock::bind(&self.path()).unwrap(),
            Some(n) => bind_with_backlog(&self.path(), n),
        };
        *self.listener.borrow_mut() = Some(fd);
    }

    /// Accepts one waiting connection and reads its hello (answering it),
    /// without waiting for one.
    pub fn try_accept(&self) -> Option<usize> {
        let fd = {
            let l = self.listener.borrow();
            sock::accept(l.as_ref()?.as_fd()).unwrap()?
        };
        let mut buf = vec![0; MAX_MESSAGE + 1];
        let n = match recv_one(fd.as_fd(), &mut buf) {
            Ok(Some(n)) => n,
            _ => panic!("no hello queued"),
        };
        let name = decode(&buf[..n]).expect_err("the first message is a hello");
        let _ = sock::send(fd.as_fd(), &hello_reply());
        let mut c = self.conns.borrow_mut();
        c.push(FConn { fd, name: Some(name), eof: false });
        Some(c.len() - 1)
    }

    /// Accepts one connection, waiting up to 2 s.
    pub fn accept_one(&self) -> usize {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(c) = self.try_accept() {
                return c;
            }
            assert!(Instant::now() < until, "no connection");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Accepts and closes every waiting connection.
    pub fn drain_backlog(&self) {
        let l = self.listener.borrow();
        while sock::accept(l.as_ref().unwrap().as_fd()).unwrap().is_some() {}
    }

    pub fn name(&self, c: usize) -> Option<String> {
        self.conns.borrow()[c].name.clone()
    }

    /// Everything queued on connection `c`, without waiting.
    pub fn read(&self, c: usize) -> Vec<Msg> {
        let mut out = Vec::new();
        let mut buf = vec![0; MAX_MESSAGE + 1];
        let mut conns = self.conns.borrow_mut();
        let conn = &mut conns[c];
        loop {
            match recv_one(conn.fd.as_fd(), &mut buf) {
                Ok(Some(n)) => out.push(decode(&buf[..n]).expect("a second hello")),
                Ok(None) => break,
                Err(()) => {
                    conn.eof = true;
                    break;
                }
            }
        }
        out
    }

    /// Everything on connection `c` up to its end (waiting up to 2 s).
    pub fn read_to_end(&self, c: usize) -> Vec<Msg> {
        let until = Instant::now() + Duration::from_secs(2);
        let mut out = Vec::new();
        loop {
            out.extend(self.read(c));
            if self.conns.borrow()[c].eof {
                return out;
            }
            assert!(Instant::now() < until, "no end of file");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Accepts every waiting connection and reads every open one: what
    /// each connection (by name) sent since the last read.
    pub fn drain_all(&self) -> BTreeMap<String, Model> {
        while self.try_accept().is_some() {}
        let n = self.conns.borrow().len();
        let mut out: BTreeMap<String, Model> = BTreeMap::new();
        for c in 0..n {
            if self.conns.borrow()[c].eof {
                continue;
            }
            let msgs = self.read(c);
            let name = self.name(c).unwrap();
            let m = out.entry(name).or_default();
            for x in &msgs {
                m.apply(x);
            }
        }
        out
    }
}
