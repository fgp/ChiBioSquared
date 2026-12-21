//! `add_script` (docs/design.md 7.4): a script added to a running reactor,
//! switched off, without disturbing the others; kept by a resume.

use super::*;
use chibio_api::control::{ControlError, ScriptState};

/// Counts its runs (every 30 s) and reads `probe.n`, another script's
/// variable.
const COUNTER: &str = r#"
declare_variable("k", #{ defaultvalue: 0, record: true });
declare_variable("seen", #{ defaultvalue: 0, record: true });
on(every(30.0), "tick");
fn tick(info) {
    counter.k += 1;
    counter.seen = probe.n;
}
"#;

fn n(c: &Coordinator) -> i64 {
    c.store().get("probe.n").unwrap().as_f64().unwrap() as i64
}

fn k(c: &Coordinator) -> i64 {
    c.store().get("counter.k").unwrap().as_f64().unwrap() as i64
}

fn state_of(c: &Coordinator, name: &str) -> Option<ScriptState> {
    c.status().unwrap().scripts.into_iter().find(|s| s.name == name).map(|s| s.state)
}

/// The run the coordinator is in: (experiment, generation).
fn run_of(c: &Coordinator) -> (String, u64) {
    let l = c.lifecycle_state().unwrap();
    (l.experiment.unwrap(), l.generation.unwrap())
}

fn add(c: &Coordinator, row: ScriptRow) -> Result<(), ControlError> {
    let (e, g) = run_of(c);
    c.add_script(&e, g, row)
}

/// Added while `probe` runs: `probe` goes on exactly on its schedule (no
/// run more or less, still on, still owning nothing new), the new script is
/// there, off, with its variables at their defaults; switched on, it runs and
/// sees `probe`'s variables. The change is in the run configuration
/// (`run/config/counter`) and recorded (`script_added`).
#[test]
fn adding_a_script_while_others_run_does_not_disturb_them() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(150.0);
    assert_eq!(n(&c), 3);
    let row = rig.scripts(&[("counter", COUNTER)]).remove(0);
    add(&c, row.clone()).unwrap();
    rig.settle();
    assert_eq!(state_of(&c, "counter"), Some(ScriptState::Inactive));
    assert!(matches!(state_of(&c, "probe"), Some(ScriptState::Idle | ScriptState::InHandler { .. })));
    assert_eq!(k(&c), 0, "its variables at their defaults");
    assert_eq!(c.host().active_scripts(), vec!["probe".to_string()]);
    // `probe` keeps its schedule (due at 180 s).
    rig.run_for(25.0);
    assert_eq!(n(&c), 3);
    rig.run_for(10.0);
    assert_eq!(n(&c), 4);
    assert_eq!(k(&c), 0, "nothing runs while it is off");

    c.activate_script("counter").unwrap();
    rig.settle();
    assert_eq!(k(&c), 1, "an activation runs the handlers at once");
    assert_eq!(c.store().get("counter.seen").unwrap().as_f64().unwrap() as i64, 4);
    rig.run_for(60.0);
    assert_eq!(k(&c), 3);
    assert_eq!(n(&c), 5);

    let st = db_state(&rig);
    let PlainValue::Map(m) = &st["run/config/counter"] else { panic!("{st:?}") };
    assert_eq!(m.get("path"), Some(&PlainValue::String(row.path.clone())));
    assert_eq!(m.get("sha256"), Some(&PlainValue::String(row.sha256.clone())));
    assert!(st.contains_key("run/config/probe"));
    let recs = all_records(&rig, &c);
    let added = events(&recs, "script_added");
    assert_eq!(added.len(), 1);
    assert_eq!(event_data(added[0])["script"], "counter");
    assert_eq!(event_data(added[0])["path"], row.path.as_str());
    assert!(events(&recs, "script_deactivated").is_empty(), "nothing was switched off");
    assert_eq!(events(&recs, "script_activated").len(), 2);
}

/// An added script is part of the run configuration: a crash and the
/// resume bring it back, switched on as it was, with its state; added and
/// left off, it comes back off.
#[test]
fn an_added_script_survives_a_crash() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    let rows = rig.scripts(&[("counter", COUNTER), ("light", "declare_variable(\"x\", #{ defaultvalue: 0 });")]);
    add(&c, rows[0].clone()).unwrap();
    add(&c, rows[1].clone()).unwrap();
    c.activate_script("counter").unwrap();
    rig.run_for(65.0);
    assert_eq!(k(&c), 3);
    // (A commit checkpoint with the active set: the coordinator's own,
    // within a few seconds.)
    rig.run_for(5.0);
    rig.flush();
    rig.crash(c);

    let c = rig.coordinator();
    rig.resume(&c);
    assert!(running(&c));
    let mut active = c.host().active_scripts();
    active.sort();
    assert_eq!(active, vec!["counter".to_string(), "probe".to_string()]);
    assert_eq!(state_of(&c, "light"), Some(ScriptState::Inactive));
    assert_eq!(k(&c), 3, "its variables restored");
    rig.run_for(30.0);
    assert_eq!(k(&c), 4, "and it goes on");
    // A second resume (the keys survived the first).
    rig.crash(c);
    let c = rig.coordinator();
    rig.resume(&c);
    let names: Vec<String> = c.status().unwrap().scripts.into_iter().map(|s| s.name).collect();
    for s in ["probe", "counter", "light"] {
        assert!(names.contains(&s.to_string()), "{s} missing: {names:?}");
    }
}

/// A script whose `needs` are not attached, a name attached already, an
/// `own()` of an unknown variable, an altered file: refused, and nothing
/// changes (no slot, no variables, no `run/config` key); the running
/// script goes on.
#[test]
fn bad_additions_are_refused_without_side_effects() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    let needy = rig.scripts(&[("needy", "needs([\"absent\"]); declare_variable(\"y\", #{ defaultvalue: 0 });")]).remove(0);
    match add(&c, needy) {
        Err(ControlError::InvalidArgument { message }) => assert!(message.contains("absent"), "{message}"),
        r => panic!("{r:?}"),
    }
    // A name attached already (another file).
    let clash = rig.scripts(&[("probe", "declare_variable(\"other\", #{ defaultvalue: 0 });")]).remove(0);
    match add(&c, clash) {
        Err(ControlError::Script { script, message }) => {
            assert_eq!(script, "probe");
            assert!(message.contains("attached already"), "{message}");
        }
        r => panic!("{r:?}"),
    }
    let owner = rig.scripts(&[("owner", "own([\"nobody.x\"]);")]).remove(0);
    assert!(matches!(add(&c, owner), Err(ControlError::Script { .. })), "own() of an unknown variable");
    // A file that differs from its hash.
    let mut altered = rig.scripts(&[("altered", "declare_variable(\"z\", #{ defaultvalue: 0 });")]).remove(0);
    altered.sha256 = "0".repeat(64);
    assert!(matches!(add(&c, altered), Err(ControlError::Script { .. })));
    // A script that does not compile.
    let broken = rig.scripts(&[("broken", "fn (")]).remove(0);
    assert!(matches!(add(&c, broken), Err(ControlError::Script { .. })));

    rig.run_for(65.0);
    assert_eq!(n(&c), 2, "probe went on");
    let names: Vec<String> = c.status().unwrap().scripts.into_iter().map(|s| s.name).collect();
    assert_eq!(names, vec!["probe".to_string()]);
    for v in ["needy.y", "probe.other", "altered.z"] {
        assert!(c.store().get(v).is_err(), "{v} declared");
    }
    let st = db_state(&rig);
    let configs: Vec<&String> = st.keys().filter(|k| k.starts_with("run/config/")).collect();
    assert_eq!(configs, vec!["run/config/probe"]);
    // With what it needs attached, it can be added.
    let absent = rig.scripts(&[("absent", "declare_variable(\"w\", #{ defaultvalue: 0 });")]).remove(0);
    add(&c, absent).unwrap();
    let needy = rig.scripts(&[("needy", "needs([\"absent\"]); declare_variable(\"y\", #{ defaultvalue: 0 });")]).remove(0);
    add(&c, needy).unwrap();
}

/// Only in a running reactor, and only for the run it is in.
#[test]
fn only_a_running_reactor_takes_a_script() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let row = rig.scripts(&[("counter", COUNTER)]).remove(0);
    // Idle.
    assert!(matches!(c.add_script(&rig.exp.folder, 1, row.clone()), Err(ControlError::InvalidState { .. })));
    // Loaded.
    let req = rig.join_request(rig.scripts(&[("probe", PROBE)]), &[]);
    let generation = req.generation;
    c.join(req).unwrap();
    assert!(matches!(
        c.add_script(&rig.exp.folder, generation, row.clone()),
        Err(ControlError::InvalidState { .. })
    ));
    c.run(RunRequest { experiment: rig.exp.folder.clone(), generation, chunks: 0 }).unwrap();
    rig.settle();
    // Another generation.
    assert!(matches!(
        c.add_script(&rig.exp.folder, generation.wrapping_add(1), row.clone()),
        Err(ControlError::InvalidState { .. })
    ));
    c.add_script(&rig.exp.folder, generation, row).unwrap();
}
