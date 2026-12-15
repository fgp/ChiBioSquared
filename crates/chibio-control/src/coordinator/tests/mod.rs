//! Coordinator tests: `HalCore<SimBackend>` in-process on a `VirtualClock`,
//! a temporary data directory, an in-process datalogger
//! ([`LocalDatalogger`]), inline scripts. Every thread that does
//! simulated work (HAL core, adapters, scripts, monitor, coordinator) is a
//! clock participant; the test thread drives time with `run_until`.

mod api;
mod concurrency;
mod datalogger;
mod hal_poll;
mod library;
mod lifecycle;
mod manual;
mod nextgen;
mod resume;
mod standard;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chibio_api::control::{
    ExperimentRef, ReactorControl, RunConfig, RunState, ScriptSpec,
};
use chibio_api::data::{BootTime, Record, RecordBody};
use chibio_api::hal::{Controller, HalConfig};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::{Clock, EpochMs, VirtualClock};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{SimBackend, SimBuilder};

use super::datalink::{DataloggerLink, LocalDatalogger};
use super::trust::FixedTrust;
use super::{BootClock, Coordinator, CoordinatorConfig};
use crate::storage::{ExperimentStore, Io, Layout};

/// 2026-12-08T15:30:00Z.
pub(super) const T0: EpochMs = EpochMs(1_796_743_800_000);

/// A script that records what its handler sees.
pub(super) const PROBE: &str = r#"
export("n", #{ default: 0, record: true });
export("dt", #{ default: 0.0, record: true });
export("missed", #{ default: 0, record: true });
export("reliable", #{ default: true, record: true });
export("first", #{ default: false, record: true });
on(every(60.0), "tick");
persist.n = 0;
fn tick(info) {
    persist.n += 1;
    probe.n = persist.n;
    probe.dt = info.dt;
    probe.missed = info.missed;
    probe.reliable = info.dt_reliable;
    probe.first = info.first;
}
"#;

/// Thermostat (target ≤ 35 °C) with a 1 s heater TTL-safe
/// output written every 30 s.
pub(super) const THERMOSTAT: &str = r#"
export("target", #{ unit: "°C", min: 0.0, max: 50.0, default: 33.0, direction: "bidirectional",
                    record: true, role: "temperature_setpoint" });
export("temp", #{ unit: "°C", default: 0.0, record: true });
own(["heater"]);
on(every(30.0), "control");
state.integral = 0.0;
fn control(info) { measure(#{ temperatures: true }, "measured"); }
fn measured(info, result) {
    if info.error != () { throw info.error; }
    let t = result.temperatures;
    if t.ir == () { throw "IR thermometer did not answer"; }
    thermostat.temp = t.ir;
    let e = thermostat.target - t.ir;
    let p = if e.abs() < 2.0 { 0.25 * e } else { 0.5 * e };
    if e.abs() < 2.0 { state.integral = clamp(state.integral + 0.0005 * 30.0 * e, 0.0, 1.0); }
    hw.heater.duty = clamp(p + state.integral, 0.0, 1.0);
}
"#;

/// OD measurement cycle.
pub(super) const CYCLE: &str = r#"
own(["stir", "pump1", "pump2"]);
export("od", #{ default: 0.0, record: true });
export("od_target", #{ default: 0.5, min: 0.0, max: 10.0, direction: "bidirectional", record: true });
on(every(60.0), "cycle");
state.cycles = 0;
fn cycle(info) {
    hw.stir.level = 0.0;
    on(after(5.0), "settled");
}
fn settled(info) { measure(#{ od: 4 }, "measured"); }
fn measured(info, result) {
    if info.error != () { throw info.error; }
    let sum = 0.0;
    for r in result.od { sum += r; }
    cycle.od = sum / 4.0;
    pump_run("pump1", 3.0);
    pump_run("pump2", 17.0);
    hw.stir.level = 0.5;
    state.cycles += 1;
}
"#;

/// The script library the rigs' experiments are created from (the
/// repository's `scripts/`).
pub(super) fn std_library() -> std::path::PathBuf {
    std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts"))
}

/// A temporary data directory, on tmpfs if there is one (the tests fsync a
/// lot; on a disk that dominates their run time).
fn test_dir() -> tempfile::TempDir {
    let shm = std::path::Path::new("/dev/shm");
    if shm.is_dir() {
        if let Ok(d) = tempfile::tempdir_in(shm) {
            return d;
        }
    }
    tempfile::tempdir().unwrap()
}

/// The HAL configuration of the tests: the watchdog
/// (not under test here) off and a 1 s safety tick, which makes long
/// simulations several times faster.
fn hal_config() -> HalConfig {
    HalConfig {
        watchdog: chibio_api::hal::WatchdogConfig {
            enabled: false,
            ..Default::default()
        },
        safety_tick: Duration::from_secs(1),
        ..HalConfig::default()
    }
}

pub(super) struct Rig {
    pub clock: Arc<VirtualClock>,
    pub sim: SimBackend,
    pub hal: Arc<HalCore<SimBackend>>,
    pub dir: tempfile::TempDir,
    pub trust: Arc<FixedTrust>,
    pub id: DeviceId,
    pub exp: ExperimentRef,
    pub exps: ExperimentStore,
    pub poll: Duration,
    /// The current boot of the machine; 0: not known (then every restart
    /// counts as a reboot).
    pub boot: Arc<AtomicU64>,
    /// The datalogger, with the rig's experiment open (as the supervisor
    /// opens it). No committer thread: tests commit with `commit_now`.
    pub ds: Arc<Datalogger>,
}

impl Rig {
    pub fn new() -> Rig {
        Rig::with_poll(Duration::from_secs(2))
    }

    pub fn with_poll(poll: Duration) -> Rig {
        Rig::build(poll, &std_library())
    }

    /// A rig whose experiment is created from the library at `library`.
    pub fn with_library(library: &std::path::Path) -> Rig {
        Rig::build(Duration::from_secs(2), library)
    }

    fn build(poll: Duration, library: &std::path::Path) -> Rig {
        let clock = VirtualClock::new(T0);
        clock.set_quiesce_timeout(Duration::from_secs(60));
        let c: Arc<dyn Clock> = clock.clone();
        let sim = SimBuilder::new(c.clone()).seed(7).first_n(1).build();
        sim.set_temp(Slot::M0, 25.0);
        clock.set_auto_advance(true);
        let hal = HalCore::start(
            Arc::new(sim.clone()),
            c.clone(),
            hal_config(),
            HalCoreOptions {
                // The confirmation probes sleep on the clock, and these rigs
                // scan from the thread that advances virtual time.
                scan_confirm_probes: 0,
                ..HalCoreOptions::default()
            },
        )
        .expect("HAL core");
        clock.set_auto_advance(false);
        let id = hal.devices().unwrap()[0].device_id.clone();
        let dir = test_dir();
        let exps = ExperimentStore::new(Layout::new(dir.path()), Io::new(), c);
        let e = exps
            .create_experiment("test run", T0, ClockTrust::Synced, BTreeMap::new(), &[library], &chibio_script::library::undescribed)
            .unwrap();
        exps.set_current(&e.folder, T0).unwrap();
        let exp = ExperimentRef {
            path: exps
                .layout()
                .experiment_dir(&e.folder)
                .to_string_lossy()
                .into_owned(),
            folder: e.folder.clone(),
            name: e.name,
        };
        let ds = Datalogger::new(clock.clone(), DataloggerConfig::new(dir.path()));
        ds.open_experiment(&exp.folder).unwrap();
        Rig {
            ds,
            clock,
            sim,
            hal: Arc::new(hal),
            dir,
            trust: FixedTrust::new(ClockTrust::Synced),
            id,
            exp,
            exps,
            poll,
            boot: Arc::default(),
        }
    }

    /// A configuration of the given scripts (name, source). The tests' own
    /// scripts are not in the library the experiment was created from: they
    /// are added to its copy here as if they had been (file and `scripts`
    /// row, path `test/<name>-<hash>.rhai`), and the configuration names
    /// them by path like any other.
    pub fn scripts(&self, scripts: &[(&str, &str)]) -> RunConfig {
        let dir = self.exps.layout().scripts_dir(&self.exp.folder).join("test");
        std::fs::create_dir_all(&dir).unwrap();
        let db = db_rw(self);
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        let scripts = scripts
            .iter()
            .map(|(name, code)| {
                let sha = crate::storage::sha256_hex(code.as_bytes());
                let path = format!("test/{name}-{}.rhai", &sha[..12]);
                std::fs::write(dir.join(format!("{name}-{}.rhai", &sha[..12])), code).unwrap();
                db.execute(
                    "INSERT OR IGNORE INTO scripts (path, sha256, error) VALUES (?1, ?2, 'not described (test)')",
                    [&path, &sha],
                )
                .unwrap();
                ScriptSpec { name: name.to_string(), path }
            })
            .collect();
        RunConfig { scripts }
    }

    /// The link to the rig's datalogger.
    pub fn link(&self) -> Arc<dyn DataloggerLink> {
        Arc::new(LocalDatalogger(self.ds.clone()))
    }

    pub fn config(&self) -> CoordinatorConfig {
        let mut cfg = CoordinatorConfig::new(self.id.clone(), self.dir.path());
        cfg.poll_interval = self.poll;
        let (boot, clock) = (self.boot.clone(), self.clock.clone());
        cfg.boot = BootClock::new(move || match boot.load(Ordering::SeqCst) {
            0 => None,
            n => Some(BootTime { id: n.to_string(), uptime_ms: clock.now().as_nanos() / 1_000_000 }),
        });
        cfg
    }

    /// A coordinator that has joined the experiment (as at process start).
    pub fn coordinator(&self) -> Arc<Coordinator> {
        let c = Coordinator::new(
            self.config(),
            self.clock.clone(),
            self.hal.clone(),
            self.trust.clone(),
            self.link(),
        )
        .unwrap();
        let joined = c.join_current().unwrap();
        assert_eq!(joined.map(|e| e.folder), Some(self.exp.folder.clone()));
        self.settle();
        c
    }

    /// Lets every participant run until blocked (no time passes).
    pub fn settle(&self) {
        self.clock.advance(Duration::ZERO);
    }

    pub fn run_for(&self, secs: f64) {
        let t = self.clock.now() + Duration::from_secs_f64(secs);
        let reached = self.clock.run_until(t);
        assert_eq!(reached, t, "simulation stalled:\n{}", self.clock.describe());
    }

    /// Runs `f` on a helper thread while advancing virtual time in small
    /// steps until it returns (for calls that wait for a script inside a
    /// measurement). Time moves only as far as needed.
    pub fn drive<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|s| {
            let h = s.spawn(f);
            loop {
                // Give it real time first: most calls need no virtual time.
                std::thread::sleep(Duration::from_millis(20));
                if h.is_finished() {
                    break;
                }
                self.clock.advance(Duration::from_millis(100));
            }
            h.join().unwrap()
        })
    }

    /// Simulates a crash: drops the coordinator without a shutdown.
    pub fn crash(&self, c: Arc<Coordinator>) {
        assert_eq!(Arc::strong_count(&c), 1);
        self.drive(move || drop(c));
    }

    /// Clean shutdown (SIGTERM path).
    pub fn shutdown(&self, c: Arc<Coordinator>) {
        self.drive(move || {
            c.shutdown();
            drop(c)
        });
    }

    /// Every script off (the reactor stays joined).
    pub fn stop(&self, c: &Coordinator) {
        self.drive(|| {
            c.deactivate_all().unwrap();
            c.host().join_inactive();
        });
    }

    /// Joins (unless joined already) and switches the named scripts on.
    pub fn start(&self, c: &Coordinator, scripts: &[(&str, &str)]) {
        if !c.status().unwrap().joined {
            c.join(self.scripts(scripts)).unwrap();
        }
        for (n, _) in scripts {
            c.activate_script(n).unwrap();
        }
        self.settle();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.clock.set_auto_advance(true);
    }
}

/// Every record of the rig's device in the database, after the datalogger
/// committed what it holds.
pub(super) fn db_records(rig: &Rig) -> Vec<Record> {
    rig.ds.commit_now().unwrap();
    crate::storage::db::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
        .unwrap()
        .records(&rig.id, 0, None)
        .unwrap()
}

/// The stored checkpoint of the rig's device (one row, overwritten at every
/// commit): `[(last_record_seq, last_record_seq, run)]`, empty if there is
/// none.
pub(super) fn db_checkpoints(rig: &Rig) -> Vec<(u64, u64, chibio_api::data::RunCheckpoint)> {
    rig.ds.commit_now().unwrap();
    let r = crate::storage::db::DbReader::open(&rig.exps.db_path(&rig.exp.folder)).unwrap();
    r.checkpoint(&rig.id)
        .unwrap()
        .into_iter()
        .map(|c| (c.last_record_seq, c.last_record_seq, c.data.run))
        .collect()
}

/// A read-write connection to the experiment database (tests that damage it).
pub(super) fn db_rw(rig: &Rig) -> rusqlite::Connection {
    rusqlite::Connection::open(rig.exps.db_path(&rig.exp.folder)).unwrap()
}

/// Every record of the run: what the coordinator has produced is sent and
/// committed first.
pub(super) fn all_records(rig: &Rig, c: &Coordinator) -> Vec<Record> {
    c.sync_data().unwrap();
    db_records(rig)
}

pub(super) fn events<'a>(recs: &'a [Record], name: &str) -> Vec<&'a Record> {
    recs.iter()
        .filter(|r| matches!(&r.body, RecordBody::Event { event, .. } if event == name))
        .collect()
}

pub(super) fn event_data(r: &Record) -> &serde_json::Value {
    match &r.body {
        RecordBody::Event { data, .. } => data,
        _ => panic!("not an event"),
    }
}

/// Sample records of `source`.
pub(super) fn samples<'a>(recs: &'a [Record], source: &str) -> Vec<&'a Record> {
    recs.iter()
        .filter(|r| r.source == source && matches!(r.body, RecordBody::Sample { .. }))
        .collect()
}

pub(super) fn val(r: &Record, key: &str) -> Value {
    match &r.body {
        RecordBody::Sample { values } => values
            .get(key)
            .cloned()
            .unwrap_or_else(|| panic!("no {key} in {r:?}")),
        _ => panic!("not a sample"),
    }
}

pub(super) fn f(r: &Record, key: &str) -> f64 {
    val(r, key).as_f64().unwrap()
}

/// `seq` strictly increasing, with gaps only after a `records_lost` marker
/// (which accounts for the whole gap).
pub(super) fn assert_gaps_marked(recs: &[Record]) {
    for w in recs.windows(2) {
        assert_eq!(
            w[1].seq,
            chibio_api::data::RecordsLost::covered_by(&w[0]) + 1,
            "unmarked gap or disorder between {:?} and {:?}",
            w[0],
            w[1]
        );
    }
}

pub(super) fn running(c: &Coordinator) -> bool {
    c.status().unwrap().run_state == RunState::Joined
}
