//! The experiment lifecycle in the manager (design.md 7.12, 7.10;
//! docs/datasink.md 5.2, 5.3, G8): fake reactors with the lifecycle's state
//! machine, a fake supervisor and the real datalogger in this process.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::ids::*;
use chibio_api::stream::{Entry, EventRecord, PlainValue};
use chibio_api::time::ClockTrust;
use chibio_api::vars::*;
use chibio_clock::{Clock, EpochMs, SystemClock};
use chibio_cq::services::datalogger::{self as dl_wire, DataSink, DataSinkOptions, DataloggerClient};
use chibio_cq::services::reactor as reactor_wire;
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_manager::lifecycle::Timing;
use chibio_manager::server::Manager;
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

type Hook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct St {
    phase: Option<LifecyclePhase>,
    experiment: Option<String>,
    generation: Option<u64>,
    joins: Vec<JoinRequest>,
    chunks: Vec<ResumeChunk>,
    runs: Vec<RunRequest>,
    stops: u32,
    /// `add_script` calls: experiment, generation, row.
    adds: Vec<(String, u64, ScriptRow)>,
    /// `set_value` calls while running: key, value.
    sets: Vec<(String, PlainValue)>,
    fail_stop: bool,
    /// What `stop` answers (the values its adapters would still report).
    stop_report: StopReport,
    /// The process can't be reached: the supervisor's restart doesn't
    /// reach it either.
    cut: bool,
    /// Called at the start of `run`, outside the lock (a test holds the
    /// run there).
    on_run: Option<Hook>,
}

/// The lifecycle state machine of a reactor (8): `join` from `Idle`,
/// `resume` and `run` in `Loaded`, `stop` of the current generation. It
/// sends nothing to the datalogger (the tests send for it).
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
    fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        let mut s = self.st();
        if s.phase != Some(LifecyclePhase::Running) {
            return Err(ControlError::InvalidState { message: "not running".into() });
        }
        // A variable this reactor's scripts do not declare.
        if key.ends_with(".refused") {
            return Err(ControlError::NotFound { what: format!("key {key}") });
        }
        s.sets.push((key.to_string(), value.clone()));
        Ok(value)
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
        let hook = self.st().on_run.clone();
        if let Some(h) = hook {
            h();
        }
        let mut s = self.st();
        if s.phase != Some(LifecyclePhase::Loaded) || s.generation != Some(request.generation) {
            return Err(ControlError::InvalidState { message: "not loaded".into() });
        }
        s.phase = Some(LifecyclePhase::Running);
        s.runs.push(request);
        Ok(())
    }
    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<StopReport> {
        let mut s = self.st();
        if s.fail_stop {
            return Err(ControlError::Internal { message: "stop failed".into() });
        }
        if s.experiment.as_deref() != Some(experiment) || s.generation != Some(generation) {
            return Err(ControlError::InvalidState { message: "another run".into() });
        }
        (s.phase, s.experiment, s.generation) = (None, None, None);
        s.stops += 1;
        Ok(s.stop_report.clone())
    }
    fn add_script(&self, experiment: &str, generation: u64, script: ScriptRow) -> ControlResult<()> {
        let mut s = self.st();
        if s.phase != Some(LifecyclePhase::Running) || s.experiment.as_deref() != Some(experiment) || s.generation != Some(generation) {
            return Err(ControlError::InvalidState { message: "not running this run".into() });
        }
        // A script this reactor refuses (as one that does not compile).
        if script.name == "refused" {
            return Err(ControlError::InvalidArgument { message: "refused".into() });
        }
        s.adds.push((experiment.to_string(), generation, script));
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
    reactor_srvs: BTreeMap<DeviceId, chibio_cq::Server>,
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
        stop_report_wait: STOP_WAIT,
        stop_report_poll: Duration::from_millis(20),
    }
}

/// The end's wait for the values a stop released (tests: short).
const STOP_WAIT: Duration = Duration::from_secs(1);

impl Rig {
    fn new() -> Rig {
        let h = Harness::new();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std");
        copy_dir(&repo, &h.data.path().join("scripts/std"));
        let sup = FakeSupervisor::new();
        *sup.trust.lock().unwrap() = Some(ClockTrust::Synced);
        let sup_srv = h.start_supervisor(&sup);
        let mut reactors = BTreeMap::new();
        for d in [m0(), m2()] {
            reactors.insert(d, LcReactor::default());
        }
        // A failing stop at the end: the supervisor restarts the reactor.
        let rs = reactors.clone();
        *sup.on_restart.lock().unwrap() = Some(Box::new(move |d: &DeviceId| {
            if let Some(r) = rs.get(d)
                && !r.st().cut
            {
                r.st().fail_stop = false;
                r.restart();
            }
        }));
        let mut rig =
            Rig { h, sup, _sup_srv: sup_srv, reactors, reactor_srvs: BTreeMap::new(), dl: None, manager: None };
        for d in [m0(), m2()] {
            rig.serve_reactor(&d);
        }
        rig.start_datalogger();
        rig
    }

    fn r(&self, d: &DeviceId) -> &LcReactor {
        &self.reactors[d]
    }

    /// `d`'s reactor process answers (again).
    fn serve_reactor(&mut self, d: &DeviceId) {
        let r = self.reactors[d].clone();
        r.st().cut = false;
        let b = reactor_wire::server_builder().ext_listener(reactor_wire::ext_socket_path(self.h.dir.path(), d));
        let srv = reactor_wire::serve(b, Arc::new(reactor_wire::SyncReactor::new(Arc::new(r)))).unwrap();
        self.reactor_srvs.insert(d.clone(), srv);
    }

    /// `d`'s reactor process can't be reached (its state stays as it is).
    fn unreachable(&mut self, d: &DeviceId) {
        if let Some(srv) = self.reactor_srvs.remove(d) {
            srv.shutdown();
        }
        self.reactors[d].st().cut = true;
    }

    fn start_datalogger(&mut self) {
        self.start_datalogger_in(chibio_clock::boot_id());
    }

    /// The datalogger started in boot `boot_id` (another one than the
    /// system's: a reboot).
    fn start_datalogger_in(&mut self, boot_id: &str) {
        let clock = Arc::new(BootIdClock { inner: SystemClock::shared(), boot_id: boot_id.to_string() });
        let ds = Datalogger::new(clock, DataloggerConfig::new(self.h.data.path()));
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

    fn ds(&self) -> &Arc<Datalogger> {
        &self.dl.as_ref().unwrap().0
    }

    /// The experiment id `d`'s last `run` carried (what it tags its
    /// values and events with).
    fn run_id(&self, d: &DeviceId) -> Option<ExperimentId> {
        self.r(d).st().runs.last().map(|r| r.experiment_id)
    }

    fn start_manager(&mut self, _: Option<&str>) {
        let mut cfg = self.h.config();
        cfg.local.timing = timing();
        self.manager = Some(Manager::start(cfg).unwrap());
    }

    fn stop_manager(&mut self) {
        drop(self.manager.take());
    }

    fn lc(&self) -> Arc<chibio_manager::lifecycle::Lifecycle> {
        self.manager.as_ref().unwrap().lifecycle().clone()
    }

    fn store(&self) -> chibio_manager::storage::ExperimentStore {
        chibio_manager::storage::ExperimentStore::new(
            chibio_manager::storage::Layout::new(self.h.data.path()),
            chibio_manager::storage::Io::new(),
            SystemClock::shared(),
        )
    }

    /// The member `d` of `folder` (the manager's own record).
    fn member(&self, folder: &str, d: &DeviceId) -> chibio_manager::storage::db::Member {
        self.store().members(folder).unwrap().into_iter().find(|m| &m.device == d).unwrap()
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

    /// What one of `d`'s owners sends: `entries`, `events` (tagged with
    /// the experiment id of `d`'s last `run`, as a running reactor tags
    /// them) and a checkpoint; once the datalogger has applied it, its
    /// connection ends and everything is committed.
    fn send(&self, d: &DeviceId, entries: Vec<Entry>, events: Vec<EventRecord>) {
        let id = self.run_id(d);
        let entries: Vec<Entry> = entries.into_iter().map(|e| e.in_experiment(id)).collect();
        let events: Vec<EventRecord> = events.into_iter().map(|e| e.in_experiment(id)).collect();
        let o = DataSinkOptions::new(dl_wire::socket_path(self.h.dir.path()), format!("reactor-{d}"), "test");
        let s = DataSink::new(o, chibio_cq::timers::schedule);
        let want: Vec<(String, Option<PlainValue>)> = entries.iter().map(|e| (e.key.clone(), e.value.clone())).collect();
        s.report(entries, events, Some(0));
        let key = Some(d.clone());
        wait_for("the datalogger to apply the checkpoint", || {
            let st = self.ds().inspect(|b| b.state_of(&key));
            want.iter().all(|(k, v)| st.get(k) == Some(v))
        });
        drop(s);
        DataloggerClient::new(dl_wire::ext_socket_path(self.h.dir.path()), "test").flush(false).unwrap();
    }
}

fn member(d: &DeviceId) -> MemberSpec {
    MemberSpec {
        device: d.clone(),
        scripts: vec![ScriptSpec { name: "thermostat".into(), path: "std/thermostat.rhai".into() }],
    }
}

fn resumed(r: &LcReactor) -> BTreeMap<String, PlainValue> {
    r.st().chunks.iter().flat_map(|c| c.entries.iter().map(|e| (e.key.clone(), e.value.clone().unwrap()))).collect()
}

/// A gate in a reactor's `run`: `entered` receives when a run arrives; the
/// run goes on once `release` is sent to.
struct Gate {
    entered: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn gate(r: &LcReactor) -> Gate {
    let (etx, entered) = mpsc::channel();
    let (release, rrx) = mpsc::channel::<()>();
    let (etx, rrx) = (Mutex::new(etx), Mutex::new(rrx));
    r.st().on_run = Some(Arc::new(move || {
        let _ = etx.lock().unwrap().send(());
        let _ = rrx.lock().unwrap().recv_timeout(WAIT);
    }));
    Gate { entered, release }
}

// ---------------------------------------------------------------------------

/// A first start (its `run` carries the experiment's id, the join
/// recorded by the manager), `add_device`, a reactor killed after a checkpoint (resumes the
/// stored state, with the member's scripts), killed mid-resume (`Loaded`:
/// stop and a resume), a running reactor left alone, the end with a failing
/// stop.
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
    wait_for("M0's join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    assert_eq!(rig.run_id(&m0()), Some(e.file.id), "the run carries the experiment's id");
    assert_eq!(rig.run_id(&m2()), None);
    {
        let s = r0.st();
        assert_eq!(s.joins.len(), 1);
        assert_eq!(s.joins[0].scripts[0].path, "std/thermostat.rhai");
        assert_eq!(s.runs[0].chunks, 0);
    }
    wait_for("M0's run confirmed", || {
        rig.lc().join_status()[&m0()].experiment.as_deref() == Some(folder.as_str())
    });
    assert_eq!(rig.lc().join_status()[&m0()].join_error, None);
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
    wait_for("M2's join recorded", || rig.member(&folder, &m2()).joined_at.is_some());
    let mut devices = rig.c().current_experiment().unwrap().unwrap().file.devices;
    devices.sort();
    assert_eq!(devices, {
        let mut v = vec![m0(), m2()];
        v.sort();
        v
    });

    // M0 killed right after a checkpoint with a change: the new process
    // resumes exactly that state, with the member's scripts.
    let join0 = r0.st().joins[0].clone();
    rig.send(&m0(), vec![Entry::set("var/thermostat.target", 33.5), Entry::null("var/thermostat.never")], Vec::new());
    r0.restart();
    rig.present(&m0());
    wait_for("M0 resumed", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 2);
    {
        let s = r0.st();
        let j = &s.joins[1];
        assert_ne!(j.generation, join0.generation, "a new generation");
        assert_eq!(j.scripts, join0.scripts, "the member's scripts");
        assert_eq!(s.runs[1].chunks as usize, s.chunks.len());
        assert!(s.chunks.iter().all(|c| c.generation == j.generation && c.experiment == folder));
    }
    let st = resumed(&r0);
    assert_eq!(st.get("var/thermostat.target"), Some(&PlainValue::Float(33.5)), "{st:?}");
    assert!(!st.contains_key("var/thermostat.never"), "a null is no value to restore: {st:?}");
    {
        // The same boot: the same time base row (the creation's).
        let s = r0.st();
        assert_eq!((s.joins[0].segment, s.joins[1].segment), (0, 0));
        assert_eq!(s.joins[0].time_offset_s, s.joins[1].time_offset_s);
        let tb = chibio_store_read::DbReader::open(Path::new(&e.db_path)).unwrap().time_base().unwrap();
        assert_eq!(tb.rows.len(), 1);
        assert_eq!(tb.rows[0].offset(), s.joins[0].time_offset_s);
    }

    // M2 killed mid-resume (its new process loaded, not running) while the
    // manager is down: at the manager's start it gets stop + a resume; M0
    // (running) is confirmed by a flush, not joined again.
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
    wait_for("M0's run confirmed", || {
        rig.lc().join_status().get(&m0()).is_some_and(|s| s.experiment.as_deref() == Some(folder.as_str()))
    });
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
    assert_eq!(rig.lc().join_status()[&m0()].experiment, None);
    // A presence notice after the end joins nothing.
    rig.present(&m0());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r0.phase(), LifecyclePhase::Idle);
    // The stored state has the last checkpoint.
    let r = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap();
    assert!(r.state_commit(&m0()).unwrap().is_some());
    rig.stop_manager();
}

/// After a reboot (another boot ID) the datalogger writes the boot's
/// `time_base` row when it opens the experiment at its start, before the
/// reactor starts: the next segment, at the highest experiment time
/// stored, floating; the join carries its offset, read from the
/// datalogger. The creation's row (also the datalogger's) stays as it is.
#[test]
fn a_resume_after_a_reboot_continues_the_experiment_time() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let e = rig.create(&[m0()]);
    wait_for("M0's join recorded", || rig.member(&e.file.folder, &m0()).joined_at.is_some());
    let j = r0.st().joins[0].clone();
    assert_eq!(j.segment, 0);
    std::thread::sleep(Duration::from_millis(100));
    rig.send(&m0(), vec![Entry::set("var/thermostat.target", 30.0)], Vec::new());
    let db = || chibio_store_read::DbReader::open(Path::new(&e.db_path)).unwrap();
    wait_for("the state's commit", || db().state_commit(&m0()).unwrap().is_some_and(|c| c.t_exp.is_some()));
    let t_exp = db().state_commit(&m0()).unwrap().unwrap().t_exp.expect("t_exp of the commit");
    assert!(t_exp > 0.0);
    let first = db().time_base().unwrap().rows[0].clone();
    assert!(first.real.is_some(), "the creation's row is anchored");
    // The reboot: a new datalogger and manager in another boot; the
    // reactor comes back.
    rig.stop_manager();
    rig.stop_datalogger();
    rig.start_datalogger_in("another-boot");
    rig.start_manager(None);
    r0.restart();
    rig.present(&m0());
    wait_for("M0 resumed", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 2);
    let j = r0.st().joins[1].clone();
    let tb = db().time_base().unwrap();
    assert_eq!(tb.rows.len(), 2);
    assert_eq!(tb.rows[0], first, "an old row is never touched");
    let row = &tb.rows[1];
    assert_eq!((row.segment, row.boot, row.real, row.boot_id.as_str()), (1, 0.0, None, "another-boot"));
    assert!(row.exp >= t_exp, "{} < {t_exp}", row.exp);
    assert_eq!((j.segment, j.time_offset_s), (1, row.exp));
    // A second resume in the same boot: the same row.
    r0.restart();
    rig.present(&m0());
    wait_for("M0 resumed again", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 3);
    assert_eq!(r0.st().joins[2].time_offset_s, row.exp);
    assert_eq!(db().time_base().unwrap().rows.len(), 2);
    rig.stop_manager();
}

/// The end waits after a member's `stop` until the values the stop
/// released (its report: here the heater's 0, which its adapters thread
/// sends a little later) are in the live view, so the end's flush stores
/// them; a value that never comes delays the end by the wait only.
#[test]
fn the_end_waits_for_the_values_a_stop_released() {
    for comes in [true, false] {
        let mut rig = Rig::new();
        rig.start_manager(None);
        let r0 = rig.r(&m0()).clone();
        rig.present(&m0());
        let e = rig.create(&[m0()]);
        wait_for("M0 runs", || r0.phase() == LifecyclePhase::Running);
        let folder = e.file.folder.clone();
        wait_for("confirmed", || rig.member(&folder, &m0()).joined_at.is_some());
        let id = rig.run_id(&m0());
        rig.send(&m0(), vec![Entry::set("var/hw.heater.duty", 0.4)], Vec::new());
        let key = if comes { "var/hw.heater.duty" } else { "var/hw.stir.level" };
        r0.st().stop_report = StopReport { pending: vec![Entry::set(key, 0.0).in_experiment(id)] };
        // The adapters thread's report, 300 ms after the stop.
        let sock = dl_wire::socket_path(rig.h.dir.path());
        let (stopped, at_stop) = mpsc::channel::<()>();
        let r = r0.clone();
        let sender = std::thread::spawn(move || {
            while r.st().stops == 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(300));
            let o = DataSinkOptions::new(sock, format!("reactor-{}", m0()), "test");
            let s = DataSink::new(o, chibio_cq::timers::schedule);
            s.report(vec![Entry::set("var/hw.heater.duty", 0.0).in_experiment(id)], Vec::new(), Some(0));
            let _ = at_stop.recv_timeout(WAIT);
            drop(s);
        });
        let t0 = Instant::now();
        let ended = rig.c().end_experiment().unwrap();
        let took = t0.elapsed();
        stopped.send(()).unwrap();
        sender.join().unwrap();
        let st = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap().state(&m0()).unwrap();
        let duty = st.iter().find(|e| e.key == "var/hw.heater.duty").and_then(|e| e.value.clone());
        if comes {
            assert!(took < STOP_WAIT, "took {took:?}");
            assert_eq!(duty, Some(PlainValue::Float(0.0)), "the released value is stored");
        } else {
            assert!(took >= STOP_WAIT && took < STOP_WAIT + Duration::from_secs(5), "took {took:?}");
            assert!(!st.iter().any(|e| e.key == "var/hw.stir.level"));
        }
        rig.stop_manager();
    }
}

/// An end where every released output was at its default already (review
/// 2, finding 4): the report's entry equals the live view's value and id,
/// but its metadata (owner none) is the release's; the end waits for the
/// adapters thread's report of it, and stores owner none.
#[test]
fn the_end_waits_for_a_released_outputs_owner_change() {
    use chibio_api::stream::{KeyKind, Meta};
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let e = rig.create(&[m0()]);
    wait_for("M0 runs", || r0.phase() == LifecyclePhase::Running);
    let folder = e.file.folder.clone();
    wait_for("confirmed", || rig.member(&folder, &m0()).joined_at.is_some());
    let id = rig.run_id(&m0());
    let meta = |owner: Owner| Meta { owner: Some(owner), ..Meta::new(KeyKind::Output { persist: false }) };
    let with = |owner: Owner| Entry { meta: Some(meta(owner)), ..Entry::set("var/hw.heater.duty", 0.0) };
    // At 0 already, owned by script h, and the datalogger's live view has it.
    rig.send(&m0(), vec![with(Owner::Script("h".into()))], Vec::new());
    r0.st().stop_report = StopReport { pending: vec![with(Owner::None).in_experiment(id)] };
    let sock = dl_wire::socket_path(rig.h.dir.path());
    let (stopped, at_stop) = mpsc::channel::<()>();
    let r = r0.clone();
    let released = with(Owner::None).in_experiment(id);
    let sender = std::thread::spawn(move || {
        while r.st().stops == 0 {
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(500));
        let o = DataSinkOptions::new(sock, format!("reactor-{}", m0()), "test");
        let s = DataSink::new(o, chibio_cq::timers::schedule);
        s.report(vec![released], Vec::new(), Some(0));
        let _ = at_stop.recv_timeout(WAIT);
        drop(s);
    });
    let t0 = Instant::now();
    let ended = rig.c().end_experiment().unwrap();
    let took = t0.elapsed();
    stopped.send(()).unwrap();
    sender.join().unwrap();
    assert!(took >= Duration::from_millis(500) && took < STOP_WAIT, "took {took:?}");
    let st = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap().state(&m0()).unwrap();
    let duty = st.iter().find(|e| e.key == "var/hw.heater.duty").expect("stored");
    assert_eq!(duty.value, Some(PlainValue::Float(0.0)));
    assert_eq!(duty.meta.as_ref().and_then(|m| m.owner.clone()), Some(Owner::None), "{duty:?}");
    rig.stop_manager();
}

/// `create_experiment` needs a trusted clock: refused without one and
/// without a time; with the client's time (the web UI's browser time) the
/// supervisor sets the clock and confirms it first. A trusted clock is
/// not set.
#[test]
fn create_needs_a_trusted_clock_or_a_time_to_set_it_to() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    *rig.sup.trust.lock().unwrap() = Some(ClockTrust::Unconfirmed);
    let req = |t: Option<EpochMs>| CreateExperiment { name: "x".into(), confirm_time: t, default_config: None, members: vec![] };
    assert!(matches!(rig.c().create_experiment(req(None)), Err(ControlError::ClockUnconfirmed)));
    assert!(rig.c().current_experiment().unwrap().is_none());
    let t = EpochMs(1_796_743_800_000);
    let e = rig.c().create_experiment(req(Some(t))).unwrap();
    assert!(rig.sup.beh.calls().contains(&format!("confirm_time {t:?}")));
    assert_eq!(e.file.created_clock, ClockTrust::UserConfirmed);
    let tb = chibio_store_read::DbReader::open(Path::new(&e.db_path)).unwrap().time_base().unwrap();
    assert_eq!(tb.rows.len(), 1);
    assert!(tb.rows[0].real.is_some() && tb.rows[0].exp == 0.0);
    rig.c().end_experiment().unwrap();
    let n = rig.sup.beh.calls().iter().filter(|c| c.starts_with("confirm_time")).count();
    rig.c().create_experiment(req(Some(t))).unwrap();
    assert_eq!(rig.sup.beh.calls().iter().filter(|c| c.starts_with("confirm_time")).count(), n, "trusted: not set");
    rig.stop_manager();
}

/// Every time the manager hands out carries both times: experiment time
/// and the real time of the experiment's time base (the creation's row:
/// created + t_exp).
#[test]
fn replies_carry_experiment_and_real_time() {
    use chibio_api::stream::{KeyKind, Meta};
    use chibio_api::watch::{WatchCursor, WatchItem, WatchReply};
    let mut rig = Rig::new();
    rig.start_manager(None);
    rig.present(&m0());
    let e = rig.create(&[m0()]);
    wait_for("M0's join recorded", || rig.member(&e.file.folder, &m0()).joined_at.is_some());
    let mut var = Entry::set("var/thermostat.target", 33.5);
    var.meta = Some(Meta { record: true, ..Meta::new(KeyKind::Output { persist: true }) });
    let ev = EventRecord::immediate("test", "hello", serde_json::json!({}));
    rig.send(&m0(), vec![var], vec![ev]);
    let tb = chibio_store_read::DbReader::open(Path::new(&e.db_path)).unwrap().time_base().unwrap();
    let created = tb.rows[0].real.unwrap();
    let real = |t: f64| EpochMs(created.0 + (t * 1000.0).round() as i64);
    // records
    let q = RecordQuery { limit: 100, ..RecordQuery::default() };
    let page = rig.c().records(m0(), None, q).unwrap();
    assert!(!page.records.is_empty(), "{page:?}");
    for r in &page.records {
        assert!(r.t_exp > 0.0, "{r:?}");
        assert_eq!(r.t_real, Some(real(r.t_exp)), "{r:?}");
    }
    // history
    let q = HistoryQuery { names: vec!["thermostat.target".into()], ..HistoryQuery::default() };
    let h = rig.c().history(m0(), None, q, None).unwrap();
    let points = &h.range.series[0].points;
    assert!(!points.is_empty());
    for p in points {
        assert_eq!(p.t_real, Some(real(p.t_exp)), "{p:?}");
    }
    // experiment_state
    let st = rig.c().experiment_state(None).unwrap();
    let saved = st.reactors.iter().find(|r| r.device == m0()).unwrap();
    let at = saved.saved_at_exp.expect("saved_at_exp");
    assert_eq!(saved.saved_at, Some(real(at)));
    assert_eq!(saved.scripts.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["thermostat"], "the member's scripts");
    // watch: the device's state and its records
    let mut seen_state = false;
    wait_for("the state in the watch", || {
        let WatchReply::Items { items, .. } = rig.c().watch_next(WatchCursor::default(), vec![], Duration::from_millis(500)).unwrap() else {
            return false;
        };
        for it in &items {
            if let WatchItem::State(s) = it
                && s.device == m0()
                && let Some(t) = s.t_exp
            {
                assert_eq!(s.t_real, Some(real(t)), "{s:?}");
                seen_state = true;
            }
        }
        seen_state
    });
    rig.stop_manager();
}

/// A new experiment's history has none of the previous experiment's rows
/// that the manager still held in memory: its range ends at the new
/// experiment's newest value (not at the old one's, later in experiment
/// time).
#[test]
fn a_new_experiments_history_ignores_the_previous_experiments_rows() {
    use chibio_api::stream::{KeyKind, Meta};
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let recorded = |name: &str, v: f64| {
        let mut e = Entry::set(format!("var/{name}"), v);
        e.meta = Some(Meta { record: true, ..Meta::new(KeyKind::Output { persist: true }) });
        e
    };
    let q = HistoryQuery { names: vec!["test.a".into(), "test.b".into()], ..HistoryQuery::default() };
    let points = |h: &HistoryPage, i: usize| h.range.series[i].points.iter().map(|p| p.mean).collect::<Vec<_>>();
    // A: `test.a`, recorded late.
    let a = rig.create(&[m0()]);
    wait_for("M0 in A", || rig.member(&a.file.folder, &m0()).joined_at.is_some());
    std::thread::sleep(Duration::from_millis(1500));
    rig.send(&m0(), vec![recorded("test.a", 11.0)], Vec::new());
    let ha = rig.c().history(m0(), None, q.clone(), None).unwrap();
    assert!(ha.range.to_t_exp >= 1.5, "{:?}", ha.range);
    assert!(points(&ha, 0).contains(&11.0));
    rig.c().end_experiment().unwrap();
    // B: `test.b`, recorded at once.
    let b = rig.create(&[m0()]);
    wait_for("M0 in B", || r0.st().joins.len() == 2 && rig.member(&b.file.folder, &m0()).joined_at.is_some());
    rig.send(&m0(), vec![recorded("test.b", 22.0)], Vec::new());
    let hb = rig.c().history(m0(), None, q, None).unwrap();
    assert!(hb.range.to_t_exp < ha.range.to_t_exp - 1.0, "B {:?}, A {:?}", hb.range, ha.range);
    assert_eq!(points(&hb, 1).last(), Some(&22.0));
    assert!(points(&hb, 0).is_empty(), "nothing tagged with A's id is B's: {hb:?}");
    rig.stop_manager();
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
    wait_for("M0's join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    rig.send(&m0(), vec![Entry::set("var/thermostat.target", 31.0)], Vec::new());

    rig.stop_datalogger();
    r0.restart();
    rig.present(&m0());
    let lc = rig.lc();
    wait_for("the join retried with back-off", || {
        lc.join_status().get(&m0()).is_some_and(|s| s.failures >= 2 && s.backoff.is_some())
    });
    let s = lc.join_status()[&m0()].clone();
    assert!(s.last_failure.as_deref().is_some_and(|f| f.contains("flush")), "{s:?}");
    assert_eq!(s.join_error, None, "no refusal");
    assert_eq!(r0.phase(), LifecyclePhase::Idle, "nothing joined without the stored state");
    rig.start_datalogger();
    wait_for("M0 resumed once the datalogger is back", || r0.phase() == LifecyclePhase::Running);
    assert!(r0.st().runs.last().unwrap().chunks > 0, "a resume");
    wait_for("no failures", || lc.join_status()[&m0()].failures == 0);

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

/// A first start counts once it is confirmed (docs/datasink.md 5.3, G8):
/// with the datalogger gone right after `run`, the join is not recorded and
/// the confirmation (`flush` with sync) is retried with back-off; the
/// reactor runs on and is neither restarted nor joined again; once the
/// datalogger is back the join is recorded.
#[test]
fn a_join_whose_flush_fails_is_confirmed_later_without_a_restart() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    let g = gate(&r0);
    rig.present(&m0());
    let folder = rig.create(&[m0()]).file.folder;
    g.entered.recv_timeout(WAIT).expect("the first start's run");
    rig.stop_datalogger();
    g.release.send(()).unwrap();
    r0.st().on_run = None;
    let lc = rig.lc();
    wait_for("the confirmation retried", || lc.join_status().get(&m0()).is_some_and(|s| s.failures >= 2));
    let s = lc.join_status()[&m0()].clone();
    assert!(s.last_failure.as_deref().is_some_and(|f| f.contains("confirming")), "{s:?}");
    assert_eq!(s.experiment, None, "not confirmed");
    assert_eq!(r0.phase(), LifecyclePhase::Running, "runs on");
    assert_eq!(rig.member(&folder, &m0()).joined_at, None, "the join is not recorded");
    rig.start_datalogger();
    wait_for("the join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    wait_for("confirmed", || lc.join_status()[&m0()].experiment.as_deref() == Some(folder.as_str()));
    let s = r0.st();
    assert_eq!((s.joins.len(), s.runs.len(), s.stops), (1, 1, 0), "one first start, never stopped");
    drop(s);
    assert!(!rig.sup.beh.calls().iter().any(|c| c.starts_with("restart_reactor")), "{:?}", rig.sup.beh.calls());
    assert_eq!(lc.join_status()[&m0()].failures, 0);
    rig.stop_manager();
}

/// While the confirmation of a join keeps failing (here: the database is
/// locked, every commit fails; the subscription is up),
/// `manager/alert/join/<device>` says so; once the run is confirmed it is
/// null again. The reactor runs on meanwhile (activation stays allowed).
#[test]
fn an_unconfirmed_join_is_an_alert_until_it_is_confirmed() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    let g = gate(&r0);
    rig.present(&m0());
    let e = rig.create(&[m0()]);
    let folder = e.file.folder.clone();
    g.entered.recv_timeout(WAIT).expect("the first start's run");
    // Another writer holds the database: the datalogger's commits fail
    // (it has something of the run to commit).
    let lock = rusqlite::Connection::open(&e.db_path).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let o = DataSinkOptions::new(dl_wire::socket_path(rig.h.dir.path()), format!("reactor-{}", m0()), "test");
    let sink = DataSink::new(o, chibio_cq::timers::schedule);
    sink.report(vec![Entry::set("var/thermostat.target", 33.0).in_experiment(Some(e.file.id))], Vec::new(), Some(0));
    let k = Some(m0());
    wait_for("the value applied", || rig.ds().inspect(|b| b.state_of(&k)).contains_key("var/thermostat.target"));
    g.release.send(()).unwrap();
    r0.st().on_run = None;
    let key = format!("manager/alert/join/{}", m0());
    let live = rig.manager.as_ref().unwrap().live().clone();
    let alert = || {
        live.state(None, &key).ok().and_then(|v| v.into_iter().find(|e| e.key == key)).and_then(|e| e.value)
    };
    wait_for("the alert", || alert().is_some());
    let Some(PlainValue::String(text)) = alert() else { panic!("{:?}", alert()) };
    assert!(text.starts_with("join not confirmed: the datalogger's flush keeps failing since 20"), "{text}");
    assert_eq!(r0.phase(), LifecyclePhase::Running, "runs on");
    // The next failures keep it as it is (the time of the first).
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(alert(), Some(PlainValue::String(text)));
    lock.execute_batch("ROLLBACK").unwrap();
    drop(lock);
    drop(sink);
    wait_for("confirmed", || rig.member(&folder, &m0()).joined_at.is_some());
    wait_for("the alert gone", || {
        live.state(None, &key).is_ok_and(|v| v.iter().any(|e| e.key == key && e.value.is_none()))
    });
    rig.stop_manager();
}

/// The manager killed in a first start after `run`, before the join was
/// recorded: at its next start the running reactor's run is confirmed by a
/// flush and the join recorded; nothing is joined again. A first start
/// killed before `run` (`loaded`) is stopped and made again, as a first
/// start.
#[test]
fn a_manager_restart_mid_join_confirms_or_repeats_it() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let (r0, r2) = (rig.r(&m0()).clone(), rig.r(&m2()).clone());
    let g = gate(&r0);
    rig.present(&m0());
    let folder = rig.create(&[m0(), m2()]).file.folder;
    g.entered.recv_timeout(WAIT).expect("the first start's run");
    rig.stop_manager();
    g.release.send(()).unwrap();
    r0.st().on_run = None;
    wait_for("M0 running", || r0.phase() == LifecyclePhase::Running);
    assert_eq!(rig.member(&folder, &m0()).joined_at, None);
    // M2: joined (loaded) by a manager that died before `run`.
    {
        let mut s = r2.st();
        s.phase = Some(LifecyclePhase::Loaded);
        s.experiment = Some(folder.clone());
        s.generation = Some(7);
    }
    rig.start_manager(None);
    rig.present(&m0());
    rig.present(&m2());
    wait_for("M0's join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    let n = {
        let s = r0.st();
        (s.joins.len(), s.runs.len())
    };
    assert_eq!(n, (1, 1), "not joined again");
    wait_for("M2's first start", || r2.phase() == LifecyclePhase::Running && rig.member(&folder, &m2()).joined_at.is_some());
    let s = r2.st();
    assert_eq!(s.stops, 1);
    assert_eq!(s.runs.len(), 1);
    assert_eq!(s.runs[0].chunks, 0, "a first start");
    drop(s);
    rig.stop_manager();
}

/// A refused join or run is the join status' `join_error` (the manager
/// keeps it, docs/datasink.md 2); a later start clears it.
#[test]
fn a_refused_run_is_the_join_error() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    // The first run refused, as by a script whose check fails.
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let (refuse, r) = (refuse.clone(), r0.clone());
        r0.st().on_run = Some(Arc::new(move || {
            if refuse.load(std::sync::atomic::Ordering::SeqCst) {
                let mut s = r.st();
                (s.phase, s.experiment, s.generation) = (None, None, None);
            }
        }));
    }
    rig.present(&m0());
    let folder = rig.create(&[m0()]).file.folder;
    let lc = rig.lc();
    wait_for("the join error", || lc.join_status().get(&m0()).is_some_and(|s| s.join_error.is_some()));
    let e = lc.join_status()[&m0()].join_error.clone().unwrap();
    assert!(e.starts_with("run: "), "{e}");
    // Published with the join status.
    let st = rig.c().state(None, chibio_manager::live::join_key(&m0())).unwrap();
    assert!(
        st.iter().any(|x| matches!(&x.value, Some(PlainValue::Map(m)) if m.contains_key("join_error"))),
        "{st:?}"
    );
    refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    wait_for("the join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    assert_eq!(lc.join_status()[&m0()].join_error, None);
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

/// A member whose reactor can't be reached at the end is absent: the end
/// does not wait for it (docs/datasink.md G8), and once the experiment is
/// closed nothing it sends is stored. When its reactor comes back still running the
/// ended experiment, the manager stops it.
#[test]
fn an_absent_member_is_not_waited_for_and_stopped_when_it_comes_back() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let (r0, r2) = (rig.r(&m0()).clone(), rig.r(&m2()).clone());
    rig.present(&m0());
    rig.present(&m2());
    let e = rig.create(&[m0(), m2()]);
    let folder = e.file.folder.clone();
    wait_for("both joined", || {
        rig.member(&folder, &m0()).joined_at.is_some() && rig.member(&folder, &m2()).joined_at.is_some()
    });
    assert_eq!(rig.run_id(&m2()), Some(e.file.id));
    // M2's process can't be reached (and the supervisor has not noticed).
    rig.unreachable(&m2());
    let t0 = Instant::now();
    let ended = rig.c().end_experiment().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    assert!(ended.file.ended.is_some());
    assert_eq!(r0.phase(), LifecyclePhase::Idle);
    assert_eq!(r2.phase(), LifecyclePhase::Running, "never reached");
    // What it sends now, tagged with the ended experiment's id, is not
    // stored (nothing is open).
    let before = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap().state(&m2()).unwrap();
    rig.send(&m2(), vec![Entry::set("var/thermostat.target", 36.0)], Vec::new());
    let after = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap().state(&m2()).unwrap();
    assert_eq!(before, after, "nothing stored after the end");
    // It comes back, still running the ended experiment: stopped.
    rig.serve_reactor(&m2());
    rig.present(&m2());
    wait_for("M2 stopped", || r2.phase() == LifecyclePhase::Idle);
    assert_eq!(r2.st().stops, 1);
    assert_eq!(r2.st().joins.len(), 1, "joins nothing");
    rig.stop_manager();
}

/// A member whose reactor isn't there at the create joins, as a first
/// start, when its reactor appears.
#[test]
fn a_late_member_joins_as_a_first_start_when_its_reactor_appears() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let (r0, r2) = (rig.r(&m0()).clone(), rig.r(&m2()).clone());
    rig.present(&m0());
    let folder = rig.create(&[m0(), m2()]).file.folder;
    wait_for("M0's first start", || r0.phase() == LifecyclePhase::Running);
    assert_eq!(r2.phase(), LifecyclePhase::Idle, "not there yet");
    assert_eq!(rig.member(&folder, &m2()).joined_at, None);
    rig.present(&m2());
    wait_for("M2's first start", || r2.phase() == LifecyclePhase::Running);
    wait_for("M2's join recorded", || rig.member(&folder, &m2()).joined_at.is_some());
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
/// the members join.
#[test]
fn a_create_cut_before_open_experiment_is_completed_at_the_next_start() {
    let mut rig = Rig::new();
    let store = rig.store();
    let lib = chibio_script::library::ScriptLibrary::new(rig.h.data.path().join("scripts"));
    let mut n = chibio_manager::storage::NewExperiment::named("cut", SystemClock.wall(), ClockTrust::Synced);
    n.members = vec![member(&m0())];
    let e = store.create_experiment(&n, lib.roots(), &|r, p| lib.describe(r, p)).unwrap();
    store.set_current(&e.folder, SystemClock.wall()).unwrap();
    let open = |rig: &Rig| rig.ds().inspect(|b| b.open().map(str::to_string));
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
/// stops them and ends it.
#[test]
fn an_end_cut_after_the_ending_mark_with_reactors_running_is_finished_by_ending_again() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let folder = rig.create(&[m0()]).file.folder;
    wait_for("M0's join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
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

/// `add_script`: the manager names the reactor's run (its confirmed
/// generation) and the file's hash from the experiment's `scripts` table,
/// and keeps the script in the member's scripts, which a resume joins with
/// (docs/datasink.md 2); a script the reactor refuses is taken out again.
/// It refuses a device that is no member, a path not in the experiment's
/// copy, a reactor that has not joined (yet), and an ending experiment.
#[test]
fn add_script_goes_to_the_running_member_and_into_its_scripts() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    rig.present(&m2());
    let e = rig.create(&[m0()]);
    let zigzag = || ScriptSpec { name: "zigzag".into(), path: "std/zigzag.rhai".into() };
    // Until the first start is confirmed: not yet (then it goes through).
    let t0 = Instant::now();
    loop {
        match rig.c().add_script(m0(), zigzag()) {
            Ok(()) => break,
            Err(ControlError::InvalidState { .. }) if t0.elapsed() < WAIT => std::thread::sleep(Duration::from_millis(20)),
            r => panic!("{r:?}"),
        }
    }
    let hashes = rig.store().script_hashes(&e.file.folder).unwrap();
    let row = ScriptRow { name: "zigzag".into(), path: "std/zigzag.rhai".into(), sha256: hashes["std/zigzag.rhai"].clone() };
    {
        let s = r0.st();
        assert_eq!(s.adds.len(), 1);
        let (folder, generation, added) = &s.adds[0];
        assert_eq!(folder, &e.file.folder);
        assert_eq!(*generation, s.joins[0].generation);
        assert_eq!(added, &row);
    }
    // In the member's scripts.
    let scripts = rig.member(&e.file.folder, &m0()).scripts;
    assert_eq!(scripts.len(), 2);
    assert_eq!(scripts[1], row);
    // A script the reactor refuses: not kept.
    let refused = ScriptSpec { name: "refused".into(), path: "std/zigzag.rhai".into() };
    assert!(matches!(rig.c().add_script(m0(), refused), Err(ControlError::InvalidArgument { .. })));
    assert_eq!(rig.member(&e.file.folder, &m0()).scripts, scripts);
    // No member.
    assert!(matches!(rig.c().add_script(m2(), zigzag()), Err(ControlError::InvalidState { .. })));
    // Not in the experiment's copy.
    let nowhere = ScriptSpec { name: "nowhere".into(), path: "std/nowhere.rhai".into() };
    assert!(matches!(rig.c().add_script(m0(), nowhere), Err(ControlError::NotFound { .. })));
    // A reactor that is not running (restarted, not presented again).
    r0.restart();
    assert!(matches!(rig.c().add_script(m0(), zigzag()), Err(ControlError::InvalidState { .. })));
    assert_eq!(r0.st().adds.len(), 1);
    // Its resume joins with both scripts.
    rig.present(&m0());
    wait_for("M0 resumed", || r0.phase() == LifecyclePhase::Running && r0.st().joins.len() == 2);
    assert_eq!(r0.st().joins[1].scripts, scripts);
    // No experiment.
    rig.c().end_experiment().unwrap();
    assert!(matches!(rig.c().add_script(m0(), zigzag()), Err(ControlError::NoExperiment)));
}

/// System defaults of script settings (design.md 7.13): `set_default`
/// accepts only `input` and `bidirectional` variables of a library script
/// with a fitting value and keeps them in `state/defaults.json`;
/// a first start writes the defaults of the member's scripts as
/// `set_value`s before the join is confirmed; a resume writes none.
#[test]
fn system_defaults_are_set_at_a_first_start() {
    let mut rig = Rig::new();
    rig.start_manager(None);
    let c = rig.c();
    let name = |n: &str| VarName::new(n).unwrap();
    let refused = |n: &str, v: Value| {
        let r = c.set_default(name(n), Some(v));
        assert!(matches!(r, Err(ControlError::InvalidArgument { .. })), "{n}: {r:?}");
    };
    refused("thermostat.thermalized", Value::Bool(true)); // an output
    refused("thermostat.nope", Value::Float(1.0)); // not declared
    refused("nowhere.x", Value::Float(1.0)); // no such script
    refused("hw.stir.level", Value::Float(0.5)); // not a script's
    refused("od.calibrate", Value::Bool(true)); // an event
    refused("thermostat.target", Value::Float(70.0)); // above the cap
    refused("chemostat.flow", Value::String("4".into())); // wrong type
    refused("chemostat.cycle", Value::Float(1.5)); // not an int
    assert_eq!(c.get_default(name("thermostat.target")).unwrap(), None);
    c.set_default(name("thermostat.target"), Some(Value::Int(30))).unwrap();
    c.set_default(name("chemostat.flow"), Some(Value::Float(3.5))).unwrap();
    c.set_default(name("chemostat.cycle"), Some(Value::Float(2.0))).unwrap();
    assert_eq!(c.get_default(name("thermostat.target")).unwrap(), Some(Value::Float(30.0)), "stored as a float");
    assert_eq!(c.get_default(name("chemostat.cycle")).unwrap(), Some(Value::Int(2)), "stored as an int");
    c.set_default(name("chemostat.cycle"), None).unwrap();
    c.set_default(name("chemostat.cycle"), None).unwrap(); // removing nothing is fine
    assert_eq!(c.get_default(name("chemostat.cycle")).unwrap(), None);
    let file = rig.h.data.path().join("state/defaults.json");
    let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(stored, serde_json::json!({"chemostat.flow": 3.5, "thermostat.target": 30.0}));
    assert!(!chibio_manager::storage::io::tmp_path(&file).exists());

    // A default the reactor refuses is skipped (the start goes on).
    let mut all: BTreeMap<String, serde_json::Value> = serde_json::from_value(stored).unwrap();
    all.insert("thermostat.refused".into(), serde_json::json!(1.0));
    std::fs::write(&file, serde_json::to_vec(&all).unwrap()).unwrap();

    let r0 = rig.r(&m0()).clone();
    rig.present(&m0());
    let folder = rig.create(&[m0()]).file.folder;
    wait_for("M0's first start with the defaults", || !r0.st().sets.is_empty());
    wait_for("M0's join recorded", || rig.member(&folder, &m0()).joined_at.is_some());
    // Only the member's scripts (thermostat), not chemostat's.
    assert_eq!(r0.st().sets, vec![("var/thermostat.target".to_string(), PlainValue::Float(30.0))]);

    // A resume writes nothing; later edits do not reach the reactor.
    c.set_default(name("thermostat.target"), Some(Value::Float(25.0))).unwrap();
    rig.send(&m0(), vec![Entry::set("var/thermostat.target", 30.0)], Vec::new());
    r0.restart();
    rig.present(&m0());
    wait_for("M0's resume", || r0.phase() == LifecyclePhase::Running);
    assert!(r0.st().runs.last().unwrap().chunks > 0, "a resume");
    assert_eq!(r0.st().sets.len(), 1);
    rig.stop_manager();
}

/// The system clock in another boot (a reboot, for the datalogger).
#[derive(Debug)]
struct BootIdClock {
    inner: Arc<dyn Clock>,
    boot_id: String,
}

impl Clock for BootIdClock {
    fn now(&self) -> chibio_clock::MonoTime {
        self.inner.now()
    }
    fn wall(&self) -> EpochMs {
        self.inner.wall()
    }
    fn boot_ns(&self) -> i64 {
        self.inner.boot_ns()
    }
    fn boot_id(&self) -> String {
        self.boot_id.clone()
    }
    fn wait_until(&self, deadline: Option<chibio_clock::MonoTime>, signal: Option<&chibio_clock::Signal>) -> chibio_clock::WaitOutcome {
        self.inner.wait_until(deadline, signal)
    }
    fn set_system_time(&self, wall: EpochMs) -> Result<(), chibio_clock::ClockError> {
        self.inner.set_system_time(wall)
    }
}
