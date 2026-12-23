//! The experiment lifecycle (design.md 7.12) and the reactors' joins (7.10):
//! the manager's.
//!
//! * **Create** builds the experiment in a temporary folder (database,
//!   copy of the library, members), renames it into place, sets the
//!   pointer, opens it in the datalogger and answers; the joins run in the
//!   background, per device. If the datalogger can't open it, the create
//!   fails and the pointer is cleared again (the folder stays,
//!   `half_created`: delete it).
//! * **End** (docs/datasink.md G8): the "ending" mark; `stop` to every
//!   member and every other reactor present (a failing one is restarted by
//!   the supervisor and comes back idle; a member that can't be reached is
//!   absent: nobody waits for it, and once the experiment is closed nothing
//!   it sends tagged with the experiment's id is stored; if its reactor
//!   comes back still running the ended experiment, its join sequence
//!   stops it); `flush` with sync, again each second while the datalogger
//!   is unavailable, up to the caller's deadline; the end written;
//!   `close_experiment` (its own deadline, `LONG`: a large database on
//!   slow flash); the pointer cleared. A step that fails leaves the
//!   experiment half-ended (still current); ending it again runs the same
//!   steps (each is idempotent).
//! * **Nothing is repaired automatically.** [`Lifecycle::experiments`]
//!   marks every experiment `complete`, `current`, `half_created` or
//!   `half_ended`; the user ends or deletes it.
//! * **Joins** ([`Lifecycle::kick`]): one task per device runs the
//!   sequence of design.md 7.10 at each presence notice, one sequence per device at a
//!   time; a notice meanwhile asks again afterwards. A failure is retried
//!   with back-off (1 s doubling to 60 s, reset by a success or a new
//!   notice; unlimited); a script error waits for the next notice; a gone
//!   reactor stops the work on its device. The join status is kept per
//!   device ([`Lifecycle::join_status`]). No RPC caller waits for a join
//!   (docs/datasink.md G8): create and `add_device` answer at once.
//! * **The manager's own record** (docs/datasink.md 2, 5.3): the members'
//!   scripts (the first start's and those `add_script` added: a resume
//!   joins with them) and whether a member's first start joined
//!   (`members.joined_at`); the reactor sends no run keys. The error of a
//!   refused `join`, `resume` or `run` is the join status' `join_error`.
//! * **A join counts once it is confirmed** (docs/datasink.md 5.3): every
//!   sequence opens the experiment in the datalogger (idempotent), which
//!   answers the experiment's id and this boot's `time_base` row (it
//!   writes the row if the boot has none: the datalogger is the table's
//!   only writer); the join carries the row, the `run` the id, which the
//!   reactor tags everything it writes with until it stops (design.md
//!   6.10). A first start is `join`, `run` (no script is switched on), the
//!   system defaults, then `flush` with sync, and only then the join
//!   recorded. A member without a recorded join starts afresh,
//!   running `lifecycle("check")` and `lifecycle("enabled")` again; one
//!   with it resumes its stored state. A resume is confirmed the same way
//!   (`flush` with sync). A reactor found running whose run this manager
//!   has not confirmed (a failed flush after `run`, or a restart of the
//!   manager) is confirmed by the flush alone: a failed flush is retried
//!   with back-off, the reactor is never restarted for it (G8; once the
//!   datalogger is back every owner reconnects with its full state).
//!   While the flush keeps failing, `manager/alert/join/<device>` says so
//!   (a warning; null once confirmed, or once the device is gone).
//!
//! Lifecycle operations are serialised (`op`) and each runs in a task of
//! its own: a caller that gives up (its deadline, a closed connection)
//! does not cut an operation in half.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::control::{
    ControlError, ControlResult, CreateExperiment, ExperimentCondition,
    ExperimentEntry, ExperimentInfo, ExperimentRef, ExperimentState, ExportCursor, ExportPage, JoinRequest,
    LifecyclePhase, LifecycleState, MemberSpec, Presence, ResumeChunk, RunConfig, RunRequest, ScriptRow, ScriptSpec,
    StopReport,
};
use chibio_api::data::ExperimentFile;
use chibio_api::ids::DeviceId;
use chibio_api::stream::{Entry, OpenedExperiment, PlainValue, keys};
use chibio_api::time::{ClockTrust, TimeStatus};
use chibio_clock::Clock;
#[cfg(test)]
use chibio_clock::EpochMs;
use crate::storage::{ExperimentStore, Io, Layout, Listed, NewExperiment, StorageError};
use chibio_cq::MonoNs;
use chibio_cq::services::{datalogger as dl_wire, reactor as reactor_wire, supervisor as supervisor_wire};
use chibio_script::library::ScriptLibrary;
use tokio::sync::Notify;

use crate::forward::{Forwarder, Target};
use crate::live::{EXPERIMENT_KEY, Live, join_alert_key, join_key, name_key};
use crate::local::PresenceRecord;

/// The intervals of the lifecycle; tests shorten them.
#[derive(Clone, Debug)]
pub struct Timing {
    /// A failed join sequence waits this long first, doubling up to
    /// `backoff_max`.
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
    /// The end's `flush` is sent again after this while the datalogger is
    /// unavailable.
    pub flush_retry: Duration,
    /// At the start, `open_experiment` of the current experiment is sent
    /// again after this until it goes through.
    pub open_retry: Duration,
    /// Deadline of each call of a join sequence (but `run` and `stop`:
    /// their rows' `STOP`).
    pub call: Duration,
    /// The end waits at most this long after a member's `stop` for the
    /// values it released to reach the live view ([`STOP_REPORT_WAIT`]).
    pub stop_report_wait: Duration,
    /// How often it looks meanwhile.
    pub stop_report_poll: Duration,
}

/// How long the end waits after a member's `stop` for the values the stop
/// released (its [`StopReport`]) to appear in the live view, applied by
/// the datalogger: the adapters thread reports them after its current HAL
/// step, with a checkpoint at most once a second. Then a warning, and the
/// end goes on (design.md 7.10).
pub const STOP_REPORT_WAIT: Duration = Duration::from_secs(5);

impl Default for Timing {
    fn default() -> Self {
        Timing {
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(60),
            flush_retry: Duration::from_secs(1),
            open_retry: Duration::from_secs(1),
            call: chibio_cq::service::deadlines::DEFAULT,
            stop_report_wait: STOP_REPORT_WAIT,
            stop_report_poll: Duration::from_millis(100),
        }
    }
}

/// The join status of a device (design.md 7.10): what its last sequence did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct JoinStatus {
    /// Sequences run.
    pub runs: u64,
    /// Failed sequences since the last success or notice.
    pub failures: u32,
    /// The wait before the next try, while retrying.
    pub backoff: Option<Duration>,
    /// The last failure (cleared by a success).
    pub last_failure: Option<String>,
    /// What the last successful sequence did.
    pub last_action: Option<String>,
    /// The generation of the last join.
    pub generation: Option<u64>,
    /// The experiment (folder) of the run this manager confirmed; `None`
    /// once it is stopped, or before.
    pub experiment: Option<String>,
    /// The error of the last refused `join`, `resume` or `run` (cleared by
    /// a run that starts).
    pub join_error: Option<String>,
}

/// One device's join engine.
#[derive(Default)]
struct DeviceJoin {
    notify: Notify,
    /// Held while a sequence runs; the end takes it to wait for one.
    seq: tokio::sync::Mutex<()>,
    status: Mutex<JoinStatus>,
    /// The generation whose join this manager confirmed (committed).
    confirmed: Mutex<Option<u64>>,
    /// Since when its run's confirmation keeps failing
    /// (`manager/alert/join/<device>`).
    unconfirmed_since: Mutex<Option<chibio_clock::EpochMs>>,
}

/// How a join sequence failed.
enum Fail {
    /// Retried with back-off.
    Retry(String),
    /// A script error: waits for the next notice.
    Script(String),
}

impl From<ControlError> for Fail {
    fn from(e: ControlError) -> Fail {
        match e {
            ControlError::Script { .. } => Fail::Script(e.to_string()),
            e => Fail::Retry(e.to_string()),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_err(e: StorageError) -> ControlError {
    match e {
        StorageError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        StorageError::Invalid(m) => ControlError::InvalidArgument { message: m },
        e => ControlError::Io { message: e.to_string() },
    }
}

fn internal(e: impl std::fmt::Display) -> ControlError {
    ControlError::Internal { message: e.to_string() }
}

fn invalid_state(message: impl Into<String>) -> ControlError {
    ControlError::InvalidState { message: message.into() }
}

fn validate_name(name: &str, what: &str) -> ControlResult<()> {
    if name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument { message: format!("{what} must be printable characters, not only spaces") });
    }
    Ok(())
}

/// Runs blocking work (file and database I/O) off the runtime's workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> ControlResult<T> + Send + 'static) -> ControlResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}

/// The condition of an experiment (design.md 7.12), `current` naming the pointer's
/// folder.
pub fn condition(e: &ExperimentFile, current: Option<&str>) -> ExperimentCondition {
    let is_current = current == Some(e.folder.as_str());
    match (is_current, e.ending.is_some(), e.ended.is_some()) {
        (true, false, false) => ExperimentCondition::Current,
        (true, _, _) => ExperimentCondition::HalfEnded,
        (false, _, true) => ExperimentCondition::Complete,
        (false, true, false) => ExperimentCondition::HalfEnded,
        (false, false, false) => ExperimentCondition::HalfCreated,
    }
}

/// See the module docs.
pub struct Lifecycle {
    store: ExperimentStore,
    library: Arc<ScriptLibrary>,
    fwd: Arc<Forwarder>,
    presence: Arc<PresenceRecord>,
    clock: Arc<dyn Clock>,
    timing: Timing,
    /// Serialises create, end, `add_device`, `add_script` and delete.
    op: tokio::sync::Mutex<()>,
    devices: Mutex<BTreeMap<DeviceId, Arc<DeviceJoin>>>,
    /// The manager's keys (`manager/…`) go there.
    live: Arc<Live>,
    /// The `manager/name/<device>` keys set.
    names: Mutex<BTreeMap<DeviceId, String>>,
    /// The system defaults of script settings (design.md 7.13).
    defaults: Arc<crate::defaults::DefaultsFile>,
}

impl Lifecycle {
    pub fn new(
        data_root: PathBuf,
        library: Arc<ScriptLibrary>,
        fwd: Arc<Forwarder>,
        presence: Arc<PresenceRecord>,
        timing: Timing,
        live: Arc<Live>,
    ) -> Arc<Lifecycle> {
        let clock: Arc<dyn Clock> = chibio_clock::SystemClock::shared();
        let defaults = Arc::new(crate::defaults::DefaultsFile::new(&data_root));
        Arc::new(Lifecycle {
            defaults,
            store: ExperimentStore::new(Layout::new(data_root), Io::new(), clock.clone()),
            library,
            fwd,
            presence,
            clock,
            timing,
            op: tokio::sync::Mutex::new(()),
            devices: Mutex::new(BTreeMap::new()),
            live,
            names: Mutex::new(BTreeMap::new()),
        })
    }

    /// The system defaults of script settings.
    pub fn defaults(&self) -> &Arc<crate::defaults::DefaultsFile> {
        &self.defaults
    }

    /// Sets the system defaults of the scripts `scripts` in `device`, which
    /// just made its first start (design.md 7.13), as a user's writes. A
    /// write the reactor refuses, or that fails, is logged and skipped:
    /// the start goes on.
    async fn write_defaults(&self, device: &DeviceId, scripts: &[String]) {
        let defaults = self.defaults.clone();
        let all = match blocking(move || defaults.all()).await {
            Ok(all) => all,
            Err(e) => {
                tracing::warn!(%device, "the system defaults cannot be read, none set: {e}");
                return;
            }
        };
        use reactor_wire::set_value as m;
        for (name, value) in crate::defaults::for_scripts(&all, scripts) {
            let req = m::Request { key: keys::var(name), value: PlainValue::from(value.clone()) };
            match self.reactor::<_, PlainValue>(device, m::NAME, m::ID, false, &req, self.timing.call).await {
                Ok(_) => tracing::info!(%device, %name, %value, "system default set"),
                Err(e) => tracing::warn!(%device, %name, %value, "system default not set: {e}"),
            }
        }
    }

    /// `set_variable_meta` (design.md 7.14): overrides one metadata field of
    /// a variable of the current experiment. The variable must exist on some
    /// reactor (`NotFound` else); the key is set on every reactor that has
    /// it, and the answer names the reactors that took it. A reactor that
    /// refuses is not an error — reactors may run different versions of a
    /// script, and one whose script declares `record: true` refuses to have
    /// it taken away. An empty answer means every reactor refused.
    pub async fn set_variable_meta(
        &self,
        name: chibio_api::vars::VarName,
        field: String,
        value: chibio_api::vars::Value,
    ) -> ControlResult<Vec<DeviceId>> {
        let c = self.current_file().await?.ok_or(ControlError::NoExperiment)?;
        let (store, folder) = (self.store.clone(), c.folder.clone());
        let members = blocking(move || store.members(&folder).map_err(io_err)).await?;
        let var_key = keys::var(&name);
        let mut have: Vec<DeviceId> = Vec::new();
        for m in &members {
            let entries = self.live.state(Some(&m.device), &var_key)?;
            if entries.iter().any(|e| e.key == var_key && e.value.is_some()) {
                have.push(m.device.clone());
            }
        }
        if have.is_empty() {
            return Err(ControlError::NotFound {
                what: format!("variable {name} on a reactor of {}", c.folder),
            });
        }
        let key = keys::meta(&var_key, &field);
        let mut applied = Vec::new();
        use reactor_wire::set_value as m;
        for device in have {
            let req = m::Request { key: key.clone(), value: PlainValue::from(value.clone()) };
            match self.reactor::<_, PlainValue>(&device, m::NAME, m::ID, false, &req, self.timing.call).await {
                Ok(_) => {
                    tracing::info!(%device, %key, "variable metadata set");
                    applied.push(device);
                }
                Err(e) => tracing::info!(%device, %key, "variable metadata refused: {e}"),
            }
        }
        Ok(applied)
    }

    /// Every variable that is recorded on some reactor of the experiment,
    /// declared or overridden alike (design.md 7.14). Read from the live
    /// view, so a reactor whose state has not arrived yet contributes
    /// nothing — this is a convenience, not a guarantee.
    fn recorded_anywhere(&self, members: &[crate::storage::db::Member]) -> BTreeSet<chibio_api::vars::VarName> {
        let mut out = BTreeSet::new();
        for m in members {
            let Ok(entries) = self.live.state(Some(&m.device), keys::VAR) else { continue };
            for e in entries {
                let Some(n) = keys::var_name(&e.key) else { continue };
                if e.meta.as_ref().is_some_and(|x| x.record)
                    && let Ok(v) = chibio_api::vars::VarName::new(n)
                {
                    out.insert(v);
                }
            }
        }
        out
    }

    /// Gives `device` `record: true` for every variable that is recorded on
    /// some other reactor of the experiment and that `device` has without
    /// recording it already (design.md 7.14). Called after a first start and
    /// after `add_script`. Failures are logged and skipped, like the system
    /// defaults.
    async fn write_meta_overrides(&self, device: &DeviceId, members: &[crate::storage::db::Member]) {
        let recorded = self.recorded_anywhere(members);
        if recorded.is_empty() {
            return;
        }
        let Ok(entries) = self.live.state(Some(device), keys::VAR) else {
            tracing::warn!(%device, "the live state cannot be read: no metadata propagated");
            return;
        };
        let mine: BTreeMap<&str, bool> = entries
            .iter()
            .filter(|e| e.value.is_some())
            .filter_map(|e| Some((keys::var_name(&e.key)?, e.meta.as_ref().is_some_and(|x| x.record))))
            .collect();
        use reactor_wire::set_value as m;
        for name in &recorded {
            // Already recorded there: nothing to do. A variable the live
            // view does not show is still sent — at a first start the new
            // reactor's own state has not reached the manager yet, and a
            // reactor answers `NotFound` for a variable it does not have,
            // which is ignored below.
            if mine.get(name.as_str()) == Some(&true) {
                continue;
            }
            let key = keys::meta(&keys::var(name), chibio_api::vars::META_RECORD);
            let req = m::Request { key: key.clone(), value: PlainValue::Bool(true) };
            match self.reactor::<_, PlainValue>(device, m::NAME, m::ID, false, &req, self.timing.call).await {
                Ok(_) => tracing::info!(%device, %key, "recorded like the other reactors"),
                // A variable this reactor does not have is the ordinary case
                // when it runs other scripts: not a problem.
                Err(ControlError::NotFound { .. }) => {}
                Err(e) => tracing::warn!(%device, %key, "metadata not propagated: {e}"),
            }
        }
    }

    /// The store (read-only uses: the script calls).
    pub fn store(&self) -> &ExperimentStore {
        &self.store
    }

    /// At the manager's start (on its runtime): opens the current
    /// experiment in the datalogger, again every `open_retry` until it went
    /// through (the datalogger opens the pointer's experiment at its own
    /// start too; this covers one that was down). Repairs nothing.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            me.publish().await;
            loop {
                let cur = match me.current_file().await {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::error!("reading the current experiment: {e}");
                        return;
                    }
                };
                let Some(c) = cur.filter(|c| c.ending.is_none() && c.ended.is_none()) else { return };
                match me.open_in_datalogger(&c.folder).await {
                    Ok(_) => {
                        tracing::info!(folder = %c.folder, "current experiment open in the datalogger");
                        return;
                    }
                    Err(e) => tracing::debug!(folder = %c.folder, "open_experiment: {e}; retrying"),
                }
                tokio::time::sleep(me.timing.open_retry).await;
            }
        });
    }

    // -----------------------------------------------------------------
    // Calls to the stack

    fn deadline(d: Duration) -> MonoNs {
        MonoNs::now().saturating_add(d)
    }

    async fn reactor<Req: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        device: &DeviceId,
        name: &'static str,
        id: u16,
        urgent: bool,
        req: &Req,
        d: Duration,
    ) -> ControlResult<T> {
        self.fwd.call(Target::Reactor(device.clone()), name, id, urgent, req, Self::deadline(d)).await
    }

    async fn lifecycle_state(&self, device: &DeviceId) -> ControlResult<LifecycleState> {
        use reactor_wire::lifecycle_state as m;
        self.reactor(device, m::NAME, m::ID, false, &m::Request {}, self.timing.call).await
    }

    async fn stop(&self, device: &DeviceId, experiment: &str, generation: u64) -> ControlResult<StopReport> {
        use reactor_wire::stop as m;
        let req = m::Request { experiment: experiment.to_string(), generation };
        self.reactor(device, m::NAME, m::ID, true, &req, m::DEADLINE).await
    }

    async fn supervisor<Req: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        name: &'static str,
        id: u16,
        req: &Req,
        d: Duration,
    ) -> ControlResult<T> {
        self.fwd.call(Target::Supervisor, name, id, false, req, Self::deadline(d)).await
    }

    async fn time_status(&self) -> ControlResult<TimeStatus> {
        use supervisor_wire::time_status as m;
        self.supervisor(m::NAME, m::ID, &m::Request {}, m::DEADLINE).await
    }

    /// `open_experiment`: the experiment's id and this boot's time base
    /// row (the datalogger writes it if there is none).
    async fn open_in_datalogger(&self, folder: &str) -> ControlResult<OpenedExperiment> {
        use dl_wire::open_experiment as m;
        let req = m::Request { folder: folder.to_string() };
        self.fwd.call(Target::Datalogger, m::NAME, m::ID, false, &req, Self::deadline(m::DEADLINE)).await
    }

    /// `close_experiment` (its own deadline, `LONG`; idempotent).
    async fn close_in_datalogger(&self, folder: &str) -> ControlResult<()> {
        use dl_wire::close_experiment as m;
        let req = m::Request { folder: folder.to_string() };
        self.fwd.call(Target::Datalogger, m::NAME, m::ID, false, &req, Self::deadline(m::DEADLINE)).await
    }

    /// The datalogger's `flush`: everything it read committed; with `sync`
    /// also synced to disk (docs/datasink.md 5.3).
    async fn flush(&self, sync: bool, d: Duration) -> ControlResult<()> {
        use dl_wire::flush as m;
        self.fwd.call(Target::Datalogger, m::NAME, m::ID, false, &m::Request { sync }, Self::deadline(d)).await
    }


    // -----------------------------------------------------------------
    // Reading

    /// The experiment the pointer names (whatever its condition).
    async fn current_file(&self) -> ControlResult<Option<ExperimentFile>> {
        let store = self.store.clone();
        blocking(move || Ok(store.current_experiment().map_err(io_err)?.map(|c| c.experiment))).await
    }

    fn info(&self, file: ExperimentFile, current: bool) -> ExperimentInfo {
        ExperimentInfo {
            path: self.store.layout().experiment_dir(&file.folder).display().to_string(),
            db_path: self.store.db_path(&file.folder).display().to_string(),
            file,
            current,
        }
    }

    fn exp_ref(&self, e: &ExperimentFile) -> ExperimentRef {
        ExperimentRef {
            folder: e.folder.clone(),
            path: self.store.layout().experiment_dir(&e.folder).display().to_string(),
            name: e.name.clone(),
        }
    }

    /// The experiment `folder` (`None`: the current one).
    pub async fn experiment_info(&self, folder: Option<String>) -> ControlResult<ExperimentInfo> {
        let cur = self.current_file().await?;
        let cur_folder = cur.as_ref().map(|c| c.folder.clone());
        match folder {
            None => cur.map(|c| self.info(c, true)).ok_or(ControlError::NoExperiment),
            Some(f) => {
                let store = self.store.clone();
                let ff = f.clone();
                let file = blocking(move || store.read_experiment(&ff).map_err(io_err)).await?;
                Ok(self.info(file, cur_folder.as_deref() == Some(f.as_str())))
            }
        }
    }

    /// `current_experiment`: from the pointer.
    pub async fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        Ok(self.current_file().await?.map(|c| self.info(c, true)))
    }

    /// The manager's keys of the current experiment (design.md 7.8):
    /// `manager/experiment` and `manager/name/<device>`.
    pub async fn publish(&self) {
        let cur = match self.current_experiment().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!("reading the current experiment: {e}");
                return;
            }
        };
        let names = cur.as_ref().map(|c| c.file.reactor_names.clone()).unwrap_or_default();
        let plain = cur.as_ref().and_then(|c| serde_json::to_value(c).ok()).and_then(|j| PlainValue::from_json(&j));
        self.live.set_key(EXPERIMENT_KEY.to_string(), plain);
        self.live.set_experiment(cur.as_ref().map(|c| PathBuf::from(&c.db_path)));
        let mut set = lock(&self.names);
        for d in set.keys().filter(|d| !names.contains_key(*d)) {
            self.live.set_key(name_key(d), None);
        }
        for (d, n) in &names {
            self.live.set_key(name_key(d), Some(PlainValue::String(n.clone())));
        }
        *set = names;
    }

    fn publish_join(&self, device: &DeviceId, st: &JoinStatus) {
        let mut m = BTreeMap::new();
        m.insert("runs".to_string(), PlainValue::Int(st.runs as i64));
        m.insert("failures".to_string(), PlainValue::Int(st.failures as i64));
        if let Some(b) = st.backoff {
            m.insert("backoff_s".to_string(), PlainValue::Float(b.as_secs_f64()));
        }
        if let Some(f) = &st.last_failure {
            m.insert("last_failure".to_string(), PlainValue::String(f.clone()));
        }
        if let Some(a) = &st.last_action {
            m.insert("last_action".to_string(), PlainValue::String(a.clone()));
        }
        if let Some(g) = st.generation {
            m.insert("generation".to_string(), PlainValue::String(g.to_string()));
        }
        if let Some(e) = &st.experiment {
            m.insert("experiment".to_string(), PlainValue::String(e.clone()));
        }
        if let Some(e) = &st.join_error {
            m.insert("join_error".to_string(), PlainValue::String(e.clone()));
        }
        self.live.set_key(join_key(device), Some(PlainValue::Map(m)));
    }

    /// `experiments`: every experiment with its condition, newest first. A
    /// temporary folder (an interrupted creation) is listed half-created,
    /// by its folder name.
    pub async fn experiments(&self) -> ControlResult<Vec<ExperimentEntry>> {
        let store = self.store.clone();
        let (all, cur) = blocking(move || {
            let cur = store.current_folder().map_err(io_err)?;
            Ok((store.list_all(), cur))
        })
        .await?;
        let mut v: Vec<ExperimentEntry> = all
            .into_iter()
            .map(|l| match l {
                Listed::Experiment(e) => {
                    let condition = condition(&e, cur.as_deref());
                    let current = cur.as_deref() == Some(e.folder.as_str());
                    ExperimentEntry { info: self.info(e, current), condition }
                }
                Listed::Temporary { folder, modified } => ExperimentEntry {
                    info: self.info(
                        ExperimentFile {
                            // (Its database is not read: no id.)
                            id: chibio_api::ids::ExperimentId::from_bits(0),
                            name: folder.clone(),
                            folder,
                            created: modified,
                            created_clock: ClockTrust::Unconfirmed,
                            devices: Vec::new(),
                            reactor_names: BTreeMap::new(),
                            ending: None,
                            ended: None,
                            notes: String::new(),
                            default_config: None,
                        },
                        false,
                    ),
                    condition: ExperimentCondition::HalfCreated,
                },
            })
            .collect();
        v.reverse();
        Ok(v)
    }

    /// `experiment_state`: the members' (and any other joined device's)
    /// scripts and stored state.
    pub async fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        let info = self.experiment_info(experiment).await?;
        blocking(move || {
            let db = PathBuf::from(&info.db_path);
            let reactors = info
                .file
                .devices
                .iter()
                .map(|d| crate::storage::state::from_db(&db, d))
                .collect::<ControlResult<_>>()?;
            Ok(ExperimentState { experiment: info, reactors })
        })
        .await
    }

    /// `export`: CSV files per device in the experiment's `export/` folder.
    /// One page of a device's CSV file (`storage::export::export_page`).
    pub async fn export_page(&self, folder: String, device: DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
        let store = self.store.clone();
        blocking(move || {
            crate::storage::export::export_page(&store, &folder, &device, page.as_ref(), crate::storage::export::PAGE_ROWS)
                .map_err(io_err)
        })
        .await
    }

    // -----------------------------------------------------------------
    // The lifecycle

    /// Runs `f` as an operation of its own: serialised with the others, in
    /// its own task.
    async fn operation<T, F>(self: &Arc<Self>, f: impl FnOnce(Arc<Self>) -> F + Send + 'static) -> ControlResult<T>
    where
        T: Send + 'static,
        F: std::future::Future<Output = ControlResult<T>> + Send + 'static,
    {
        let me = self.clone();
        tokio::spawn(async move {
            let _op = me.op.lock().await;
            let r = f(me.clone()).await;
            me.publish().await;
            r
        })
        .await
        .map_err(internal)?
    }

    /// Checks a member's scripts against the library; `InvalidArgument`
    /// with every error.
    async fn check_member(&self, m: &MemberSpec) -> ControlResult<()> {
        let config = RunConfig { scripts: m.scripts.clone() };
        let lib = self.library.clone();
        let check = blocking(move || Ok(lib.check_config(&config).check)).await?;
        if check.errors.is_empty() {
            Ok(())
        } else {
            let list: Vec<String> = check.errors.into_iter().map(|e| e.message).collect();
            Err(ControlError::InvalidArgument { message: format!("{}: {}", m.device, list.join("; ")) })
        }
    }

    /// `create_experiment` (see the module docs).
    pub async fn create(self: &Arc<Self>, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        validate_name(&request.name, "an experiment name")?;
        let mut seen = std::collections::BTreeSet::new();
        for m in &request.members {
            if !seen.insert(m.device.clone()) {
                return Err(ControlError::InvalidArgument { message: format!("{} is listed twice", m.device) });
            }
        }
        self.operation(move |me| async move {
            if let Some(c) = me.current_file().await? {
                return Err(ControlError::ExperimentActive { folder: c.folder });
            }
            // An untrusted clock is set to the client's time (the web UI's
            // browser time) and confirmed by the supervisor first; without
            // one the create is refused. A trusted clock is left alone.
            let mut trust = me.time_status().await?.trust;
            if !trust.is_trusted()
                && let Some(t) = request.confirm_time
            {
                use supervisor_wire::confirm_time as m;
                trust = me.supervisor::<_, TimeStatus>(m::NAME, m::ID, &m::Request { now: t }, m::DEADLINE).await?.trust;
                if !trust.is_trusted() {
                    trust = me.time_status().await?.trust;
                }
            }
            if !trust.is_trusted() {
                return Err(ControlError::ClockUnconfirmed);
            }
            let created = me.clock.wall();
            for m in &request.members {
                me.check_member(m).await?;
            }
            let new = NewExperiment {
                name: request.name.clone(),
                created,
                created_clock: trust,
                reactor_names: BTreeMap::new(),
                default_config: request.default_config.clone(),
                members: request.members.clone(),
            };
            let (store, lib) = (me.store.clone(), me.library.clone());
            let exp = blocking(move || {
                let e = store
                    .create_experiment(&new, lib.roots(), &|root, path| lib.describe(root, path))
                    .map_err(io_err)?;
                store.set_current(&e.folder, created).map_err(io_err)?;
                Ok(e)
            })
            .await?;
            if let Err(e) = me.open_in_datalogger(&exp.folder).await {
                // Without the datalogger nothing of the experiment would be
                // recorded: the create fails, the pointer goes (the folder
                // stays, half-created, for the user to delete).
                tracing::warn!(folder = %exp.folder, "open_experiment: {e}; the create fails");
                let store = me.store.clone();
                if let Err(c) = blocking(move || store.clear_current().map_err(io_err)).await {
                    tracing::error!(folder = %exp.folder, "clearing the pointer after a failed create: {c}");
                }
                // Then closed (idempotent): the datalogger may have opened
                // it after all (its own retry, or a late end of this call).
                // An open that ends after this close finds the pointer
                // cleared and closes it itself (review 3, B1).
                if let Err(c) = me.close_in_datalogger(&exp.folder).await {
                    tracing::warn!(folder = %exp.folder, "close_experiment after a failed create: {c}");
                }
                return Err(ControlError::Unavailable {
                    message: format!(
                        "the datalogger could not open the experiment ({e}); it is left half-created in {}: delete it and create it again",
                        exp.folder
                    ),
                });
            }
            tracing::info!(folder = %exp.folder, name = %exp.name, members = exp.devices.len(), "experiment created");
            for d in &exp.devices {
                me.kick(d);
            }
            Ok(me.info(exp, true))
        })
        .await
    }

    /// `add_device`: a new member of the current experiment, then its join.
    pub async fn add_device(self: &Arc<Self>, member: MemberSpec) -> ControlResult<()> {
        self.operation(move |me| async move {
            let c = me.current_file().await?.ok_or(ControlError::NoExperiment)?;
            if c.ending.is_some() || c.ended.is_some() {
                return Err(invalid_state(format!("experiment {} is ending", c.folder)));
            }
            let store = me.store.clone();
            let folder = c.folder.clone();
            let members = blocking(move || store.members(&folder).map_err(io_err)).await?;
            if members.iter().any(|m| m.device == member.device) {
                return Err(invalid_state(format!("{} is a member already", member.device)));
            }
            me.check_member(&member).await?;
            let store = me.store.clone();
            let folder = c.folder.clone();
            let at = me.clock.wall();
            let m2 = member.clone();
            blocking(move || store.add_member(&folder, &m2, at).map_err(io_err)).await?;
            tracing::info!(device = %member.device, folder = %c.folder, "device added");
            me.kick(&member.device);
            Ok(())
        })
        .await
    }

    /// `add_script` (design.md 7.4): a script of the experiment's copy of
    /// the library added to a member's running reactor, switched off. The
    /// current experiment (not ending), a member, its reactor running this
    /// experiment with a run this manager confirmed (else `InvalidState`:
    /// add it once the reactor has joined), the path in the experiment's
    /// `scripts` table (else `NotFound`); then, between two join sequences
    /// of the device, the script into the member's scripts (the manager's
    /// own record, docs/datasink.md 2: a resume joins with it) and the
    /// reactor's `add_script` (it checks the rest, as at a join). A refusal
    /// takes the script out of the record again; a call that timed out or
    /// could not be sent leaves it in (the reactor may have taken it: at
    /// worst a resume has it, switched off).
    pub async fn add_script(self: &Arc<Self>, device: DeviceId, script: ScriptSpec) -> ControlResult<()> {
        self.operation(move |me| async move {
            let c = me.current_file().await?.ok_or(ControlError::NoExperiment)?;
            if c.ending.is_some() || c.ended.is_some() {
                return Err(invalid_state(format!("experiment {} is ending", c.folder)));
            }
            let (store, folder) = (me.store.clone(), c.folder.clone());
            let (members, hashes) = blocking(move || {
                Ok((store.members(&folder).map_err(io_err)?, store.script_hashes(&folder).map_err(io_err)?))
            })
            .await?;
            let Some(member) = members.iter().find(|m| m.device == device).cloned() else {
                return Err(invalid_state(format!("{device} is not a member of {}", c.folder)));
            };
            let sha256 = hashes.get(&script.path).cloned().ok_or_else(|| ControlError::NotFound {
                what: format!("script file {} in the experiment's copy of the library", script.path),
            })?;
            let dj = me.device(&device);
            let _seq = dj.seq.lock().await;
            let st = me.lifecycle_state(&device).await?;
            let generation = match (st.phase, st.experiment.as_deref(), st.generation) {
                (LifecyclePhase::Running, Some(e), Some(g)) if e == c.folder && *lock(&dj.confirmed) == Some(g) => g,
                _ => {
                    return Err(invalid_state(format!(
                        "{device} has not joined {} yet: add the script once it runs",
                        c.folder
                    )));
                }
            };
            use reactor_wire::add_script as m;
            let row = ScriptRow { name: script.name.clone(), path: script.path.clone(), sha256 };
            let before = member.scripts.clone();
            let mut after = before.clone();
            after.push(row.clone());
            me.set_member_scripts(&c.folder, &device, after).await?;
            let req = m::Request { experiment: c.folder.clone(), generation, script: row };
            if let Err(e) = me.reactor::<_, ()>(&device, m::NAME, m::ID, false, &req, m::DEADLINE).await {
                if !matches!(e, ControlError::Timeout { .. } | ControlError::Unavailable { .. }) {
                    me.set_member_scripts(&c.folder, &device, before).await?;
                }
                return Err(e);
            }
            tracing::info!(%device, script = %script.name, path = %script.path, folder = %c.folder, "script added");
            // The new script's variables are recorded like the others
            // (design.md 7.14).
            me.write_meta_overrides(&device, &members).await;
            Ok(())
        })
        .await
    }

    /// `end_experiment` (see the module docs).
    pub async fn end(self: &Arc<Self>, deadline: MonoNs) -> ControlResult<ExperimentInfo> {
        self.operation(move |me| async move {
            let c = me.current_file().await?.ok_or(ControlError::NoExperiment)?;
            me.finish_end(&c.folder, deadline).await
        })
        .await
    }

    /// The steps of the end, each idempotent (the end of a half-ended
    /// experiment runs them again).
    async fn finish_end(self: &Arc<Self>, folder: &str, deadline: MonoNs) -> ControlResult<ExperimentInfo> {
        tracing::info!(%folder, "ending the experiment");
        // 1. The ending mark: no join from now on.
        let (store, f, at) = (self.store.clone(), folder.to_string(), self.clock.wall());
        blocking(move || store.set_ending(&f, at).map_err(io_err)).await?;
        // 2. Stop every member, and every other reactor present (a device
        // not yet marked present, e.g. right after a restart of the manager,
        // is asked all the same). The end goes on whatever fails: a reactor
        // that can't be stopped nor restarted now is stopped by its next
        // join sequence (it runs in an experiment that is not current). A
        // member not stopped is absent: the end does not wait for it
        // (docs/datasink.md G8); once the experiment is closed nothing it
        // sends is stored (design.md 6.10).
        let (store, f) = (self.store.clone(), folder.to_string());
        let file = blocking(move || store.read_experiment(&f).map_err(io_err)).await?;
        let mut devices: BTreeSet<DeviceId> = file.devices.into_iter().collect();
        devices.extend(
            self.presence.snapshot().into_iter().filter(|(_, p)| *p == Presence::Present).map(|(d, _)| d),
        );
        let devices: Vec<DeviceId> = devices.into_iter().collect();
        let stops = devices.iter().map(|d| self.stop_for_end(d, folder));
        for (r, d) in futures::future::join_all(stops).await.into_iter().zip(&devices) {
            if let Err(e) = r {
                tracing::warn!(device = %d, %folder, "not stopped at the end: {e} (its next join sequence stops it)");
            }
        }
        // 3. Everything the reactors sent is committed and synced.
        loop {
            let left = deadline.remaining();
            match self.flush(true, left.min(dl_wire::flush::DEADLINE)).await {
                Ok(_) => break,
                Err(e @ (ControlError::Unavailable { .. } | ControlError::Timeout { .. }))
                    if deadline.remaining() > self.timing.flush_retry =>
                {
                    tracing::info!(%folder, "flush at the end: {e}; again in {:?}", self.timing.flush_retry);
                    tokio::time::sleep(self.timing.flush_retry).await;
                }
                Err(e) => {
                    return Err(ControlError::Unavailable {
                        message: format!("flush at the end: {e}; the experiment is half-ended"),
                    });
                }
            }
        }
        // 4. The end, durable, before the close.
        let (store, f, at) = (self.store.clone(), folder.to_string(), self.clock.wall());
        let ended = blocking(move || store.end_experiment(&f, at).map_err(io_err)).await?;
        // 5. The datalogger closes it (its own deadline: a truncating
        // checkpoint of a large database on slow flash).
        self.close_in_datalogger(folder).await.map_err(|e| ControlError::Unavailable {
            message: format!("close_experiment: {e}; the experiment is half-ended"),
        })?;
        // 6. The pointer.
        let store = self.store.clone();
        let f = folder.to_string();
        blocking(move || {
            if store.current_folder().map_err(io_err)?.as_deref() == Some(f.as_str()) {
                store.clear_current().map_err(io_err)?;
            }
            Ok(())
        })
        .await?;
        tracing::info!(%folder, devices = ended.devices.len(), "experiment ended");
        Ok(self.info(ended, false))
    }

    /// Stops `device`'s reactor if it runs in `folder` (after its join
    /// sequence, if one runs); a failing `stop` gets `restart_reactor` (the
    /// new process starts idle).
    async fn stop_for_end(&self, device: &DeviceId, folder: &str) -> ControlResult<()> {
        let dj = self.device(device);
        let _seq = dj.seq.lock().await;
        self.forget_run(device, &dj);
        let r = match self.lifecycle_state(device).await {
            Ok(st) => match (st.experiment, st.generation) {
                (Some(e), Some(g)) if e == folder => self.stop(device, &e, g).await,
                _ => return Ok(()),
            },
            // Not here: nothing to restart.
            Err(e) if !self.present(device) => return Err(e),
            Err(e) => Err(e),
        };
        let e = match r {
            Ok(report) => {
                tracing::info!(%device, %folder, pending = report.pending.len(), "reactor stopped");
                self.await_stop_report(device, folder, &report).await;
                return Ok(());
            }
            Err(e) => e,
        };
        tracing::warn!(%device, "stop at the end failed ({e}): restarting the reactor");
        use supervisor_wire::restart_reactor as m;
        self.supervisor(m::NAME, m::ID, &m::Request { device: device.clone() }, m::DEADLINE).await
    }

    /// Waits until the live view shows every entry of `report` exactly (the
    /// same value, metadata and experiment id: applied by the datalogger at a
    /// checkpoint, so stored by the end's `flush`), at most
    /// `stop_report_wait`; then a warning. Only values certain to come
    /// (design.md 7.10).
    async fn await_stop_report(&self, device: &DeviceId, folder: &str, report: &StopReport) {
        if report.pending.is_empty() {
            return;
        }
        let shown = || {
            let Ok(state) = self.live.state(Some(device), keys::VAR) else { return false };
            let by_key: BTreeMap<&str, &Entry> = state.iter().map(|e| (e.key.as_str(), e)).collect();
            // Exactly the reported entry: value, metadata (the release's
            // owner change) and id, as the sink's `same`.
            report
                .pending
                .iter()
                .all(|p| by_key.get(p.key.as_str()).is_some_and(|e| e.value == p.value && e.meta == p.meta && e.experiment == p.experiment))
        };
        let until = tokio::time::Instant::now() + self.timing.stop_report_wait;
        while !shown() {
            if tokio::time::Instant::now() >= until {
                tracing::warn!(
                    %device,
                    %folder,
                    pending = report.pending.len(),
                    "the values the stop released did not reach the datalogger in {:?}: they may not be stored",
                    self.timing.stop_report_wait
                );
                return;
            }
            tokio::time::sleep(self.timing.stop_report_poll).await;
        }
    }

    /// `delete_experiment`: any experiment but the current one.
    pub async fn delete(self: &Arc<Self>, experiment: String) -> ControlResult<()> {
        self.operation(move |me| async move {
            if me.current_file().await?.is_some_and(|c| c.folder == experiment) {
                return Err(invalid_state("the current experiment cannot be deleted: end it first"));
            }
            let store = me.store.clone();
            let f = experiment.clone();
            blocking(move || store.delete_experiment(&f).map_err(io_err)).await?;
            tracing::info!(folder = %experiment, "experiment deleted");
            Ok(())
        })
        .await
    }

    /// `set_notes`.
    pub async fn set_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        let cur = self.current_file().await?.map(|c| c.folder);
        let folder = experiment.or(cur.clone()).ok_or(ControlError::NoExperiment)?;
        let store = self.store.clone();
        let f = folder.clone();
        let file = blocking(move || store.set_notes(&f, &notes).map_err(io_err)).await?;
        self.publish().await;
        Ok(self.info(file, cur.as_deref() == Some(folder.as_str())))
    }

    /// `set_name`: a reactor's readable name in the current experiment.
    pub async fn set_name(&self, device: DeviceId, name: Option<String>) -> ControlResult<()> {
        if let Some(n) = &name {
            validate_name(n, "a reactor name")?;
        }
        let c = self.current_file().await?.ok_or(ControlError::NoExperiment)?;
        let store = self.store.clone();
        blocking(move || store.set_reactor_name(&c.folder, &device, name.as_deref()).map(|_| ()).map_err(io_err)).await?;
        self.publish().await;
        Ok(())
    }

    // -----------------------------------------------------------------
    // The joins (design.md 7.10)

    fn device(&self, device: &DeviceId) -> Arc<DeviceJoin> {
        lock(&self.devices).entry(device.clone()).or_default().clone()
    }

    /// The join status of every device seen.
    pub fn join_status(&self) -> BTreeMap<DeviceId, JoinStatus> {
        lock(&self.devices).iter().map(|(d, j)| (d.clone(), lock(&j.status).clone())).collect()
    }

    /// A presence notice (or a new member): `device`'s sequence runs (again).
    pub fn kick(self: &Arc<Self>, device: &DeviceId) {
        let (dj, new) = {
            let mut m = lock(&self.devices);
            match m.get(device) {
                Some(d) => (d.clone(), false),
                None => {
                    let d = Arc::new(DeviceJoin::default());
                    m.insert(device.clone(), d.clone());
                    (d, true)
                }
            }
        };
        if new {
            let me = self.clone();
            let device = device.clone();
            let dj = dj.clone();
            tokio::spawn(async move { me.engine(device, dj).await });
        }
        dj.notify.notify_one();
    }

    fn present(&self, device: &DeviceId) -> bool {
        self.presence.get(device) == Some(Presence::Present)
    }

    /// One device's join engine (see the module docs).
    async fn engine(self: Arc<Self>, device: DeviceId, dj: Arc<DeviceJoin>) {
        loop {
            dj.notify.notified().await;
            let mut backoff = self.timing.backoff_initial;
            lock(&dj.status).failures = 0;
            loop {
                if !self.present(&device) {
                    lock(&dj.status).backoff = None;
                    // Gone: its run is no longer this manager's to confirm.
                    self.set_unconfirmed(&device, &dj, false);
                    break;
                }
                let r = {
                    let _seq = dj.seq.lock().await;
                    self.sequence(&device, &dj).await
                };
                let done = {
                    let mut st = lock(&dj.status);
                    st.runs += 1;
                    match r {
                        Ok(action) => {
                            if action != "nothing" {
                                tracing::info!(%device, "{action}");
                            }
                            st.last_action = Some(action);
                            st.last_failure = None;
                            st.failures = 0;
                            st.backoff = None;
                            true
                        }
                        Err(Fail::Script(e)) => {
                            tracing::warn!(%device, "join failed: {e} (waiting for the next presence notice)");
                            st.last_failure = Some(e);
                            st.failures += 1;
                            st.backoff = None;
                            true
                        }
                        Err(Fail::Retry(e)) => {
                            tracing::warn!(%device, "join sequence failed: {e} (again in {backoff:?})");
                            st.last_failure = Some(e);
                            st.failures += 1;
                            st.backoff = Some(backoff);
                            false
                        }
                    }
                };
                let st = lock(&dj.status).clone();
                self.publish_join(&device, &st);
                if done {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {
                        backoff = (backoff * 2).min(self.timing.backoff_max);
                    }
                    _ = dj.notify.notified() => {
                        backoff = self.timing.backoff_initial;
                        lock(&dj.status).failures = 0;
                    }
                }
            }
        }
    }

    /// Whether `folder` is half-ended (its reactors are the end's to stop).
    async fn half_ended(&self, folder: &str, current: Option<&str>) -> bool {
        let store = self.store.clone();
        let f = folder.to_string();
        match blocking(move || store.read_experiment(&f).map_err(io_err)).await {
            Ok(e) => condition(&e, current) == ExperimentCondition::HalfEnded,
            Err(_) => false,
        }
    }

    /// The run of `device` is no longer this manager's confirmed one (it is
    /// being stopped): the join status says so.
    fn forget_run(&self, device: &DeviceId, dj: &DeviceJoin) {
        *lock(&dj.confirmed) = None;
        self.set_unconfirmed(device, dj, false);
        let st = {
            let mut st = lock(&dj.status);
            st.experiment = None;
            st.clone()
        };
        self.publish_join(device, &st);
    }

    /// A call that starts `device`'s run (`join`, `resume`, `run`); a
    /// refusal is kept as the join status' `join_error` (docs/datasink.md 2:
    /// the manager keeps it, the reactor no longer publishes it).
    async fn start_call<Req: serde::Serialize>(
        &self,
        device: &DeviceId,
        dj: &DeviceJoin,
        (name, id): (&'static str, u16),
        req: &Req,
        d: Duration,
    ) -> Result<(), Fail> {
        match self.reactor::<_, ()>(device, name, id, false, req, d).await {
            Ok(()) => Ok(()),
            Err(e) => {
                if !matches!(e, ControlError::Timeout { .. } | ControlError::Unavailable { .. }) {
                    lock(&dj.status).join_error = Some(format!("{name}: {e}"));
                }
                Err(e.into())
            }
        }
    }

    /// The sequence of design.md 7.10 for `device`; what it did.
    async fn sequence(&self, device: &DeviceId, dj: &DeviceJoin) -> Result<String, Fail> {
        let st = self.lifecycle_state(device).await?;
        let cur = self.current_file().await?;
        let cur_folder = cur.as_ref().map(|c| c.folder.clone());
        // The current experiment, if no end has begun.
        let open = cur.filter(|c| c.ending.is_none() && c.ended.is_none());
        match (st.phase, st.experiment, st.generation) {
            (LifecyclePhase::Running, Some(e), Some(g)) if open.as_ref().is_some_and(|c| c.folder == e) => {
                if *lock(&dj.confirmed) == Some(g) {
                    return Ok("nothing".into());
                }
                // Running, its run not confirmed by this manager (a failed
                // flush after `run`, or the manager's own restart): the
                // flush confirms it; never restarted for it (G8).
                self.confirm(device, &e, g, dj).await?;
                return Ok(format!("confirmed the run in {e}"));
            }
            (LifecyclePhase::Running, Some(e), Some(_)) if self.half_ended(&e, cur_folder.as_deref()).await => {
                // The end's to stop.
                return Ok("nothing".into());
            }
            (LifecyclePhase::Running | LifecyclePhase::Loaded, Some(e), Some(g)) => {
                // Another experiment (an ended one: a member that was
                // absent at its end), or a run of the current one that is
                // not running (`loaded`): stopped, then joined afresh.
                tracing::info!(%device, experiment = %e, phase = ?st.phase, "stopping the reactor's run");
                self.forget_run(device, dj);
                self.stop(device, &e, g).await?;
            }
            _ => {}
        }
        let Some(c) = open else {
            return Ok("nothing".into());
        };
        let store = self.store.clone();
        let folder = c.folder.clone();
        let members = blocking(move || store.members(&folder).map_err(io_err)).await?;
        let Some(member) = members.iter().find(|m| &m.device == device).cloned() else {
            return Ok("nothing".into());
        };
        // Everything received committed: the stored state (a resume reads
        // it).
        self.flush(false, self.timing.call).await.map_err(|e| Fail::Retry(format!("flush: {e}")))?;
        // The experiment's id and this boot's time base row: the
        // datalogger's (it writes the row when it opens the experiment in a
        // boot without one, before it stores anything).
        let opened =
            self.open_in_datalogger(&c.folder).await.map_err(|e| Fail::Retry(format!("open_experiment: {e}")))?;
        let experiment = self.exp_ref(&c);
        let generation = crate::random_generation();
        lock(&dj.status).generation = Some(generation);
        use reactor_wire::{join, resume, run};
        if member.joined_at.is_none() {
            // No join recorded (none yet, or one that was not confirmed): a
            // first start, with `lifecycle("check")` and
            // `lifecycle("enabled")` of the scripts switched on later.
            let names: Vec<String> = member.scripts.iter().map(|r| r.name.clone()).collect();
            let req = JoinRequest {
                experiment,
                generation,
                scripts: member.scripts,
                time_offset_s: opened.time_offset_s,
                segment: opened.segment,
            };
            self.start_call(device, dj, (join::NAME, join::ID), &join::Request { request: req }, self.timing.call).await?;
            let req = RunRequest { experiment: c.folder.clone(), generation, chunks: 0, experiment_id: opened.id };
            self.start_call(device, dj, (run::NAME, run::ID), &run::Request { request: req }, run::DEADLINE).await?;
            lock(&dj.status).join_error = None;
            self.write_defaults(device, &names).await;
            self.write_meta_overrides(device, &members).await;
            self.confirm(device, &c.folder, generation, dj).await?;
            return Ok(format!("first start in {}", c.folder));
        }
        let (state, _) = self.stored_state(&c.folder, device).await?;
        let chunks = resume_sequence(device, &c.folder, generation, &state)?;
        let req = JoinRequest {
            experiment,
            generation,
            scripts: member.scripts,
            time_offset_s: opened.time_offset_s,
            segment: opened.segment,
        };
        self.start_call(device, dj, (join::NAME, join::ID), &join::Request { request: req }, self.timing.call).await?;
        let n = chunks.len() as u32;
        for chunk in chunks {
            self.start_call(device, dj, (resume::NAME, resume::ID), &resume::Request { chunk }, self.timing.call).await?;
        }
        let req = RunRequest { experiment: c.folder.clone(), generation, chunks: n, experiment_id: opened.id };
        self.start_call(device, dj, (run::NAME, run::ID), &run::Request { request: req }, run::DEADLINE).await?;
        lock(&dj.status).join_error = None;
        self.confirm(device, &c.folder, generation, dj).await?;
        Ok(format!("resumed in {} ({n} chunks)", c.folder))
    }

    /// `device`'s stored state in `folder`, without `status/` and nulls
    /// (a resume restores values).
    async fn stored_state(
        &self,
        folder: &str,
        device: &DeviceId,
    ) -> ControlResult<(BTreeMap<String, PlainValue>, Option<chibio_store_read::StoredCommit>)> {
        let store = self.store.clone();
        let (folder, dev) = (folder.to_string(), device.clone());
        let (rows, commit) = blocking(move || {
            let r = chibio_store_read::DbReader::open(&store.db_path(&folder)).map_err(internal)?;
            Ok((r.state(&dev).map_err(internal)?, r.state_commit(&dev).map_err(internal)?))
        })
        .await?;
        let state =
            rows.into_iter().filter(|e| !e.key.starts_with("status/")).filter_map(|e| Some((e.key, e.value?))).collect();
        Ok((state, commit))
    }

    /// Replaces the scripts of member `device` in `folder` (the manager's
    /// own record).
    async fn set_member_scripts(&self, folder: &str, device: &DeviceId, scripts: Vec<ScriptRow>) -> ControlResult<()> {
        let (store, f, d) = (self.store.clone(), folder.to_string(), device.clone());
        blocking(move || store.set_member_scripts(&f, &d, &scripts).map_err(io_err)).await
    }

    /// Confirms the run of `device` (generation `generation` in `folder`):
    /// `flush` with sync, then, for a first start, the join recorded
    /// (docs/datasink.md 5.3). A failed flush is retried by the engine,
    /// with back-off; the reactor runs on meanwhile (G8).
    async fn confirm(&self, device: &DeviceId, folder: &str, generation: u64, dj: &DeviceJoin) -> Result<(), Fail> {
        if let Err(e) = self.flush(true, self.timing.call).await {
            self.set_unconfirmed(device, dj, true);
            return Err(Fail::Retry(format!("confirming the run in {folder}: flush: {e}")));
        }
        let (store, f, d, at) = (self.store.clone(), folder.to_string(), device.clone(), self.clock.wall());
        blocking(move || {
            let members = store.members(&f).map_err(io_err)?;
            if members.iter().any(|m| m.device == d && m.joined_at.is_none()) {
                store.set_joined(&f, &d, at).map_err(io_err)?;
            }
            Ok(())
        })
        .await?;
        *lock(&dj.confirmed) = Some(generation);
        lock(&dj.status).experiment = Some(folder.to_string());
        self.set_unconfirmed(device, dj, false);
        Ok(())
    }

    /// `manager/alert/join/<device>` (a warning, design.md 7.10): set at the
    /// first failed confirmation of `device`'s run (kept, with its time, at
    /// the next ones), null once it is confirmed or no longer pending.
    fn set_unconfirmed(&self, device: &DeviceId, dj: &DeviceJoin, failing: bool) {
        let mut since = lock(&dj.unconfirmed_since);
        match (failing, *since) {
            (true, None) => {
                let at = self.clock.wall();
                *since = Some(at);
                let text = format!(
                    "join not confirmed: the datalogger's flush keeps failing since {}",
                    crate::storage::export::iso_utc(at)
                );
                self.live.set_key(join_alert_key(device), Some(PlainValue::String(text)));
            }
            (false, Some(_)) => {
                *since = None;
                self.live.set_key(join_alert_key(device), None);
            }
            _ => {}
        }
    }
}

/// The `resume` chunks of a stored state.
fn resume_sequence(
    device: &DeviceId,
    folder: &str,
    generation: u64,
    state: &BTreeMap<String, PlainValue>,
) -> Result<Vec<ResumeChunk>, Fail> {
    let entries: Vec<Entry> = state.iter().map(|(k, v)| Entry::set(k.clone(), v.clone())).collect();
    chibio_cq::batch::resume_chunks(folder, generation, entries, usize::MAX)
        .map_err(|e| Fail::Retry(format!("{device}: encoding the resume chunks: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(folder: &str, ending: bool, ended: bool) -> ExperimentFile {
        ExperimentFile {
            id: chibio_api::ids::ExperimentId::from_bits(1),
            name: "x".into(),
            folder: folder.into(),
            created: EpochMs(0),
            created_clock: ClockTrust::Synced,
            devices: Vec::new(),
            reactor_names: BTreeMap::new(),
            ending: ending.then_some(EpochMs(1)),
            ended: ended.then_some(EpochMs(2)),
            notes: String::new(),
            default_config: None,
        }
    }

    #[test]
    fn conditions() {
        use ExperimentCondition::*;
        assert_eq!(condition(&file("a", false, false), Some("a")), Current);
        assert_eq!(condition(&file("a", true, false), Some("a")), HalfEnded);
        assert_eq!(condition(&file("a", true, true), Some("a")), HalfEnded);
        assert_eq!(condition(&file("a", false, false), Some("b")), HalfCreated);
        assert_eq!(condition(&file("a", false, false), None), HalfCreated);
        assert_eq!(condition(&file("a", true, false), None), HalfEnded);
        assert_eq!(condition(&file("a", true, true), None), Complete);
    }
}

