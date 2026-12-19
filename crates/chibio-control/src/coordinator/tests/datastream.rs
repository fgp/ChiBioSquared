//! The reactor's side of the data stream (design.md 6.10, 6.3): its keyed view
//! reaches the datalogger with checkpoints, history comes from the `record`
//! variables, an idle reactor's state is relayed and never written, a
//! restarted datalogger gets the whole view from the woken coordinator.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chibio_api::stream::{ListenRequest, PlainValue, StreamItem, keys};
use chibio_api::data::RecordBody;
use chibio_api::vars::{Value, VarName};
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

/// A variable its script did not declare `record` for gets a history once
/// the user overrides its metadata, and stops getting one when that is
/// taken back (design.md 7.14). The override is state, never a history row,
/// and a declared `record: true` cannot be taken away.
#[test]
fn the_user_can_record_a_variable_the_script_does_not_declare() {
    const QUIET: &str = r#"
declare_variable("n", #{ defaultvalue: 0 });
declare_variable("kept", #{ defaultvalue: 0, record: true });
on(every(60.0), "tick");
persist.n = 0;
fn tick(info) { persist.n += 1; quiet.n = persist.n; quiet.kept = persist.n; }
"#;
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("quiet", QUIET)]);
    rig.flush();
    rig.run_for(65.0);
    rig.flush();
    let recs = all_records(&rig, &c);
    assert!(history(&recs, "quiet.n").is_empty(), "not declared: no history");
    assert_eq!(history(&recs, "quiet.kept").len(), 3, "declared: the first row and the ticks at 0 and 60 s");

    // Recording it writes its current value as its first row at the next
    // checkpoint, not only at its next change.
    let key = keys::meta(&keys::var(&VarName::new("quiet.n").unwrap()), "record");
    assert_eq!(c.set_value(&key, PlainValue::Bool(true)).unwrap(), PlainValue::Bool(true));
    rig.run_for(1.0);
    rig.flush();
    let recs = all_records(&rig, &c);
    assert_eq!(values_of(&recs, "quiet.n"), [Value::Int(2)], "the value it has now");
    // The override is ordinary state; it is never a history row itself.
    // (SQLite has no booleans: the stored `true` reads back as 1, which is
    // why a resume accepts either.)
    assert!(matches!(db_state(&rig)[&key], PlainValue::Bool(true) | PlainValue::Int(1)));
    assert!(all_records(&rig, &c).iter().all(|r| !matches!(&r.body,
        RecordBody::Sample { values } if values.keys().any(|k| k.contains("meta.")))), "no metadata in the history");

    rig.run_for(60.0);
    rig.flush();
    assert_eq!(values_of(&all_records(&rig, &c), "quiet.n"), [Value::Int(2), Value::Int(3)]);

    // Taken back, the rows stop; the variable keeps its value.
    assert_eq!(c.set_value(&key, PlainValue::Bool(false)).unwrap(), PlainValue::Bool(false));
    rig.run_for(60.0);
    rig.flush();
    assert_eq!(values_of(&all_records(&rig, &c), "quiet.n"), [Value::Int(2), Value::Int(3)], "no rows once it is off");
    assert_eq!(db_state(&rig)["var/quiet.n"], PlainValue::Int(4), "it still has its value");
    // An override that agrees with the declaration is no override: the key is
    // gone, not left saying `false`, so the state holds only what was changed.
    assert!(!db_state(&rig).contains_key(&key), "the override key is removed, not set to false");

    // What is refused.
    let kept = keys::meta(&keys::var(&VarName::new("quiet.kept").unwrap()), "record");
    assert!(c.set_value(&kept, PlainValue::Bool(false)).is_err(), "a declaration is never taken away");
    assert!(c.set_value("var/quiet.n/meta.plot", PlainValue::Bool(true)).is_err(), "unknown field");
    assert!(c.set_value("var/quiet.nope/meta.record", PlainValue::Bool(true)).is_err(), "no such variable");
    assert!(c.set_value("var/quiet.n/meta.record", PlainValue::Int(1)).is_err(), "not a bool");
    assert!(c.set_value("var/quiet.n/meta.record/meta.record", PlainValue::Bool(true)).is_err(), "never qualified itself");
}

/// A resume restores the overrides: they travel in the ordinary chunks, so
/// the reactor records the variable again from its first checkpoint without
/// the manager saying anything (design.md 7.14).
#[test]
fn a_resume_restores_what_the_user_records() {
    const QUIET: &str = r#"
declare_variable("n", #{ defaultvalue: 0 });
on(every(60.0), "tick");
persist.n = 0;
fn tick(info) { persist.n += 1; quiet.n = persist.n; }
"#;
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("quiet", QUIET)]);
    let key = keys::meta(&keys::var(&VarName::new("quiet.n").unwrap()), "record");
    c.set_value(&key, PlainValue::Bool(true)).unwrap();
    rig.run_for(65.0);
    rig.flush();
    assert_eq!(values_of(&all_records(&rig, &c), "quiet.n"), [Value::Int(1), Value::Int(2)]);
    rig.crash(c);

    // A new reactor process, resumed from the stored state alone.
    let c = rig.coordinator();
    rig.resume(&c);
    rig.run_for(60.0);
    rig.flush();
    let vals = values_of(&all_records(&rig, &c), "quiet.n");
    assert_eq!(vals.last(), Some(&Value::Int(3)), "still recorded after the resume: {vals:?}");
    assert!(matches!(db_state(&rig)[&key], PlainValue::Bool(true) | PlainValue::Int(1)));
}

/// The history values of one variable, in order.
fn values_of(recs: &[chibio_api::data::Record], var: &str) -> Vec<Value> {
    history(recs, var).into_iter().map(|(_, v)| v).collect()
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
