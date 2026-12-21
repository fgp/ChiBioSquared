//! The manager's live state and `watch_next` (design.md 7.8): the
//! real datalogger in this process, the reactors' owners and the
//! supervisor as data sinks (docs/datasink.md 4).

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::ids::*;
use chibio_api::limits::CHECKPOINT_DELAY;
use chibio_api::stream::{ClearPattern, Entry, PlainValue, StreamItem};
use chibio_api::watch::*;
use chibio_clock::{Clock, SystemClock};
use chibio_cq::services::datalogger::{self as dl_wire, DataSink, DataSinkOptions, DataloggerClient};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_manager::live::{Live, WINDOW_ITEMS};
use chibio_manager::server::Manager;
use common::*;

const WAIT: Duration = Duration::from_secs(10);

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Rig {
    h: Harness,
    dl: Option<(Arc<Datalogger>, chibio_cq::Server)>,
    manager: Option<Manager>,
}

impl Rig {
    fn new() -> Rig {
        let mut r = Rig { h: Harness::new(), dl: None, manager: None };
        r.start_datalogger();
        r.manager = Some(r.h.start_manager());
        r
    }
    fn start_datalogger(&mut self) {
        let ds = Datalogger::new(SystemClock::shared(), DataloggerConfig::new(self.h.data.path()));
        ds.spawn_committer().unwrap();
        let srv = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(self.h.dir.path()), ds.clone()).unwrap();
        self.dl = Some((ds, srv));
    }
    fn stop_datalogger(&mut self) {
        let (ds, srv) = self.dl.take().unwrap();
        srv.shutdown();
        ds.shutdown_committer();
    }
    fn c(&self) -> chibio_manager::api::ControlClient {
        self.h.control()
    }
    fn flush(&self) {
        DataloggerClient::new(dl_wire::ext_socket_path(self.h.dir.path()), "test").flush(false).unwrap();
    }
    /// One of a reactor's owners (no experiment: an idle reactor).
    fn reactor(&self, d: &DeviceId, owner: &str) -> DataSink {
        let o = DataSinkOptions::new(dl_wire::socket_path(self.h.dir.path()), format!("reactor-{d}"), owner);
        DataSink::new(o, chibio_cq::timers::schedule)
    }
    fn supervisor(&self) -> DataSink {
        let o = DataSinkOptions::new(dl_wire::socket_path(self.h.dir.path()), "supervisor", "watch");
        DataSink::new(o, chibio_cq::timers::schedule)
    }
    /// The live state is up (the subscription is there).
    fn wait_up(&self) {
        wait_for("the live state", || self.c().state(None, String::new()).is_ok());
    }
    /// The device's keys under `prefix` with a value.
    fn state(&self, d: &DeviceId, prefix: &str) -> BTreeMap<String, PlainValue> {
        self.c()
            .state(Some(d.clone()), prefix.into())
            .unwrap()
            .into_iter()
            .filter_map(|e| Some((e.key, e.value?)))
            .collect()
    }
    /// The device's keys under `prefix`, nulls included.
    fn keys(&self, d: &DeviceId, prefix: &str) -> BTreeMap<String, Option<PlainValue>> {
        self.c().state(Some(d.clone()), prefix.into()).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    }
}

/// Sends `entries` with or without a checkpoint.
fn send(s: &DataSink, entries: &[(&str, PlainValue)], checkpoint: bool) {
    let es: Vec<Entry> = entries.iter().map(|(k, v)| Entry::set(*k, v.clone())).collect();
    s.report(es, Vec::new(), checkpoint.then_some(0));
}

fn items(r: WatchReply) -> (Vec<WatchItem>, WatchCursor) {
    match r {
        WatchReply::Items { items, cursor } => (items, cursor),
        WatchReply::Reload { committed } => panic!("unexpected reload {committed:?}"),
    }
}

/// Polls until an item passes `f`; returns it and the cursor.
fn poll_until(
    c: &chibio_manager::api::ControlClient,
    mut cursor: WatchCursor,
    filter: &[WatchFilter],
    mut f: impl FnMut(&WatchItem) -> bool,
) -> (WatchItem, WatchCursor) {
    let t0 = Instant::now();
    loop {
        assert!(t0.elapsed() < WAIT, "no matching item");
        let (its, next) = items(c.watch_next(cursor, filter.to_vec(), Duration::from_secs(1)).unwrap());
        cursor = next;
        if let Some(i) = its.into_iter().find(|i| f(i)) {
            return (i, cursor);
        }
    }
}

fn state_item(i: &WatchItem, d: &DeviceId) -> Option<StateItem> {
    match i {
        WatchItem::State(s) if &s.device == d => Some(s.clone()),
        _ => None,
    }
}

/// An idle reactor's state is visible; values without their checkpoint are
/// never (neither in `state` nor in `watch_next`); a change appears within
/// `CHECKPOINT_DELAY`; the prefix filter passes only its keys; a state
/// larger than a command-queue message comes through whole.
#[test]
fn live_state_and_watch_next() {
    let rig = Rig::new();
    rig.wait_up();
    let s = rig.reactor(&m0(), "adapters");
    send(&s, &[("status/phase", "idle".into()), ("var/a", 1.0.into())], true);
    rig.flush();
    wait_for("the idle reactor's state", || rig.state(&m0(), "").len() == 2);
    assert_eq!(rig.state(&m0(), "var/")["var/a"], PlainValue::Float(1.0));

    let c = rig.c();
    let filter = vec![WatchFilter { device: m0(), prefix: "var/".into() }];
    let (first, cursor) = items(c.watch_next(WatchCursor::default(), filter.clone(), Duration::from_secs(1)).unwrap());
    let st = first.iter().find_map(|i| state_item(i, &m0())).expect("the device's state first");
    assert!(st.full);
    assert_eq!(st.entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), ["var/a"], "only the prefix");

    // Values without a checkpoint: not visible.
    send(&s, &[("var/a", 2.0.into()), ("status/phase", "busy".into())], false);
    rig.flush();
    let (its, cursor) = items(c.watch_next(cursor, filter.clone(), Duration::from_millis(300)).unwrap());
    // (System items pass any filter.)
    assert!(its.iter().all(|i| matches!(i, WatchItem::System { .. })), "{its:?}");
    assert_eq!(rig.state(&m0(), "")["var/a"], PlainValue::Float(1.0));

    // The checkpoint: the change, within CHECKPOINT_DELAY, filtered.
    let poller = {
        let c = c.clone();
        let filter = filter.clone();
        std::thread::spawn(move || {
            poll_until(&c, cursor, &filter, |i| state_item(i, &m0()).is_some())
        })
    };
    std::thread::sleep(Duration::from_millis(100));
    let t = Instant::now();
    s.checkpoint(0);
    let (item, cursor) = poller.join().unwrap();
    assert!(t.elapsed() < CHECKPOINT_DELAY, "{:?}", t.elapsed());
    let st = state_item(&item, &m0()).unwrap();
    assert!(!st.full);
    assert_eq!(st.entries.iter().map(|e| (e.key.as_str(), e.value.clone())).collect::<Vec<_>>(), [("var/a", Some(2.0.into()))]);
    assert_eq!(rig.state(&m0(), "status/")["status/phase"], PlainValue::from("busy"));

    // An empty poll answers at its max_wait, before the call's deadline.
    // (A system item, such as the datalogger's last commit, may end a poll
    // early: poll until one is empty.)
    let only_m0 = vec![WatchFilter { device: m0(), prefix: "nothing/".into() }];
    let mut cursor = cursor;
    loop {
        let t = Instant::now();
        let (its, next) = items(c.watch_next(cursor, only_m0.clone(), Duration::from_millis(500)).unwrap());
        cursor = next;
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        assert!(its.iter().all(|i| matches!(i, WatchItem::System { .. })), "{its:?}");
        if its.is_empty() {
            assert!(t.elapsed() >= Duration::from_millis(450), "{:?}", t.elapsed());
            break;
        }
    }

    // Many variables: far more than one command-queue message (4 KiB).
    let many: Vec<(String, PlainValue)> =
        (0..400).map(|i| (format!("var/script.variable_number_{i:04}"), PlainValue::Float(i as f64 + 0.5))).collect();
    let refs: Vec<(&str, PlainValue)> = many.iter().map(|(k, v)| (k.as_str(), v.clone())).collect();
    send(&s, &refs, true);
    rig.flush();
    wait_for("400 variables", || rig.state(&m0(), "var/").len() == 401);
    let st = rig.state(&m0(), "var/");
    assert_eq!(st["var/script.variable_number_0399"], PlainValue::Float(399.5));
}

/// The system state arrives as `System` items; the datalogger down is
/// `Datalogger {up: false}` and `state` is `Unavailable`; back up, an old
/// cursor reloads, and the device's state is what the new datalogger has:
/// what the owners send again (the old keys went with the old datalogger).
#[test]
fn system_items_and_a_datalogger_restart() {
    let mut rig = Rig::new();
    rig.wait_up();
    let c = rig.c();
    let sup = rig.supervisor();
    let s = rig.reactor(&m0(), "adapters");
    send(&s, &[("var/a", 1.0.into()), ("var/b", 2.0.into())], true);
    rig.flush();
    wait_for("the state", || rig.state(&m0(), "").len() == 2);
    let (_, cursor) = items(c.watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());

    let v = PlainValue::Map([("trusted".to_string(), PlainValue::Bool(true))].into());
    sup.report(vec![Entry::set("system/time", v.clone())], Vec::new(), Some(0));
    rig.flush();
    // The datalogger's own `datalogger/…` keys are system items too: wait
    // for the one carrying the supervisor's key.
    let (item, cursor) = poll_until(&c, cursor, &[], |i| {
        matches!(i, WatchItem::System { entries, .. } if entries.iter().any(|e| e.key == "system/time"))
    });
    let WatchItem::System { .. } = item else { unreachable!() };
    assert!(c.state(None, "system/".into()).unwrap().iter().any(|e| e.key == "system/time"));

    rig.stop_datalogger();
    drop(s);
    let (_, cursor) = poll_until(&c, cursor, &[], |i| matches!(i, WatchItem::Datalogger { up: false }));
    assert!(matches!(c.state(Some(m0()), String::new()), Err(ControlError::Unavailable { .. })));

    rig.start_datalogger();
    // The old cursor: reload.
    wait_for("a reload", || matches!(c.watch_next(cursor.clone(), vec![], Duration::from_millis(200)), Ok(WatchReply::Reload { .. })));
    rig.wait_up();
    assert!(rig.keys(&m0(), "").is_empty(), "the old datalogger's view is gone");
    // The owner back (a new connection) with its keys.
    let s = rig.reactor(&m0(), "adapters");
    let (_, fresh) = items(c.watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());
    send(&s, &[("var/a", 1.0.into()), ("var/c", 3.0.into())], true);
    rig.flush();
    let (item, _) = poll_until(&c, fresh, &[], |i| state_item(i, &m0()).is_some());
    let st = state_item(&item, &m0()).unwrap();
    let by: BTreeMap<_, _> = st.entries.iter().map(|e| (e.key.as_str(), e.value.clone())).collect();
    assert_eq!(by.get("var/c"), Some(&Some(PlainValue::Float(3.0))), "{by:?}");
    assert_eq!(rig.state(&m0(), "").keys().cloned().collect::<Vec<_>>(), ["var/a", "var/c"]);
}

/// Several owners of a device (docs/datasink.md 5.1): an owner that
/// reconnects starts nothing over (the other owners' keys and its own
/// that it no longer sends stay); a null is a key without a value, sent
/// in an incremental state; a `clear` removes keys, and its checkpoint is
/// relayed as the full state (G2).
#[test]
fn owners_reconnect_nulls_and_clears() {
    let rig = Rig::new();
    rig.wait_up();
    let c = rig.c();
    let adapters = rig.reactor(&m0(), "adapters");
    send(&adapters, &[("status/hal_state", "ready".into())], true);
    let script = rig.reactor(&m0(), "script:od");
    send(&script, &[("var/od.a", 1.0.into()), ("var/od.b", 2.0.into())], true);
    rig.flush();
    wait_for("both owners' keys", || rig.state(&m0(), "").len() == 3);
    // The script's owner reconnects (a new connection of the same name)
    // and sends only some of its keys: nothing is replaced.
    drop(script);
    let script = rig.reactor(&m0(), "script:od");
    let (_, cursor) = items(c.watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());
    send(&script, &[("var/od.c", 3.0.into())], true);
    rig.flush();
    let (item, cursor) = poll_until(&c, cursor, &[], |i| state_item(i, &m0()).is_some());
    let st = state_item(&item, &m0()).unwrap();
    assert!(!st.full, "{st:?}");
    assert_eq!(rig.state(&m0(), "").keys().cloned().collect::<Vec<_>>(), ["status/hal_state", "var/od.a", "var/od.b", "var/od.c"]);
    // A null: the key stays, without a value.
    script.report(vec![Entry::null("var/od.a")], Vec::new(), Some(0));
    rig.flush();
    let (item, cursor) = poll_until(&c, cursor, &[], |i| state_item(i, &m0()).is_some());
    let st = state_item(&item, &m0()).unwrap();
    assert!(!st.full);
    assert_eq!(st.entries.iter().map(|e| (e.key.as_str(), e.value.clone())).collect::<Vec<_>>(), [("var/od.a", None)]);
    assert_eq!(rig.keys(&m0(), "var/od.a").get("var/od.a"), Some(&None));
    // A clear of the script's keys (stamped now: after every value sent
    // so far), with a value after it: the full state, without them.
    let now = (SystemClock.boot_ns() / 1000) as u64;
    script.clear(ClearPattern { prefixes: vec!["var/od.".into()], except: vec![] }, now);
    send(&script, &[("var/od.d", 4.0.into())], true);
    rig.flush();
    let (item, _) = poll_until(&c, cursor, &[], |i| state_item(i, &m0()).is_some());
    let st = state_item(&item, &m0()).unwrap();
    assert!(st.full, "{st:?}");
    let mut keys: Vec<&str> = st.entries.iter().map(|e| e.key.as_str()).collect();
    keys.sort();
    assert_eq!(keys, ["status/hal_state", "var/od.d"]);
    assert_eq!(rig.keys(&m0(), "").keys().cloned().collect::<Vec<_>>(), ["status/hal_state", "var/od.d"]);
}

/// A manager restart: an old cursor reloads; a `gone` notice drops the
/// device's state.
#[test]
fn a_manager_restart_and_a_gone_device() {
    let mut rig = Rig::new();
    rig.wait_up();
    let c = rig.c();
    let s = rig.reactor(&m0(), "adapters");
    send(&s, &[("var/a", 1.0.into())], true);
    rig.flush();
    wait_for("the state", || rig.state(&m0(), "").len() == 1);
    let (_, cursor) = items(c.watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());

    drop(rig.manager.take());
    rig.manager = Some(rig.h.start_manager());
    wait_for("the state again", || rig.c().state(Some(m0()), String::new()).is_ok_and(|v| v.len() == 1));
    assert!(matches!(rig.c().watch_next(cursor, vec![], Duration::from_millis(200)).unwrap(), WatchReply::Reload { .. }));

    let (_, cursor) = items(rig.c().watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());
    rig.h.notify(&m0(), Presence::Gone);
    let _ = poll_until(&rig.c(), cursor, &[], |i| matches!(i, WatchItem::Presence { presence: Presence::Gone, .. }));
    assert!(rig.state(&m0(), "").is_empty());
}

/// A cursor older than the window reloads.
#[test]
fn a_cursor_older_than_the_window_reloads() {
    let dir = tempfile::tempdir().unwrap();
    let live = Live::new(dir.path());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    live.apply(StreamItem::Reset);
    let wait = |c: WatchCursor| {
        rt.block_on(live.watch_next(c, vec![], Duration::ZERO, chibio_cq::MonoNs::after(Duration::from_secs(5))))
    };
    let (_, cursor) = items(wait(WatchCursor::default()));
    let one = || StreamItem::Values { device: None, entries: vec![Entry::set("system/x", 1i64)] };
    live.apply(one());
    let (its, recent) = items(wait(cursor.clone()));
    assert_eq!(its.len(), 1);
    for _ in 0..WINDOW_ITEMS {
        live.apply(one());
    }
    assert!(matches!(wait(cursor), WatchReply::Reload { .. }));
    assert!(matches!(wait(recent), WatchReply::Items { .. }));
}

/// Many clients' long polls against the in-flight limit: all answered.
#[test]
fn many_long_polls() {
    let rig = Rig::new();
    rig.wait_up();
    let (_, cursor) = items(rig.c().watch_next(WatchCursor::default(), vec![], Duration::from_secs(1)).unwrap());
    let conns: Vec<_> = (0..4).map(|_| rig.h.control()).collect();
    let polls: Vec<_> = (0..80)
        .map(|i| {
            let c = conns[i % 4].clone();
            let cursor = cursor.clone();
            std::thread::spawn(move || c.watch_next(cursor, vec![], Duration::from_secs(2)))
        })
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    let sup = rig.supervisor();
    sup.report(vec![Entry::set("system/x", 1i64)], Vec::new(), Some(0));
    rig.flush();
    for p in polls {
        let r = p.join().unwrap();
        assert!(matches!(r, Ok(WatchReply::Items { .. })), "{r:?}");
    }
}

/// `--offline` is refused while a manager runs, and answers without one.
#[test]
fn offline_mode() {
    let h = Harness::new();
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_chibio-manager"))
            .arg("--socket-dir")
            .arg(h.dir.path())
            .arg("--data-root")
            .arg(h.data.path())
            .args(["--offline", "experiments"])
            .output()
            .unwrap()
    };
    let mut m = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-manager"))
        .arg("--socket-dir")
        .arg(h.dir.path())
        .arg("--data-root")
        .arg(h.data.path())
        .args(["--log-level", "warn"])
        .spawn()
        .unwrap();
    wait_for("the manager", || h.control().experiments().is_ok());
    let out = run();
    let _ = m.kill();
    let _ = m.wait();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("the stack runs"), "{out:?}");
    let out = run();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "[]");
}
