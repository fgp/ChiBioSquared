//! The reactor's side of the data stream (design.md 6.10, 6.3): its keyed view
//! reaches the datalogger with checkpoints, history comes from the `record`
//! variables, an idle reactor's state is relayed and never written, a
//! restarted datalogger gets the whole view from the woken coordinator.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chibio_api::stream::{ListenRequest, PlainValue, StreamItem, keys};
use chibio_api::vars::Value;
use chibio_cq::services::datalogger::{DataloggerListen, ext_socket_path};

use super::*;

/// The device's state as the datalogger relays it (a subscription's
/// snapshot, then its updates for `wait`).
fn relayed(rig: &Rig, wait: Duration) -> BTreeMap<String, PlainValue> {
    let mut l = DataloggerListen::connect(ext_socket_path(&rig.sock_dir), "test", ListenRequest::default()).unwrap();
    let mut out = BTreeMap::new();
    let until = Instant::now() + wait;
    while Instant::now() < until {
        match l.next(Duration::from_millis(50)).unwrap() {
            Some(StreamItem::Values { device: Some(d), entries }) if d == rig.id => {
                for e in entries {
                    match e.value {
                        Some(v) => out.insert(e.key, v),
                        None => out.remove(&e.key),
                    };
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn the_view_with_history_and_events_reaches_the_database() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    // The datalogger stamps a checkpoint when it reads it, in real time,
    // while virtual time runs on: each run's checkpoint is read (`flush`)
    // before the clock moves, so its history row has the run's time.
    rig.flush();
    for _ in 0..3 {
        rig.run_for(60.0);
        rig.flush();
    }
    rig.run_for(5.0);
    let recs = all_records(&rig, &c);
    let st = db_state(&rig);
    assert_eq!(st[keys::RUN_EXPERIMENT], PlainValue::String(rig.exp.folder.clone()));
    assert!(st.contains_key("run/active/probe"));
    assert_eq!(st["var/probe.n"], PlainValue::Int(4), "{st:?}");
    assert_eq!(st["script/probe/n"], PlainValue::Int(4));
    assert!(st.contains_key("run/timer/probe/tick"));
    assert!(st.keys().any(|k| k.starts_with("status/")));
    // The first checkpoint writes every `record` variable (the default 0),
    // then one history row per change of `probe.n` (runs at 0, 60, 120,
    // 180 s), at its experiment time.
    let n = history(&recs, "probe.n");
    let values: Vec<_> = n.iter().map(|(_, v)| v.clone()).collect();
    assert_eq!(values, [0, 1, 2, 3, 4].map(Value::Int).to_vec(), "{n:?}");
    for (w, k) in n[1..].windows(2).zip(0..) {
        assert!((w[1].0 - w[0].0 - 60.0).abs() < 2.0, "row {k}: {w:?}");
    }
    assert_eq!(events(&recs, "joined").len(), 1);
    assert_eq!(events(&recs, "script_activated").len(), 1);
}

#[test]
fn an_idle_reactors_state_is_relayed_and_never_written() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.run_for(3.0);
    let rel = relayed(&rig, Duration::from_millis(300));
    assert!(rel.contains_key("var/hw.stir.level"), "{:?}", rel.keys().collect::<Vec<_>>());
    assert!(!rel.contains_key(keys::RUN_EXPERIMENT));
    rig.flush();
    assert!(db_state(&rig).is_empty());
    drop(c);
}

/// `stop` deactivates every script, sends the last values and events and a
/// commit checkpoint with `sync` before the run keys go: the final state is
/// the committed one.
#[test]
fn stop_commits_and_then_removes_the_run_keys() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    rig.leave(&c);
    let st = db_state(&rig);
    assert_eq!(st[keys::RUN_EXPERIMENT], PlainValue::String(rig.exp.folder.clone()));
    assert_eq!(st["var/probe.n"], PlainValue::Int(2), "{st:?}");
    assert_eq!(st["script/probe/n"], PlainValue::Int(2));
    assert!(!st.contains_key("run/active/probe"), "stop's state: every script off: {st:?}");
    // The idle state follows, relayed and never written.
    let rel = relayed(&rig, Duration::from_millis(300));
    assert!(!rel.contains_key(keys::RUN_EXPERIMENT), "relayed: idle");
    assert!(!rel.contains_key("var/probe.n"));
    assert_eq!(db_state(&rig), st);
    // A stale `stop` (another generation) is refused; in `idle` it is a no-op.
    assert!(c.stop(&rig.exp.folder, 1).is_ok());
}

#[test]
fn a_crash_keeps_the_last_checkpointed_state() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(125.0);
    rig.crash(c);
    assert_eq!(db_state(&rig)["var/probe.n"], PlainValue::Int(3));
}

#[test]
fn a_restarted_datalogger_gets_the_whole_view_from_the_woken_coordinator() {
    let mut rig = Rig::new();
    let c = rig.coordinator();
    let server = crate::coordinator::serve(&rig.dir.path().join("reactor"), &rig.id, c.clone()).unwrap();
    c.set_poster(server.poster());
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    rig.flush();
    rig.restart_datalogger();
    // The hang-up wakes the coordinator; while the new datalogger isn't
    // listening yet, it tries again about once a second.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        rig.run_for(0.5);
        let rel = relayed(&rig, Duration::from_millis(100));
        if rel.contains_key("var/probe.n") && rel.contains_key("script/probe/n") {
            break;
        }
        assert!(Instant::now() < until, "the view didn't come: {:?}", rel.keys().collect::<Vec<_>>());
    }
    let st = db_state(&rig);
    assert_eq!(st["var/probe.n"], PlainValue::Int(2), "{st:?}");
    assert!(st.contains_key("script/probe/n"));
    server.shutdown();
    rig.crash(c);
}

/// The coordinator closing its own watched connection (at a hang-up, here
/// one made up by a second `set_poster`) is no hang-up of the next one: the
/// old connection's watch fires late, and taken as the new one's hang-up it
/// closed that one too, and so on (a reconnect loop, each connection with
/// the full state, that filled the datalogger's queue).
#[test]
fn closing_its_own_connection_is_no_hang_up_of_the_next() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let server = crate::coordinator::serve(&rig.dir.path().join("reactor"), &rig.id, c.clone()).unwrap();
    c.set_poster(server.poster());
    rig.run_for(2.0);
    let newest = |rig: &Rig| rig.ds.inspect(|b| b.sender_conns().into_iter().max().unwrap_or(0));
    // The reactor's first connections (all its threads', not only the
    // coordinator's) can come late on a loaded machine: wait until they
    // stay put (a reconnect loop never does).
    let until = Instant::now() + Duration::from_secs(10);
    let (mut last, mut quiet) = (newest(&rig), 0);
    while quiet < 10 {
        rig.run_for(0.1);
        std::thread::sleep(Duration::from_millis(20));
        let now = newest(&rig);
        if now == last && now > 0 { quiet += 1 } else { (last, quiet) = (now, 0) }
        assert!(Instant::now() < until, "the connections never settled: {last}");
    }
    for _ in 0..5 {
        let before = newest(&rig);
        c.set_poster(server.poster());
        for _ in 0..10 {
            rig.run_for(0.1);
            std::thread::sleep(Duration::from_millis(20));
        }
        let after = newest(&rig);
        assert!(after - before <= 3, "connections {before} -> {after}: a reconnect loop");
    }
    server.shutdown();
    rig.crash(c);
}

/// Only `every` timers are keyed (`run/timer/<script>/<handler>`; a
/// runtime `after` is not). The key goes when its script is switched off:
/// on the datalogger's board and, after the next commit, in the stored
/// state.
#[test]
fn a_timers_key_is_removed_with_its_script() {
    const ONCE: &str = r#"
on(every(60.0), "tick");
fn tick(info) { on(after(30.0), "fire"); }
fn fire(info) { }
"#;
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("once", ONCE)]);
    rig.flush();
    rig.run_for(5.0);
    let timers = |st: &BTreeMap<String, PlainValue>| -> Vec<String> {
        st.keys().filter(|k| k.starts_with("run/timer/once/")).cloned().collect()
    };
    c.send_view();
    assert_eq!(timers(&live_state(&rig)), ["run/timer/once/tick"], "the after() is not keyed");
    assert_eq!(timers(&db_state(&rig)), ["run/timer/once/tick"]);
    rig.run_for(30.0);
    rig.drive(|| c.deactivate_script("once").unwrap());
    rig.run_for(1.0);
    c.send_view();
    assert_eq!(timers(&live_state(&rig)), Vec::<String>::new());
    assert_eq!(timers(&db_state(&rig)), Vec::<String>::new());
}
