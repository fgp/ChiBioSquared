//! `InProcRig` (tier T1): `SimBackend` + `HalCore` + one `Reactor` per
//! reactor in this process, on a `VirtualClock`. Lifted from the rigs of
//! `chibio-control` (`reactor/tests/mod.rs::Rig`,
//! `runtime/tests/std_scripts.rs::sim`): every thread that does simulated
//! work is a clock participant; the rig drives time with `run_until`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chibio_api::control::{
    ExperimentRef, JoinRequest, ReactorControl, RunConfig, RunRequest, ScriptRow, ScriptSpec,
};
use chibio_api::stream::PlainValue;
use chibio_api::hal::{Controller, HalConfig, WatchdogConfig};
use chibio_api::ids::{DeviceId, Output, PumpId, Slot};
use chibio_api::safety::SafetyConfig;
use chibio_api::time::ClockTrust;
use chibio_api::vars::VarName;
use chibio_clock::{Clock, EpochMs, MonoTime, VirtualClock};
use chibio_api::data::Record;
use chibio_control::reactor::{Reactor as Coordinator, ReactorConfig as CoordinatorConfig};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_manager::storage::{ExperimentStore, Io, Layout};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{ReactorConfig, ReactorKey, SimBackend, SimBuilder};

use crate::fault::Fault;
use crate::observe::{ObsRecord, Observation, ReactorObs, ShotTrace, Truth};
use crate::probe::{Probed, ShotLog};
use crate::rig::{Applied, Rig, RigError, Tier};
use crate::scenario::{Action, Restart, Scenario, Scripts};

/// 2026-12-08T15:30:00Z (the same origin as the control crate's tests).
const T0: EpochMs = EpochMs(1_796_743_800_000);
/// The supervisor's periodic rescan (`rescan_interval`, docs/hal.md 7.2
/// "Leaving Faulted"), emulated.
const RESCAN_EVERY: Duration = Duration::from_secs(60);

const THERMOSTAT: &str = include_str!("../../../scripts/std/thermostat.rhai");
const CHEMOSTAT: &str = include_str!("../../../scripts/std/chemostat.rhai");
const OD: &str = include_str!("../../../scripts/std/od.rhai");
const TURBIDOSTAT: &str = include_str!("../../../scripts/std/turbidostat.rhai");

/// The standard scripts as inline sources.
pub fn std_scripts() -> Vec<(String, String)> {
    [
        ("thermostat", THERMOSTAT),
        ("chemostat", CHEMOSTAT),
        ("od", OD),
        ("turbidostat", TURBIDOSTAT),
    ]
    .into_iter()
    .map(|(n, c)| (n.to_string(), c.to_string()))
    .collect()
}

/// Writes a script library at `dir` for a rig's experiments: the files of
/// `base` (if given, e.g. the repository's library) and the rig's own
/// `scripts` (name, source) as `test/<name>.rhai`. Returns the run
/// configuration that names those scripts. Scripts reach a reactor only by
/// path, from the experiment's copy of the library made at its creation:
/// the rig's scripts must be in the library before the experiment exists.
pub fn write_library(dir: &std::path::Path, base: Option<&std::path::Path>, scripts: &[(String, String)]) -> RunConfig {
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).expect("library dir");
        for e in std::fs::read_dir(from).expect("reading the library").flatten() {
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                copy(&e.path(), &to.join(e.file_name()));
            } else {
                std::fs::copy(e.path(), to.join(e.file_name())).expect("copying the library");
            }
        }
    }
    match base {
        Some(b) => copy(b, dir),
        None => std::fs::create_dir_all(dir).expect("library dir"),
    }
    std::fs::create_dir_all(dir.join("test")).expect("library dir");
    let scripts = scripts
        .iter()
        .map(|(n, c)| {
            std::fs::write(dir.join(format!("test/{n}.rhai")), c).expect("writing a script");
            ScriptSpec { name: n.clone(), path: format!("test/{n}.rhai") }
        })
        .collect();
    RunConfig { scripts }
}

/// A temporary data directory, on tmpfs if there is one (the coordinator
/// fsyncs a lot).
fn temp_dir() -> tempfile::TempDir {
    let shm = std::path::Path::new("/dev/shm");
    if shm.is_dir() {
        if let Ok(d) = tempfile::tempdir_in(shm) {
            return d;
        }
    }
    tempfile::tempdir().expect("temporary directory")
}

/// One reactor of the rig.
struct Unit {
    slot: Slot,
    id: DeviceId,
    exp: ExperimentRef,
    /// The unit's own datalogger, in process, serving the data stream on
    /// `sock`.
    ds: Arc<Datalogger>,
    server: Option<chibio_cq::Server>,
    sock: std::path::PathBuf,
    db: std::path::PathBuf,
    coord: Option<Arc<Coordinator>>,
    /// The data sinks' reconnect counter of the unit's reactor process.
    reconnects: Arc<chibio_cq::services::datalogger::Reconnects>,
    last_seq: u64,
    unplugged: Option<ReactorKey>,
}

pub struct InProcRig {
    clock: Arc<VirtualClock>,
    sim: SimBackend,
    hal: Arc<HalCore<Probed>>,
    shots: ShotLog,
    units: Vec<Unit>,
    /// Keeps the data directories alive.
    _dir: tempfile::TempDir,
    /// The run configuration of the rig's scripts (in every experiment's
    /// copy of the library).
    config: RunConfig,
    origin: MonoTime,
    origin_wall: EpochMs,
    seed: u64,
    poll: Duration,
    safety: SafetyConfig,
    /// When the emulated periodic rescan (the supervisor's, 60 s) runs
    /// next. A `Faulted` or `Absent` device is re-admitted only by a scan.
    next_scan: Duration,
    /// The log of the rig's coordinators (scripts' failures and log
    /// lines): their threads inherit the dispatcher of the thread that
    /// built the rig.
    logs: chibio_cq::logging::capture::Captured,
    /// How many of `logs` the observations have reported.
    logs_seen: usize,
    _log: tracing::dispatcher::DefaultGuard,
}

impl InProcRig {
    /// Builds the rig a scenario describes: `reactors` simulated reactors in
    /// the first slots, each with its own coordinator that has joined its
    /// own experiment with the scenario's scripts. No script is active.
    pub fn for_scenario(sc: &Scenario) -> InProcRig {
        let scripts = match &sc.scripts {
            Scripts::Std => std_scripts(),
            Scripts::Inline(v) => v.clone(),
            Scripts::None => Vec::new(),
        };
        let mut rig = InProcRig::new_with(sc.seed, sc.reactors, sc.poll, sc.watchdog_power_model, sc.doubling_time_min, &scripts);
        if let Some(t) = sc.initial_temp_c {
            for u in &rig.units {
                rig.sim.set_temp(u.slot, t);
            }
        }
        for i in 0..rig.units.len() {
            rig.join(i);
        }
        rig
    }

    /// `n` reactors, nothing joined yet.
    pub fn new(seed: u64, n: usize, poll: Duration) -> InProcRig {
        InProcRig::new_with(seed, n, poll, false, None, &[])
    }

    /// As [`InProcRig::new`]; with `watchdog_power_model` the HAL toggles the
    /// watchdog pin and the simulator cuts the reactors' power when the HAL
    /// stops toggling (as the hardware does: the "controlled power cycle" of
    /// docs/hal.md needs it). Slower: 5 pin edges per virtual second.
    pub fn new_with(
        seed: u64,
        n: usize,
        poll: Duration,
        watchdog_power_model: bool,
        doubling_time_min: Option<f64>,
        scripts: &[(String, String)],
    ) -> InProcRig {
        assert!((1..=8).contains(&n), "1..=8 reactors");
        let clock = VirtualClock::new(T0);
        // A participant that does not block (a bug: see the VirtualClock
        // docs) is reported after 60 s of real time (debug builds are slow).
        clock.set_quiesce_timeout(Duration::from_secs(60));
        let c: Arc<dyn Clock> = clock.clone();
        init_test_log(&clock);
        let (dispatch, logs) = rig_dispatch();
        let log_guard = tracing::dispatcher::set_default(&dispatch);
        let mut builder = SimBuilder::new(c.clone()).seed(seed);
        for slot in Slot::ALL.into_iter().take(n) {
            let mut rc = ReactorConfig::default();
            if let Some(t) = doubling_time_min {
                rc.physics.mu_max_per_h = 60.0 * std::f64::consts::LN_2 / t;
            }
            builder = builder.reactor(slot, rc);
        }
        if watchdog_power_model {
            builder = builder.watchdog_powers_reactors(Duration::from_millis(1700));
        }
        let sim = builder.build();
        for s in Slot::ALL.iter().take(n) {
            sim.set_temp(*s, 25.0);
        }
        let (probed, shots) = Probed::new(sim.clone());
        // Start-up (boot wait, initial scan) needs time to pass.
        clock.set_auto_advance(true);
        let hal = HalCore::start(
            Arc::new(probed),
            c.clone(),
            HalConfig {
                // The watchdog is a T2/T3 matter; a 1 s safety tick makes
                // long simulations several times faster.
                watchdog: WatchdogConfig {
                    enabled: watchdog_power_model,
                    ..Default::default()
                },
                safety_tick: Duration::from_secs(1),
                ..HalConfig::default()
            },
            HalCoreOptions {
                // The confirmation probes sleep on the clock, and this rig
                // scans from the thread that advances virtual time.
                scan_confirm_probes: 0,
                ..HalCoreOptions::default()
            },
        )
        .expect("HAL core");
        clock.set_auto_advance(false);
        let safety = hal.hal_info().expect("HAL info").safety;
        let hal = Arc::new(hal);
        let mut devices = hal.devices().expect("devices");
        devices.sort_by_key(|d| d.slot.index());
        let dir = temp_dir();
        let library = dir.path().join("library");
        let config = write_library(&library, None, scripts);
        let units = devices
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let udir = dir.path().join(format!("r{i}"));
                std::fs::create_dir_all(&udir).expect("data dir");
                let exps = ExperimentStore::new(Layout::new(&udir), Io::new(), c.clone());
                let e = exps
                    .create_experiment(&chibio_manager::storage::NewExperiment::named("test run", T0, ClockTrust::Synced), &[&library], &chibio_script::library::undescribed)
                    .expect("experiment");
                exps.set_current(&e.folder, T0).expect("current experiment");
                let ds = Datalogger::new(c.clone(), DataloggerConfig::new(&udir));
                ds.open_experiment(&e.folder).expect("open the experiment in the datalogger");
                ds.spawn_committer().expect("datalogger committer");
                let sock = udir.join("sock");
                std::fs::create_dir_all(&sock).expect("socket dir");
                let server =
                    chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(&sock), ds.clone())
                        .expect("serving the datalogger");
                let db = exps.db_path(&e.folder);
                // The manager's part: the device is recorded (docs/datasink.md 5.2).
                chibio_cq::services::datalogger::DataloggerClient::new(chibio_cq::services::datalogger::ext_socket_path(&sock), "testkit")
                    .record(&d.device_id)
                    .expect("record the device");
                let exp = ExperimentRef {
                    path: exps
                        .layout()
                        .experiment_dir(&e.folder)
                        .to_string_lossy()
                        .into_owned(),
                    folder: e.folder.clone(),
                    name: e.name,
                };
                Unit {
                    slot: d.slot,
                    id: d.device_id.clone(),
                    exp,
                    ds,
                    server: Some(server),
                    sock,
                    db,
                    coord: None,
                    reconnects: chibio_cq::services::datalogger::Reconnects::new(),
                    last_seq: 0,
                    unplugged: None,
                }
            })
            .collect();
        let origin = clock.now();
        let origin_wall = clock.wall();
        InProcRig {
            clock,
            sim,
            hal,
            shots,
            units,
            _dir: dir,
            config,
            origin,
            origin_wall,
            seed,
            poll,
            safety,
            next_scan: RESCAN_EVERY,
            logs,
            logs_seen: 0,
            _log: log_guard,
        }
    }

    /// The log of the rig's coordinators so far (INFO and more severe).
    pub fn logs(&self) -> Vec<chibio_cq::logging::Record> {
        self.logs.all()
    }

    /// The simulator, for tests that want to look at (or poke) the ground
    /// truth directly.
    pub fn sim(&self) -> &SimBackend {
        &self.sim
    }

    /// The virtual clock.
    pub fn clock(&self) -> &Arc<VirtualClock> {
        &self.clock
    }

    pub fn slot_of(&self, reactor: usize) -> Slot {
        self.units[reactor].slot
    }

    /// The coordinator of a reactor.
    pub fn coordinator(&self, reactor: usize) -> &Arc<Coordinator> {
        self.units[reactor]
            .coord
            .as_ref()
            .expect("coordinator running")
    }

    fn new_coordinator(&self, i: usize) -> Arc<Coordinator> {
        let u = &self.units[i];
        let mut cfg = CoordinatorConfig::new(u.id.clone());
        cfg.poll_interval = self.poll;
        cfg.reconnects = u.reconnects.clone();
        let c = Coordinator::new(
            cfg,
            self.clock.clone(),
            self.hal.clone(),
            chibio_cq::services::datalogger::socket_path(&u.sock),
        )
        .expect("coordinator");
        self.settle();
        c
    }

    /// A restarted reactor resumes its stored (committed) state, as the
    /// stack does it.
    fn resume(&self, i: usize, c: &Coordinator) {
        use chibio_cq::services::datalogger::{DataloggerClient, ext_socket_path};
        let u = &self.units[i];
        // As the manager: the stored state after everything received is
        // committed (the ended connections' last checkpoints).
        DataloggerClient::new(ext_socket_path(&u.sock), "testkit")
            .flush(false)
            .unwrap_or_else(|e| panic!("flushing before the resume of reactor {i}: {e}"));
        let state: BTreeMap<String, chibio_api::stream::PlainValue> = chibio_manager::storage::db::DbReader::open(&u.db)
            .and_then(|r| r.state(&u.id))
            .expect("reading the stored state")
            .into_iter()
            .filter(|e| !e.key.starts_with("status/"))
            .filter_map(|e| Some((e.key, e.value?)))
            .collect();
        let scripts = self.scripts(i);
        self.drive(|| resume_stored(c, u.exp.clone(), scripts, state)).expect("resume the stored state");
    }

    /// The run's scripts of reactor `i` (what the manager keeps): every
    /// script of the rig's configuration, by path and hash.
    fn scripts(&self, i: usize) -> Vec<ScriptRow> {
        let hashes = chibio_manager::storage::db::DbReader::open(&self.units[i].db)
            .and_then(|r| r.experiment_script_hashes())
            .expect("the experiment's script hashes");
        self.config
            .scripts
            .iter()
            .map(|s| ScriptRow { name: s.name.clone(), path: s.path.clone(), sha256: hashes[&s.path].clone() })
            .collect()
    }

    /// The records of `reactor` after `after`, as the web reads them: what
    /// the reactor's owner threads sent is committed first.
    pub fn records_after(&self, reactor: usize, after: u64) -> Vec<Record> {
        use chibio_cq::services::datalogger::{DataloggerClient, ext_socket_path};
        let u = &self.units[reactor];
        DataloggerClient::new(ext_socket_path(&u.sock), "testkit")
            .flush(false)
            .unwrap_or_else(|e| panic!("flushing the records of reactor {reactor}: {e}"));
        chibio_manager::storage::db::DbReader::open(&u.db)
            .and_then(|r| r.records(&u.id, after, None))
            .expect("reading the records")
    }

    fn join(&mut self, i: usize) {
        let c = self.new_coordinator(i);
        let scripts = self.scripts(i);
        let u = &self.units[i];
        let generation = chibio_manager::random_generation();
        let (time_offset_s, segment) = boot_time(&u.db);
        c.join(JoinRequest { experiment: u.exp.clone(), generation, scripts, time_offset_s, segment })
            .expect("join the run");
        c.run(RunRequest { experiment: u.exp.folder.clone(), generation, chunks: 0 }).expect("start the run");
        self.settle();
        self.units[i].coord = Some(c);
    }

    /// Lets every participant run until blocked (no time passes).
    fn settle(&self) {
        self.clock.advance(Duration::ZERO);
    }

    /// Runs `f` on a helper thread while advancing virtual time until it
    /// returns (see [`drive_call`]).
    pub fn drive<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
        drive_call(&self.clock, f)
    }

    fn rig_secs(&self, t: MonoTime) -> f64 {
        t.saturating_duration_since(self.origin).as_secs_f64()
    }

    fn truth(&self, slot: Slot) -> Option<Truth> {
        let s = self.sim.snapshot(slot)?;
        Some(Truth {
            temp_c: s.temp_c,
            ambient_c: s.ambient_c,
            od: s.od,
            volume_ml: s.volume_ml,
            overflow_ml: s.overflow_ml,
            powered: s.powered,
            outputs: Output::ALL
                .iter()
                .map(|o| (*o, self.sim.output_level(slot, *o).unwrap_or(0.0)))
                .collect(),
            pumps: [
                self.sim
                    .pump_drive(slot, PumpId::P1)
                    .unwrap_or(chibio_api::backend::PumpDrive::Off),
                self.sim
                    .pump_drive(slot, PumpId::P2)
                    .unwrap_or(chibio_api::backend::PumpDrive::Off),
                self.sim
                    .pump_drive(slot, PumpId::P3)
                    .unwrap_or(chibio_api::backend::PumpDrive::Off),
                self.sim
                    .pump_drive(slot, PumpId::P4)
                    .unwrap_or(chibio_api::backend::PumpDrive::Off),
            ],
        })
    }

    fn err<E: std::fmt::Display>(what: &str, e: E) -> RigError {
        RigError::Failed(format!("{what}: {e}"))
    }

    fn inject(&mut self, reactor: usize, fault: &Fault) {
        if matches!(fault, Fault::Unplug) {
            let slot = self.units[reactor].slot;
            self.units[reactor].unplugged = self.sim.unplug(slot);
        } else {
            fault.apply(&self.sim, self.units[reactor].slot);
        }
    }

    fn clear(&mut self, reactor: usize, fault: &Fault) {
        if matches!(fault, Fault::Unplug) {
            let slot = self.units[reactor].slot;
            if let Some(key) = self.units[reactor].unplugged.take() {
                self.sim.plug_existing(key, slot);
            }
        } else {
            fault.revert(&self.sim, self.units[reactor].slot);
        }
    }
}

impl Rig for InProcRig {
    fn tier(&self) -> Tier {
        Tier::T1
    }

    fn seed(&self) -> u64 {
        self.seed
    }

    fn reactors(&self) -> usize {
        self.units.len()
    }

    fn safety(&self) -> SafetyConfig {
        self.safety.clone()
    }

    fn now(&self) -> Duration {
        self.clock.now().saturating_duration_since(self.origin)
    }

    fn advance(&mut self, d: Duration) -> Result<(), RigError> {
        let t = self.clock.now() + d;
        let reached = self.clock.run_until(t);
        if reached != t {
            return Err(RigError::Stalled(self.clock.describe()));
        }
        if self.now() >= self.next_scan {
            self.next_scan = self.now() + RESCAN_EVERY;
            let hal = self.hal.clone();
            let _ = self.drive(move || Controller::scan(&*hal));
            self.settle();
        }
        Ok(())
    }

    fn apply(&mut self, action: &Action) -> Result<Applied, RigError> {
        let n = self.units.len();
        if let Some(r) = action.reactor() {
            if r >= n {
                return Err(RigError::Failed(format!("{action:?}: no reactor {r}")));
            }
        }
        match action {
            Action::Set {
                reactor,
                name,
                value,
            } => {
                let c = self.coordinator(*reactor).clone();
                VarName::new(name.clone()).map_err(|e| Self::err("variable name", e))?;
                let key = format!("var/{name}");
                self.drive(|| c.set_value(&key, PlainValue::from(value.clone())))
                    .map_err(|e| Self::err(&format!("set {name}"), e))?;
            }
            Action::Activate { reactor, script } => {
                let c = self.coordinator(*reactor).clone();
                self.drive(|| c.activate_script(script))
                    .map_err(|e| Self::err(&format!("activate {script}"), e))?;
            }
            Action::Deactivate { reactor, script } => {
                let c = self.coordinator(*reactor).clone();
                self.drive(|| c.deactivate_script(script))
                    .map_err(|e| Self::err(&format!("deactivate {script}"), e))?;
            }
            Action::AllOff { reactor } => {
                let c = self.coordinator(*reactor).clone();
                self.drive(|| c.deactivate_all())
                    .map_err(|e| Self::err("all-off", e))?;
            }
            Action::End { reactor } => {
                let c = self.coordinator(*reactor).clone();
                let l = c.lifecycle_state().map_err(|e| Self::err("lifecycle state", e))?;
                if let (Some(e), Some(g)) = (l.experiment, l.generation) {
                    self.drive(|| c.stop(&e, g)).map_err(|e| Self::err("stop", e))?;
                }
            }
            Action::SimOd { reactor, od } => self.sim.set_od(self.units[*reactor].slot, *od),
            Action::SimTemp { reactor, temp_c } => {
                self.sim.set_temp(self.units[*reactor].slot, *temp_c)
            }
            Action::SimAmbient { reactor, temp_c } => {
                self.sim.set_ambient(self.units[*reactor].slot, *temp_c)
            }
            Action::Inject { reactor, fault, .. } => self.inject(*reactor, fault),
            Action::Clear { reactor, fault } => self.clear(*reactor, fault),
            Action::Signal { process, sig } => {
                return Ok(Applied::Skipped(format!(
                    "{sig:?} to {process:?}: no processes in-process"
                )));
            }
            Action::RestartReactor { reactor, how } => {
                let c = self.units[*reactor]
                    .coord
                    .take()
                    .expect("coordinator running");
                match how {
                    Restart::Crash => {
                        assert_eq!(
                            Arc::strong_count(&c),
                            1,
                            "someone else holds the coordinator"
                        );
                        self.drive(move || drop(c));
                    }
                    Restart::Clean => {
                        self.drive(move || {
                            c.shutdown();
                            drop(c)
                        });
                    }
                }
                // The rig reads only committed records, and the restarted
                // coordinator continues after the highest seq the datalogger
                // has seen: nothing to rewind.
                let c = self.new_coordinator(*reactor);
                self.resume(*reactor, &c);
                self.units[*reactor].coord = Some(c);
            }
        }
        self.settle();
        Ok(Applied::Done)
    }

    fn observe(&mut self) -> Result<Observation, RigError> {
        self.settle();
        let t = self.now().as_secs_f64();
        let mut reactors = Vec::new();
        let mut new_records = Vec::new();
        for i in 0..self.units.len() {
            let c = self.units[i].coord.clone().expect("coordinator running");
            let status = c.status().map_err(|e| Self::err("status", e))?;
            let vars = c.variables().map_err(|e| Self::err("variables", e))?;
            let hal = self.hal.reactor(&self.units[i].id).info().ok();
            let truth = self.truth(self.units[i].slot);
            // New records.
            let mut after = self.units[i].last_seq;
            for r in self.records_after(i, after) {
                after = r.seq;
                let rt = r.t_real.map_or(t, |w| (w.0 - self.origin_wall.0) as f64 / 1000.0);
                new_records.push(ObsRecord { t: rt, reactor: i, record: r });
            }
            self.units[i].last_seq = after;
            reactors.push(ReactorObs {
                index: i,
                device: self.units[i].id.to_string(),
                status,
                vars,
                hal,
                truth,
            });
        }
        let raw: Vec<_> =
            std::mem::take(&mut *self.shots.lock().unwrap_or_else(|e| e.into_inner()));
        let shots = raw
            .into_iter()
            .filter_map(|s| {
                let reactor = self.units.iter().position(|u| u.slot == s.slot)?;
                Some(ShotTrace {
                    reactor,
                    t: self.rig_secs(s.t),
                    stir_start: s.stir_start,
                    stir_end: s.stir_end,
                    optical_start: s.optical_start,
                    optical_end: s.optical_end,
                })
            })
            .collect();
        let new = self.logs.since(self.logs_seen);
        self.logs_seen += new.len();
        let new_logs = new
            .into_iter()
            .map(|r| crate::observe::ObsLog {
                t,
                reactor: None,
                level: r.level,
                target: r.target,
                fields: r.fields,
                message: r.message,
            })
            .collect();
        Ok(Observation {
            t,
            reactors,
            new_records,
            shots,
            hal: None,
            process: None,
            new_logs,
        })
    }
}

impl Drop for InProcRig {
    fn drop(&mut self) {
        // Faults still installed (a scenario that ended with an error in the
        // middle of one) must not keep the shutdown waiting on a hung or
        // slow transfer.
        let _ = chibio_api::backend::Backend::fault_clear(&self.sim, None);
        for u in &self.units {
            self.sim.release_hangs(u.slot);
            self.sim.set_slow(u.slot, Duration::ZERO, None);
            self.sim.set_bus_jam(u.slot, false);
            self.sim.set_powered(u.slot, true);
        }
        self.sim.set_bus_unusable(false);
        // Let the coordinators' threads finish their final flush.
        self.clock.set_auto_advance(true);
        let coords: Vec<_> = self
            .units
            .iter_mut()
            .filter_map(|u| u.coord.take())
            .collect();
        // Drop the coordinators on a helper thread. A shutdown that never
        // settles (observed after some chaos runs: see docs of the chaos
        // tests) must not hang or panic the test: give up after 15 s of real
        // time, freeze the clock and leak the threads.
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d2 = done.clone();
        let h = std::thread::spawn(move || {
            drop(coords);
            d2.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        while !done.load(std::sync::atomic::Ordering::SeqCst) {
            if started.elapsed() > Duration::from_secs(15) {
                eprintln!(
                    "InProcRig: shutdown did not settle in 15 s; freezing the clock and leaking the coordinator threads"
                );
                self.clock.set_auto_advance(false);
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = h.join();
        for u in &mut self.units {
            if let Some(server) = u.server.take() {
                server.shutdown();
            }
            u.ds.shutdown_committer();
        }
    }
}

/// The clock of the first rig created in this process (the test log's
/// time stamps).
static CLOCK: std::sync::OnceLock<Arc<VirtualClock>> = std::sync::OnceLock::new();

/// Virtual time stamps for the test log.
struct VTime;
impl tracing_subscriber::fmt::time::FormatTime for VTime {
    fn format_time(&self, w: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
        match CLOCK.get() {
            Some(c) => write!(w, "v{:9.3}", c.now().since_origin().as_secs_f64()),
            None => write!(w, "v?"),
        }
    }
}

/// The rig's dispatcher: captures the log (INFO and more severe) and, with
/// `CHIBIO_TEST_LOG` set, writes it to stderr like [`init_test_log`].
fn rig_dispatch() -> (tracing::Dispatch, chibio_cq::logging::capture::Captured) {
    use tracing_subscriber::layer::{Layer as _, SubscriberExt as _};
    let logs = chibio_cq::logging::capture::Captured::default();
    let capture = chibio_cq::logging::capture::CaptureLayer { logs: logs.clone(), max: tracing::Level::INFO };
    let text = std::env::var("CHIBIO_TEST_LOG").ok().map(|f| {
        tracing_subscriber::fmt::layer()
            .with_timer(VTime)
            .with_writer(std::io::stderr)
            .with_filter(tracing_subscriber::EnvFilter::new(f))
    });
    let s = tracing_subscriber::registry().with(capture).with(text);
    (tracing::Dispatch::new(s), logs)
}

/// Diagnostics: with `CHIBIO_TEST_LOG=<filter>` set, the HAL, simulator and
/// control logs go to stderr, stamped with the virtual time (seconds since
/// the clock origin) of the first rig created in this process.
fn init_test_log(clock: &Arc<VirtualClock>) {
    let Ok(filter) = std::env::var("CHIBIO_TEST_LOG") else {
        return;
    };
    if CLOCK.set(clock.clone()).is_err() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
        .with_timer(VTime)
        .with_writer(std::io::stderr)
        .try_init();
}

/// The offset and segment of the experiment's newest `time_base` row, as
/// the manager sends them with `join` (this rig has one boot: the
/// creation's row).
fn boot_time(db: &std::path::Path) -> (f64, u32) {
    let tb = chibio_manager::storage::db::DbReader::open(db).and_then(|r| r.time_base()).expect("the time base");
    let row = tb.last().expect("a time base row");
    (row.offset(), row.segment)
}

/// The manager's resume sequence (design.md 7.10) against a reactor in
/// this process: `join` with the run's scripts (the manager keeps them),
/// the state in `resume` chunks, `run`.
fn resume_stored(
    c: &Coordinator,
    experiment: chibio_api::control::ExperimentRef,
    scripts: Vec<ScriptRow>,
    state: BTreeMap<String, chibio_api::stream::PlainValue>,
) -> chibio_api::control::ControlResult<()> {
    use chibio_api::control::{ControlError, JoinRequest, ReactorControl, RunRequest};
    use chibio_api::stream::Entry;
    let folder = experiment.folder.clone();
    let generation = chibio_manager::random_generation();
    let db = chibio_manager::storage::db::db_path(std::path::Path::new(&experiment.path));
    let (time_offset_s, segment) = boot_time(&db);
    ReactorControl::join(c, JoinRequest { experiment, generation, scripts, time_offset_s, segment })?;
    let entries = state.into_iter().map(|(k, v)| Entry::set(k, v)).collect();
    let chunks = chibio_cq::batch::resume_chunks(&folder, generation, entries, usize::MAX)
        .map_err(|e| ControlError::Internal { message: e.to_string() })?;
    let n = chunks.len() as u32;
    for ch in chunks {
        ReactorControl::resume(c, ch)?;
    }
    ReactorControl::run(c, RunRequest { experiment: folder, generation, chunks: n })
}

/// Runs the blocking call `f` on a helper thread (not a clock participant:
/// in-process control calls also block on channels, joins and real-time
/// polls) and advances virtual time until it returns, for calls that need
/// simulated time (a script inside a measurement, a scan).
///
/// Time moves only while the call cannot go on without it: every
/// participant is blocked on the clock, no hold is alive, and the helper
/// thread is asleep in the kernel and has not run since the participants
/// were seen blocked. Then the clock steps to the next pending deadline (at
/// most 100 ms on) and the check repeats. A call that is merely slow in
/// real time (a loaded machine) therefore never lets virtual time pass, so
/// the time at which the call's effects happen does not depend on the
/// machine's load. Without `/proc` (not Linux), time moves whenever the
/// participants are blocked.
pub fn drive_call<T: Send>(clock: &VirtualClock, f: impl FnOnce() -> T + Send) -> T {
    use std::sync::atomic::{AtomicI32, Ordering};
    const STEP: Duration = Duration::from_millis(100);
    let tid = AtomicI32::new(0);
    std::thread::scope(|s| {
        let tid = &tid;
        let f = chibio_cq::logging::inherit(f);
        let h = s.spawn(move || {
            // SAFETY: plain syscall without arguments.
            tid.store(unsafe { libc::syscall(libc::SYS_gettid) } as i32, Ordering::SeqCst);
            f()
        });
        loop {
            if h.is_finished() {
                break;
            }
            // Let the participants settle (no time passes).
            clock.advance(Duration::ZERO);
            if h.is_finished() {
                break;
            }
            let t = tid.load(Ordering::SeqCst);
            let idle = t != 0
                && match thread_sched(t) {
                    // Asleep before and after the participants were seen
                    // blocked, without a context switch in between: the
                    // helper did not run (and wake anyone) meanwhile.
                    Some(('S', n)) => clock.is_quiet() && thread_sched(t) == Some(('S', n)),
                    Some(_) => false,
                    None => clock.is_quiet(),
                };
            if !idle {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            let now = clock.now();
            let to = clock.next_deadline().map_or(now + STEP, |d| d.min(now + STEP));
            clock.run_until(to);
        }
        h.join().expect("driven call panicked")
    })
}

/// The kernel's view of thread `tid` of this process: its state letter
/// (`R` running or runnable, `S` asleep, ...) and its number of context
/// switches. `None` if `/proc` can't tell.
fn thread_sched(tid: i32) -> Option<(char, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/self/task/{tid}/stat")).ok()?;
    // `tid (comm) S ...`: the name may contain anything, the state follows
    // the last `)`.
    let state = stat.rsplit_once(')')?.1.trim_start().chars().next()?;
    let status = std::fs::read_to_string(format!("/proc/self/task/{tid}/status")).ok()?;
    let switches = status
        .lines()
        .filter(|l| l.contains("ctxt_switches:"))
        .filter_map(|l| l.split(':').nth(1)?.trim().parse::<u64>().ok())
        .sum();
    Some((state, switches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_clock::Signal;

    /// A participant that ticks every second, as the HAL's threads do.
    fn ticker(clock: &Arc<VirtualClock>, stop: &Signal) -> std::thread::JoinHandle<()> {
        let (c, stop) = (clock.clone(), stop.clone());
        let (tx, rx) = std::sync::mpsc::channel();
        let h = std::thread::spawn(move || {
            let _p = c.participant("ticker");
            tx.send(()).unwrap();
            while c.wait_until(Some(c.now() + Duration::from_secs(1)), Some(&stop)) == chibio_clock::WaitOutcome::DeadlineReached {}
        });
        rx.recv().unwrap();
        h
    }

    #[test]
    fn drive_lets_no_time_pass_for_a_call_that_is_only_slow() {
        let clock = VirtualClock::new(T0);
        let stop = Signal::new();
        let h = ticker(&clock, &stop);
        // Busy for a while in real time (as on a loaded machine): needs no
        // virtual time, so none may pass.
        let t = drive_call(&clock, || {
            let t0 = std::time::Instant::now();
            while t0.elapsed() < Duration::from_millis(100) {
                std::hint::spin_loop();
            }
            clock.now()
        });
        assert_eq!(t, MonoTime::ZERO);
        stop.raise();
        h.join().unwrap();
    }

    #[test]
    fn drive_advances_time_for_a_call_that_waits_on_the_clock() {
        let clock = VirtualClock::new(T0);
        let stop = Signal::new();
        let h = ticker(&clock, &stop);
        let t = drive_call(&clock, || {
            clock.sleep(Duration::from_millis(2500));
            clock.now()
        });
        assert_eq!(t, MonoTime::ZERO + Duration::from_millis(2500));
        assert_eq!(clock.now(), t);
        stop.raise();
        h.join().unwrap();
    }
}
