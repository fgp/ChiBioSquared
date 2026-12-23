//! The reactor's side of the data stream (docs/datasink.md): every owner's
//! keys reach the datalogger with checkpoints, history comes from the
//! `record` variables, only what is tagged with the open experiment's id
//! is stored (an idle reactor, a manual session on it, a process before
//! its resume, another experiment: shown only), the live view's script
//! keys are cleared at a process
//! start and at `stop`, a restarted datalogger gets every owner's state
//! back.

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
    let c = rig.reactor();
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
    assert_eq!(st.get("run/active/probe"), Some(&PlainValue::Int(1)));
    assert_eq!(st["var/probe.n"], PlainValue::Int(4), "{st:?}");
    assert_eq!(st["script/probe/n"], PlainValue::Int(4));
    assert!(st.contains_key("run/timer/probe/tick"));
    assert!(st.keys().any(|k| k.starts_with("status/")));
    // The script's first checkpoint (at `run`) has no value yet for its
    // `record` variables (never written: a gap, review G10), then one
    // history row per change of `probe.n` (runs at 0, 60, 120, 180 s
    // from the switch-on), at its experiment time.
    let n = history(&recs, "probe.n");
    let values: Vec<_> = n.iter().map(|(_, v)| v.clone()).collect();
    assert_eq!(values, [1, 2, 3, 4].map(Value::Int).to_vec(), "{n:?}");
    for (w, k) in n.windows(2).zip(0..) {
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
    let c = rig.reactor();
    rig.start(&c, &[("quiet", QUIET)]);
    rig.flush();
    rig.run_for(65.0);
    rig.flush();
    let recs = all_records(&rig, &c);
    assert!(history(&recs, "quiet.n").is_empty(), "not declared: no history");
    assert_eq!(history(&recs, "quiet.kept").len(), 2, "declared: the ticks at 0 and 60 s");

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
    let c = rig.reactor();
    rig.start(&c, &[("quiet", QUIET)]);
    let key = keys::meta(&keys::var(&VarName::new("quiet.n").unwrap()), "record");
    c.set_value(&key, PlainValue::Bool(true)).unwrap();
    rig.run_for(65.0);
    rig.flush();
    assert_eq!(values_of(&all_records(&rig, &c), "quiet.n"), [Value::Int(1), Value::Int(2)]);
    rig.crash(c);

    // A new reactor process, resumed from the stored state alone.
    let c = rig.reactor();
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

/// Whether `key` is a persisted `hw.*` variable of `c` (a raw output,
/// `hw.led_v.scale`).
fn persisted_hw(c: &Reactor, key: &str) -> bool {
    keys::var_name(key)
        .filter(|n| n.starts_with("hw."))
        .and_then(|n| c.store().meta(n).ok())
        .is_some_and(|m| m.persist)
}

/// The value of `key` as a float (an int too).
fn num(m: &BTreeMap<String, PlainValue>, key: &str) -> Option<f64> {
    match m.get(key) {
        Some(PlainValue::Float(x)) => Some(*x),
        Some(PlainValue::Int(x)) => Some(*x as f64),
        _ => None,
    }
}

/// A script that owns the heater and the stirrer and switches both on.
const HEATSTIR: &str = r#"
own(["heater", "stir"]);
on(every(30.0), "c");
fn c(info) { hw.heater.duty = 0.4; hw.stir.level = 0.5; }
"#;

/// An idle reactor sends all its keys, the persisted `hw.*` included, but
/// tagged with no experiment: nothing is stored (design.md 6.10). A manual
/// session on it is shown, and so is its end (review finding 1: the
/// released stirrer shows 0, not the session's 0.5).
#[test]
fn an_idle_reactor_is_shown_and_not_stored_also_in_a_manual_session() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.run_for(3.0);
    let rel = relayed(&rig, Duration::from_millis(300));
    let keys_of = |m: &BTreeMap<String, PlainValue>| m.keys().cloned().collect::<Vec<_>>();
    assert!(rel.contains_key("status/hal_state"), "{:?}", keys_of(&rel));
    assert!(rel.contains_key(keys::RUN_SLOT), "{:?}", keys_of(&rel));
    assert!(rel.contains_key("var/hw.id"), "{:?}", keys_of(&rel));
    assert!(rel.keys().any(|k| persisted_hw(&c, k)), "{:?}", keys_of(&rel));
    assert!(!rel.keys().any(|k| k.starts_with("var/hw.temp.")), "never measured: null");
    assert!(db_state(&rig).is_empty(), "no experiment: nothing stored");

    // A manual session: shown, not stored; it expires: the release shown.
    let s = chibio_api::ids::ManualSession::new("m").unwrap();
    c.manual_set(&s, &VarName::new("hw.stir.level").unwrap(), Value::Float(0.5)).unwrap();
    rig.run_for(3.0);
    assert_eq!(num(&live_state(&rig), "var/hw.stir.level"), Some(0.5));
    rig.run_for(20.0);
    assert_eq!(rig.sim.output_level(Slot::M0, chibio_api::ids::Output::Stir).unwrap(), 0.0);
    assert_eq!(num(&live_state(&rig), "var/hw.stir.level"), Some(0.0), "the session's end is shown");
    assert!(db_state(&rig).is_empty(), "nothing stored");
    drop(c);
}

/// `stop` releases the scripts' outputs; the released values are written
/// while the run is current, so they are the experiment's (tagged with its
/// id when written, design.md 6.10) even though the adapters thread sends
/// them after the reactor went idle: shown and stored as 0 (review finding
/// 1), also with a HAL whose operations take 50 ms.
#[test]
fn stop_shows_and_stores_the_released_outputs() {
    for slow in [false, true] {
        let rig = Rig::new();
        let c = rig.reactor();
        rig.start(&c, &[("hs", HEATSTIR)]);
        rig.run_for(35.0);
        let st = db_state(&rig);
        assert_eq!((num(&st, "var/hw.heater.duty"), num(&st, "var/hw.stir.level")), (Some(0.4), Some(0.5)), "slow {slow}");
        if slow {
            rig.sim.set_slow(Slot::M0, Duration::from_millis(50), None);
        }
        // The stop's report: the released outputs, the run's, as the
        // adapters thread will send them.
        let report = rig.leave(&c);
        let pending: BTreeMap<String, (Option<PlainValue>, Option<chibio_api::ids::ExperimentId>)> =
            report.pending.iter().map(|e| (e.key.clone(), (e.value.clone(), e.experiment))).collect();
        for k in ["var/hw.heater.duty", "var/hw.stir.level"] {
            assert_eq!(pending.get(k), Some(&(Some(PlainValue::Float(0.0)), Some(rig.exp_id))), "{k} in {pending:?}");
        }
        assert!(!pending.contains_key("var/hw.pump1.dir"), "unchanged: not in the report: {pending:?}");
        // With the release's metadata: owner none (review 2, finding 4).
        for e in &report.pending {
            assert!(e.meta.as_ref().is_some_and(|m| m.owner == Some(chibio_api::vars::Owner::None)), "{e:?}");
        }
        rig.run_for(5.0);
        assert_eq!(rig.sim.output_level(Slot::M0, chibio_api::ids::Output::Heat).unwrap(), 0.0);
        let (live, st) = (live_state(&rig), db_state(&rig));
        for k in ["var/hw.heater.duty", "var/hw.stir.level"] {
            assert_eq!(num(&live, k), Some(0.0), "{k} shown, slow {slow}");
            assert_eq!(num(&st, k), Some(0.0), "{k} stored, slow {slow}");
        }
        drop(c);
    }
}

/// A restarted reactor process stores nothing before its resume (it is
/// idle: its values carry no experiment), though it is shown; what the
/// resume restores and what is written from then on carries the
/// experiment's id, and storing goes on.
#[test]
fn a_restarted_process_stores_nothing_before_its_resume() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("hs", HEATSTIR)]);
    rig.run_for(35.0);
    rig.crash(c);
    let before = db_state(&rig);
    assert_eq!(num(&before, "var/hw.heater.duty"), Some(0.4));
    let c = rig.reactor();
    rig.run_for(3.0);
    assert_eq!(num(&live_state(&rig), "var/hw.heater.duty"), Some(0.0), "the new process's value is shown");
    assert_eq!(db_state(&rig), before, "nothing stored before the resume");
    rig.resume(&c);
    c.activate_script("hs").unwrap();
    rig.run_for(31.0);
    let after = db_state(&rig);
    assert_eq!(num(&after, "var/hw.heater.duty"), Some(0.4));
    assert_ne!(after.get("status/hal_state"), None);
    rig.crash(c);
}

/// The `var/hw.*` keys of a state.
fn hw_of(m: &BTreeMap<String, PlainValue>) -> BTreeMap<String, PlainValue> {
    m.iter().filter(|(k, _)| k.starts_with("var/hw.")).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// A resume whose `run` fails after the join (here: a thread that cannot
/// be spawned) leaves the stored `hw.*` state alone: a resume re-tags
/// nothing, so the new process's idle values (outputs at their defaults)
/// stay untagged and are only shown (review 2, finding 3).
#[test]
fn a_failed_resume_leaves_the_stored_hw_state_alone() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("hs", HEATSTIR)]);
    rig.run_for(35.0);
    rig.crash(c);
    let before = hw_of(&db_state(&rig));
    assert_eq!(num(&before, "var/hw.heater.duty"), Some(0.4));
    let c = rig.reactor();
    rig.run_for(3.0);
    // The manager's resume, its `run` failing.
    let mut state = db_state(&rig);
    state.retain(|k, _| !k.starts_with("status/"));
    let scripts = rig.run_scripts.lock().unwrap().values().cloned().collect();
    let (time_offset_s, segment) = boot_time(&rig.exp);
    let generation = random_generation();
    ReactorControl::join(&*c, JoinRequest { experiment: rig.exp.clone(), generation, scripts, time_offset_s, segment }).unwrap();
    let entries = state.into_iter().map(|(k, v)| Entry::set(k, v)).collect();
    let chunks = chibio_cq::batch::resume_chunks(&rig.exp.folder, generation, entries, usize::MAX).unwrap();
    let n = chunks.len() as u32;
    assert!(n > 0);
    for ch in chunks {
        ReactorControl::resume(&*c, ch).unwrap();
    }
    *c.host().fail_spawn.lock().unwrap() = Some(0);
    let r = ReactorControl::run(&*c, RunRequest { experiment: rig.exp.folder.clone(), generation, chunks: n, experiment_id: rig.exp_id });
    assert!(r.is_err(), "{r:?}");
    rig.run_for(5.0);
    assert_eq!(num(&live_state(&rig), "var/hw.heater.duty"), Some(0.0), "the new process's value is shown");
    assert_eq!(hw_of(&db_state(&rig)), before, "nothing of the idle process stored");
    rig.crash(c);
}

/// A first join stores the device's full `hw.*` state: at its `run` every
/// variable the reactor holds is re-tagged with the experiment, also those
/// that never change (`hw.id`, `hw.slot`, the calibration).
#[test]
fn a_first_join_stores_the_full_hw_state() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.run_for(3.0);
    assert!(db_state(&rig).is_empty());
    let live = hw_of(&live_state(&rig));
    assert!(live.contains_key("var/hw.id") && live.contains_key("var/hw.slot"), "{:?}", live.keys().collect::<Vec<_>>());
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE)]), &[]);
    rig.run_for(3.0);
    let st = hw_of(&db_state(&rig));
    let missing: Vec<&String> = live.keys().filter(|k| !st.contains_key(*k)).collect();
    assert!(missing.is_empty(), "not stored: {missing:?}");
    assert!(st.keys().any(|k| persisted_hw(&c, k)), "{:?}", st.keys().collect::<Vec<_>>());
    rig.crash(c);
}

/// A reactor that runs another experiment than the open one (an ended one
/// it was not stopped in, a mistake) is shown but stores nothing: its
/// values carry the other experiment's id. The datalogger warns once per
/// connection.
#[test]
fn a_reactor_running_another_experiment_stores_nothing() {
    let rig = Rig::new();
    let c = rig.reactor();
    let req = rig.join_request(rig.scripts(&[("probe", PROBE)]));
    let generation = req.generation;
    c.join(req).unwrap();
    let other = chibio_api::ids::ExperimentId::from_bits(!rig.exp_id.bits());
    c.run(RunRequest { experiment: rig.exp.folder.clone(), generation, chunks: 0, experiment_id: other }).unwrap();
    rig.settle();
    c.activate_script("probe").unwrap();
    rig.run_for(65.0);
    assert_eq!(live_state(&rig).get("var/probe.n"), Some(&PlainValue::Int(2)), "shown");
    assert!(db_state(&rig).is_empty(), "nothing stored: {:?}", db_state(&rig));
    let warned = rig.ds.inspect(|b| b.foreign_warnings());
    assert!(warned >= 1, "warned");
    rig.run_for(30.0);
    assert_eq!(rig.ds.inspect(|b| b.foreign_warnings()), warned, "once per connection and id");
    rig.crash(c);
}

/// `stop` deactivates every script (each thread sends its last values:
/// `run/active = false`), then the lifecycle lane clears the script keys
/// from the live view; the stored state keeps them.
#[test]
fn stop_clears_the_live_view_and_keeps_the_stored_state() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    rig.leave(&c);
    rig.run_for(1.5);
    let st = db_state(&rig);
    assert_eq!(st["var/probe.n"], PlainValue::Int(2), "{st:?}");
    assert_eq!(st["script/probe/n"], PlainValue::Int(2));
    assert_eq!(st.get("run/active/probe"), Some(&PlainValue::Int(0)), "stop's state: every script off: {st:?}");
    let live = live_state(&rig);
    let script_keys: Vec<&String> = live.keys().filter(|k| k.contains("probe")).collect();
    assert!(script_keys.is_empty(), "cleared: {script_keys:?}");
    assert!(live.contains_key("status/hal_state"));
    assert_eq!(db_state(&rig).get("var/probe.n"), Some(&PlainValue::Int(2)));
    // A stale `stop` (another generation) is refused; in `idle` it is a no-op.
    assert!(c.stop(&rig.exp.folder, 1).is_ok());
}

#[test]
fn a_crash_keeps_the_last_checkpointed_state() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(125.0);
    rig.crash(c);
    assert_eq!(db_state(&rig)["var/probe.n"], PlainValue::Int(3));
}

/// A new reactor process clears the dead one's script keys from the live
/// view at its start (docs/datasink.md 3); the stored state keeps them (a
/// resume reads them).
#[test]
fn a_new_process_clears_the_dead_ones_script_keys() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    assert!(live_state(&rig).contains_key("var/probe.n"));
    rig.crash(c);
    assert!(live_state(&rig).contains_key("var/probe.n"), "a crash leaves them");
    let c = rig.reactor();
    rig.run_for(1.5);
    let live = live_state(&rig);
    assert!(!live.keys().any(|k| k.contains("probe")), "{:?}", live.keys().collect::<Vec<_>>());
    assert_eq!(db_state(&rig).get("var/probe.n"), Some(&PlainValue::Int(2)));
    rig.resume(&c);
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(2));
    assert!(live_state(&rig).contains_key("var/probe.n"));
}

/// The keys every owner of a running reactor holds, as the live view
/// should show them: the adapters thread's, both scripts' (one of them
/// inactive and quiet), the monitor's.
fn owners_back(rel: &BTreeMap<String, PlainValue>) -> bool {
    ["var/probe.n", "script/probe/n", "run/active/quiet", "var/quiet.x", "status/hal_state", "var/hw.stir.level", "run/slot"]
        .iter()
        .all(|k| rel.contains_key(*k))
}

/// A datalogger restart (docs/datasink.md 4, review B6): every owner,
/// quiet ones included, reconnects and sends its full state within a
/// second or two; the run goes on undisturbed.
#[test]
fn a_restarted_datalogger_gets_every_owners_state_back() {
    let mut rig = Rig::new();
    let c = rig.reactor();
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE), ("quiet", "declare_variable(\"x\", #{ direction: \"input\", defaultvalue: 4 });")]), &["probe"]);
    let s = chibio_api::ids::ManualSession::new("m").unwrap();
    rig.run_for(65.0);
    assert!(owners_back(&relayed(&rig, Duration::from_millis(200))));
    rig.restart_datalogger();
    let t0 = rig.clock.now();
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        rig.run_for(0.25);
        let rel = relayed(&rig, Duration::from_millis(100));
        if owners_back(&rel) {
            break;
        }
        assert!(Instant::now() < until, "the state didn't come back: {:?}", rel.keys().collect::<Vec<_>>());
    }
    let took = rig.clock.now().saturating_duration_since(t0);
    assert!(took <= Duration::from_secs(3), "took {took:?}");
    rig.run_for(60.0);
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(3), "the run went on");
    let st = db_state(&rig);
    assert_eq!(st["var/probe.n"], PlainValue::Int(3), "{st:?}");
    drop(s);
    rig.crash(c);
}

/// The owners' connections settle: no owner reconnects without a reason
/// (a reconnect loop, each connection with the full state, once filled the
/// datalogger's queue).
#[test]
fn the_owners_connections_settle() {
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("probe", PROBE)]);
    let newest = |rig: &Rig| rig.ds.inspect(|b| b.sender_conns().into_iter().max().unwrap_or(0));
    rig.run_for(2.0);
    std::thread::sleep(Duration::from_millis(100));
    let before = newest(&rig);
    for _ in 0..50 {
        rig.run_for(1.0);
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(newest(&rig), before, "an owner reconnected");
    rig.crash(c);
}

/// Only `every` timers are keyed (`run/timer/<script>/<handler>`; a
/// runtime `after` is not). The key goes when its script is switched off
/// (its thread sends it as null).
#[test]
fn a_timers_key_is_removed_with_its_script() {
    const ONCE: &str = r#"
on(every(60.0), "tick");
fn tick(info) { on(after(30.0), "fire"); }
fn fire(info) { }
"#;
    let rig = Rig::new();
    let c = rig.reactor();
    rig.start(&c, &[("once", ONCE)]);
    rig.flush();
    rig.run_for(5.0);
    let timers = |st: &BTreeMap<String, PlainValue>| -> Vec<String> {
        st.keys().filter(|k| k.starts_with("run/timer/once/")).cloned().collect()
    };
    assert_eq!(timers(&live_state(&rig)), ["run/timer/once/tick"], "the after() is not keyed");
    assert_eq!(timers(&db_state(&rig)), ["run/timer/once/tick"]);
    rig.run_for(30.0);
    rig.drive(|| c.deactivate_script("once").unwrap());
    rig.run_for(1.0);
    assert_eq!(timers(&live_state(&rig)), Vec::<String>::new());
    assert_eq!(timers(&db_state(&rig)), Vec::<String>::new());
}
