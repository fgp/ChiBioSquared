//! Resume after a crash or a clean shutdown: gap handling with a trusted
//! and an unconfirmed clock, slot moves, fallbacks, device-ID mismatch.

use super::*;
use std::sync::atomic::Ordering;
use chibio_api::control::{ControlError, ExportRequest};
use chibio_api::time::TimeSource;

use crate::storage::export_csv;

fn bool_of(r: &Record, k: &str) -> bool {
    matches!(val(r, k), Value::Bool(true))
}

/// Runs the probe for `secs`, then crashes.
fn run_then_crash(rig: &Rig, secs: f64) -> Vec<Record> {
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(secs);
    let recs = all_records(rig, &c);
    rig.crash(c);
    recs
}

fn downtime(rig: &Rig, secs: f64) {
    // Nothing of ours runs; the HAL keeps going.
    rig.run_for(secs);
}

#[test]
fn resume_after_crash_with_trusted_clock() {
    let rig = Rig::new();
    let before = run_then_crash(&rig, 10.0 * 60.0 + 30.0);
    assert_eq!(
        f(samples(&before, "probe").last().unwrap(), "probe.n"),
        11.0
    );
    downtime(&rig, 3600.0);

    let c = rig.coordinator();
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    let resume = events(&recs, "resume");
    assert_eq!(resume.len(), 1);
    let d = event_data(resume[0]);
    let gap = d["gap_s"].as_f64().unwrap();
    // The crash lost at most a minute of controller state.
    assert!((3600.0..3600.0 + 61.0).contains(&gap), "gap {gap}");
    assert!(d["checkpoint_seq"].as_u64().unwrap() >= 1); // its last_record_seq
    // The first run after the resume sees the downtime.
    let s = samples(&recs, "probe");
    let first = s.iter().find(|r| r.seq > resume[0].seq).unwrap();
    assert!(f(first, "probe.dt") > 3600.0, "{first:?}");
    assert!(f(first, "probe.missed") >= 59.0);
    assert!(bool_of(first, "probe.reliable"));
    assert!(!first.t_tentative);
    // Experiment time includes the gap.
    assert!(
        (first.t_exp - (630.0 + 3600.0)).abs() < 5.0,
        "t_exp {}",
        first.t_exp
    );
    // State resumed from the checkpoint (≤ 1 min old).
    let n = f(first, "probe.n");
    assert!((11.0..=12.0).contains(&n), "n {n}");
    rig.run_for(120.0);
    assert_eq!(c.status().unwrap().segment, Some(1));
}

#[test]
fn clean_shutdown_resumes_and_reapplies_outputs() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("thermostat", THERMOSTAT), ("probe", PROBE)]);
    rig.run_for(300.0);
    let duty = c.store().get_f64("hw.heater.duty").unwrap();
    assert!(duty > 0.0);
    let n_before = c.store().get("probe.n").unwrap();
    let seq_before = all_records(&rig, &c).last().unwrap().seq;
    rig.shutdown(c);
    downtime(&rig, 10.0);

    let c = rig.coordinator();
    assert!(running(&c));
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    // Nothing lost: everything before the shutdown was flushed.
    assert!(recs.last().unwrap().seq >= seq_before);
    // The desired output came back before any handler ran again.
    let restored = c.store().get_f64("hw.heater.duty").unwrap();
    assert!(restored > 0.0, "hw.heater.duty restored: {restored}");
    assert_eq!(
        c.script_state("probe").unwrap()["n"].as_i64(),
        n_before.as_f64().map(|x| x as i64)
    );
    let gap = event_data(events(&recs, "resume")[0])["gap_s"]
        .as_f64()
        .unwrap();
    assert!(gap < 15.0, "gap {gap}");
}

#[test]
fn resume_with_unconfirmed_clock_and_later_correction() {
    let rig = Rig::new();
    run_then_crash(&rig, 5.0 * 60.0 + 30.0);
    downtime(&rig, 7200.0);

    rig.trust.set(ClockTrust::Unconfirmed);
    let c = rig.coordinator();
    assert!(running(&c), "never waits for the clock");
    let st = c.status().unwrap();
    assert!(st.t_tentative);
    let t_exp_resume = st.t_exp.unwrap();
    assert!(t_exp_resume < 400.0, "zero gap assumed: {t_exp_resume}");
    rig.run_for(190.0);
    let recs = all_records(&rig, &c);
    let resume = events(&recs, "resume");
    assert!(event_data(resume[0])["gap_s"].is_null());
    let s: Vec<&Record> = samples(&recs, "probe")
        .into_iter()
        .filter(|r| r.segment == 1)
        .collect();
    assert!(s.len() >= 3, "{} samples", s.len());
    assert!(s.iter().all(|r| r.t_tentative));
    assert!(
        !bool_of(s[0], "probe.reliable"),
        "first run after the resume: dt unreliable"
    );
    assert!(f(s[0], "probe.dt") < 120.0, "zero gap assumed");
    assert!(bool_of(s[1], "probe.reliable"));
    assert_eq!(c.store().get("probe.first").unwrap(), Value::Bool(false));
    // Tentative wall times continue from the checkpoint.
    let tw = s[0].t_wall;
    assert!(
        tw.0 < rig.clock.wall().0 - 7_000_000,
        "tentative t_wall {tw:?}"
    );

    // The clock becomes trusted (NTP).
    rig.trust.set(ClockTrust::Synced);
    rig.run_for(5.0);
    let st = c.status().unwrap();
    assert!(!st.t_tentative);
    assert!(st.t_exp.unwrap() > 7200.0, "t_exp shifted: {:?}", st.t_exp);
    rig.run_for(60.0);
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    let conf: Vec<&Record> = recs
        .iter()
        .filter(|r| matches!(r.body, RecordBody::ClockConfirmed { .. }))
        .collect();
    assert_eq!(conf.len(), 1);
    assert_eq!(conf[0].segment, 1);
    assert_eq!(conf[0].source, TimeSource::Ntp.as_str());
    let RecordBody::ClockConfirmed { gap_s, .. } = conf[0].body else {
        unreachable!()
    };
    assert!((7200.0..7200.0 + 61.0).contains(&gap_s), "gap {gap_s}");
    // Records after the confirmation are final; the scheduling was not
    // disturbed (one run per minute).
    let after: Vec<&Record> = samples(&recs, "probe")
        .into_iter()
        .filter(|r| r.seq > conf[0].seq)
        .collect();
    assert_eq!(after.len(), 1);
    assert!(!after[0].t_tentative);
    assert!(bool_of(after[0], "probe.reliable"));
    // The history was corrected in place.
    c.sync_data().unwrap();
    rig.ds.commit_now().unwrap();
    let h = chibio_store_read::history_with(
        &rig.exps.db_path(&rig.exp.folder),
        &rig.id,
        &chibio_api::control::HistoryQuery { names: vec!["probe.n".into()], max_points: 100, ..Default::default() },
        &[],
    )
    .unwrap();
    let pts = &h.series[0].points;
    assert!(!pts.is_empty());
    assert!(pts.iter().all(|p| !p.tentative), "{pts:?}");
    assert!(pts.windows(2).all(|w| w[0].t_exp <= w[1].t_exp));

    // The CSV export applies the correction: corrected rows are in epoch 0
    // and their times line up with the final ones.
    rig.stop(&c);
    let res = export_csv(
        &rig.exps,
        &ExportRequest {
            experiment: None,
            devices: None,
        },
    )
    .unwrap();
    let csv = std::fs::read_to_string(&res.files[0]).unwrap();
    let header: Vec<&str> = csv.lines().next().unwrap().split(',').collect();
    let col = |n: &str| header.iter().position(|h| *h == n).unwrap();
    let rows: Vec<Vec<String>> = csv
        .lines()
        .skip(1)
        .map(|l| l.split(',').map(str::to_string).collect())
        .collect();
    assert!(rows.iter().all(|r| r[col("epoch")] == "0"));
    let t: Vec<f64> = rows
        .iter()
        .map(|r| r[col("t_exp_s")].parse().unwrap())
        .collect();
    assert!(
        t.windows(2).all(|w| w[0] < w[1]),
        "monotonic corrected t_exp"
    );
}

#[test]
fn several_unconfirmed_resumes_leave_unresolved_segments() {
    let rig = Rig::new();
    run_then_crash(&rig, 130.0);
    rig.trust.set(ClockTrust::Unconfirmed);
    downtime(&rig, 600.0);
    let c = rig.coordinator();
    rig.run_for(130.0);
    rig.crash(c);
    downtime(&rig, 600.0);
    let c = rig.coordinator();
    rig.run_for(10.0);
    rig.trust.set(ClockTrust::UserConfirmed);
    rig.run_for(10.0);
    let recs = all_records(&rig, &c);
    let unresolved: Vec<&Record> = recs
        .iter()
        .filter(|r| matches!(r.body, RecordBody::ClockUnresolved {}))
        .collect();
    assert_eq!(unresolved.len(), 1);
    assert_eq!(unresolved[0].segment, 1);
    let conf: Vec<&Record> = recs
        .iter()
        .filter(|r| matches!(r.body, RecordBody::ClockConfirmed { .. }))
        .collect();
    assert_eq!(conf.len(), 1);
    assert_eq!(conf[0].segment, 2);
    assert_eq!(conf[0].source, "user");
}

fn unresolved(recs: &[Record]) -> Vec<u32> {
    recs.iter().filter(|r| matches!(r.body, RecordBody::ClockUnresolved {})).map(|r| r.segment).collect()
}

fn confirmed(recs: &[Record]) -> Vec<(u32, f64)> {
    recs.iter()
        .filter_map(|r| match r.body {
            RecordBody::ClockConfirmed { gap_s, .. } => Some((r.segment, gap_s)),
            _ => None,
        })
        .collect()
}

/// A process restart without a reboot: the gap is measured with the time
/// since boot, whatever the wall clock's state, and the segment goes on.
#[test]
fn a_restart_without_a_reboot_continues_the_segment() {
    let rig = Rig::new();
    rig.boot.store(1, Ordering::SeqCst);
    run_then_crash(&rig, 330.0);
    downtime(&rig, 600.0);
    rig.trust.set(ClockTrust::Unconfirmed);
    let c = rig.coordinator();
    assert!(running(&c));
    let st = c.status().unwrap();
    assert_eq!((st.segment, st.t_tentative), (Some(0), false));
    assert!((st.t_exp.unwrap() - 930.0).abs() < 5.0, "t_exp {:?}", st.t_exp);
    rig.run_for(120.0);
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    let gap = event_data(events(&recs, "resume")[0])["gap_s"].as_f64().unwrap();
    assert!((600.0..661.0).contains(&gap), "gap {gap}");
    let resume_seq = events(&recs, "resume")[0].seq;
    let first = samples(&recs, "probe").into_iter().find(|r| r.seq > resume_seq).unwrap();
    assert!(bool_of(first, "probe.reliable"));
    assert!(f(first, "probe.dt") > 600.0);
    assert!(unresolved(&recs).is_empty() && confirmed(&recs).is_empty());
}

/// A reboot without a confirmed clock, then process restarts: they share one
/// unknown offset, which the confirmation resolves for all the data.
#[test]
fn restarts_after_an_unconfirmed_reboot_stay_resolvable() {
    let rig = Rig::new();
    rig.boot.store(1, Ordering::SeqCst);
    run_then_crash(&rig, 130.0);
    rig.boot.store(2, Ordering::SeqCst);
    rig.trust.set(ClockTrust::Unconfirmed);
    downtime(&rig, 600.0);
    let mut crashes = Vec::new();
    for _ in 0..2 {
        let c = rig.coordinator();
        let st = c.status().unwrap();
        assert_eq!((st.segment, st.t_tentative), (Some(1), true));
        rig.run_for(200.0);
        crashes.push(rig.clock.wall());
        rig.crash(c);
        downtime(&rig, 900.0);
    }
    let c = rig.coordinator();
    rig.run_for(130.0);
    rig.trust.set(ClockTrust::Synced);
    rig.run_for(70.0);
    assert!(!c.status().unwrap().t_tentative);
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    assert!(unresolved(&recs).is_empty());
    let conf = confirmed(&recs);
    assert_eq!(conf.len(), 1);
    assert_eq!(conf[0].0, 1);
    assert!((600.0..661.0).contains(&conf[0].1), "only the reboot's gap was unknown: {conf:?}");
    // The corrected times are the true ones, in every process's data.
    let corr = crate::storage::ClockCorrections::from_records(&recs);
    let walls: Vec<EpochMs> = samples(&recs, "probe")
        .iter()
        .filter(|r| r.segment == 1)
        .map(|r| corr.apply(r).t_wall)
        .collect();
    for crash in crashes {
        let last = walls.iter().rfind(|w| **w <= crash).unwrap();
        let before = crash.seconds_since(*last);
        assert!(before < 130.0, "last sample {before} s before the crash");
        // None in the 900 s that the process was down.
        assert!(!walls.iter().any(|w| (1.0..890.0).contains(&w.seconds_since(crash))), "{walls:?}");
    }
    // t_exp and wall time agree throughout. (Measured from the first sample,
    // not from T0: the HAL's start-up runs on auto-advance, which takes a
    // few virtual seconds more on a loaded machine.)
    let probes = samples(&recs, "probe");
    let offset = |r: &Record| {
        let t = corr.apply(r);
        t.t_wall.seconds_since(T0) - t.t_exp
    };
    let first = offset(probes[0]);
    for r in probes {
        assert!((offset(r) - first).abs() < 5.0, "{r:?}");
    }
}

/// A second reboot before the confirmation: the gaps cannot be told apart.
#[test]
fn a_second_unconfirmed_reboot_leaves_an_unresolved_segment() {
    let rig = Rig::new();
    rig.boot.store(1, Ordering::SeqCst);
    run_then_crash(&rig, 130.0);
    rig.trust.set(ClockTrust::Unconfirmed);
    for boot in [2, 3] {
        rig.boot.store(boot, Ordering::SeqCst);
        downtime(&rig, 600.0);
        let c = rig.coordinator();
        rig.run_for(130.0);
        rig.crash(c);
    }
    rig.trust.set(ClockTrust::Synced);
    let c = rig.coordinator();
    rig.run_for(10.0);
    assert_eq!(c.status().unwrap().segment, Some(2));
    let recs = all_records(&rig, &c);
    assert_eq!(unresolved(&recs), [1]);
    assert_eq!(confirmed(&recs).iter().map(|x| x.0).collect::<Vec<_>>(), [2]);
}

/// The device moved to another slot while the process was down: the run
/// resumes (identity is the device ID) and the records show the new slot.
#[test]
fn resume_after_the_device_moved_slots() {
    let rig = Rig::new();
    let before = run_then_crash(&rig, 200.0);
    assert!(
        samples(&before, "probe")
            .iter()
            .all(|r| r.slot == Some(Slot::M0))
    );
    rig.sim.move_reactor(Slot::M0, Slot::M5);
    rig.hal.scan().unwrap();
    downtime(&rig, 30.0);

    let c = rig.coordinator();
    assert!(running(&c));
    assert_eq!(c.status().unwrap().slot, Some(Slot::M5));
    rig.run_for(120.0);
    let recs = all_records(&rig, &c);
    let resumed = events(&recs, "resume")[0].seq;
    let after: Vec<&Record> = recs.iter().filter(|r| r.seq >= resumed).collect();
    assert!(!after.is_empty());
    assert!(after.iter().all(|r| r.slot == Some(Slot::M5)), "{after:?}");

    // And during a run: a `slot_changed` event, then the new slot.
    rig.sim.move_reactor(Slot::M5, Slot::M1);
    rig.hal.scan().unwrap();
    rig.run_for(65.0);
    let recs = all_records(&rig, &c);
    let ev = events(&recs, "slot_changed");
    assert_eq!(ev.len(), 1);
    assert_eq!(event_data(ev[0])["from"], "M5");
    assert_eq!(event_data(ev[0])["to"], "M1");
    assert_eq!(samples(&recs, "probe").last().unwrap().slot, Some(Slot::M1));
    assert!(running(&c));
}

#[test]
fn an_undecodable_checkpoint_refuses_to_resume() {
    let rig = Rig::new();
    run_then_crash(&rig, 200.0);
    assert_eq!(db_checkpoints(&rig).len(), 1);
    // Garbage in the blob: there is no older checkpoint to fall back to.
    db_rw(&rig)
        .execute("UPDATE checkpoints SET data = x'00010203'", [])
        .unwrap();
    let c = rig.coordinator();
    let st = c.status().unwrap();
    assert!(
        matches!(&st.run_state, RunState::Idle { error: Some(e) } if e.contains("cannot be decoded")),
        "{st:?}"
    );
    assert!(matches!(c.activate_script("probe"), Err(ControlError::InvalidState { .. })));
    // Left untouched for inspection.
    assert_eq!(db_checkpoints_raw_count(&rig), 1);
}

fn db_checkpoints_raw_count(rig: &Rig) -> i64 {
    db_rw(rig)
        .query_row("SELECT count(*) FROM checkpoints", [], |r| r.get(0))
        .unwrap()
}


/// A wedged script thread: the process saves (records, events, a forced
/// checkpoint, without waiting for the thread), then leaves (here: the exit
/// hook) and the run resumes from that checkpoint, losing nothing.
#[test]
fn a_wedged_script_makes_the_process_save_and_leave_and_the_run_resumes() {
    use std::sync::atomic::AtomicBool;
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(10.0 * 60.0 + 45.0);
    let n_before = c.script_state("probe").unwrap()["n"].as_i64().unwrap();
    let seq_before = all_records(&rig, &c).last().unwrap().seq;
    let left = Arc::new(AtomicBool::new(false));
    let l2 = left.clone();
    c.set_wedge_exit(Arc::new(move || l2.store(true, Ordering::SeqCst)));
    let inner = c.inner.clone();
    rig.drive(move || inner.restart_for_wedged("script probe: the script thread made no progress"));
    assert!(left.load(Ordering::SeqCst), "the process leaves after saving");
    // The process is gone (no clean shutdown of the scripts).
    rig.crash(c);
    downtime(&rig, 5.0);

    let c = rig.coordinator();
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    assert!(recs.last().unwrap().seq >= seq_before, "records saved before leaving");
    assert!(
        c.script_state("probe").unwrap()["n"].as_i64().unwrap() >= n_before,
        "the last committed state was saved"
    );
    assert_eq!(events(&recs, "resume").len(), 1);
}
