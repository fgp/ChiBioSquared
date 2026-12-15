//! Phase A's experiment lifecycle, kept **only as the interim caller of
//! the reactors** until WP13b3 moves it to the manager and deletes it
//! (proposal 13, WP13a). It is isolated here: the process management in
//! [`crate::supervisor`] holds no experiment state and never waits on
//! anything in this module.
//!
//! * the experiments (create, end, notes, delete, export, state), their
//!   folders and SQLite metadata, the script library (Rhai);
//! * the thread `sup-experiment`: every `ping_interval` it asks each
//!   running reactor process for its `status` and `lifecycle_state` and
//!   brings its experiment in line with the current one, or `stop`s it: a
//!   device with a stored state in the experiment resumes it
//!   ([`resume_stored`]), else `join` with the experiment's default
//!   configuration (else the standard set, nothing active) and a first
//!   start (`run` without chunks). (The manager's from WP13b3.)
//!   it opens the current experiment in a (re)started datalogger; every
//!   60 s the durability tick (`wal_checkpoint(PASSIVE)`) and the newest
//!   commit time for the clock trust.
//!
//! # Locks
//! `exp_op` (RwLock) serialises `create_experiment` / `end_experiment`
//! (write) against the reconciliation (`try_read`, skipped while an
//! operation runs). `current` guards the cached current experiment and
//! every write of the experiment metadata.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

use chibio_api::control::{
    ControlError, ControlResult, CreateExperiment, ExperimentInfo, ExperimentRef, ExperimentState, ExportRequest,
    ExportResult, JoinRequest, LibraryEntry, LifecyclePhase, LifecycleState, ReactorControl, ReactorStatus,
    RunConfig, RunRequest, RunState, ScriptInfo, ScriptRow,
};
use chibio_api::data::ExperimentFile;
use chibio_api::ids::DeviceId;
use chibio_clock::{Clock, EpochMs};
use chibio_script::library::ScriptLibrary;
use chibio_control::coordinator::resume_stored;
use chibio_control::storage::db::WAL_ALERT_BYTES;
use chibio_control::storage::{ExperimentStore, Io, Layout, StorageError};

use crate::supervisor::{Config, ReactorChild, Supervisor, lock};

/// The largest `resume` chunk: as large as a message allows.
const RESUME_CHUNK: usize = usize::MAX;

/// Interval of the newest-commit scan (and the check of the durability
/// tick).
const COMMIT_SCAN: Duration = Duration::from_secs(60);

fn io_err(e: StorageError) -> ControlError {
    match e {
        StorageError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        StorageError::Invalid(m) if m == "no current experiment" => ControlError::NoExperiment,
        StorageError::Invalid(m) => ControlError::InvalidArgument { message: m },
        e => ControlError::Io { message: e.to_string() },
    }
}

/// Stops the reactor's run if it is in `folder` (any phase but idle).
fn stop_in(client: &impl ReactorControl, folder: &str) -> ControlResult<()> {
    let st = client.lifecycle_state()?;
    match (st.experiment, st.generation) {
        (Some(e), Some(g)) if e == folder => client.stop(&e, g),
        _ => Ok(()),
    }
}

fn validate_name(name: &str, max: usize, what: &str) -> ControlResult<()> {
    let n = name.chars().count();
    if n == 0 || n > max || name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument { message: format!("{what} must be 1-{max} printable characters") });
    }
    Ok(())
}

/// See the module docs.
pub struct Experiments {
    pub(crate) store: ExperimentStore,
    pub(crate) current: Mutex<Option<ExperimentFile>>,
    pub(crate) exp_op: RwLock<()>,
    library: Arc<ScriptLibrary>,
    /// The datalogger instance the current experiment was opened in (a new
    /// instance, or another experiment: open it again).
    pub(crate) opened: Mutex<Option<(u64, Option<String>)>>,
    /// The last `status` of each reactor process (for the published system
    /// state's run states).
    statuses: Mutex<BTreeMap<DeviceId, ReactorStatus>>,
}

impl Experiments {
    /// Cleans up `state/` leftovers, reads the current experiment
    /// (repairing a missing or corrupt pointer *before* any reactor reads
    /// it) and checks its database. Also returns the newest commit time
    /// over all experiments (for the clock trust).
    pub fn new(cfg: &Config, clock: Arc<dyn Clock>) -> anyhow::Result<(Experiments, Option<EpochMs>)> {
        let store = ExperimentStore::new(Layout::new(&cfg.data_dir), Io::new(), clock);
        if let Err(e) = store.cleanup_stale_tmp() {
            tracing::warn!("cleaning up leftovers: {e}");
        }
        let current = match store.current_experiment() {
            Ok(Some(c)) => {
                if c.recovered {
                    tracing::warn!(folder = %c.folder, "current experiment pointer rebuilt by scanning");
                }
                tracing::info!(folder = %c.folder, name = %c.experiment.name, "current experiment");
                Some(c.experiment)
            }
            Ok(None) => {
                tracing::info!("no current experiment");
                None
            }
            Err(e) => {
                tracing::error!("reading the current experiment: {e}");
                None
            }
        };
        let newest = store.list_experiments().iter().filter_map(|e| store.newest_commit_wall(&e.folder)).max();
        // Opens (checks) the current experiment's database and makes
        // whatever the last run left in the WAL durable.
        if let Some(c) = &current
            && let Err(e) = store.tick(&c.folder)
        {
            tracing::error!(folder = %c.folder, "opening the experiment database: {e}");
        }
        let library = ScriptLibrary::with_system(
            cfg.system_script_dir.clone(),
            cfg.script_dir.clone().unwrap_or_else(|| cfg.data_dir.join("scripts")),
        );
        let exp = Experiments {
            store,
            current: Mutex::new(current.clone()),
            exp_op: RwLock::new(()),
            library,
            opened: Mutex::new(None),
            statuses: Mutex::new(BTreeMap::new()),
        };
        if let Some(c) = current {
            exp.sync_devices(&c.folder);
        }
        Ok((exp, newest))
    }

    /// The readable names of the current experiment's reactors.
    pub fn names(&self) -> BTreeMap<DeviceId, String> {
        lock(&self.current).as_ref().map(|c| c.reactor_names.clone()).unwrap_or_default()
    }

    /// The run state of `device` from its last `status`.
    pub fn run_state(&self, device: &DeviceId) -> Option<RunState> {
        lock(&self.statuses).get(device).map(|s| s.run_state.clone())
    }

    /// The current experiment, as `ExperimentInfo`.
    pub fn current_info(&self) -> Option<ExperimentInfo> {
        lock(&self.current).clone().map(|e| self.info(e, true))
    }

    /// The `sup-experiment` thread (see the module docs).
    pub fn run(&self, sup: &Arc<Supervisor>) {
        let mut last_poll: Option<Instant> = None;
        let mut last_commit_scan = Instant::now();
        let mut last_tick = Instant::now();
        let mut wal_watch = WalWatch::new(WAL_ALERT_BYTES);
        while !sup.stopping() {
            self.open_current(sup);
            if last_poll.is_none_or(|t| t.elapsed() >= sup.cfg.ping_interval) {
                last_poll = Some(Instant::now());
                self.poll_reactors(sup);
            }
            if last_commit_scan.elapsed() >= COMMIT_SCAN {
                last_commit_scan = Instant::now();
                let tick_due = last_tick.elapsed() >= sup.cfg.wal_checkpoint_interval;
                if tick_due {
                    last_tick = Instant::now();
                }
                self.commit_scan(sup, tick_due, &mut wal_watch);
            }
            sup.sleep_tick();
        }
    }

    /// The durability tick (every `wal_checkpoint_interval`: every
    /// process's commits become durable) and the newest commit time.
    fn commit_scan(&self, sup: &Supervisor, tick_due: bool, wal_watch: &mut WalWatch) {
        let Some(c) = lock(&self.current).clone() else { return };
        if tick_due {
            match self.store.tick(&c.folder) {
                Ok(r) if r.busy => tracing::debug!("durability tick: busy ({} WAL frames)", r.wal_frames),
                // A reader that never ends its transaction keeps the WAL from
                // being reset: it grows until the disk is full.
                Ok(r) => match wal_watch.observe(r.wal_live_bytes()) {
                    WalAlert::Raised(b) => tracing::error!(
                        "the WAL of {} is {} MB (limit {} MB) after the checkpoint: a reader holds it up (a hung \
                         history query or an external tool?)",
                        c.folder,
                        b >> 20,
                        wal_watch.limit >> 20
                    ),
                    WalAlert::Cleared => tracing::info!("the WAL of {} is back to normal", c.folder),
                    WalAlert::None => {}
                },
                Err(e) => tracing::error!("durability tick: {e}"),
            }
        }
        sup.note_commit_wall(self.store.newest_commit_wall(&c.folder));
    }

    /// Asks each running reactor process for its status and reconciles it,
    /// in parallel. A failure here says nothing about a process's health
    /// (that is `ping`'s, in the process management).
    fn poll_reactors(&self, sup: &Supervisor) {
        let reactors = sup.running_reactors();
        std::thread::scope(|sc| {
            for r in &reactors {
                sc.spawn(move || {
                    let client = r.client.with_deadline(chibio_cq::service::deadlines::LIVENESS);
                    match client.status() {
                        Ok(st) => {
                            lock(&self.statuses).insert(r.device.clone(), st);
                        }
                        Err(e) => tracing::debug!(device = %r.device, "status failed: {e}"),
                    }
                    match client.lifecycle_state() {
                        Ok(l) => self.reconcile(r, &l),
                        Err(e) => tracing::debug!(device = %r.device, "lifecycle_state failed: {e}"),
                    }
                });
            }
        });
    }

    /// Brings the process's experiment in line with the current one, and
    /// refreshes the cached device list when a device joined.
    fn reconcile(&self, r: &ReactorChild, st: &LifecycleState) {
        if st.phase == LifecyclePhase::Running
            && let Some(e) = &st.experiment
        {
            self.note_joined(e, &r.device);
        }
        let Some(_g) = self.exp_read() else { return };
        let current = lock(&self.current).clone();
        let in_current = current.as_ref().is_some_and(|c| st.experiment.as_ref() == Some(&c.folder));
        // Another experiment, an ended one, or a join that never ran
        // (`loaded`): stop it.
        if let (Some(e), Some(g)) = (&st.experiment, st.generation)
            && (!in_current || st.phase == LifecyclePhase::Loaded)
        {
            tracing::info!(device = %r.device, experiment = %e, "stopping the reactor's run");
            if let Err(err) = r.client.stop(e, g) {
                tracing::warn!(device = %r.device, "stop failed: {err}");
                return;
            }
        }
        if let Some(c) = &current
            && (!in_current || st.phase == LifecyclePhase::Loaded)
        {
            tracing::info!(device = %r.device, experiment = %c.folder, "starting the reactor in the current experiment");
            if let Err(e) = self.start_reactor(&r.client, &r.device, c) {
                tracing::warn!(device = %r.device, "starting the run failed: {e}");
            }
        }
    }

    /// Resumes the stored state of `device` in `e`, if it has one; else
    /// `join` with the experiment's default configuration (else the
    /// standard set), nothing active, and a first start.
    fn start_reactor(&self, client: &impl ReactorControl, device: &DeviceId, e: &ExperimentFile) -> ControlResult<()> {
        let stored = chibio_store_read::DbReader::open(&self.store.db_path(&e.folder))
            .and_then(|db| db.state(device))
            .map_err(|err| ControlError::Io { message: format!("reading the stored state of {device}: {err}") })?;
        if !stored.is_empty() {
            let state = stored.into_iter().map(|x| (x.key, x.value)).collect();
            tracing::info!(%device, experiment = %e.folder, "resuming the stored state");
            return resume_stored(client, self.exp_ref(e), state, RESUME_CHUNK).map(|_| ());
        }
        let config = e.default_config.clone().unwrap_or_else(RunConfig::standard);
        let hashes = self.store.script_hashes(&e.folder).map_err(io_err)?;
        let scripts = config
            .scripts
            .into_iter()
            .map(|s| {
                let sha256 = hashes.get(&s.path).cloned().ok_or_else(|| ControlError::NotFound {
                    what: format!("script {} in the experiment's copy of the library", s.path),
                })?;
                Ok(ScriptRow { name: s.name, path: s.path, sha256 })
            })
            .collect::<ControlResult<Vec<_>>>()?;
        let generation = chibio_control::coordinator::random_generation();
        client.join(JoinRequest { experiment: self.exp_ref(e), generation, scripts, activate: Vec::new() })?;
        client.run(RunRequest { experiment: e.folder.clone(), generation, chunks: 0 })
    }

    /// The read side of `exp_op`, or `None` while `create_experiment` /
    /// `end_experiment` runs. A poisoned lock (a panicked writer) still
    /// guards nothing, so it is not "busy".
    pub(crate) fn exp_read(&self) -> Option<RwLockReadGuard<'_, ()>> {
        match self.exp_op.try_read() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// A reactor runs in the experiment: its first commit registered it in
    /// the database; refresh the cached device list.
    fn note_joined(&self, folder: &str, device: &DeviceId) {
        let known =
            lock(&self.current).as_ref().is_none_or(|c| c.folder != folder || c.devices.contains(device));
        if !known {
            self.sync_devices(folder);
        }
    }

    /// Re-reads the joined devices (and names) of the current experiment
    /// from its database.
    fn sync_devices(&self, folder: &str) {
        let mut cur = lock(&self.current);
        let Some(c) = cur.as_mut() else { return };
        if c.folder != folder {
            return;
        }
        match self.store.read_experiment(folder) {
            Ok(e) => {
                for d in e.devices.iter().filter(|d| !c.devices.contains(d)) {
                    tracing::info!(device = %d, experiment = %folder, "device joined the experiment");
                }
                *c = e;
            }
            Err(e) => tracing::error!("reading {folder}: {e}"),
        }
    }

    fn exp_ref(&self, e: &ExperimentFile) -> ExperimentRef {
        ExperimentRef {
            folder: e.folder.clone(),
            path: self.store.layout().experiment_dir(&e.folder).display().to_string(),
            name: e.name.clone(),
        }
    }

    fn info(&self, e: ExperimentFile, current: bool) -> ExperimentInfo {
        ExperimentInfo {
            path: self.store.layout().experiment_dir(&e.folder).display().to_string(),
            db_path: self.store.db_path(&e.folder).display().to_string(),
            file: e,
            current,
        }
    }

    /// Opens the current experiment in a ready datalogger that has not got
    /// it (a new or restarted one; the datalogger also reopens the
    /// pointer's experiment itself at start). Not while an experiment
    /// operation runs: that one opens or closes it.
    pub(crate) fn open_current(&self, sup: &Supervisor) {
        let Some(instance) = sup.datalogger.instance_id() else { return };
        let Some(_r) = self.exp_read() else { return };
        let folder = lock(&self.current).as_ref().map(|c| c.folder.clone());
        let want = Some((instance, folder.clone()));
        if !sup.ds_ready() || *lock(&self.opened) == want {
            return;
        }
        if let Some(f) = &folder {
            match sup.datalogger.open_experiment(f) {
                Ok(()) => tracing::info!(folder = %f, "experiment open in the datalogger"),
                Err(e) => {
                    tracing::warn!(folder = %f, "opening the experiment in the datalogger: {e} (retrying)");
                    return;
                }
            }
        }
        *lock(&self.opened) = want;
    }

    /// At the supervisor's stop: the reactors have committed their final
    /// checkpoints; make them durable and truncate the WAL.
    pub fn close(&self) {
        self.store.close();
    }

    // -----------------------------------------------------------------
    // The experiment calls of `ControlService`
    // -----------------------------------------------------------------

    pub fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        if let Some(n) = &name {
            validate_name(n, 40, "a reactor name")?;
        }
        let mut cur = lock(&self.current);
        let c = cur.as_mut().ok_or(ControlError::NoExperiment)?;
        *c = self.store.set_reactor_name(&c.folder, device, name.as_deref()).map_err(io_err)?;
        Ok(())
    }

    pub fn create_experiment(&self, sup: &Supervisor, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        validate_name(&request.name, 200, "an experiment name")?;
        let _w = self.exp_op.write().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = self.store.current_experiment().map_err(io_err)? {
            return Err(ControlError::ExperimentActive { folder: c.folder });
        }
        if let Some(t) = request.confirm_time {
            sup.apply_confirmation(t)?;
        }
        let trust = sup.trust_now();
        if !trust.is_trusted() {
            return Err(ControlError::ClockUnconfirmed);
        }
        let created = sup.clock.wall();
        let mut exp = self
            .store
            .create_experiment(&request.name, created, trust, BTreeMap::new(), self.library.roots(), &|root, path| {
                self.library.describe(root, path)
            })
            .map_err(io_err)?;
        if let Some(c) = &request.default_config {
            exp = self.store.set_default_config(&exp.folder, c).map_err(io_err)?;
        }
        self.store.set_current(&exp.folder, created).map_err(io_err)?;
        *lock(&self.current) = Some(exp.clone());
        tracing::info!(folder = %exp.folder, name = %exp.name, "experiment created");
        // Before the reactors join: their `open` needs it. A datalogger that
        // is down gets it when it is back (`open_current`); the reactors
        // retry their `open` until then.
        match sup.datalogger.open_experiment(&exp.folder) {
            Ok(()) => {
                let instance = sup.datalogger.instance_id();
                *lock(&self.opened) = instance.map(|i| (i, Some(exp.folder.clone())));
            }
            Err(e) => tracing::warn!(folder = %exp.folder, "opening the experiment in the datalogger: {e} (retrying)"),
        }
        let reactors = sup.live_reactors();
        std::thread::scope(|sc| {
            for rc in &reactors {
                let exp = &exp;
                sc.spawn(move || {
                    // Inside the caller's DEFAULT deadline (30 s); a slower
                    // start is finished by the reconciliation poll.
                    if let Err(e) = self.start_reactor(&rc.client.with_deadline(Duration::from_secs(10)), &rc.device, exp) {
                        tracing::warn!(device = %rc.device, "starting the run failed: {e} (will retry)");
                    }
                });
            }
        });
        Ok(self.info(exp, true))
    }

    pub fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        Ok(self.current_info())
    }

    pub fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        let cur = lock(&self.current).as_ref().map(|c| c.folder.clone());
        let mut v: Vec<ExperimentInfo> = self
            .store
            .list_experiments()
            .into_iter()
            .map(|e| {
                let is = cur.as_deref() == Some(e.folder.as_str());
                self.info(e, is)
            })
            .collect();
        v.reverse();
        Ok(v)
    }

    pub fn end_experiment(&self, sup: &Supervisor) -> ControlResult<ExperimentInfo> {
        let _w = self.exp_op.write().unwrap_or_else(|e| e.into_inner());
        let cur = self.store.current_experiment().map_err(io_err)?.ok_or(ControlError::NoExperiment)?;
        tracing::info!(folder = %cur.folder, "ending the experiment");
        let reactors = sup.live_reactors();
        let folder = cur.folder.as_str();
        let errors: Vec<String> = std::thread::scope(|sc| {
            let hs: Vec<_> = reactors
                .iter()
                .map(|rc| sc.spawn(move || (rc.device.clone(), stop_in(&rc.client, folder))))
                .collect();
            hs.into_iter()
                .filter_map(|h| match h.join() {
                    Ok((_, Ok(()))) => None,
                    Ok((d, Err(ControlError::Unavailable { message }))) => {
                        tracing::warn!(device = %d, "stop: process unreachable ({message}); continuing");
                        None
                    }
                    Ok((d, Err(e))) => Some(format!("{d}: {e}")),
                    Err(_) => Some("a stop thread panicked".into()),
                })
                .collect()
        });
        if !errors.is_empty() {
            return Err(ControlError::Internal {
                message: format!("stop failed ({}); the experiment is still current", errors.join("; ")),
            });
        }
        // The reactors have recorded their final state: the datalogger
        // commits what it holds and stops taking records; then complete the
        // device list, mark the experiment ended, clear the pointer.
        sup.datalogger.close_experiment(&cur.folder).map_err(|e| ControlError::Unavailable {
            message: format!("closing the experiment in the datalogger: {e}; the experiment is still current"),
        })?;
        *lock(&self.opened) = None;
        *lock(&self.current) = Some(cur.experiment.clone());
        self.sync_devices(&cur.folder);
        // `current` guards every metadata write: a concurrent name change
        // cannot interleave with the end.
        let ended = {
            let mut g = lock(&self.current);
            let ended = self.store.end_experiment(&cur.folder, sup.clock.wall()).map_err(io_err)?;
            self.store.clear_current().map_err(io_err)?;
            *g = None;
            ended
        };
        // Everything is committed: a truncating checkpoint leaves the ended
        // experiment's database without a WAL.
        self.store.close();
        tracing::info!(folder = %ended.folder, devices = ended.devices.len(), "experiment ended");
        Ok(self.info(ended, false))
    }

    pub fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        // `current` guards the metadata writes (as for the reactor names),
        // including the end of the experiment.
        let mut cur = lock(&self.current);
        let current_folder = cur.as_ref().map(|c| c.folder.clone());
        let folder = match experiment {
            Some(f) => f,
            None => current_folder.clone().ok_or(ControlError::NoExperiment)?,
        };
        let file = self.store.set_notes(&folder, &notes).map_err(io_err)?;
        let is_current = current_folder.as_deref() == Some(folder.as_str());
        if is_current {
            *cur = Some(file.clone());
        }
        Ok(self.info(file, is_current))
    }

    pub fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        let _w = self.exp_op.write().unwrap_or_else(|e| e.into_inner());
        // Also guards the metadata writes.
        let cur = lock(&self.current);
        if cur.as_ref().is_some_and(|c| c.folder == experiment) {
            return Err(ControlError::InvalidState {
                message: "the current experiment cannot be deleted: end it first".into(),
            });
        }
        self.store.delete_experiment(&experiment).map_err(io_err)?;
        tracing::info!(folder = %experiment, "experiment deleted");
        Ok(())
    }

    pub fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        let current = lock(&self.current).as_ref().map(|c| c.folder.clone());
        let folder = experiment.or(current).ok_or(ControlError::NoExperiment)?;
        let db = self.store.checked_db_path(&folder).map_err(io_err)?;
        let experiment = self
            .list_experiments()?
            .into_iter()
            .find(|e| e.file.folder == folder)
            .ok_or_else(|| ControlError::NotFound { what: format!("experiment {folder}") })?;
        let reactors = experiment
            .file
            .devices
            .iter()
            .map(|d| chibio_control::storage::state::from_db(&db, d))
            .collect::<ControlResult<_>>()?;
        Ok(ExperimentState { experiment, reactors })
    }

    pub fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        let current = lock(&self.current).as_ref().map(|c| c.folder.clone());
        let folder = request.experiment.clone().or(current.clone()).ok_or(ControlError::NoExperiment)?;
        if Some(&folder) == current.as_ref() {
            self.sync_devices(&folder);
        }
        let mut req = request;
        req.experiment = Some(folder);
        chibio_control::storage::export_csv(&self.store, &req).map_err(io_err)
    }

    pub fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        Ok(self.library.list())
    }

    pub fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        self.library.info(path)
    }

    /// The confirmation file's path (`state/time_confirmation.json`).
    pub fn confirmation_path(&self) -> std::path::PathBuf {
        confirmation_path(self.store.layout())
    }

    /// Writes `bytes` to `path` atomically (the store's I/O).
    pub fn write_state_file(&self, path: &Path, bytes: &[u8]) -> Result<(), StorageError> {
        self.store
            .io()
            .create_dir_all(&self.store.layout().root_state_dir())
            .and_then(|()| self.store.io().write_atomic(path, bytes))
    }
}

/// `state/time_confirmation.json` under the data root.
pub fn confirmation_path(layout: &Layout) -> std::path::PathBuf {
    layout.root_state_dir().join("time_confirmation.json")
}

/// Raises the alert when the live WAL size crosses the limit (once, and
/// again after it has been back below it), and reports the recovery.
pub(crate) struct WalWatch {
    limit: u64,
    over: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum WalAlert {
    None,
    Raised(u64),
    Cleared,
}

impl WalWatch {
    pub(crate) fn new(limit: u64) -> Self {
        WalWatch { limit, over: false }
    }

    pub(crate) fn observe(&mut self, live_bytes: u64) -> WalAlert {
        match (self.over, live_bytes > self.limit) {
            (false, true) => {
                self.over = true;
                WalAlert::Raised(live_bytes)
            }
            (true, false) => {
                self.over = false;
                WalAlert::Cleared
            }
            _ => WalAlert::None,
        }
    }
}
