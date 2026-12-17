//! The experiment lifecycle in the manager (proposal 6.2, 6.4; WP13b3):
//! fake reactors with the lifecycle's state machine, a fake supervisor and
//! the real datalogger in this process.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::ids::*;
use chibio_api::vars::*;
use chibio_api::stream::{CheckpointArgs, Entry, PlainValue, keys};
use chibio_api::time::ClockTrust;
use chibio_clock::{Clock, SystemClock};
use chibio_cq::services::datalogger::{self as dl_wire, Batch, DataStream, DataStreamOptions, DataloggerClient};
use chibio_cq::services::reactor as reactor_wire;
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_manager::server::Manager;
use chibio_manager::lifecycle::Timing;
use common::*;

const WAIT: Duration = Duration::from_secs(10);

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < WAIT, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// A reactor's lifecycle

#[derive(Default)]
struct St {
    phase: Option<LifecyclePhase>,
    experiment: Option<String>,
    generation: Option<u64>,
    joins: Vec<JoinRequest>,
    chunks: Vec<ResumeChunk>,
    runs: Vec<RunRequest>,
    stops: u32,
    /// Where a first start commits its state (the datalogger's sockets)
    /// and the device; `None`: the commit is lost (a crash before it).
    commit_to: Option<(std::path::PathBuf, DeviceId)>,
    fail_stop: bool,
}

/// The lifecycle state machine of a reactor (8): `join` from `Idle`,
/// `resume` and `run` in `Loaded`, `stop` of the current generation.
#[derive(Clone, Default)]
struct LcReactor(Arc<Mutex<St>>);

impl LcReactor {
    fn st(&self) -> std::sync::MutexGuard<'_, St> {
        self.0.lock().unwrap()
    }
    /// The process died and a new one started: idle.
    fn restart(&self) {
        let mut s = self.st();
        (s.phase, s.experiment, s.generation) = (None, None, None);
    }
    fn phase(&self) -> LifecyclePhase {
        self.st().phase.unwrap_or(LifecyclePhase::Idle)
    }
}

fn no<T>() -> ControlResult<T> {
    Err(ControlError::Internal { message: "not in this fake".into() })
}

impl ReactorControl for LcReactor {
    fn ping(&self) -> ControlResult<PingInfo> {
        Ok(ping_info())
    }
    fn set_value(&self, _: &str, _: PlainValue) -> ControlResult<PlainValue> {
        no()
    }
    fn manual_set(&self, _: &ManualSession, _: &VarName, _: Value) -> ControlResult<Value> {
        no()
    }
    fn release_manual(&self, _: &ManualSession, _: &str) -> ControlResult<()> {
        no()
    }
    fn manual_keepalive(&self, _: &ManualSession) -> ControlResult<Vec<String>> {
        no()
    }
    fn lifecycle_state(&self) -> ControlResult<LifecycleState> {
        let s = self.st();
        Ok(LifecycleState { phase: s.phase.unwrap_or(LifecyclePhase::Idle), experiment: s.experiment.clone(), generation: s.generation })
    }
    fn join(&self, request: JoinRequest) -> ControlResult<()> {
        let mut s = self.st();
        if s.phase.is_some_and(|p| p != LifecyclePhase::Idle) {
            return Err(ControlError::InvalidState { message: "not idle".into() });
        }
        s.phase = Some(LifecyclePhase::Loaded);
        s.experiment = Some(request.experiment.folder.clone());
        s.generation = Some(request.generation);
        s.joins.push(request);
        Ok(())
    }
    fn resume(&self, chunk: ResumeChunk) -> ControlResult<()> {
        let mut s = self.st();
        if s.phase != Some(LifecyclePhase::Loaded) || s.generation != Some(chunk.generation) {
            return Err(ControlError::InvalidState { message: "not loaded".into() });
        }
        s.chunks.push(chunk);
        Ok(())
    }
    fn run(&self, request: RunRequest) -> ControlResult<()> {
        let mut s = self.st();
        if s.phase != Some(LifecyclePhase::Loaded) || s.generation != Some(request.generation) {
            return Err(ControlError::InvalidState { message: "not loaded".into() });
        }
        s.phase = Some(LifecyclePhase::Running);
        // A first start commits the run keys with `run/joined`, as the
        // reactor does once the scripts' check and enabled ran.
        if request.chunks == 0 {
            if let Some((dir, d)) = s.commit_to.clone() {
                let j = s.joins.last().unwrap().clone();
                send_state(&dir, &d, &request.experiment, request.generation, config_entries(&j));
            }
        }
        s.runs.push(request);
        Ok(())
    }
    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<()> {
        let mut s = self.st();
        if s.fail_stop {
            return Err(ControlError::Internal { message: "stop failed".into() });
        }
        if s.experiment.as_deref() != Some(experiment) || s.generation != Some(generation) {
            return Err(ControlError::InvalidState { message: "another run".into() });
        }
        (s.phase, s.experiment, s.generation) = (None, None, None);
        s.stops += 1;
        Ok(())
    }
    fn activate_script(&self, _: &str) -> ControlResult<()> {
        no()
    }
    fn deactivate_script(&self, _: &str) -> ControlResult<()> {
        no()
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        no()
    }
    fn measure(&self, _: MeasureRequest) -> ControlResult<MeasureResult> {
        no()
    }
}

// ---------------------------------------------------------------------------
// The rig

struct Rig {
    h: Harness,
    sup: FakeSupervisor,
    _sup_srv: chibio_cq::Server,
    reactors: BTreeMap<DeviceId, LcReactor>,
    _reactor_srvs: Vec<chibio_cq::Server>,
    dl: Option<(Arc<Datalogger>, chibio_cq::Server)>,
    manager: Option<Manager>,
}

fn timing() -> Timing {
    Timing {
        backoff_initial: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        flush_retry: Duration::from_millis(50),
        open_retry: Duration::from_millis(50),
        call: Duration::from_secs(2),
    }
}

impl Rig {
    fn new() -> Rig {
        let h = Harness::new();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std");
        copy_dir(&repo, &h.data.path().join("scripts/std"));
        let sup = FakeSupervisor::new();
        *sup.trust.lock().unwrap() = Some(ClockTrust::Synced);
        let sup_srv = h.start_supervisor(&sup);
        let mut reactors = BTreeMap::new();
        let mut srvs = Vec::new();
        for d in [m0(), m2()] {
            let r = LcReactor::default();
            r.st().commit_to = Some((h.dir.path().to_path_buf(), d.clone()));
            let b = reactor_wire::server_builder().ext_listener(reactor_wire::ext_socket_path(h.dir.path(), &d));
            srvs.push(reactor_wire::serve(b, Arc::new(reactor_wire::SyncReactor::new(Arc::new(r.clone())))).unwrap());
            reactors.insert(d, r);
        }
        // A failing stop at the end: the supervisor restarts the reactor.
        let rs = reactors.clone();
        *sup.on_restart.lock().unwrap() = Some(Box::new(move |d: &DeviceId| {
            if let Some(r) = rs.get(d) {
                r.st().fail_stop = false;
                r.restart();
            }
        }));
        let mut rig = Rig { h, sup, _sup_srv: sup_srv, reactors, _reactor_srvs: srvs, dl: None, manager: None };
        rig.start_datalogger();
        rig
    }

    fn r(&self, d: &DeviceId) -> &LcReactor {
        &self.reactors[d]
    }

    fn start_datalogger(&mut self) {
        let ds = Datalogger::new(SystemClock::shared(), DataloggerConfig::new(self.h.data.path()));
        // (At its start it opens the pointer's experiment, as the binary does.)
        if let Some(f) = self.store().current_folder().unwrap() {
            ds.open_experiment(&f).unwrap();
        }
        ds.spawn_committer().unwrap();
        let srv = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(self.h.dir.path()), ds.clone()).unwrap();
        self.dl = Some((ds, srv));
    }

    fn stop_datalogger(&mut self) {
        let (ds, srv) = self.dl.take().unwrap();
        srv.shutdown();
        ds.shutdown_committer();
    }

    fn start_manager(&mut self, boot_id: Option<&str>) {
        let mut cfg = self.h.config();
        cfg.local.timing = timing();
        cfg.local.boot_id = boot_id.map(str::to_string);
        self.manager = Some(Manager::start(cfg).unwrap());
    }

    fn stop_manager(&mut self) {
        drop(self.manager.take());
    }

    fn store(&self) -> chibio_manager::storage::ExperimentStore {
        chibio_manager::storage::ExperimentStore::new(
            chibio_manager::storage::Layout::new(self.h.data.path()),
            chibio_manager::storage::Io::new(),
            SystemClock::shared(),
        )
    }

    fn c(&self) -> chibio_manager::api::ControlClient {
        self.h.control()
    }

    fn present(&self, d: &DeviceId) {
        self.h.notify(d, chibio_api::control::Presence::Present);
    }

    fn create(&self, members: &[DeviceId]) -> ExperimentInfo {
        self.c()
            .create_experiment(CreateExperiment {
                name: "lifecycle".into(),
                confirm_time: None,
                default_config: None,
                members: members.iter().map(member).collect(),
            })
            .unwrap()
    }

    /// What a reactor in `folder` sent last: its run keys, `entries`, and
    /// a commit checkpoint; then its process dies (the connection ends).
    /// The supervisor's `system/time`: whether the datalogger's rows are
    /// tentative from now on. The stream stays connected.
    fn system_time(&self, trusted: bool) -> DataStream {
        let mut o = DataStreamOptions::new(dl_wire::socket_path(self.h.dir.path()), "supervisor", false);
        o.connect_interval = Duration::ZERO;
        let s = DataStream::new(o);
        let v = PlainValue::Map([("trusted".to_string(), PlainValue::Bool(trusted))].into());
        s.send("time", Batch::default(), &mut || vec![Entry::set("system/time", v.clone()).at(1)]);
        DataloggerClient::new(dl_wire::ext_socket_path(self.h.dir.path()), "test").flush().unwrap();
        s
    }

    fn reactor_sent(&self, d: &DeviceId, folder: &str, generation: u64, entries: Vec<Entry>) {
        send_state(self.h.dir.path(), d, folder, generation, entries);
    }
}

/// What a reactor in `folder` sends: its run keys (with `run/joined`: it
/// joined), `entries`, and a commit checkpoint; then its connection ends.
fn send_state(dir: &Path, d: &DeviceId, folder: &str, generation: u64, entries: Vec<Entry>) {
    let mut o = DataStreamOptions::new(dl_wire::socket_path(dir), format!("reactor-{d}"), true);
    o.connect_interval = Duration::ZERO;
    let s = DataStream::new(o);
    let clock = SystemClock;
    let tb = PlainValue::Map(
        [
            ("exp".to_string(), PlainValue::Float(100.0)),
            ("mono_ns".to_string(), PlainValue::Int(clock.mono_ns())),
            ("boot_id".to_string(), PlainValue::from(chibio_clock::boot_id())),
        ]
        .into(),
    );
    let mut full = vec![
        Entry::set(keys::RUN_EXPERIMENT, folder.to_string()).at(1),
        Entry::set(keys::RUN_GENERATION, generation as i64).at(2),
        Entry::set(keys::RUN_TIME_BASE, tb).at(3),
        Entry::set(keys::RUN_JOINED, true).at(4),
    ];
    full.extend(entries.into_iter().enumerate().map(|(i, e)| e.at(10 + i as u64)));
    let b = Batch { checkpoint: Some(CheckpointArgs { commit: true, sync: false }), ..Batch::default() };
    s.send("coordinator", b, &mut || full.clone());
    // The datalogger may be down (a test stops it): then nothing is stored.
    let _ = DataloggerClient::new(dl_wire::ext_socket_path(dir), "test").flush();
}

fn member(d: &DeviceId) -> MemberSpec {
    MemberSpec {
        device: d.clone(),
        scripts: vec![ScriptSpec { name: "thermostat".into(), path: "std/thermostat.rhai".into() }],
        activate: vec!["thermostat".into()],
    }
}

/// The `run/config` keys of a join's scripts.
fn config_entries(j: &JoinRequest) -> Vec<Entry> {
    j.scripts
        .iter()
        .map(|s| {
            let m = [
                ("path".to_string(), PlainValue::from(s.path.as_str())),
                ("sha256".to_string(), PlainValue::from(s.sha256.as_str())),
            ];
            Entry::set(keys::run_config(&s.name), PlainValue::Map(m.into()))
        })
        .collect()
}

fn resumed(r: &LcReactor) -> BTreeMap<String, PlainValue> {
    r.st().chunks.iter().flat_map(|c| c.entries.iter().map(|e| (e.key.clone(), e.value.clone().unwrap()))).collect()
}

// ---------------------------------------------------------------------------

/// A first start, `add_device`, a reactor killed after a commit checkpoint
/// (resumes the stored state), killed mid-resume (`Loaded`: stop and a fresh
/// join), a running reactor left alone, the end with a failing stop.
#[test]
fn joins_resumes_and_the_end() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let (r0, r2) = (rig.r(&m0()).clone(), rig.r(&m2()).clone());
    rig.present(&m0());
    rig.present(&m2());
    let e = rig.create(&[m0()]);
    let folder = e.file.folder.clone();
    assert_eq!(e.file.devices, vec![m0()]);
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
    {
        let s = r0.st();
        assert_eq!(s.joins.len(), 1);
        assert_eq!(s.joins[0].activate, vec!["thermostat".to_string()]);
        assert_eq!(s.joins[0].scripts[0].path, "std/thermostat.rhai");
        assert_eq!(s.runs[0].chunks, 0);
    }
    assert_eq!(r2.phase(), LifecyclePhase::Idle, "not a member");
    // A second experiment is refused while this one runs.
    assert!(matches!(
        rig.c().create_experiment(CreateExperiment { name: "x".into(), confirm_time: None, default_config: None, members: vec![] }),
        Err(ControlError::ExperimentActive { .. })
    ));

    // add_device: a member is refused; a new device joins (first start).
    assert!(matches!(rig.c().add_device(member(&m0())), Err(ControlError::InvalidState { .. })));
    rig.c().add_device(member(&m2())).unwrap();
    wait_for("M2's first start", || r2.phase() == LifecyclePhase::Running);
    let mut devices = rig.c().current_experiment().unwrap().unwrap().file.devices;
    devices.sort();
    assert_eq!(devices, {
        let mut v = vec![m0(), m2()];
        v.sort();
        v
    });

    // M0 killed right after a commit checkpoint with a change: the new
    // process resumes exactly that state.
    let join0 = r0.st().joins[0].clone();
    let mut entries = config_entries(&join0);
    entries.push(Entry::set("var/thermostat.target", 33.5));
    rig.reactor_sent(&m0(), &folder, join0.generation, entries);
    r0.restart();
    rig.present(&m0());
    wait_for("M0 resumed", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 2);
    {
        let s = r0.st();
        let j = &s.joins[1];
        assert_ne!(j.generation, join0.generation, "a new generation");
        assert_eq!(j.scripts, join0.scripts, "the stored scripts");
        assert!(j.activate.is_empty());
        assert_eq!(s.runs[1].chunks as usize, s.chunks.len());
        assert!(s.chunks.iter().all(|c| c.generation == j.generation && c.experiment == folder));
    }
    let st = resumed(&r0);
    assert_eq!(st.get("var/thermostat.target"), Some(&PlainValue::Float(33.5)), "{st:?}");
    assert!(!st.contains_key(keys::RUN_CONTINUE_EXP), "same boot: no continue_exp");

    // M2 killed mid-resume (its new process loaded, not running) while the
    // manager is down: at the manager's start it gets stop + a fresh join;
    // M0 (running) is left alone.
    rig.stop_manager();
    {
        let mut s = r2.st();
        s.phase = Some(LifecyclePhase::Loaded);
        s.generation = Some(99);
    }
    let joins0 = r0.st().joins.len();
    rig.start_manager(None);
    rig.present(&m0());
    rig.present(&m2());
    wait_for("M2 stopped and joined again", || r2.phase() == LifecyclePhase::Running && r2.st().stops == 1);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r0.st().joins.len(), joins0, "a running reactor is left alone");
    assert_eq!(r0.phase(), LifecyclePhase::Running);

    // The end: M2's stop fails → restart_reactor; the end completes.
    r2.st().fail_stop = true;
    let ended = rig.c().end_experiment().unwrap();
    assert!(ended.file.ended.is_some() && ended.file.ending.is_some());
    assert!(rig.sup.beh.calls().contains(&format!("restart_reactor {}", m2())));
    assert_eq!((r0.phase(), r2.phase()), (LifecyclePhase::Idle, LifecyclePhase::Idle));
    assert!(rig.c().current_experiment().unwrap().is_none());
    let list = rig.c().experiments().unwrap();
    assert_eq!(list[0].condition, ExperimentCondition::Complete);
    // A presence notice after the end joins nothing.
    rig.present(&m0());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r0.phase(), LifecyclePhase::Idle);
    // The stored state has the final commit.
    let r = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap();
    assert!(r.state_commit(&m0()).unwrap().is_some());
    rig.stop_manager();
}

/// A resume with another boot ID continues the experiment time: the last
/// committed `t_exp` plus the wall-clock downtime while the clock is
/// trusted, plus 0 while it is not.
#[test]
fn a_resume_after_a_reboot_continues_the_experiment_time() {
    // (the supervisor's trust now, the trust at the commit, + downtime?)
    for (trust, committed_trusted, plus_downtime) in [
        (ClockTrust::Synced, true, true),
        (ClockTrust::Synced, false, false),
        (ClockTrust::Unconfirmed, true, false),
    ] {
        let mut rig = Rig::new();
        rig.start_manager(Some("another-boot"));
        let r0 = rig.r(&m0()).clone();
        rig.present(&m0());
        let e = rig.create(&[m0()]);
        wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
        let j = r0.st().joins[0].clone();
        let _sys = rig.system_time(committed_trusted);
        rig.reactor_sent(&m0(), &e.file.folder, j.generation, config_entries(&j));
        let read = || chibio_store_read::DbReader::open(Path::new(&e.db_path)).unwrap().state_commit(&m0()).unwrap();
        wait_for("the state's commit", || read().is_some());
        let commit = read().unwrap();
        let t_exp = commit.t_exp.expect("t_exp of the commit");
        assert_eq!(commit.t_tentative, !committed_trusted);
        std::thread::sleep(Duration::from_millis(300));
        *rig.sup.trust.lock().unwrap() = Some(trust);
        r0.restart();
        rig.present(&m0());
        wait_for("M0 resumed", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 2);
        let PlainValue::Float(cont) = resumed(&r0)[keys::RUN_CONTINUE_EXP] else { panic!("continue_exp") };
        if plus_downtime {
            assert!(cont >= t_exp + 0.25 && cont < t_exp + 5.0, "{cont} vs {t_exp}");
        } else {
            assert_eq!(cont, t_exp);
        }
        rig.stop_manager();
    }
}

/// The datalogger down: the join's flush is retried with back-off (shown
/// in the join status) and the reactor stays idle; the end retries its
/// flush and, still failing at its deadline, leaves the experiment
/// half-ended, which ending it again completes. `run` and `stop` work
/// without the datalogger.
#[test]
fn the_datalogger_down_at_a_join_and_at_the_end() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let e = rig.create(&[m0()]);
    let folder = e.file.folder.clone();
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);

    rig.stop_datalogger();
    r0.restart();
    rig.present(&m0());
    let lc = rig.manager.as_ref().unwrap().lifecycle().clone();
    wait_for("the join retried with back-off", || {
        lc.join_status().get(&m0()).is_some_and(|s| s.failures >= 2 && s.backoff.is_some())
    });
    let s = lc.join_status()[&m0()].clone();
    assert!(s.last_failure.as_deref().is_some_and(|f| f.contains("flush")), "{s:?}");
    assert_eq!(r0.phase(), LifecyclePhase::Idle, "nothing joined without the stored state");
    rig.start_datalogger();
    wait_for("M0 joined once the datalogger is back", || r0.phase() == LifecyclePhase::Running);
    assert_eq!(lc.join_status()[&m0()].failures, 0);

    // The end with the datalogger down past its deadline: half-ended.
    rig.stop_datalogger();
    let t0 = Instant::now();
    let err = rig.c().with_deadline(Duration::from_millis(1500)).end_experiment().unwrap_err();
    assert!(matches!(&err, ControlError::Unavailable { message } if message.contains("half-ended")), "{err:?}");
    assert!(t0.elapsed() >= Duration::from_millis(1000), "retried until the deadline");
    assert_eq!(r0.phase(), LifecyclePhase::Idle, "stopped without the datalogger");
    let list = rig.c().experiments().unwrap();
    let x = list.iter().find(|x| x.info.file.folder == folder).unwrap();
    assert_eq!(x.condition, ExperimentCondition::HalfEnded);
    // No join into a half-ended experiment.
    rig.present(&m0());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r0.phase(), LifecyclePhase::Idle);
    // Still current: it can't be deleted.
    assert!(matches!(rig.c().delete_experiment(folder.clone()), Err(ControlError::InvalidState { .. })));
    // The datalogger back after a while: the flush is retried each interval.
    let c = rig.c();
    let t = std::thread::spawn(move || c.end_experiment());
    std::thread::sleep(Duration::from_millis(300));
    rig.start_datalogger();
    let done = t.join().unwrap().unwrap();
    assert!(done.file.ended.is_some());
    assert!(rig.c().current_experiment().unwrap().is_none());
    assert_eq!(rig.c().experiments().unwrap()[0].condition, ExperimentCondition::Complete);
    rig.stop_manager();
}

/// The manager killed after each step of the creation and of the end: the
/// next start finds the experiment's condition and joins nothing into a
/// half-ended one; delete removes a half-created one, ending again
/// completes a half-ended one.
#[test]
fn interrupted_creation_and_end_are_found_and_cleaned_up() {
    let mut rig = Rig::new();
    let store = rig.store();
    let lib = chibio_script::library::ScriptLibrary::new(rig.h.data.path().join("scripts"));
    let now = SystemClock.wall();
    let new = |name: &str| {
        let mut n = chibio_manager::storage::NewExperiment::named(name, now, ClockTrust::Synced);
        n.members = vec![member(&m0())];
        n
    };
    // Killed in the folder's creation: a temporary folder.
    std::fs::create_dir_all(rig.h.data.path().join("experiments/2026-01-01T00-00-00_t.tmp")).unwrap();
    // Killed after the rename, before the pointer: half-created.
    let half = store.create_experiment(&new("half"), lib.roots(), &|r, p| lib.describe(r, p)).unwrap();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let list = rig.c().experiments().unwrap();
    let cond = |list: &[ExperimentEntry], f: &str| list.iter().find(|x| x.info.file.folder == f).map(|x| x.condition);
    assert_eq!(cond(&list, &half.folder), Some(ExperimentCondition::HalfCreated));
    assert_eq!(cond(&list, "2026-01-01T00-00-00_t.tmp"), Some(ExperimentCondition::HalfCreated));
    assert!(rig.c().current_experiment().unwrap().is_none());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r0.phase(), LifecyclePhase::Idle, "nothing joined");
    // Both are deleted.
    rig.c().delete_experiment("2026-01-01T00-00-00_t.tmp".into()).unwrap();
    rig.c().delete_experiment(half.folder.clone()).unwrap();
    let list = rig.c().experiments().unwrap();
    assert!(cond(&list, &half.folder).is_none() && cond(&list, "2026-01-01T00-00-00_t.tmp").is_none(), "{list:?}");
    let e = rig.create(&[m0()]);
    let folder = e.file.folder.clone();
    wait_for("M0 joined", || r0.phase() == LifecyclePhase::Running);

    // Killed after the ending mark (the stop already done): half-ended at
    // the next start; nothing joins.
    rig.stop_manager();
    store.set_ending(&folder, SystemClock.wall()).unwrap();
    r0.restart();
    rig.start_manager(None);
    rig.present(&m0());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r0.phase(), LifecyclePhase::Idle, "no join into a half-ended experiment");
    let list = rig.c().experiments().unwrap();
    assert_eq!(cond(&list, &folder), Some(ExperimentCondition::HalfEnded));
    rig.c().end_experiment().unwrap();
    assert!(rig.c().current_experiment().unwrap().is_none());

    // Killed after `end` was written, before the pointer was cleared:
    // half-ended too; finish clears the pointer.
    let e2 = store.create_experiment(&new("second"), lib.roots(), &|r, p| lib.describe(r, p)).unwrap();
    store.set_current(&e2.folder, SystemClock.wall()).unwrap();
    store.set_ending(&e2.folder, SystemClock.wall()).unwrap();
    store.end_experiment(&e2.folder, SystemClock.wall()).unwrap();
    rig.stop_manager();
    rig.start_manager(None);
    let list = rig.c().experiments().unwrap();
    assert_eq!(cond(&list, &e2.folder), Some(ExperimentCondition::HalfEnded));
    rig.c().end_experiment().unwrap();
    assert_eq!(cond(&rig.c().experiments().unwrap(), &e2.folder), Some(ExperimentCondition::Complete));
    // Deleting: any but the current one.
    rig.c().delete_experiment(e2.folder.clone()).unwrap();
    assert_eq!(cond(&rig.c().experiments().unwrap(), &e2.folder), None);
    rig.stop_manager();
}

/// A first start counts once it is committed: a reactor whose join's
/// commit is lost (it crashed before it) is restarted through the
/// supervisor and joined again as a first start.
#[test]
fn a_join_whose_commit_is_lost_is_made_again() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    let commit_to = r0.st().commit_to.take();
    rig.present(&m0());
    rig.create(&[m0()]);
    let restarted = format!("restart_reactor {}", m0());
    wait_for("the reactor restarted", || rig.sup.beh.calls().contains(&restarted));
    r0.st().commit_to = commit_to;
    wait_for("joined again", || r0.phase() == LifecyclePhase::Running && rig.r(&m0()).st().runs.len() >= 2);
    std::thread::sleep(Duration::from_millis(300));
    let s = r0.st();
    assert_eq!(s.phase, Some(LifecyclePhase::Running));
    assert!(s.runs.iter().all(|r| r.chunks == 0), "every join is a first start");
    assert!(s.joins.iter().all(|j| j.activate == vec!["thermostat".to_string()]));
    drop(s);
    let lc = rig.manager.as_ref().unwrap().lifecycle().clone();
    assert_eq!(lc.join_status()[&m0()].failures, 0);
    rig.stop_manager();
}

/// The datalogger down at a create: the create fails and leaves no current
/// experiment, only a half-created folder to delete.
#[test]
fn a_create_fails_when_the_datalogger_cannot_open_the_experiment() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    rig.stop_datalogger();
    let err = rig
        .c()
        .create_experiment(CreateExperiment { name: "x".into(), confirm_time: None, default_config: None, members: vec![member(&m0())] })
        .unwrap_err();
    assert!(matches!(err, ControlError::Unavailable { .. }), "{err:?}");
    assert!(rig.c().current_experiment().unwrap().is_none());
    assert!(rig.store().current_folder().unwrap().is_none(), "the pointer is cleared");
    let list = rig.c().experiments().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].condition, ExperimentCondition::HalfCreated);
    rig.c().delete_experiment(list[0].info.file.folder.clone()).unwrap();
    rig.start_datalogger();
    rig.create(&[]);
    rig.stop_manager();
}

/// The end stops every member, also one the manager doesn't see as present
/// (it still runs the experiment).
#[test]
fn the_end_stops_members_that_are_not_present() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r2 = rig.r(&m2()).clone();
    let e = rig.create(&[m0(), m2()]);
    {
        let mut s = r2.st();
        s.phase = Some(LifecyclePhase::Running);
        s.experiment = Some(e.file.folder.clone());
        s.generation = Some(5);
    }
    rig.c().end_experiment().unwrap();
    assert_eq!(r2.st().stops, 1);
    assert_eq!(r2.phase(), LifecyclePhase::Idle);
    rig.stop_manager();
}

/// A member whose reactor isn't there at the create joins, as a first
/// start, when its reactor appears (proposal 13, WP13b3).
#[test]
fn a_late_member_joins_as_a_first_start_when_its_reactor_appears() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let (r0, r2) = (rig.r(&m0()).clone(), rig.r(&m2()).clone());
    rig.present(&m0());
    rig.create(&[m0(), m2()]);
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
    assert_eq!(r2.phase(), LifecyclePhase::Idle, "not there yet");
    rig.present(&m2());
    wait_for("M2's first start", || r2.phase() == LifecyclePhase::Running);
    {
        let s = r2.st();
        assert_eq!(s.joins.len(), 1);
        assert_eq!(s.runs.len(), 1);
        assert_eq!(s.runs[0].chunks, 0, "a first start");
    }
    rig.stop_manager();
}

/// The manager killed in a create after the pointer was set, before the
/// datalogger opened the experiment: its next start opens it there, and
/// the members join (proposal 13, WP13b3).
#[test]
fn a_create_cut_before_open_experiment_is_completed_at_the_next_start() {
    let mut rig = Rig::new();
    let store = rig.store();
    let lib = chibio_script::library::ScriptLibrary::new(rig.h.data.path().join("scripts"));
    let mut n = chibio_manager::storage::NewExperiment::named("cut", SystemClock.wall(), ClockTrust::Synced);
    n.members = vec![member(&m0())];
    let e = store.create_experiment(&n, lib.roots(), &|r, p| lib.describe(r, p)).unwrap();
    store.set_current(&e.folder, SystemClock.wall()).unwrap();
    let open = |rig: &Rig| rig.dl.as_ref().unwrap().0.inspect(|b| b.open().map(str::to_string));
    assert_eq!(open(&rig), None, "the datalogger started before the pointer was set");
    rig.start_manager(None);
    wait_for("the datalogger to open it", || open(&rig).as_deref() == Some(e.folder.as_str()));
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
    assert_eq!(r0.st().runs[0].chunks, 0);
    assert_eq!(rig.c().current_experiment().unwrap().unwrap().file.folder, e.folder);
    rig.stop_manager();
}

/// The manager killed in an end after the ending mark, its reactors still
/// running: at its next start nothing joins or stops them; ending again
/// stops them and ends it (proposal 13, WP13b3).
#[test]
fn an_end_cut_after_the_ending_mark_with_reactors_running_is_finished_by_ending_again() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let folder = rig.create(&[m0()]).file.folder;
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
    rig.stop_manager();
    rig.store().set_ending(&folder, SystemClock.wall()).unwrap();
    rig.start_manager(None);
    rig.present(&m0());
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(r0.phase(), LifecyclePhase::Running, "left for the end to stop");
    assert_eq!(r0.st().stops, 0);
    assert_eq!(r0.st().joins.len(), 1, "no join into a half-ended experiment");
    let cond = |f: &str| rig.c().experiments().unwrap().into_iter().find(|x| x.info.file.folder == f).map(|x| x.condition);
    assert_eq!(cond(&folder), Some(ExperimentCondition::HalfEnded));
    rig.c().end_experiment().unwrap();
    assert_eq!(r0.phase(), LifecyclePhase::Idle);
    assert_eq!(r0.st().stops, 1);
    assert_eq!(cond(&folder), Some(ExperimentCondition::Complete));
    assert!(rig.c().current_experiment().unwrap().is_none());
    rig.stop_manager();
}
