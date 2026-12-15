//! The connection hook: `Request::conn` and `Service::connection_closed`.

mod common;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_cq::wire::MsgKind;
use chibio_cq::{
    Class, ConnId, CqClient, CqListen, MethodKind, MethodSpec, MonoNs, Request, Responder, Server, Service, StreamSink,
};
use common::{Raw, opts, wait_until};

const ECHO: u16 = 1;
const RECORD: u16 = 2;
const LISTEN: u16 = 3;

/// Records, per message, the connection it came on, and every
/// `connection_closed` together with how many messages of that connection
/// it had seen by then.
#[derive(Default)]
struct Hooked {
    seen: Mutex<Vec<(ConnId, u16)>>,
    closed: Mutex<Vec<(ConnId, usize)>>,
    sinks: Mutex<Vec<StreamSink>>,
}

impl Hooked {
    fn seen_on(&self, conn: ConnId) -> usize {
        self.seen.lock().unwrap().iter().filter(|(c, _)| *c == conn).count()
    }
    fn conns(&self) -> Vec<ConnId> {
        let mut v: Vec<ConnId> = self.seen.lock().unwrap().iter().map(|(c, _)| *c).collect();
        v.dedup();
        v
    }
    fn closed(&self) -> Vec<(ConnId, usize)> {
        self.closed.lock().unwrap().clone()
    }
}

impl Service for Hooked {
    fn spec(&self, command: u16, _body: &[u8]) -> Option<MethodSpec> {
        let class = match command {
            ECHO => Class::Inline,
            RECORD => Class::OneWay,
            LISTEN => Class::Listen,
            _ => return None,
        };
        Some(MethodSpec { class, kind: MethodKind::Always })
    }
    fn handle(&self, req: Request, r: Responder) {
        self.seen.lock().unwrap().push((req.conn, req.command));
        r.ok(&req.body);
    }
    fn handle_oneway(&self, req: Request) {
        self.seen.lock().unwrap().push((req.conn, req.command));
    }
    fn listen(&self, req: Request, sink: StreamSink) {
        self.seen.lock().unwrap().push((req.conn, req.command));
        self.sinks.lock().unwrap().push(sink);
    }
    fn connection_closed(&self, conn: ConnId) {
        let n = self.seen_on(conn);
        self.closed.lock().unwrap().push((conn, n));
    }
}

struct Rig {
    dir: tempfile::TempDir,
    svc: Arc<Hooked>,
    server: Option<Server>,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let svc = Arc::new(Hooked::default());
    let server = Server::builder(common::SERVICE, common::VERSION)
        .listener(dir.path().join("t.sock"))
        .ext_listener(dir.path().join("t.ext.sock"))
        .start(svc.clone())
        .unwrap();
    Rig { dir, svc, server: Some(server) }
}

impl Rig {
    fn client(&self, ext: bool) -> CqClient {
        let name = if ext { "t.ext.sock" } else { "t.sock" };
        CqClient::new(self.dir.path().join(name), opts("hook"))
    }
    fn wait_closed(&self, n: usize) -> Vec<(ConnId, usize)> {
        wait_until(Duration::from_secs(5), || self.svc.closed().len() >= n, || format!("closed: {:?}", self.svc.closed()));
        self.svc.closed()
    }
}

fn deadline() -> MonoNs {
    MonoNs::after(Duration::from_secs(5))
}

#[test]
fn ids_are_unique_across_listeners_and_reported_once_on_eof() {
    let r = rig();
    // Two threads on each listener: four connections.
    for ext in [false, true, false, true] {
        let c = r.client(ext);
        std::thread::spawn(move || {
            c.call(ECHO, b"x", deadline()).unwrap();
            c.send_oneway(RECORD, b"y").unwrap();
        })
        .join()
        .unwrap();
    }
    let conns: BTreeSet<ConnId> = r.svc.conns().into_iter().collect();
    assert_eq!(conns.len(), 4, "{:?}", r.svc.seen.lock().unwrap());
    // Each thread exited, closing its connection: reported once each, after
    // both of its messages were dispatched.
    let closed = r.wait_closed(4);
    std::thread::sleep(Duration::from_millis(50));
    let closed_now = r.svc.closed();
    assert_eq!(closed_now.len(), 4, "reported more than once: {closed_now:?}");
    assert_eq!(closed.iter().map(|(c, _)| *c).collect::<BTreeSet<_>>(), conns);
    assert!(closed.iter().all(|(_, n)| *n == 2), "{closed:?}");
}

#[test]
fn messages_sent_before_the_close_are_dispatched_first() {
    let r = rig();
    let raw = Raw::connect(&r.dir.path().join("t.sock"), chibio_cq::sock::CALL_BUFFER);
    for _ in 0..50 {
        raw.send(MsgKind::OneWay, RECORD, 0, 0, b"m").unwrap();
    }
    drop(raw);
    let closed = r.wait_closed(1);
    assert_eq!(closed[0].1, 50);
}

#[test]
fn a_connection_without_hello_is_not_reported() {
    let r = rig();
    let fd = chibio_cq::sock::connect(&r.dir.path().join("t.sock"), Duration::from_secs(1), 4096).unwrap();
    drop(fd);
    // A later, proper connection is reported; the first never is.
    let c = r.client(false);
    std::thread::spawn(move || c.call(ECHO, b"", deadline()).unwrap()).join().unwrap();
    let closed = r.wait_closed(1);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(r.svc.closed().len(), 1);
    assert_eq!(closed[0].1, 1);
}

#[test]
fn reported_when_the_server_closes_a_subscription() {
    let r = rig();
    let mut l = CqListen::connect(&r.dir.path().join("t.sock"), &opts("web"), LISTEN, b"").unwrap();
    wait_until(Duration::from_secs(5), || !r.svc.sinks.lock().unwrap().is_empty(), || "no subscription".into());
    let sink = r.svc.sinks.lock().unwrap()[0].clone();
    sink.close();
    let closed = r.wait_closed(1);
    assert_eq!(closed[0].0, r.svc.conns()[0]);
    assert!(l.next(Duration::from_secs(5)).is_err());
}

#[test]
fn reported_for_every_open_connection_at_server_stop() {
    let mut r = rig();
    let a = r.client(false);
    let b = r.client(true);
    a.call(ECHO, b"", deadline()).unwrap();
    b.call(ECHO, b"", deadline()).unwrap();
    assert!(r.svc.closed().is_empty());
    r.server.take().unwrap().shutdown();
    let closed = r.svc.closed();
    assert_eq!(closed.len(), 2, "{closed:?}");
    let conns: BTreeSet<ConnId> = r.svc.conns().into_iter().collect();
    assert_eq!(closed.iter().map(|(c, _)| *c).collect::<BTreeSet<_>>(), conns);
}
