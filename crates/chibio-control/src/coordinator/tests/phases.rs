//! The reactor's phases (proposal 8): `join`, `resume` chunks, `run`,
//! `stop`, the generation check, what a resume restores, experiment time
//! across restarts, `set_value`.

use super::*;
use chibio_api::control::{ControlError, ControlResult};
use chibio_api::stream::keys;

/// Fields that encode to more than 4 KiB together (each below 2 KiB),
/// arrays and maps, a timer, handlers' last runs.
const BIG: &str = r#"
export("count", #{ default: 0, record: true });
on(every(60.0), "tick");
on(every(300.0), "slow");
persist.a = [];
persist.b = #{};
state.c = [];
state.d = "";
persist.e = "";
fn tick(info) {
    big.count += 1;
    persist.a = [];
    for i in 0..100 { persist.a.push(i * 1.5 + big.count); }
    persist.b = #{};
    for i in 0..40 { persist.b["k" + i] = [i, "v" + i, #{ n: i }]; }
    state.c = [];
    for i in 0..100 { state.c.push(i + big.count); }
    state.d = "text " + big.count;
    for i in 0..150 { state.d += "0123456789"; }
    persist.e = "";
    for i in 0..150 { persist.e += "abcdefghij"; }
}
fn slow(info) { }
"#;

/// The keys a resume restores: script fields, timers, last runs, the
/// active set, the time base.
fn restorable(st: &BTreeMap<String, PlainValue>) -> BTreeMap<String, PlainValue> {
    st.iter()
        .filter(|(k, _)| {
            k.starts_with("script/")
                || k.starts_with("run/timer/")
                || k.starts_with("run/last_run/")
                || k.starts_with("run/active/")
                || *k == keys::RUN_TIME_BASE
                || *k == keys::RUN_SEGMENT
                || k.starts_with("var/big.")
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[test]
fn a_resume_in_chunks_restores_the_state_exactly() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("big", BIG)]);
    rig.run_for(130.0);
    rig.crash(c);
    let before = restorable(&db_state(&rig));
    let bytes: usize = before.values().map(|v| v.encoded_len()).sum();
    assert!(bytes > 4096, "{bytes} bytes");
    assert_eq!(before["var/big.count"], PlainValue::Int(3));

    let c = rig.coordinator();
    rig.resume_with(&c, 1500, |_| {});
    assert!(running(&c));
    rig.run_for(2.0); // (the coordinator's next checkpoint)
    let after = restorable(&db_state(&rig));
    assert_eq!(after, before);
    // And it goes on: the next tick at 180 s.
    rig.run_for(55.0);
    assert_eq!(c.store().get("big.count").unwrap(), Value::Int(4));
    rig.crash(c);
}

#[test]
fn run_is_refused_unless_every_chunk_arrived_once() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(65.0);
    rig.crash(c);
    let st = db_state(&rig);
    let entries: Vec<Entry> =
        st.into_iter().filter(|(k, _)| !k.starts_with("status/")).map(|(k, v)| Entry::set(k, v)).collect();
    let chunks = |g: u64| crate::coordinator::resume_chunks(&rig.exp.folder, g, entries.clone(), 400).unwrap();
    let n = chunks(0).len() as u32;
    assert!(n >= 3, "{n} chunks");
    let c = rig.coordinator();
    let folder = rig.exp.folder.clone();
    let chunk = |generation: u64, index: u32| chunks(generation).swap_remove(index as usize);
    let run = |generation: u64| c.run(RunRequest { experiment: folder.clone(), generation, chunks: n });
    let scripts = rig.scripts(&[("probe", PROBE)]);

    // A missing chunk.
    let req = rig.join_request(scripts.clone(), &[]);
    let g = req.generation;
    c.join(req).unwrap();
    for i in (0..n).filter(|i| *i != 1) {
        c.resume(chunk(g, i)).unwrap();
    }
    assert!(matches!(run(g), Err(ControlError::InvalidState { .. })));
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Loaded);
    c.stop(&folder, g).unwrap();

    // A repeated chunk.
    let req = rig.join_request(scripts, &[]);
    let g = req.generation;
    c.join(req).unwrap();
    c.resume(chunk(g, 0)).unwrap();
    for i in 0..n {
        c.resume(chunk(g, i)).unwrap();
    }
    assert!(matches!(run(g), Err(ControlError::InvalidState { .. })));
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Loaded);
    c.stop(&folder, g).unwrap();
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Idle);

    // All of them, once.
    rig.resume_with(&c, 400, |_| {});
    assert!(running(&c));
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(2));
    rig.crash(c);
}

/// A delayed message of an earlier join (another generation) is refused.
#[test]
fn messages_of_another_generation_are_refused() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let folder = rig.exp.folder.clone();
    let old = rig.join_request(rig.scripts(&[("probe", PROBE)]), &["probe"]);
    let g_old = old.generation;
    c.join(old).unwrap();
    c.stop(&folder, g_old).unwrap();
    let new = rig.join_request(rig.scripts(&[("probe", PROBE)]), &["probe"]);
    let g = new.generation;
    c.join(new).unwrap();
    let stale = |e: ControlResult<()>| assert!(matches!(e, Err(ControlError::InvalidState { .. })), "{e:?}");
    stale(c.resume(ResumeChunk { experiment: folder.clone(), generation: g_old, index: 0, entries: vec![Entry::set("var/probe.n", 7)] }));
    stale(c.run(RunRequest { experiment: folder.clone(), generation: g_old, chunks: 1 }));
    stale(c.run(RunRequest { experiment: "other".into(), generation: g, chunks: 0 }));
    stale(c.stop(&folder, g_old));
    assert_eq!(c.lifecycle_state().unwrap().generation, Some(g));
    c.run(RunRequest { experiment: folder.clone(), generation: g, chunks: 0 }).unwrap();
    rig.settle();
    assert!(running(&c));
    stale(c.stop(&folder, g_old));
    assert!(running(&c));
    // `join` and `resume` are refused while running.
    assert!(matches!(c.join(rig.join_request(rig.scripts(&[("probe", PROBE)]), &[])), Err(ControlError::InvalidState { .. })));
    stale(c.resume(ResumeChunk { experiment: folder.clone(), generation: g, index: 0, entries: vec![Entry::set("var/probe.n", 7)] }));
    rig.leave(&c);
}

const PENDING: &str = r#"
declare_event("e");
on(every(60.0), "tick"); on(event("pending.e"), "ev");
state.t = []; persist.b = 0; persist.ev = 0;
fn tick(info) { state.t.push(now()); if info.first { on(after(100.0), "b"); emit_after(100.0, "e"); } }
fn b(info) { persist.b += 1; }
fn ev(info) { persist.ev += 1; }
"#;

/// After a restart of the reactor a pending one-shot and a queued event
/// are gone; the `every` timers keep their schedule.
#[test]
fn a_restart_loses_pending_items_and_keeps_the_timers() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("pending", PENDING)]);
    rig.run_for(30.0);
    assert_eq!(c.host().status()[0].timers.len(), 3);
    rig.crash(c);
    let st = db_state(&rig);
    let run_keys: Vec<&String> = st.keys().filter(|k| k.starts_with("run/timer/") || k.starts_with("run/last_run/")).collect();
    assert_eq!(run_keys, ["run/last_run/pending/tick", "run/timer/pending/tick"], "{st:?}");
    let c = rig.coordinator();
    rig.resume(&c);
    rig.run_for(200.0);
    let s = c.script_state("pending").unwrap();
    assert_eq!((s["b"].clone(), s["ev"].clone()), (serde_json::json!(0), serde_json::json!(0)));
    let t: Vec<f64> = s["t"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
    assert_eq!(t.len(), 4, "{t:?}");
    for (k, x) in t.iter().enumerate() {
        assert!((x - 60.0 * k as f64).abs() < 1e-6, "{t:?}");
    }
    rig.crash(c);
}

const OUT: &str = r#"
export("out", #{ default: 0.0, persist: false });
export("kept", #{ default: 0.0 });
on(every(60.0), "t");
state.x = 0; persist.y = 0;
fn t(info) { o.out = 5.0; o.kept = 5.0; state.x = 3; persist.y = 4; }
"#;

/// A deactivation sends the reset `state` fields and `persist: false`
/// outputs.
#[test]
fn a_deactivation_sends_the_reset_fields_and_outputs() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("o", OUT)]);
    rig.run_for(2.0); // (the coordinator's next checkpoint)
    let st = db_state(&rig);
    assert_eq!((&st["var/o.out"], &st["script/o/x"]), (&PlainValue::Float(5.0), &PlainValue::Int(3)));
    rig.drive(|| c.deactivate_script("o").unwrap());
    rig.run_for(2.0); // (the coordinator's next checkpoint)
    let st = db_state(&rig);
    assert_eq!(st["var/o.out"], PlainValue::Float(0.0));
    assert_eq!(st["var/o.kept"], PlainValue::Float(5.0));
    assert_eq!(st["script/o/x"], PlainValue::Int(0));
    assert_eq!(st["script/o/y"], PlainValue::Int(4));
    assert!(!st.contains_key("run/active/o"));
    rig.crash(c);
}

/// `status/` keys are never restored (a chunk that carried one changes
/// nothing).
#[test]
fn a_resume_restores_no_status_key() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(5.0);
    rig.crash(c);
    let c = rig.coordinator();
    rig.resume_with(&c, 3000, |st| {
        st.insert("status/join_error".into(), PlainValue::from("bogus"));
        st.insert("status/alerts".into(), PlainValue::Array(vec![PlainValue::from("bogus")]));
    });
    rig.run_for(2.0); // (the coordinator's next checkpoint)
    let st = db_state(&rig);
    assert!(!st.contains_key("status/join_error"), "{st:?}");
    assert!(!c.status().unwrap().alerts.iter().any(|a| a == "bogus"));
    rig.crash(c);
}

#[test]
fn set_value_sets_fields_and_run_keys_and_refuses_the_rest() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    // A script field and a timer and a last run.
    assert_eq!(c.set_value("script/probe/n", PlainValue::Int(41)).unwrap(), PlainValue::Int(41));
    assert_eq!(c.script_state("probe").unwrap()["n"], 41);
    let due = PlainValue::Map([("next_due_exp_s".to_string(), PlainValue::Float(30.0))].into());
    c.set_value("run/timer/probe/tick", due).unwrap();
    c.set_value("run/last_run/probe/tick", PlainValue::Float(-100.0)).unwrap();
    rig.run_for(31.0);
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(42), "the timer moved");
    assert!((c.store().get_f64("probe.dt").unwrap() - 130.0).abs() < 1.0);
    // A variable, ignoring the direction (an output of its script).
    assert_eq!(c.set_value("var/probe.n", PlainValue::Int(7)).unwrap(), PlainValue::Int(7));
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(7));
    // Refused: actuators, status, the lifecycle's keys, unknown keys, too large values, wrong types.
    let err = |k: &str, v: PlainValue| c.set_value(k, v).unwrap_err();
    assert!(matches!(err("var/hw.stir.level", PlainValue::Float(0.5)), ControlError::InvalidArgument { .. }));
    assert!(matches!(err("var/hw.heater.duty", PlainValue::Float(0.5)), ControlError::InvalidArgument { .. }));
    assert!(matches!(err("status/slot", PlainValue::from("M1")), ControlError::NotFound { .. }));
    assert!(matches!(err("run/experiment", PlainValue::from("x")), ControlError::InvalidArgument { .. }));
    assert!(matches!(err("script/probe/nope", PlainValue::Int(1)), ControlError::NotFound { .. }));
    assert!(matches!(err("script/probe/n", PlainValue::from("text")), ControlError::InvalidArgument { .. }));
    let big = PlainValue::String("x".repeat(chibio_api::limits::MAX_VALUE_BYTES));
    assert!(matches!(err("script/probe/n", big), ControlError::InvalidArgument { .. }));
    rig.leave(&c);
    // `loaded`: refused; `idle`: variables only.
    let g = rig.join_request(rig.scripts(&[("probe", PROBE)]), &[]);
    c.join(g).unwrap();
    assert!(matches!(err("var/probe.n", PlainValue::Int(1)), ControlError::InvalidState { .. }));
}

/// A reactor killed and resumed within one boot: experiment time goes on
/// exactly (no gap, no new segment).
#[test]
fn a_restart_within_one_boot_continues_experiment_time() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(100.0);
    rig.crash(c);
    let t_crash = rig.clock.now();
    rig.run_for(42.0);
    let c = rig.coordinator();
    rig.resume(&c);
    let st = c.status().unwrap();
    let expect = 100.0 + 42.0 + rig.clock.now().saturating_duration_since(t_crash).as_secs_f64() - 42.0;
    assert!((st.t_exp.unwrap() - expect).abs() < 1e-6, "{:?} vs {expect}", st.t_exp);
    assert_eq!(st.segment, Some(0));
    // The tick due at 120 s ran at the resume (142 s): dt 82 s, nothing missed.
    assert_eq!(c.store().get("probe.n").unwrap(), Value::Int(3));
    assert!((c.store().get_f64("probe.dt").unwrap() - 82.0).abs() < 1e-3);
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "resume").len(), 1);
    assert_eq!(event_data(events(&recs, "resume")[0])["segment"], 0);
    rig.crash(c);
}

/// A resume with another boot ID starts a new segment at
/// `run/continue_exp`.
#[test]
fn a_resume_after_a_reboot_starts_a_new_segment() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(100.0);
    rig.crash(c);
    let c = rig.coordinator();
    rig.resume_with(&c, 3000, |st| {
        let Some(PlainValue::Map(m)) = st.get_mut(keys::RUN_TIME_BASE) else { panic!("no time base") };
        m.insert("boot_id".into(), PlainValue::from("an-earlier-boot"));
        st.insert(keys::RUN_CONTINUE_EXP.into(), PlainValue::Float(5000.0));
    });
    let st = c.status().unwrap();
    assert!((st.t_exp.unwrap() - 5000.0).abs() < 1e-6, "{:?}", st.t_exp);
    assert_eq!(st.segment, Some(1));
    rig.run_for(2.0); // (the coordinator's next checkpoint)
    let db = db_state(&rig);
    assert_eq!(db[keys::RUN_SEGMENT], PlainValue::Int(1));
    let PlainValue::Map(m) = &db[keys::RUN_TIME_BASE] else { panic!() };
    assert_eq!(m["exp"], PlainValue::Float(5000.0));
    assert_eq!(m["boot_id"], PlainValue::from(chibio_clock::boot_id()));
    rig.crash(c);
}
