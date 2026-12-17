//! Drains inside drains (the datalogger's commit checkpoints and
//! reconnecting senders): a connection is never read past the message
//! being dispatched, and a closing drain's continuation waits until the
//! connection it skipped is closed.

mod common;

use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use chibio_cq::wire::{self, MsgKind, RequestHeader};
use chibio_cq::{Class, ConnId, CqClient, Drain, MethodKind, MethodSpec, MonoNs, Request, Responder, Server, Service, sock};
use common::{opts, wait_until};

const STALL: u16 = 1;
const MSG: u16 = 2;

/// Logs what it sees. A one-way `commit` asks for a drain of the other
/// connections (not closing), whose continuation logs `finish <client>`; a
/// hello from `new` asks for a closing drain of `old`'s connection, whose
/// continuation logs `start_over`.
#[derive(Default)]
struct Svc {
    log: Arc<Mutex<Vec<String>>>,
    conns: Mutex<Vec<(ConnId, String)>>,
    pending: Mutex<Option<Drain>>,
    stalled: Mutex<(bool, bool)>,
    cv: Condvar,
}

impl Svc {
    fn push(&self, s: String) {
        self.log.lock().unwrap().push(s);
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
    fn name(&self, conn: ConnId) -> String {
        self.conns.lock().unwrap().iter().find(|(c, _)| *c == conn).map(|(_, n)| n.clone()).unwrap_or_default()
    }
    fn pos(&self, s: &str) -> usize {
        let log = self.log();
        log.iter().position(|x| x == s).unwrap_or_else(|| panic!("{s:?} not in {log:?}"))
    }
    fn wait_stalled(&self) {
        let mut g = self.stalled.lock().unwrap();
        while !g.0 {
            g = self.cv.wait(g).unwrap();
        }
    }
    fn release(&self) {
        self.stalled.lock().unwrap().1 = true;
        self.cv.notify_all();
    }
}

impl Service for Svc {
    fn spec(&self, command: u16, _body: &[u8]) -> Option<MethodSpec> {
        let class = match command {
            STALL => Class::Inline,
            MSG => Class::OneWay,
            _ => return None,
        };
        Some(MethodSpec { class, kind: MethodKind::Always })
    }

    fn handle(&self, _req: Request, r: Responder) {
        let mut g = self.stalled.lock().unwrap();
        g.0 = true;
        self.cv.notify_all();
        while !g.1 {
            g = self.cv.wait(g).unwrap();
        }
        drop(g);
        r.ok(b"");
    }

    fn handle_oneway(&self, req: Request) {
        let me = self.name(req.conn);
        let body = String::from_utf8_lossy(&req.body).to_string();
        self.push(format!("{me}:{body}"));
        if body == "commit" {
            let others: Vec<ConnId> =
                self.conns.lock().unwrap().iter().filter(|(c, n)| *c != req.conn && n != "stall").map(|(c, _)| *c).collect();
            let log = self.log.clone();
            *self.pending.lock().unwrap() = Some(Drain {
                conns: others,
                close: false,
                then: Some(Box::new(move || log.lock().unwrap().push(format!("finish {me}")))),
            });
        }
    }

    fn after_oneway(&self) -> Option<Drain> {
        self.pending.lock().unwrap().take()
    }

    fn connection_opened(&self, conn: ConnId, client: &str, _instance_id: u64) -> Option<Drain> {
        self.conns.lock().unwrap().push((conn, client.to_string()));
        if client != "new" {
            return None;
        }
        let old: Vec<ConnId> = self.conns.lock().unwrap().iter().filter(|(_, n)| n == "old").map(|(c, _)| *c).collect();
        let log = self.log.clone();
        Some(Drain { conns: old, close: true, then: Some(Box::new(move || log.lock().unwrap().push("start_over".into()))) })
    }

    fn connection_closed(&self, conn: ConnId) {
        let n = self.name(conn);
        self.push(format!("closed {n}"));
    }
}

struct Rig {
    dir: tempfile::TempDir,
    svc: Arc<Svc>,
    _server: Server,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let svc = Arc::new(Svc::default());
    let server = Server::builder(common::SERVICE, common::VERSION).listener(dir.path().join("t.sock")).start(svc.clone()).unwrap();
    Rig { dir, svc, _server: server }
}

fn connect(path: &Path, name: &str) -> OwnedFd {
    let fd = sock::connect(path, Duration::from_secs(1), sock::CALL_BUFFER).unwrap();
    sock::send(fd.as_fd(), &opts(name).hello_message()).unwrap();
    fd
}

fn send(fd: &OwnedFd, body: &str) {
    let h = RequestHeader { kind: MsgKind::OneWay, flags: 0, command: MSG, sender: std::process::id(), request_id: 0, deadline: 0 };
    sock::send(fd.as_fd(), &wire::encode_request(&h, body.as_bytes())).unwrap();
}

impl Rig {
    fn path(&self) -> std::path::PathBuf {
        self.dir.path().join("t.sock")
    }
    /// Blocks the dispatcher until `release`.
    fn stall(&self) -> std::thread::JoinHandle<()> {
        let c = CqClient::new(self.path(), opts("stall"));
        let t = std::thread::spawn(move || {
            c.call(STALL, b"", MonoNs::after(Duration::from_secs(30))).unwrap();
        });
        self.svc.wait_stalled();
        t
    }
    fn wait_log(&self, s: &str) {
        wait_until(Duration::from_secs(5), || self.svc.log().iter().any(|x| x == s), || format!("{s:?}: {:?}", self.svc.log()));
    }
}

#[test]
fn a_nested_drain_never_reads_the_connection_whose_message_started_it() {
    let r = rig();
    let a = connect(&r.path(), "a");
    let b = connect(&r.path(), "b");
    send(&a, "hi");
    send(&b, "hi");
    r.wait_log("a:hi");
    r.wait_log("b:hi");
    let t = r.stall();
    // Both carry a commit and a later message, queued while nothing is read.
    send(&a, "commit");
    send(&a, "after");
    send(&b, "commit");
    send(&b, "after");
    r.svc.release();
    t.join().unwrap();
    r.wait_log("a:after");
    r.wait_log("b:after");
    r.wait_log("finish a");
    r.wait_log("finish b");
    // Whichever is read first: its commit's drain reads the other one, whose
    // commit's drain must skip the first. Each connection's later message
    // comes after its own commit is finished.
    let s = &r.svc;
    assert!(s.pos("finish a") < s.pos("a:after"), "{:?}", s.log());
    assert!(s.pos("finish b") < s.pos("b:after"), "{:?}", s.log());
    drop((a, b));
}

#[test]
fn a_new_connections_start_over_waits_for_the_old_connection_being_read() {
    let r = rig();
    let old = connect(&r.path(), "old");
    let peer = connect(&r.path(), "peer");
    send(&old, "hi");
    send(&peer, "hi");
    r.wait_log("old:hi");
    r.wait_log("peer:hi");
    let t = r.stall();
    // The old instance's last commit and value, then its end; then the new
    // instance's hello and state. The old connection is read first (it was
    // ready first); its commit's drain accepts the new one, whose hello asks
    // for the old connection to be read and closed: it is being read.
    send(&old, "commit");
    send(&old, "last");
    drop(old);
    let new = connect(&r.path(), "new");
    send(&new, "state");
    r.svc.release();
    t.join().unwrap();
    r.wait_log("new:state");
    r.wait_log("start_over");
    let s = &r.svc;
    assert!(s.pos("closed old") < s.pos("start_over"), "{:?}", s.log());
    assert!(s.pos("old:last") < s.pos("start_over"), "{:?}", s.log());
    assert!(s.pos("start_over") < s.pos("new:state"), "{:?}", s.log());
    drop((new, peer));
}
