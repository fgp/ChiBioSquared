//! `stack-faults` (docs/FAULT-TEST-PLAN.md §3.1-3.4 over RPC, §3.6, §4.4,
//! §6.3; FT-7): simulator faults installed into the HAL process of a running
//! stack through `HalAdmin::fault_inject` (real processes, real time), and
//! storage / clock faults.
//!
//! All tests are `#[ignore]`d (4-7 minutes each):
//!
//! ```sh
//! cargo test -p chibio-testkit --test stack_faults -- --ignored --test-threads=4
//! ```
//!
//! Storage faults without root: "data directory full" is the file-size limit
//! (`RLIMIT_FSIZE`, set on the reactor process with `prlimit(2)`; the stack
//! runs with SIGXFSZ ignored, so a write beyond the limit fails with `EFBIG`
//! like `ENOSPC`); "database locked" is another connection holding the write
//! lock; "reader with an open transaction" is a read transaction held open.

mod stack_common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::backend::TempSensor;
use chibio_api::control::{ControlService, ReactorControl};
use chibio_testkit::*;
use stack_common::*;

// ---------------------------------------------------------------------------
// Simulator faults over RPC
// ---------------------------------------------------------------------------

/// A fault of `dur` seconds at `at`, then `tail` seconds of recovery.
fn fault_scenario(name: &str, fault: Fault, at: f64, dur: f64, tail: f64) -> Scenario {
    base(name)
        .at(secs(at), inject(fault, for_(secs(dur))))
        .at(secs(at + dur), expect_within(secs(tail), event("od.measured")))
        .at(secs(at + dur), expect_within(secs(90.0), run_joined()))
        .run_for(secs(at + dur + tail))
}

/// CY4 over RPC: the spectrometer fails for 90 s (no measurement, the cycle
/// logs and skips), then everything resumes.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn spectrometer_fails_90s() {
    let sc = fault_scenario("sf-spectrum-fail-90s", Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus)), 100.0, 90.0, 200.0)
        .during(secs(105.0)..secs(190.0), never(event("od.measured")))
        .allow(log_errors("measurement failed"));
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 190.0 + 90.0, t0 + 390.0, 3.0, 2) {
        problems.push(e);
    }
    verdict(&r, &problems);
}

/// B1/B2: a few failed writes are retried invisibly.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn isolated_write_failures_are_invisible() {
    let sc = base("sf-fail-next-3-set-output")
        .at(secs(100.0), inject(Fault::FailNext { count: 3, kind: FailKind::Bus, only: Some(OpKind::SetOutput) }, None))
        .at(secs(150.0), inject(Fault::FailNext { count: 2, kind: FailKind::Bus, only: Some(OpKind::ReadTemperature) }, None))
        .run_for(secs(300.0));
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.5, 4) {
        problems.push(e);
    }
    let epochs: Vec<_> = rig.trace().iter().filter_map(|s| s.reactors[0].boot_epoch).collect();
    if epochs.first() != epochs.last() {
        problems.push(format!("boot_epoch {:?} -> {:?}: isolated failures caused a re-initialisation", epochs.first(), epochs.last()));
    }
    verdict(&r, &problems);
}

/// B3 over RPC: the reactor loses power for 20 s (cable, brown-out). The
/// HAL marks it Faulted, the run pauses (`device_unavailable`), power
/// returns, the chips are re-initialised (`boot_epoch` + 1), the outputs
/// re-applied, the run continues.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_loses_power_for_20s() {
    let sc = fault_scenario("sf-unpowered-20s", Fault::Unpowered, 100.0, 20.0, 200.0);
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    let before = epoch_at(&rig, 0, t0 + 99.0);
    let after = epoch_at(&rig, 0, t0 + 300.0);
    if before == after {
        problems.push(format!("boot_epoch stayed {before:?} through a 20 s power loss"));
    }
    let ev = |n: &str| rig.event_times(0, n).into_iter().filter(|t| *t > t0 + 100.0).count();
    eprintln!("device_unavailable {}, device_ready {}, outputs_reapplied {}", ev("device_unavailable"), ev("device_ready"), ev("outputs_reapplied"));
    if ev("device_ready") == 0 {
        problems.push("no device_ready event after the power came back".into());
    }
    if ev("outputs_reapplied") == 0 {
        problems.push("no outputs_reapplied event after the power came back".into());
    }
    verdict(&r, &problems);
}

/// A power cycle of the reactor (chips reset): `power_lost` is noticed,
/// re-init, re-apply.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_power_cycles() {
    let sc = base("sf-power-cycle")
        .at(secs(100.0), inject(Fault::PowerCycle, None))
        .at(secs(100.0), expect_within(secs(200.0), event("od.measured")))
        .at(secs(100.0), expect_within(secs(30.0), event("outputs_reapplied")))
        .run_for(secs(300.0));
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    let before = epoch_at(&rig, 0, t0 + 99.0);
    let after = epoch_at(&rig, 0, t0 + 300.0);
    if before == after {
        problems.push(format!("boot_epoch stayed {before:?} after a power cycle"));
    }
    verdict(&r, &problems);
}

/// B4 over RPC: the multiplexer is unusable for 15 s (> 10 s: `BusFault`).
/// The HAL stops the watchdog (V12: the kicks stop while unhealthy), all
/// reactors lose power, and after the bus is back everything is
/// re-initialised and re-applied.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn multiplexer_unusable_15s() {
    let sc = fault_scenario("sf-bus-unusable-15s", Fault::BusUnusable, 100.0, 15.0, 200.0);
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    let unhealthy = rig.trace().iter().filter(|s| s.t > t0 + 100.0 && s.t < t0 + 130.0 && s.hal_healthy == Some(false)).count();
    eprintln!("unhealthy HAL samples during the bus fault: {unhealthy}");
    if unhealthy == 0 {
        problems.push("the HAL never reported itself unhealthy during a 15 s multiplexer outage (the watchdog gate)".into());
    }
    let before = epoch_at(&rig, 0, t0 + 99.0);
    let after = epoch_at(&rig, 0, t0 + 300.0);
    if before == after {
        problems.push(format!("boot_epoch stayed {before:?} through a 15 s bus outage"));
    }
    verdict(&r, &problems);
}

/// B6: the slot jams the bus for 5 s (a timeout after the select): the mux is
/// reset, the slot quarantined and re-probed; the run recovers.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn slot_jams_the_bus_5s() {
    // V2 waived by design: a hot jam leaves the heater on in the unreachable
    // reactor until its remaining TTL ends (docs/hal.md 7.5).
    let sc = fault_scenario("sf-bus-jam-5s", Fault::BusJam, 100.0, 5.0, 240.0).waive(Inv::V2);
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 105.0 + 2.0 * PERIOD, t0 + 345.0, 3.0, 2) {
        problems.push(e);
    }
    verdict(&r, &problems);
}

/// TH6 over RPC: the IR thermometer fails for 40 s while the thermostat
/// regulates. The heater must not stay on without readings (V2, V1), and the
/// thermostat is regulating again afterwards.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn ir_thermometer_fails_40s() {
    let sc = fault_scenario("sf-ir-fail-40s", Fault::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Fail(FailKind::Bus) }, 100.0, 40.0, 220.0)
        .allow(script_errors("temperature"))
        .allow(log_errors("temperature"));
    let (r, _rig) = sc.run_on_stack();
    verdict(&r, &[]);
}

/// B7: every operation takes 400 ms extra for 60 s (a slow bus). The cycle
/// keeps its period.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn slow_bus_400ms_for_60s() {
    let sc = fault_scenario("sf-slow-400ms", Fault::Slow { delay: Duration::from_millis(400) }, 100.0, 60.0, 260.0);
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 160.0 + 2.0 * PERIOD, t0 + 420.0, 3.0, 2) {
        problems.push(e);
    }
    verdict(&r, &problems);
}

/// A slot executor hangs for 8 s (> the 5 s "stuck" bound): the watchdog gate
/// closes (the reactors lose power), then recovery.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn executor_hangs_8s() {
    let sc = fault_scenario("sf-hang-8s", Fault::Hang { timeout: None }, 100.0, 8.0, 220.0);
    let (r, _rig) = sc.run_on_stack();
    verdict(&r, &[]);
}

/// V13 over RPC: reactor 1 of two loses power for 30 s; reactor 0 keeps its
/// cycle period, state and `boot_epoch`.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn one_reactor_loses_power_the_other_is_unaffected() {
    let sc = base("sf-unpowered-reactor1-isolation")
        .reactors(2)
        .at(secs(100.0), inject(Fault::Unpowered, for_(secs(30.0))).on(1))
        .at(secs(130.0), expect_within(secs(200.0), event("od.measured").on(1)))
        // V2 and V13 waived by design: the unpowered reactor jams with its
        // heater on, so after the failed emergency off all reactors are power
        // cycled (boot_epoch bump on reactor 0) once the TTL has run out
        // (docs/hal.md 7.5).
        .waive(Inv::V2)
        .waive(Inv::V13)
        // A measurement of reactor 0 that falls into that power cycle fails.
        .allow(log_errors("reactors are being power-cycled"))
        .run_for(secs(330.0));
    let (r, rig) = sc.run_on_stack();
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    // Before the fault, and after the power cycle of all reactors (reactor 0 misses a
    // measurement during it, by design).
    for (from, to) in [(5.0, 100.0), (190.0, 330.0)] {
        if let Err(e) = period_ok(&rig, 0, t0 + from, t0 + to, 2.0, 2) {
            problems.push(e);
        }
    }
    verdict(&r, &problems);
}

// ---------------------------------------------------------------------------
// Storage and clock (§3.6, §4.4)
// ---------------------------------------------------------------------------

type Notes = Arc<Mutex<Vec<String>>>;

fn note(n: &Notes, s: String) {
    eprintln!("{s}");
    n.lock().unwrap().push(s);
}

/// `(count, min, max)` of the `seq` column of the (only) device's records,
/// read from the experiment database.
fn db_seqs(rig: &StackRig) -> Result<(i64, i64, i64), String> {
    let path = rig.db_path().map_err(|e| e.to_string())?;
    let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| e.to_string())?;
    c.busy_timeout(Duration::from_secs(5)).ok();
    c.query_row("SELECT count(*), coalesce(min(seq), 0), coalesce(max(seq), 0) FROM records", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(|e| e.to_string())
}

fn status_of(rig: &StackRig) -> Option<chibio_api::control::ReactorStatus> {
    rig.reactor(0).status().ok()
}

fn newest_seq(rig: &StackRig) -> Option<u64> {
    rig.reactor(0).records(chibio_api::control::RecordQuery { limit: 1, before_seq: Some(0), ..Default::default() }).ok().map(|p| p.last_seq)
}

/// D1: the data directory is full for 90 s (writes to the reactor's files fail
/// with EFBIG): longer than the flush interval (60 s), so that a commit is
/// tried meanwhile. Control continues; the failure is alerted; once there is
/// room, the backlog is flushed and the database has every record, with no
/// seq gap. W5: the alert and the log must not flood.
#[test]
#[cfg(target_os = "linux")]
#[ignore = "finding W5: the failing commit is retried in a busy loop that floods the log; the reactor process then aborts (signal 6) and is respawned, the alert is lost (docs/openissues.md, Storage)"]
fn data_dir_full_for_90s() {
    let sc = base("st-disk-full-90s").run_for(secs(360.0));
    let mut rig = StackRig::for_scenario(&sc);
    let notes: Notes = Arc::default();
    let n1 = notes.clone();
    rig.at_activation("chemostat", secs(100.0), "file size limit: data full", move |rig| {
        let db = rig.db_path().unwrap();
        let sz = |p: &std::path::Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        let wal = std::path::PathBuf::from(format!("{}-wal", db.display()));
        let limit = sz(&db).max(sz(&wal)) + 8192;
        note(&n1, format!("limit {limit} B (db {} B, wal {} B)", sz(&db), sz(&wal)));
        rig.set_fsize_limit(0, Some(limit)).unwrap();
    });
    let n2 = notes.clone();
    rig.at_activation("chemostat", secs(188.0), "probe", move |rig| {
        let s = status_of(rig);
        note(&n2, format!("t+188: alerts {:?}, flushed seq {:?}, newest seq {:?}", s.as_ref().map(|s| s.alerts.clone()), s.as_ref().map(|s| s.last_flushed_seq), newest_seq(rig)));
    });
    rig.at_activation("chemostat", secs(190.0), "file size limit: lifted", |rig| rig.set_fsize_limit(0, None).unwrap());
    let n3 = notes.clone();
    rig.at_activation("chemostat", secs(192.0), "probe", move |rig| {
        let s = status_of(rig);
        note(&n3, format!("t+192: flushed seq {:?}, newest seq {:?}", s.as_ref().map(|s| s.last_flushed_seq), newest_seq(rig)));
    });
    let r = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    // Control continued.
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 360.0, 2.5, 5) {
        problems.push(e);
    }
    // The database has everything that existed when the disk had room again (two flush
    // intervals before the end), contiguously.
    let at_release: Option<u64> = notes.lock().unwrap().iter().find(|n| n.starts_with("t+192")).and_then(|n| n.rsplit("newest seq Some(").next()?.trim_end_matches(')').parse().ok());
    match (db_seqs(&rig), at_release) {
        (Ok((count, min, max)), Some(at_release)) => {
            eprintln!("database: {count} records, seq {min}..{max}; reactor's newest seq when the disk had room again: {at_release}");
            if count != max - min + 1 {
                problems.push(format!("seq gap in the database: {count} records for seq {min}..{max}"));
            }
            if (max as u64) < at_release {
                problems.push(format!("the backlog was not flushed after the disk had room again: database max seq {max}, the reactor was at {at_release} then"));
            }
        }
        (e, n) => problems.push(format!("cannot read the database / the reactor: {e:?} {n:?}")),
    }
    let log = rig.log_text();
    let failed_lines = log.lines().filter(|l| l.contains("writing data failed") || l.contains("File too large")).count();
    eprintln!("log lines about the failed writes: {failed_lines}");
    if failed_lines > 200 {
        problems.push(format!("W5: {failed_lines} log lines for a 90 s write failure (flood)"));
    }
    if !notes.lock().unwrap().iter().any(|n| n.contains("writing data failed")) {
        problems.push("no `writing data failed` alert during the 90 s the data directory was full".into());
    }
    verdict(&r, &problems);
}

/// D1: a reader holds a read transaction on the database for 60 s. Writers are
/// not blocked in WAL mode: the data keeps being committed.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reader_holds_a_transaction_for_60s() {
    let sc = base("st-reader-transaction-60s").run_for(secs(300.0));
    let mut rig = StackRig::for_scenario(&sc);
    let notes: Notes = Arc::default();
    let n1 = notes.clone();
    rig.at_activation("chemostat", secs(100.0), "reader begins", move |rig| {
        let path = rig.db_path().unwrap();
        std::thread::spawn(move || {
            let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            c.execute_batch("BEGIN; SELECT count(*) FROM records;").unwrap();
            std::thread::sleep(Duration::from_secs(60));
            let _ = c.execute_batch("COMMIT");
        });
        note(&n1, format!("flushed seq at the start: {:?}", status_of(rig).map(|s| s.last_flushed_seq)));
    });
    let n2 = notes.clone();
    rig.at_activation("chemostat", secs(158.0), "probe", move |rig| {
        note(&n2, format!("flushed seq 58 s into the read transaction: {:?}", status_of(rig).map(|s| s.last_flushed_seq)));
    });
    let r = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.5, 4) {
        problems.push(e);
    }
    let flushed: Vec<u64> = notes.lock().unwrap().iter().filter_map(|n| n.rsplit(": Some(").next().and_then(|x| x.trim_end_matches(')').parse().ok())).collect();
    if flushed.len() == 2 && flushed[1] <= flushed[0] {
        problems.push(format!("the reactor stopped committing while a reader held a transaction: flushed seq {} -> {}", flushed[0], flushed[1]));
    }
    match db_seqs(&rig) {
        Ok((count, min, max)) if count != max - min + 1 => problems.push(format!("seq gap in the database: {count} records for {min}..{max}")),
        Err(e) => problems.push(e),
        _ => {}
    }
    verdict(&r, &problems);
}

/// D1: another connection holds the database's write lock for 20 s ("database
/// locked"). Commits wait / fail, control continues, and everything is
/// flushed afterwards without gaps.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn database_write_locked_for_20s() {
    let sc = base("st-db-write-locked-20s").run_for(secs(300.0));
    let mut rig = StackRig::for_scenario(&sc);
    rig.at_activation("chemostat", secs(100.0), "writer lock begins", move |rig| {
        let path = rig.db_path().unwrap();
        std::thread::spawn(move || {
            let c = rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
            c.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::sleep(Duration::from_secs(20));
            let _ = c.execute_batch("ROLLBACK");
        });
    });
    // What the reactor had produced when the lock was released: all of it must be in
    // the database at the end, two flush intervals (60 s) later.
    let at_release: Arc<Mutex<Option<u64>>> = Arc::default();
    let a = at_release.clone();
    rig.at_activation("chemostat", secs(121.0), "probe", move |rig| *a.lock().unwrap() = newest_seq(rig));
    let r = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.5, 4) {
        problems.push(e);
    }
    let at_release = *at_release.lock().unwrap();
    match (db_seqs(&rig), at_release) {
        (Ok((count, min, max)), Some(at_release)) => {
            eprintln!("database: {count} records, seq {min}..{max}; reactor's newest seq when the lock was released: {at_release}");
            if count != max - min + 1 {
                problems.push(format!("seq gap in the database: {count} records for seq {min}..{max}"));
            }
            if (max as u64) < at_release {
                problems.push(format!("not flushed after the lock was released: database max seq {max}, the reactor was at {at_release} then"));
            }
        }
        (e, n) => problems.push(format!("cannot read the database / the reactor: {e:?} {n:?}")),
    }
    verdict(&r, &problems);
}

/// C1: the NTP flag is lost for 60 s in the middle of a run (the clock was
/// `Synced`). Timers run on the monotonic clock: control is unaffected.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn ntp_flag_lost_for_60s() {
    let sc = base("clock-ntp-lost-60s").run_for(secs(300.0));
    let mut rig = StackRig::for_scenario(&sc);
    let notes: Notes = Arc::default();
    let trust = |rig: &StackRig| rig.supervisor().time_status().map(|t| format!("{:?}", t.trust)).unwrap_or_else(|e| format!("error {e}"));
    let n0 = notes.clone();
    rig.at_activation("chemostat", secs(99.0), "probe", move |rig| note(&n0, format!("trust before: {}", trust(rig))));
    rig.at_activation("chemostat", secs(100.0), "ntp flag removed", |rig| rig.set_ntp(false));
    let n1 = notes.clone();
    rig.at_activation("chemostat", secs(140.0), "probe", move |rig| note(&n1, format!("trust 40 s after the flag was lost: {}", trust(rig))));
    rig.at_activation("chemostat", secs(160.0), "ntp flag back", |rig| rig.set_ntp(true));
    let n2 = notes.clone();
    rig.at_activation("chemostat", secs(200.0), "probe", move |rig| note(&n2, format!("trust 40 s after the flag came back: {}", trust(rig))));
    let r = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.0, 4) {
        problems.push(e);
    }
    let n = notes.lock().unwrap().clone();
    if n.last().is_some_and(|l| !l.ends_with("Synced")) {
        problems.push(format!("the clock is not Synced again after the flag came back: {n:?}"));
    }
    verdict(&r, &problems);
}
