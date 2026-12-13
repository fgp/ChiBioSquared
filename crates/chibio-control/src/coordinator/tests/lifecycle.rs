//! Lifecycle: start/stop, restart within the experiment, faults, leaving.

use crate::adapters::testutil::sess;
use super::*;
use chibio_api::control::{ControlError, ScriptState};

fn n(c: &Coordinator) -> i64 {
    c.store().get("probe.n").unwrap().as_f64().unwrap() as i64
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
    // The reactor stays joined; only the script is off.
    assert_eq!(c.status().unwrap().run_state, RunState::Joined);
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

    let recs = all_records(&c);
    assert_contiguous(&recs);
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
    rig.stop(&c);
    // Outputs safe / ownership released, state kept.
    assert_eq!(c.script_state("probe").unwrap()["n"], 3);
    rig.run_for(600.0);
    assert_eq!(n(&c), 3, "nothing runs while inactive");
    // Joining twice is refused: the snapshot is fixed.
    assert!(matches!(
        c.join(inline(&[("probe", PROBE)])),
        Err(ControlError::InvalidState { .. })
    ));
    c.activate_script("probe").unwrap();
    rig.settle();
    assert_eq!(n(&c), 4);
    let dt = c.store().get_f64("probe.dt").unwrap();
    assert!((dt - 630.0).abs() < 5.0, "dt {dt}");
    assert_eq!(c.store().get("probe.missed").unwrap().as_f64().unwrap() as i64, 0);
    assert_eq!(c.store().get("probe.first").unwrap(), Value::Bool(false));
    let recs = all_records(&c);
    assert_contiguous(&recs);
    let last = samples(&recs, "probe").last().cloned().unwrap();
    assert_eq!(last.segment, 0);
    assert!(
        (last.t_exp - 750.0).abs() < 5.0,
        "t_exp runs through the inactive time: {}",
        last.t_exp
    );

    // Leaving the experiment deactivates everything and writes the final
    // checkpoint.
    rig.drive(|| c.leave_experiment().unwrap());
    let st = c.status().unwrap();
    assert!(st.experiment.is_none());
    assert!(!st.joined);
    assert!(matches!(
        c.join(inline(&[("probe", PROBE)])),
        Err(ControlError::NoExperiment)
    ));
    let (_, last_record_seq, run) = db_checkpoints(&rig).pop().unwrap();
    assert!(run.active.is_empty());
    // The final checkpoint knows every record.
    let recs2 = db_records(&rig);
    assert_eq!(last_record_seq, recs2.last().unwrap().seq);
    assert_eq!(run.last_flushed_seq, last_record_seq);
    let off = events(&recs2, "script_deactivated");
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
    let recs = all_records(&c);
    assert_eq!(events(&recs, "device_unavailable").len(), 1);
    assert_eq!(events(&recs, "device_ready").len(), 1);
    assert_eq!(samples(&recs, "probe").last().unwrap().slot, Some(Slot::M2));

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
fn join_needs_a_trusted_clock_and_an_experiment() {
    let rig = Rig::new();
    rig.trust.set(ClockTrust::Unconfirmed);
    let c = rig.coordinator();
    assert!(matches!(
        c.join(inline(&[("probe", PROBE)])),
        Err(ControlError::ClockUnconfirmed)
    ));
    assert!(!c.status().unwrap().joined);
    rig.trust.set(ClockTrust::UserConfirmed);
    rig.run_for(2.0);
    c.join(inline(&[("probe", PROBE)])).unwrap();
    assert!(c.status().unwrap().joined);
    // Everything is inactive after the join; t_exp runs.
    assert_eq!(c.status().unwrap().scripts[0].state, ScriptState::Inactive);
    assert!(c.host().active_scripts().is_empty());
    rig.drive(|| c.leave_experiment().unwrap());
    assert!(matches!(
        c.join(inline(&[("probe", PROBE)])),
        Err(ControlError::NoExperiment)
    ));
}

#[test]
fn bad_scripts_are_refused_without_side_effects() {
    let rig = Rig::new();
    let c = rig.coordinator();
    // Syntax error.
    assert!(matches!(
        c.join(inline(&[("a", "fn (")])),
        Err(ControlError::Script { .. })
    ));
    // Library scripts that do not exist here.
    assert!(c.join(RunConfig::standard()).is_err());
    assert!(!c.status().unwrap().joined);
    assert!(
        crate::storage::db::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
            .ok()
            .and_then(|r| r.run_config(&rig.id).ok().flatten())
            .is_none()
    );
    c.join(inline(&[("probe", PROBE)])).unwrap();
    c.activate_script("probe").unwrap();
    rig.settle();
    let recs = all_records(&c);
    assert_eq!(recs[0].seq, 1);
    assert_eq!(events(&recs, "joined").len(), 1);
}

/// Activation is refused when a resource has another owner; the owner is
/// named. `manual` yields.
#[test]
fn ownership_conflicts_at_activation() {
    let rig = Rig::new();
    let c = rig.coordinator();
    c.join(inline(&[
        ("a", "own([\"heater\"]);"),
        ("b", "own([\"heater\"]);"),
        ("s", "own([\"stir\"]);"),
    ]))
    .unwrap();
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

/// `deactivate_all` leaves the reactor joined.
#[test]
fn deactivate_all_keeps_the_reactor_joined() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    c.deactivate_all().unwrap();
    assert!(c.status().unwrap().joined);
    assert!(c.host().active_scripts().is_empty());
    // Idempotent.
    c.deactivate_all().unwrap();
}

const OTHER: &str = r#"
persist.a = 0; state.b = 0;
on(every(60.0), "t");
fn t(info) { persist.a += 1; state.b += 1; }
"#;

/// The resume starts the scripts that were active at the last checkpoint,
/// without running their activation checks or writing activation records.
#[test]
fn resume_restores_the_active_set() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE), ("other", OTHER)]);
    rig.run_for(70.0);
    rig.drive(|| c.deactivate_script("other").unwrap());
    rig.run_for(5.0);
    rig.shutdown(c);

    let c = rig.coordinator();
    rig.run_for(5.0);
    assert!(running(&c));
    assert_eq!(c.host().active_scripts(), vec!["probe".to_string()]);
    let o = c.script_state("other").unwrap();
    assert_eq!(o["a"], 2, "persist restored for an inactive script");
    let recs = all_records(&c);
    assert_eq!(events(&recs, "script_activated").len(), 2, "no activation records at a resume");
    assert_eq!(events(&recs, "resume").len(), 1);
    // And `other` can be activated again.
    c.activate_script("other").unwrap();
    rig.settle();
    assert_eq!(c.host().active_scripts().len(), 2);
}

#[test]
fn join_needs_a_ready_device() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let key = rig.sim.unplug(Slot::M0).unwrap();
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    assert!(matches!(
        c.join(inline(&[("probe", PROBE)])),
        Err(ControlError::InvalidState { .. })
    ));
    assert!(!c.status().unwrap().joined);
    rig.sim.plug_existing(key, Slot::M0);
    rig.hal.scan().unwrap();
    rig.run_for(5.0);
    c.join(inline(&[("probe", PROBE)])).unwrap();
}

/// `cycle` without `od_calibration` is refused at the join (no obscure
/// "variable not found" at the activation), and nothing is left behind.
#[test]
fn cycle_without_od_calibration_is_refused_at_join() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let mut cfg = inline(&[("cycle", "needs([\"od_calibration\"]); own([\"stir\"]);")]);
    match c.join(cfg.clone()) {
        Err(ControlError::InvalidArgument { message }) => {
            assert!(message.contains("od_calibration"), "{message}")
        }
        r => panic!("{r:?}"),
    }
    assert!(!c.status().unwrap().joined);
    // With it, the join works (the activation check of the real cycle is the script's).
    cfg = inline(&[("cycle", "needs([\"od_calibration\"]); own([\"stir\"]);"), ("od_calibration", "own([]);")]);
    c.join(cfg).unwrap();
}

/// Commits that keep failing (a full disk; here a trigger that refuses every
/// record) are retried at the flush interval, not in a busy loop, with one
/// alert for the episode; control goes on; once commits work again the
/// backlog is written without a gap (docs/design.md 7.3; finding W5,
/// testkit `data_dir_full_for_90s`).
#[test]
fn failing_commits_are_retried_at_the_flush_interval_with_one_alert() {
    use std::sync::atomic::Ordering;
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("ticker", "export(\"n\", #{ default: 0, record: true }); on(every(2.0), \"tick\"); fn tick(info) { ticker.n += 1; }")]);
    rig.run_for(61.0);
    let db = db_rw(&rig);
    db.execute_batch("CREATE TRIGGER full BEFORE INSERT ON records BEGIN SELECT RAISE(ABORT, 'database or disk is full (test)'); END;")
        .unwrap();
    let tried0 = c.inner.sink.commits_tried.load(Ordering::SeqCst);
    let ticks = |c: &Coordinator| c.store().get("ticker.n").unwrap().as_f64().unwrap() as i64;
    let n0 = ticks(&c);
    rig.run_for(300.0);
    let tried = c.inner.sink.commits_tried.load(Ordering::SeqCst) - tried0;
    // One commit per flush interval (60 s), give or take the first one.
    assert!((4..=7).contains(&tried), "{tried} commits in 300 s");
    let alerts: Vec<String> = c.status().unwrap().alerts.into_iter().filter(|a| a.starts_with(crate::coordinator::sink::WRITE_FAILED_ALERT)).collect();
    assert_eq!(alerts.len(), 1, "{alerts:?}");
    assert!(ticks(&c) >= n0 + 140, "control went on: {} -> {}", n0, ticks(&c));
    assert!(c.inner.sink.failing());
    // Room again: the next periodic commit writes the backlog.
    db.execute_batch("DROP TRIGGER full;").unwrap();
    let at_release = c.inner.sink.last_seq();
    rig.run_for(61.0);
    assert!(!c.inner.sink.failing());
    let recs = db_records(&rig);
    assert_contiguous(&recs);
    assert!(recs.last().unwrap().seq >= at_release, "backlog not written");
    // A new episode alerts again.
    db.execute_batch("CREATE TRIGGER full BEFORE INSERT ON records BEGIN SELECT RAISE(ABORT, 'full again (test)'); END;")
        .unwrap();
    rig.run_for(61.0);
    let alerts = c.status().unwrap().alerts.into_iter().filter(|a| a.starts_with(crate::coordinator::sink::WRITE_FAILED_ALERT)).count();
    assert_eq!(alerts, 2);
    rig.stop(&c);
}
