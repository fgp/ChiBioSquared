//! Reactor tests: `HalCore<SimBackend>` in-process on a `VirtualClock`,
//! a temporary data directory, a datalogger served in-process on a
//! temporary socket (on the same clock) with the rig's experiment open
//! (it stores what is tagged with the experiment's id: the rig's device
//! from its `run` to its `stop`, design.md 6.10), inline scripts. Every
//! thread that does simulated work (HAL core, adapters, scripts, monitor)
//! is a clock participant; the test thread drives time with `run_until`.

mod add_script;
mod api;
mod concurrency;
mod datastream;
mod hal_poll;
mod library;
mod lifecycle;
mod manual;
mod nextgen;
mod owners;
mod phases;
mod standard;
mod stop_race;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chibio_api::control::{
    ExperimentRef, JoinRequest, LifecyclePhase, ReactorControl, ResumeChunk, RunRequest, RunState, ScriptRow,
};
use chibio_api::data::{Record, RecordBody};
use chibio_api::stream::{Entry, PlainValue};
use chibio_api::hal::{Controller, HalConfig};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::{Clock, EpochMs, VirtualClock};
use chibio_cq::services::datalogger::{DataloggerClient, ext_socket_path, socket_path};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{SimBackend, SimBuilder};

use super::{Reactor, ReactorConfig};
use chibio_manager::random_generation;
use chibio_manager::storage::{ExperimentStore, Io, Layout};

/// 2026-12-08T15:30:00Z.
pub(super) const T0: EpochMs = EpochMs(1_796_743_800_000);

/// A script that records what its handler sees.
pub(super) const PROBE: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
declare_variable("dt", #{ defaultvalue: 0.0, record: true });
declare_variable("missed", #{ defaultvalue: 0, record: true });
declare_variable("first", #{ defaultvalue: false, record: true });
on(every(60.0), "tick");
persist.n = 0;
fn tick(info) {
    persist.n += 1;
    probe.n = persist.n;
    probe.dt = info.dt;
    probe.missed = info.missed;
    probe.first = info.first;
}
"#;

/// Thermostat (target ≤ 35 °C) with a 1 s heater TTL-safe
/// output written every 30 s.
pub(super) const THERMOSTAT: &str = r#"
declare_variable("target", #{ unit: "°C", min: 0.0, max: 50.0, defaultvalue: 33.0, direction: "bidirectional",
                    record: true, role: "temperature_setpoint" });
declare_variable("temp", #{ unit: "°C", defaultvalue: 0.0, record: true });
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
declare_variable("od", #{ defaultvalue: 0.0, record: true });
declare_variable("od_target", #{ defaultvalue: 0.5, min: 0.0, max: 10.0, direction: "bidirectional", record: true });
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
    pub id: DeviceId,
    pub exp: ExperimentRef,
    /// The experiment's id (its `run`s carry it).
    pub exp_id: chibio_api::ids::ExperimentId,
    pub exps: ExperimentStore,
    pub poll: Duration,
    /// The datalogger, with the rig's experiment open (as the supervisor
    /// opens it), served on `sock_dir`.
    pub ds: Arc<Datalogger>,
    pub server: Option<chibio_cq::Server>,
    pub sock_dir: std::path::PathBuf,
    /// The log of this rig's reactors (their threads inherit the test
    /// thread's dispatcher).
    pub logs: chibio_cq::logging::capture::Captured,
    /// The data sinks' reconnect counter of this rig's reactor processes.
    pub reconnects: Arc<chibio_cq::services::datalogger::Reconnects>,
    /// The scripts of the run, by name (what the manager keeps; a resume
    /// joins with them).
    pub run_scripts: std::sync::Mutex<BTreeMap<String, ScriptRow>>,
    _log: tracing::dispatcher::DefaultGuard,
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
        let (dispatch, logs) = chibio_cq::logging::capture::dispatch();
        let log_guard = tracing::dispatcher::set_default(&dispatch);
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
            .create_experiment(&chibio_manager::storage::NewExperiment::named("test run", T0, ClockTrust::Synced), &[library], &chibio_script::library::undescribed)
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
        let sock_dir = dir.path().join("sock");
        let (ds, server) = serve_datalogger(&clock, dir.path(), &sock_dir, &exp.folder);
        let exp_id = e.id;
        Rig {
            exp_id,
            reconnects: chibio_cq::services::datalogger::Reconnects::new(),
            run_scripts: Default::default(),
            logs,
            _log: log_guard,
            ds,
            server: Some(server),
            sock_dir,
            clock,
            sim,
            hal: Arc::new(hal),
            dir,
            id,
            exp,
            exps,
            poll,
        }
    }

    /// The rows of the given scripts (name, source). The tests' own
    /// scripts are not in the library the experiment was created from: they
    /// are added to its copy here as if they had been (path
    /// `test/<name>-<hash>.rhai`), and the join names them by path and hash
    /// like any other.
    pub fn scripts(&self, scripts: &[(&str, &str)]) -> Vec<ScriptRow> {
        let dir = self.exps.layout().scripts_dir(&self.exp.folder).join("test");
        std::fs::create_dir_all(&dir).unwrap();
        scripts
            .iter()
            .map(|(name, code)| {
                let sha = chibio_store_read::sha256_hex(code.as_bytes());
                let path = format!("test/{name}-{}.rhai", &sha[..12]);
                std::fs::write(dir.join(format!("{name}-{}.rhai", &sha[..12])), code).unwrap();
                ScriptRow { name: name.to_string(), path, sha256: sha }
            })
            .collect()
    }

    /// The rows of scripts of the experiment's copy of the library (name,
    /// path), with their hashes.
    pub fn library_rows(&self, specs: &[(&str, &str)]) -> Vec<ScriptRow> {
        let dir = self.exps.layout().scripts_dir(&self.exp.folder);
        specs
            .iter()
            .map(|(name, path)| {
                let code = std::fs::read(dir.join(path)).unwrap();
                ScriptRow { name: name.to_string(), path: path.to_string(), sha256: chibio_store_read::sha256_hex(&code) }
            })
            .collect()
    }

    /// A join of the rig's experiment with a new generation (the rig
    /// keeps its scripts as the run's, for a resume).
    pub fn join_request(&self, scripts: Vec<ScriptRow>) -> JoinRequest {
        let (time_offset_s, segment) = boot_time(&self.exp);
        *self.run_scripts.lock().unwrap() = scripts.iter().map(|r| (r.name.clone(), r.clone())).collect();
        JoinRequest {
            experiment: self.exp.clone(),
            generation: random_generation(),
            scripts,
            time_offset_s,
            segment,
        }
    }

    /// A script added to the run (`add_script`), kept for a resume.
    pub fn added(&self, row: &ScriptRow) {
        self.run_scripts.lock().unwrap().insert(row.name.clone(), row.clone());
    }

    /// `join`, a first start (`run` with no chunks), then `activate` switched
    /// on (as the user would; the join switches nothing on).
    pub fn join_and_run(&self, c: &Reactor, scripts: Vec<ScriptRow>, activate: &[&str]) -> u64 {
        let req = self.join_request(scripts);
        let generation = req.generation;
        c.join(req).unwrap();
        c.run(RunRequest { experiment: self.exp.folder.clone(), generation, chunks: 0, experiment_id: self.exp_id }).unwrap();
        self.settle();
        for a in activate {
            c.activate_script(a).unwrap();
        }
        self.settle();
        generation
    }

    /// What the manager will do after a restart of the reactor (WP13b3):
    /// joins with the stored configuration and sends the stored state of
    /// the device (`state` rows but `status/`, then changed by `edit`) in
    /// chunks of at most `chunk_bytes` (encoded entries), then `run`.
    pub fn resume_with(
        &self,
        c: &Reactor,
        chunk_bytes: usize,
        edit: impl FnOnce(&mut BTreeMap<String, PlainValue>),
    ) -> u64 {
        let mut state = db_state(self);
        state.retain(|k, _| !k.starts_with("status/"));
        edit(&mut state);
        let scripts = self.run_scripts.lock().unwrap().values().cloned().collect();
        let generation = resume_stored(c, self.exp.clone(), scripts, state, chunk_bytes);
        self.settle();
        generation
    }

    /// [`resume_with`](Self::resume_with) in chunks as large as a message allows.
    pub fn resume(&self, c: &Reactor) -> u64 {
        self.resume_with(c, usize::MAX, |_| {})
    }

    /// `stop` with the reactor's current experiment and generation; its
    /// report (empty if it ran nothing).
    pub fn leave(&self, c: &Reactor) -> chibio_api::control::StopReport {
        let l = c.lifecycle_state().unwrap();
        match (l.experiment, l.generation) {
            (Some(e), Some(g)) => self.drive(|| c.stop(&e, g).unwrap()),
            _ => Default::default(),
        }
    }

    /// The datalogger's data-stream socket.
    pub fn link(&self) -> std::path::PathBuf {
        socket_path(&self.sock_dir)
    }

    /// `flush` on the datalogger: everything sent so far is committed.
    pub fn flush(&self) {
        DataloggerClient::new(ext_socket_path(&self.sock_dir), "test").flush(false).unwrap();
    }

    /// The datalogger dies and a new one starts (nothing it held is
    /// committed).
    pub fn restart_datalogger(&mut self) {
        self.server.take().unwrap().shutdown();
        self.ds.shutdown_committer();
        let (ds, server) = serve_datalogger(&self.clock, self.dir.path(), &self.sock_dir, &self.exp.folder);
        self.ds = ds;
        self.server = Some(server);
    }

    pub fn config(&self) -> ReactorConfig {
        let mut cfg = ReactorConfig::new(self.id.clone());
        cfg.poll_interval = self.poll;
        cfg.reconnects = self.reconnects.clone();
        cfg
    }

    /// A new reactor (`idle`, as at process start).
    pub fn reactor(&self) -> Arc<Reactor> {
        let c = Reactor::new(self.config(), self.clock.clone(), self.hal.clone(), self.link()).unwrap();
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

    /// Simulates a crash: drops the reactor without a shutdown.
    pub fn crash(&self, c: Arc<Reactor>) {
        assert_eq!(Arc::strong_count(&c), 1);
        self.drive(move || drop(c));
    }

    /// Clean shutdown (SIGTERM path).
    pub fn shutdown(&self, c: Arc<Reactor>) {
        self.drive(move || {
            c.shutdown();
            drop(c)
        });
    }

    /// Every script off (the reactor stays running).
    pub fn stop(&self, c: &Reactor) {
        self.drive(|| {
            c.deactivate_all().unwrap();
            c.host().join_inactive();
        });
    }

    /// Joins and runs (unless running already) and switches the named
    /// scripts on.
    pub fn start(&self, c: &Reactor, scripts: &[(&str, &str)]) {
        if c.lifecycle_state().unwrap().phase == LifecyclePhase::Idle {
            self.join_and_run(c, self.scripts(scripts), &[]);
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
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
        self.ds.shutdown_committer();
    }
}

/// A datalogger on `clock` with `folder` open, served on `sock_dir`.
fn serve_datalogger(
    clock: &Arc<VirtualClock>,
    root: &std::path::Path,
    sock_dir: &std::path::Path,
    folder: &str,
) -> (Arc<Datalogger>, chibio_cq::Server) {
    let ds = Datalogger::new(clock.clone(), DataloggerConfig::new(root));
    ds.open_experiment(folder).unwrap();
    ds.spawn_committer().unwrap();
    let server = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(sock_dir), ds.clone()).unwrap();
    (ds, server)
}

/// Every record of the rig's device in the database, after the datalogger
/// committed everything sent so far.
pub(super) fn db_records(rig: &Rig) -> Vec<Record> {
    rig.flush();
    chibio_store_read::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
        .unwrap()
        .records(&rig.id, 0, None)
        .unwrap()
}

/// The stored state of the rig's device, key → value.
/// The device's live state on the datalogger's board (also while idle,
/// when nothing is written to the database).
pub(super) fn live_state(rig: &Rig) -> BTreeMap<String, chibio_api::stream::PlainValue> {
    rig.flush();
    // (Nulls left out, as before stage 2 of docs/datasink.md.)
    rig.ds.inspect(|b| b.state_of(&Some(rig.id.clone()))).into_iter().filter_map(|(k, v)| Some((k, v?))).collect()
}

pub(super) fn db_state(rig: &Rig) -> BTreeMap<String, chibio_api::stream::PlainValue> {
    rig.flush();
    chibio_store_read::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
        .unwrap()
        .state(&rig.id)
        .unwrap()
        .into_iter()
        .filter_map(|e| Some((e.key, e.value?)))
        .collect()
}


/// The failed handler runs in a rig's log: (script, message).
pub(super) fn failures(rig: &Rig) -> Vec<(String, String)> {
    rig.logs
        .all()
        .into_iter()
        .filter(|r| r.target == crate::runtime::FAILURE_TARGET)
        .map(|r| (r.field("script").unwrap_or_default().to_string(), r.message))
        .collect()
}

/// The scripts' warnings and error logs in a rig's log: (script, message).
pub(super) fn script_warnings(rig: &Rig) -> Vec<(String, String)> {
    rig.logs
        .all()
        .into_iter()
        .filter(|r| r.target == chibio_script::LOG_TARGET && r.level <= tracing::Level::WARN)
        .map(|r| (r.field("script").unwrap_or_default().to_string(), r.message))
        .collect()
}

/// Every record of the run, once every owner checkpointed what it holds
/// (the adapters thread checkpoints at most once a second).
pub(super) fn all_records(rig: &Rig, _c: &Reactor) -> Vec<Record> {
    rig.run_for(1.1);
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

/// The history rows (samples) of the run.
pub(super) fn samples(recs: &[Record]) -> Vec<&Record> {
    recs.iter().filter(|r| matches!(r.body, RecordBody::Sample { .. })).collect()
}

/// The newest value of the `record` variable `key` up to each history
/// row (filled forward), as (`t_exp`, value).
pub(super) fn history(recs: &[Record], key: &str) -> Vec<(f64, Value)> {
    let mut out = Vec::new();
    for r in recs {
        if let RecordBody::Sample { values } = &r.body
            && let Some(v) = values.get(key)
        {
            out.push((r.t_exp, v.clone()));
        }
    }
    out
}

/// `seq` strictly increasing.
pub(super) fn assert_gaps_marked(recs: &[Record]) {
    for w in recs.windows(2) {
        assert!(w[1].seq > w[0].seq, "disorder between {:?} and {:?}", w[0], w[1]);
    }
}

pub(super) fn running(c: &Reactor) -> bool {
    c.status().unwrap().run_state == RunState::Running
}


/// The offset and segment of the experiment's newest `time_base` row (the
/// rigs don't reboot: this boot's), as the manager sends them with `join`.
/// The experiment's id (what its `run` carries).
pub(super) fn experiment_id(experiment: &chibio_api::control::ExperimentRef) -> chibio_api::ids::ExperimentId {
    let db = chibio_datalogger::db::db_path(std::path::Path::new(&experiment.path));
    chibio_store_read::DbReader::open(&db).unwrap().experiment().unwrap().id
}

pub(super) fn boot_time(experiment: &chibio_api::control::ExperimentRef) -> (f64, u32) {
    let db = chibio_datalogger::db::db_path(std::path::Path::new(&experiment.path));
    let tb = chibio_store_read::DbReader::open(&db).unwrap().time_base().unwrap();
    let row = tb.last().expect("a time base row");
    (row.offset(), row.segment)
}

/// The manager's resume of a restarted reactor (design.md 7.10), as the
/// rigs need it: `join` with the run's `scripts` (the manager keeps
/// them), the state in `resume` chunks, `run`. Returns the generation.
pub(super) fn resume_stored(
    ctl: &Reactor,
    experiment: chibio_api::control::ExperimentRef,
    scripts: Vec<ScriptRow>,
    state: BTreeMap<String, PlainValue>,
    max_chunk: usize,
) -> u64 {
    let time = boot_time(&experiment);
    resume_stored_at(ctl, experiment, scripts, state, max_chunk, time)
}

/// The same with the time base row's offset and segment given.
pub(super) fn resume_stored_at(
    ctl: &Reactor,
    experiment: chibio_api::control::ExperimentRef,
    scripts: Vec<ScriptRow>,
    state: BTreeMap<String, PlainValue>,
    max_chunk: usize,
    (time_offset_s, segment): (f64, u32),
) -> u64 {
    use chibio_api::control::{JoinRequest, ReactorControl, RunRequest};
    let folder = experiment.folder.clone();
    let folder_ref = experiment.clone();
    let generation = random_generation();
    let req = JoinRequest { experiment, generation, scripts, time_offset_s, segment };
    ReactorControl::join(ctl, req).unwrap();
    let entries = state.into_iter().map(|(k, v)| Entry::set(k, v)).collect();
    let chunks = chibio_cq::batch::resume_chunks(&folder, generation, entries, max_chunk).unwrap();
    let n = chunks.len() as u32;
    for c in chunks {
        ReactorControl::resume(ctl, c).unwrap();
    }
    let experiment_id = experiment_id(&folder_ref);
    ReactorControl::run(ctl, RunRequest { experiment: folder, generation, chunks: n, experiment_id }).unwrap();
    generation
}
