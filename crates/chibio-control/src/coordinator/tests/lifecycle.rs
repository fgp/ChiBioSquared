//! Lifecycle: activation and deactivation, faults, stopping.

use crate::adapters::testutil::sess;
use super::*;
use chibio_api::control::{ControlError, ScriptState};

fn n(c: &Coordinator) -> i64 {
    c.store().get("probe.n").unwrap().as_f64().unwrap() as i64
}

fn phase(c: &Coordinator) -> LifecyclePhase {
    c.lifecycle_state().unwrap().phase
}

/// Deactivate and activate again within one cycle must neither
/// duplicate the handler threads nor lose a run.
#[test]
fn deactivate_activate_within_one_cycle() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    assert_eq!(n(&c), 1, "first run at once");
    rig.run_for(1.0);
    rig.drive(|| c.deactivate_script("probe").unwrap());
    // The reactor stays running; only the script is off.
    assert_eq!(c.status().unwrap().run_state, RunState::Running);
    assert_eq!(c.status().unwrap().scripts[0].state, ScriptState::Inactive);
    rig.run_for(1.0);
    c.activate_script("probe").unwrap();
    rig.settle();
    assert!(running(&c));
    assert_eq!(n(&c), 2, "an activation runs the handlers at once");
    // Rapid toggling.
    for _ in 0..5 {
        c.deactivate_script("probe").unwrap();
        c.activate_script("probe").unwrap();
    }
    rig.settle();
    assert_eq!(c.host().status().len(), 1);
    assert!(c.host().active_scripts().contains(&"probe".to_string()));

    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    assert_eq!(events(&recs, "joined").len(), 1);
    assert_eq!(events(&recs, "script_activated").len(), 7);
    assert_eq!(events(&recs, "script_deactivated").len(), 6);
    assert_eq!(event_data(events(&recs, "script_deactivated")[0])["by"], "user");
    // Segments only at resumes.
    assert_eq!(c.status().unwrap().segment, Some(0));
}

/// A deactivated script keeps its state; reactivated, `info.dt` covers the
/// inactive time and `first` stays false.
#[test]
fn reactivation_within_experiment() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(150.0);
    assert_eq!(n(&c), 3);
    // The third run was 30 s ago (runs every 60 s from the switch-on;
    // `run_for` is exact).
    let t3 = c.status().unwrap().t_exp.unwrap() - 30.0;
    rig.stop(&c);
    // Outputs safe / ownership released, state kept.
    assert_eq!(c.script_state("probe").unwrap()["n"], 3);
    rig.run_for(600.0);
    assert_eq!(n(&c), 3, "nothing runs while inactive");
    // Joining twice is refused: the scripts are fixed.
    assert!(matches!(
        c.join(rig.join_request(rig.scripts(&[("probe", PROBE)]), &[])),
        Err(ControlError::InvalidState { .. })
    ));
    // Times from the clock, not fixed numbers: `rig.stop` advances virtual
    // time while it waits for real threads (more on a slow machine).
    let t_on = c.status().unwrap().t_exp.unwrap();
    c.activate_script("probe").unwrap();
    rig.settle();
    assert_eq!(n(&c), 4);
    assert_eq!(c.store().get("probe.missed").unwrap().as_f64().unwrap() as i64, 0);
    assert_eq!(c.store().get("probe.first").unwrap(), Value::Bool(false));
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    assert!(t_on - t3 >= 629.0, "t_exp runs through the inactive time: {t3} -> {t_on}");
    let dt = c.store().get_f64("probe.dt").unwrap();
    assert!((dt - (t_on - t3)).abs() < 1e-3, "dt {dt}, {t3} -> {t_on}");
    // A row's time is its send's (about once a second).
    let last = samples(&recs).last().cloned().unwrap();
    assert!((0.0..2.0).contains(&(last.t_exp - t_on)), "last row at {}, switched on at {t_on}", last.t_exp);

    // `stop` deactivates every script, shuts them down and commits the
    // final state, with the empty active set.
    rig.leave(&c);
    assert_eq!(phase(&c), LifecyclePhase::Idle);
    assert_eq!(c.status().unwrap().run_state, RunState::Idle);
    let st = db_state(&rig);
    assert!(!st.keys().any(|k| k.starts_with("run/active/")), "{st:?}");
    assert_eq!(st.get("script/probe/n"), Some(&PlainValue::Int(4)), "{st:?}");
    let recs = db_records(&rig);
    let off = events(&recs, "script_deactivated");
    assert_eq!(event_data(off.last().unwrap())["by"], "experiment_end");
}

/// A faulted / absent device pauses the scripts with their state kept; the
/// run resumes by itself when the device is Ready again.
#[test]
fn faulted_device_pauses_and_resumes() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(130.0);
    assert_eq!(n(&c), 3);

    // Unplugged: the next scan marks it Absent.
    let key = rig.sim.unplug(Slot::M0).unwrap();
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(
        matches!(c.status().unwrap().run_state, RunState::Paused { .. }),
        "{:?}",
        c.status().unwrap().run_state
    );
    rig.run_for(300.0);
    assert_eq!(n(&c), 3, "no handler runs while paused");
    assert_eq!(c.script_state("probe").unwrap()["n"], 3, "state kept");
    assert!(
        c.status()
            .unwrap()
            .alerts
            .iter()
            .any(|a| a.contains("paused"))
    );

    // Plugged in again (another slot, even): resumes.
    rig.sim.plug_existing(key, Slot::M2);
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(running(&c));
    assert_eq!(n(&c), 4, "the due run executes once after the pause");
    assert!(c.store().get("probe.missed").unwrap().as_f64().unwrap() as i64 >= 4);
    rig.run_for(60.0);
    assert_eq!(n(&c), 5);
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "device_unavailable").len(), 1);
    assert_eq!(events(&recs, "device_ready").len(), 1);
    assert_eq!(samples(&recs).last().unwrap().slot, Some(Slot::M2));

    // A faulted device (repeated bus failures) pauses as well.
    rig.sim
        .fail_next(Slot::M2, 100, chibio_sim::FailKind::Bus, None);
    for _ in 0..10 {
        let _ = rig.hal.reactor(&rig.id).read_temperatures();
    }
    rig.run_for(5.0);
    assert!(
        matches!(c.status().unwrap().run_state, RunState::Paused { .. }),
        "{:?}",
        c.status().unwrap()
    );
    rig.sim
        .fail_next(Slot::M2, 0, chibio_sim::FailKind::Bus, None);
    rig.drive(|| {
        let _ = rig.hal.scan();
        let _ = rig.hal.scan();
    });
    rig.run_for(65.0);
    assert!(running(&c), "{:?}", c.status().unwrap());
}

#[test]
fn a_first_start_activates_only_the_listed_scripts() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE), ("other", OTHER)]), &["other"]);
    assert_eq!(phase(&c), LifecyclePhase::Running);
    assert_eq!(c.host().active_scripts(), vec!["other".to_string()]);
    assert_eq!(c.status().unwrap().scripts[0].state, ScriptState::Inactive);
    rig.leave(&c);
    assert_eq!(phase(&c), LifecyclePhase::Idle);
    // A join may name only its own scripts to activate.
    let req = rig.join_request(rig.scripts(&[("probe", PROBE)]), &["nope"]);
    assert!(matches!(c.join(req), Err(ControlError::InvalidArgument { .. })));
}

#[test]
fn bad_scripts_are_refused_without_side_effects() {
    let rig = Rig::new();
    let c = rig.coordinator();
    // Syntax error.
    assert!(matches!(
        c.join(rig.join_request(rig.scripts(&[("a", "fn (")]), &[])),
        Err(ControlError::Script { .. })
    ));
    // A script that is not in the experiment's copy.
    let missing = ScriptRow { name: "x".into(), path: "std/missing.rhai".into(), sha256: "00".repeat(32) };
    assert!(matches!(c.join(rig.join_request(vec![missing], &[])), Err(ControlError::Script { .. })));
    assert_eq!(phase(&c), LifecyclePhase::Idle);
    // The refusal is published under `status/` (live: an idle reactor's
    // state is not written).
    let st = live_state(&rig);
    assert!(st.get("status/join_error").is_some_and(|v| v.to_string().contains("missing")), "{st:?}");
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE)]), &["probe"]);
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "joined").len(), 1);
    assert!(!live_state(&rig).contains_key("status/join_error"));
}

/// A first start switches the join's scripts on (check, enabled) before
/// the join's commit, which carries `run/joined`; a refusal (here: an
/// error in `enabled`) fails the `run`, the reactor goes back to `Idle`
/// with the error, and nothing is committed as joined.
#[test]
fn a_first_start_counts_once_its_switch_ons_ran_and_it_is_committed() {
    const EN: &str = r#"
declare_variable("fail", #{ direction: "input", defaultvalue: true });
persist.n = 0;
on(lifecycle("enabled"), "en");
fn en(info) { persist.n += 1; if en.fail { throw "not now"; } }
"#;
    let rig = Rig::new();
    let c = rig.coordinator();
    let req = rig.join_request(rig.scripts(&[("en", EN)]), &["en"]);
    let generation = req.generation;
    c.join(req).unwrap();
    let r = c.run(RunRequest { experiment: rig.exp.folder.clone(), generation, chunks: 0 });
    assert!(matches!(&r, Err(ControlError::Script { message, .. }) if message.contains("not now")), "{r:?}");
    assert_eq!(phase(&c), LifecyclePhase::Idle);
    let st = live_state(&rig);
    assert!(st.get("status/join_error").is_some_and(|v| v.to_string().contains("not now")), "{st:?}");
    assert!(!db_state(&rig).contains_key(chibio_api::stream::keys::RUN_JOINED));
    assert!(events(&db_records(&rig), "joined").is_empty());

    // The script fixed (its default changed): the join goes through.
    let fixed = EN.replace("defaultvalue: true", "defaultvalue: false");
    rig.join_and_run(&c, rig.scripts(&[("en", &fixed)]), &["en"]);
    assert_eq!(phase(&c), LifecyclePhase::Running);
    let st = db_state(&rig);
    assert!(st.contains_key(chibio_api::stream::keys::RUN_JOINED), "{st:?}");
    assert!(st.contains_key("run/active/en"), "{st:?}");
    assert!(matches!(st.get("script/en/n"), Some(PlainValue::Int(1)) | Some(PlainValue::Float(1.0))), "{st:?}");
    assert_eq!(events(&db_records(&rig), "joined").len(), 1);
}

/// Activation is refused when a resource has another owner; the owner is
/// named. `manual` yields.
#[test]
fn ownership_conflicts_at_activation() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.join_and_run(
        &c,
        rig.scripts(&[("a", "own([\"heater\"]);"), ("b", "own([\"heater\"]);"), ("s", "own([\"stir\"]);")]),
        &[],
    );
    c.activate_script("a").unwrap();
    match c.activate_script("b") {
        Err(ControlError::ResourceBusy { owner, .. }) => assert!(owner.contains('a'), "{owner}"),
        e => panic!("{e:?}"),
    }
    assert_eq!(c.status().unwrap().scripts[1].state, ScriptState::Inactive);
    rig.drive(|| c.deactivate_script("a").unwrap());
    c.activate_script("b").unwrap();
    // The manual owner yields to a script.
    rig.drive(|| c.deactivate_script("b").unwrap());
    let stir = chibio_api::vars::VarName::new("hw.stir.level").unwrap();
    c.manual_set(&sess(), &stir, Value::Float(0.1)).unwrap();
    assert_eq!(c.store().owner_of("stir"), Some(chibio_api::vars::Owner::Manual(sess())));
    c.activate_script("s").unwrap();
    assert_eq!(
        c.store().owner_of("stir"),
        Some(chibio_api::vars::Owner::Script("s".into()))
    );
}

const OTHER: &str = r#"
persist.a = 0; state.b = 0;
on(every(60.0), "t");
fn t(info) { persist.a += 1; state.b += 1; }
"#;

/// Deactivation is accepted while paused; resume starts only what is
/// still active.
#[test]
fn deactivation_while_paused() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE), ("other", OTHER)]);
    rig.run_for(70.0);
    let key = rig.sim.unplug(Slot::M0).unwrap();
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(matches!(c.status().unwrap().run_state, RunState::Paused { .. }));
    // Activation is refused, deactivation is not.
    assert!(c.activate_script("probe").is_err());
    c.deactivate_script("other").unwrap();
    // The deactivation reset `state` and kept `persist` (also while paused).
    let o = c.script_state("other").unwrap();
    assert_eq!((o["a"].as_i64(), o["b"].as_i64()), (Some(2), Some(0)));
    rig.sim.plug_existing(key, Slot::M0);
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(running(&c));
    assert_eq!(c.host().active_scripts(), vec!["probe".to_string()]);
}

/// `deactivate_all` leaves the reactor running; idle or loaded, it is a
/// no-op.
#[test]
fn deactivate_all_keeps_the_reactor_running() {
    let rig = Rig::new();
    let c = rig.coordinator();
    c.deactivate_all().unwrap();
    rig.start(&c, &[("probe", PROBE)]);
    c.deactivate_all().unwrap();
    assert_eq!(phase(&c), LifecyclePhase::Running);
    assert!(c.host().active_scripts().is_empty());
    // Idempotent.
    c.deactivate_all().unwrap();
}


/// A run on a device that is not Ready starts paused and goes on when the
/// device is back.
#[test]
fn a_run_without_a_ready_device_starts_paused() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let key = rig.sim.unplug(Slot::M0).unwrap();
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    rig.join_and_run(&c, rig.scripts(&[("probe", PROBE)]), &["probe"]);
    assert!(matches!(c.status().unwrap().run_state, RunState::Paused { .. }));
    assert_eq!(phase(&c), LifecyclePhase::Running);
    rig.sim.plug_existing(key, Slot::M0);
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(running(&c));
    assert_eq!(n(&c), 1);
}

/// `cycle` without `od_calibration` is refused at the join (no obscure
/// "variable not found" at the activation), and nothing is left behind.
#[test]
fn cycle_without_od_calibration_is_refused_at_join() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let cfg = rig.scripts(&[("cycle", "needs([\"od_calibration\"]); own([\"stir\"]);")]);
    match c.join(rig.join_request(cfg, &[])) {
        Err(ControlError::InvalidArgument { message }) => {
            assert!(message.contains("od_calibration"), "{message}")
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(phase(&c), LifecyclePhase::Idle);
    // With it, the join works (the activation check of the real cycle is the script's).
    let cfg = rig.scripts(&[("cycle", "needs([\"od_calibration\"]); own([\"stir\"]);"), ("od_calibration", "own([]);")]);
    c.join(rig.join_request(cfg, &[])).unwrap();
    assert_eq!(phase(&c), LifecyclePhase::Loaded);
}
