//! The manager's own calls on `control.json.sock` (design.md 7.4): the
//! script calls (`sysconfig`, `scripts`, `experiment_config`,
//! `experiment_scripts`, `validate_config`), parsed with `chibio-script`
//! and read with `chibio-store-read`; the live state and the reads
//! (`state`, `watch_next`, `history`, `records`, `query`; design.md 7.11, 7.8); the
//! journal (`logs`, [`crate::journal`]).
//!
//! The experiment lifecycle and its queries are in [`crate::lifecycle`];
//! the rows here hand them over.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chibio_api::control::{
    ConfigCheck, ControlError, ControlResult, CreateExperiment, ExperimentConfig, ExperimentEntry,
    ExperimentInfo, ExperimentScriptFile, ExperimentState, ExportCursor, ExportPage, ExportRequest, ExportResult, HistoryCursor, HistoryPage,
    HistoryQuery, LibraryScript, MemberSpec, PingInfo, Presence, QueryResult, RecordPage, RecordQuery, RunConfig,
    ScriptHash, ScriptInfo, ScriptSpec, SysConfig,
};
use chibio_api::ids::DeviceId;
use chibio_api::logs::{LogPage, LogQuery};
use chibio_api::stream::Entry;
use chibio_api::watch::{WatchCursor, WatchFilter, WatchReply};
use chibio_cq::MonoNs;
use std::time::Duration;

use crate::journal::{JournalCtl, LogSource};
use crate::live::Live;
use crate::reads;

use crate::lifecycle::{Lifecycle, Timing};
use chibio_script::library::{ScriptLibrary, error_text};
use chibio_script::{Inspector, check};

use crate::forward::Forwarder;

/// The manager's version, as `ping` and `health` report it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Where the manager's files are.
#[derive(Clone, Debug)]
pub struct LocalConfig {
    /// The data root (`state/`, `experiments/`).
    pub data_root: PathBuf,
    /// The user's script library.
    pub script_dir: PathBuf,
    /// The system scripts (searched first), if any.
    pub system_script_dir: Option<PathBuf>,
    /// The lifecycle's intervals.
    pub timing: Timing,
    /// The boot ID a stored commit is compared with (`None`: this boot's;
    /// tests set another one).
    pub boot_id: Option<String>,
    /// Where `logs` reads the journal (default: `journalctl`).
    pub log_source: Arc<dyn LogSource>,
}

impl LocalConfig {
    /// The manager's files under `data_root`, the user's library in
    /// `script_dir`; the default intervals.
    pub fn new(data_root: PathBuf, script_dir: PathBuf, system_script_dir: Option<PathBuf>) -> LocalConfig {
        LocalConfig {
            data_root,
            script_dir,
            system_script_dir,
            timing: Timing::default(),
            boot_id: None,
            log_source: Arc::new(JournalCtl::default()),
        }
    }
}

/// The presence of the reactor processes, as the supervisor's notices
/// told it (design.md 5): the newest presence per device.
#[derive(Default)]
pub struct PresenceRecord {
    state: Mutex<BTreeMap<DeviceId, Presence>>,
}

impl PresenceRecord {
    /// Records a notice.
    pub fn note(&self, device: DeviceId, presence: Presence) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).insert(device, presence);
    }

    /// The newest presence of `device`.
    pub fn get(&self, device: &DeviceId) -> Option<Presence> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).get(device).copied()
    }

    /// Every device with its newest presence.
    pub fn snapshot(&self) -> BTreeMap<DeviceId, Presence> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// See the module docs.
pub struct Local {
    cfg: LocalConfig,
    library: Arc<ScriptLibrary>,
    inspector: Arc<Inspector>,
    presence: Arc<PresenceRecord>,
    lifecycle: Arc<Lifecycle>,
    live: Arc<Live>,
    started: Instant,
}

fn internal(e: impl std::fmt::Display) -> ControlError {
    ControlError::Internal { message: e.to_string() }
}

/// A script's declarations that could not be had.
fn failed_info(title: &str, error: String) -> ScriptInfo {
    ScriptInfo {
        title: title.to_string(),
        description: String::new(),
        standard: false,
        needs: Vec::new(),
        owns: Vec::new(),
        variables: Vec::new(),
        error: Some(error),
    }
}

/// Runs blocking work (compiles, file and database reads) off the
/// runtime's workers.
pub(crate) async fn blocking<T: Send + 'static>(f: impl FnOnce() -> ControlResult<T> + Send + 'static) -> ControlResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}

impl Local {
    pub fn new(
        cfg: LocalConfig,
        fwd: Arc<Forwarder>,
        presence: Arc<PresenceRecord>,
        live: Arc<Live>,
    ) -> Local {
        let library = ScriptLibrary::with_system(cfg.system_script_dir.clone(), cfg.script_dir.clone());
        let lifecycle = Lifecycle::new(
            cfg.data_root.clone(),
            library.clone(),
            fwd,
            presence.clone(),
            cfg.boot_id.clone().unwrap_or_else(|| chibio_clock::boot_id().to_string()),
            cfg.timing.clone(),
            live.clone(),
        );
        Local {
            cfg,
            library,
            inspector: Arc::new(Inspector::new()),
            presence,
            lifecycle,
            live,
            started: Instant::now(),
        }
    }

    /// The experiment lifecycle.
    pub fn lifecycle(&self) -> &Arc<Lifecycle> {
        &self.lifecycle
    }

    /// The live state.
    pub fn live(&self) -> &Arc<Live> {
        &self.live
    }

    /// The presence record (`manager.sock` writes it).
    pub fn presence(&self) -> &Arc<PresenceRecord> {
        &self.presence
    }

    /// `ping` on `manager.sock`.
    pub fn ping(&self) -> PingInfo {
        PingInfo {
            device_id: None,
            pid: std::process::id(),
            version: VERSION.to_string(),
            uptime_s: self.started.elapsed().as_secs_f64(),
        }
    }

    /// The experiment `experiment` (a folder name), or the current one.
    async fn lookup(&self, _deadline: MonoNs, experiment: Option<String>) -> ControlResult<ExperimentInfo> {
        self.lifecycle.experiment_info(experiment).await
    }

    // -----------------------------------------------------------------
    // The lifecycle (crate::lifecycle)

    pub async fn create_experiment(&self, _d: MonoNs, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        self.lifecycle.create(request).await
    }

    pub async fn end_experiment(&self, d: MonoNs) -> ControlResult<ExperimentInfo> {
        self.lifecycle.end(d).await
    }

    pub async fn add_device(&self, _d: MonoNs, member: MemberSpec) -> ControlResult<()> {
        self.lifecycle.add_device(member).await
    }

    pub async fn add_script(&self, _d: MonoNs, device: DeviceId, script: ScriptSpec) -> ControlResult<()> {
        self.lifecycle.add_script(device, script).await
    }

    pub async fn delete_experiment(&self, _d: MonoNs, experiment: String) -> ControlResult<()> {
        self.lifecycle.delete(experiment).await
    }

    pub async fn set_notes(&self, _d: MonoNs, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        self.lifecycle.set_notes(experiment, notes).await
    }

    pub async fn set_name(&self, _d: MonoNs, device: DeviceId, name: Option<String>) -> ControlResult<()> {
        self.lifecycle.set_name(device, name).await
    }

    pub async fn get_default(&self, _d: MonoNs, name: chibio_api::vars::VarName) -> ControlResult<Option<chibio_api::vars::Value>> {
        let lc = self.lifecycle.clone();
        blocking(move || lc.defaults().get(&name)).await
    }

    pub async fn set_variable_meta(
        &self,
        _d: MonoNs,
        name: chibio_api::vars::VarName,
        field: String,
        value: chibio_api::vars::Value,
    ) -> ControlResult<Vec<DeviceId>> {
        self.lifecycle.set_variable_meta(name, field, value).await
    }

    pub async fn set_default(
        &self,
        _d: MonoNs,
        name: chibio_api::vars::VarName,
        value: Option<chibio_api::vars::Value>,
    ) -> ControlResult<()> {
        let (lc, lib) = (self.lifecycle.clone(), self.library.clone());
        blocking(move || lc.defaults().set(&lib, name, value)).await
    }

    pub async fn experiments(&self, _d: MonoNs) -> ControlResult<Vec<ExperimentEntry>> {
        self.lifecycle.experiments().await
    }

    pub async fn experiment(&self, _d: MonoNs, experiment: String) -> ControlResult<ExperimentInfo> {
        self.lifecycle.experiment_info(Some(experiment)).await
    }

    pub async fn current_experiment(&self, _d: MonoNs) -> ControlResult<Option<ExperimentInfo>> {
        self.lifecycle.current_experiment().await
    }

    pub async fn experiment_state(&self, _d: MonoNs, experiment: Option<String>) -> ControlResult<ExperimentState> {
        self.lifecycle.experiment_state(experiment).await
    }

    pub async fn export(&self, _d: MonoNs, request: ExportRequest) -> ControlResult<ExportResult> {
        self.lifecycle.export(request).await
    }

    pub async fn export_page(
        &self,
        _d: MonoNs,
        experiment: String,
        device: DeviceId,
        page: Option<ExportCursor>,
    ) -> ControlResult<ExportPage> {
        self.lifecycle.export_page(experiment, device, page).await
    }

    // -----------------------------------------------------------------
    // The script calls

    pub async fn sysconfig(&self, _deadline: MonoNs) -> ControlResult<SysConfig> {
        let lib = self.library.clone();
        let cfg = self.cfg.clone();
        blocking(move || {
            Ok(SysConfig {
                data_root: cfg.data_root.display().to_string(),
                library_root: cfg.script_dir.display().to_string(),
                system_library_root: cfg.system_script_dir.map(|p| p.display().to_string()),
                library: lib.list(),
            })
        })
        .await
    }

    pub async fn scripts(&self, _deadline: MonoNs) -> ControlResult<Vec<LibraryScript>> {
        let lib = self.library.clone();
        blocking(move || {
            Ok(lib
                .list()
                .into_iter()
                .map(|e| {
                    let info = lib.info(&e.path).unwrap_or_else(|err| failed_info(&e.name, error_text(&err)));
                    LibraryScript { path: e.path, name: e.name, info }
                })
                .collect())
        })
        .await
    }

    pub async fn experiment_config(
        &self,
        deadline: MonoNs,
        experiment: Option<String>,
    ) -> ControlResult<ExperimentConfig> {
        let exp = self.lookup(deadline, experiment).await?;
        blocking(move || {
            let hashes = read_hashes(Path::new(&exp.db_path))?;
            Ok(ExperimentConfig {
                folder: exp.path.clone(),
                database: exp.db_path.clone(),
                scripts_dir: chibio_store_read::scripts_dir(Path::new(&exp.path)).display().to_string(),
                scripts: hashes.into_iter().map(|(path, sha256)| ScriptHash { path, sha256 }).collect(),
            })
        })
        .await
    }

    pub async fn experiment_scripts(
        &self,
        deadline: MonoNs,
        experiment: Option<String>,
        include_sources: bool,
    ) -> ControlResult<Vec<ExperimentScriptFile>> {
        let exp = self.lookup(deadline, experiment).await?;
        blocking(move || {
            let db = chibio_store_read::DbReader::open(Path::new(&exp.db_path)).map_err(internal)?;
            let files = db.experiment_scripts().map_err(internal)?;
            let dir = chibio_store_read::scripts_dir(Path::new(&exp.path));
            Ok(files
                .into_iter()
                .map(|f| {
                    let title = Path::new(&f.path).file_stem().map(|s| s.to_string_lossy().into_owned());
                    let info = f.info.unwrap_or_else(|e| failed_info(title.as_deref().unwrap_or(&f.path), e));
                    let source =
                        include_sources.then(|| chibio_store_read::script_text(&dir, &f.path, &f.sha256).text);
                    ExperimentScriptFile { path: f.path, sha256: f.sha256, info, source }
                })
                .collect())
        })
        .await
    }

    pub async fn validate_config(
        &self,
        deadline: MonoNs,
        experiment: Option<String>,
        config: RunConfig,
    ) -> ControlResult<ConfigCheck> {
        self.check_scripts(deadline, experiment, config).await
    }

    async fn check_scripts(
        &self,
        deadline: MonoNs,
        experiment: Option<String>,
        config: RunConfig,
    ) -> ControlResult<ConfigCheck> {
        let Some(experiment) = experiment else {
            let lib = self.library.clone();
            return blocking(move || Ok(lib.check_config(&config).check)).await;
        };
        let exp = self.lookup(deadline, Some(experiment)).await?;
        let inspector = self.inspector.clone();
        blocking(move || {
            let hashes = read_hashes(Path::new(&exp.db_path))?;
            let dir = chibio_store_read::scripts_dir(Path::new(&exp.path));
            Ok(check::check_config(
                &config,
                |spec| {
                    let fail = |message: String| ControlError::Script { script: spec.name.clone(), message };
                    let sha256 = hashes.get(&spec.path).ok_or_else(|| {
                        fail(format!(
                            "{} is not a script of this experiment's copy of the library \
                             (scripts added to the library after the experiment was created are not in it)",
                            spec.path
                        ))
                    })?;
                    let source = chibio_script::library::read_script(&dir, &spec.path, sha256).map_err(fail)?;
                    Ok(((), source))
                },
                |name, src, others| inspector.inspect(name, src, others),
            )
            .check)
        })
        .await
    }

    // -----------------------------------------------------------------
    // Live data and reads (design.md 7.8)

    pub async fn state(&self, _d: MonoNs, device: Option<DeviceId>, prefix: String) -> ControlResult<Vec<Entry>> {
        self.live.state(device.as_ref(), &prefix)
    }

    pub async fn watch_next(
        &self,
        d: MonoNs,
        cursor: WatchCursor,
        filter: Vec<WatchFilter>,
        max_wait: Duration,
    ) -> ControlResult<WatchReply> {
        Ok(self.live.watch_next(cursor, filter, max_wait, d).await)
    }

    pub async fn logs(&self, d: MonoNs, query: LogQuery, max_wait: Duration) -> ControlResult<LogPage> {
        crate::journal::read_page(self.cfg.log_source.as_ref(), &query, max_wait, d).await
    }

    pub async fn history(
        &self,
        d: MonoNs,
        device: DeviceId,
        experiment: Option<String>,
        query: HistoryQuery,
        page: Option<HistoryCursor>,
    ) -> ControlResult<HistoryPage> {
        let exp = self.lookup(d, experiment).await?;
        let recent = if exp.current { self.live.recent(&device).1 } else { Vec::new() };
        blocking(move || reads::history(Path::new(&exp.db_path), &device, &query, page.as_ref(), &recent)).await
    }

    pub async fn records(
        &self,
        d: MonoNs,
        device: DeviceId,
        experiment: Option<String>,
        query: RecordQuery,
    ) -> ControlResult<RecordPage> {
        let exp = self.lookup(d, experiment).await?;
        let (recs, rows) = if exp.current { self.live.recent(&device) } else { (Vec::new(), Vec::new()) };
        blocking(move || reads::records(Path::new(&exp.db_path), &device, &query, &recs, &rows)).await
    }

    pub async fn query(
        &self,
        d: MonoNs,
        experiment: Option<String>,
        sql: String,
        params: Vec<serde_json::Value>,
    ) -> ControlResult<QueryResult> {
        let exp = self.lookup(d, experiment).await?;
        blocking(move || reads::query(Path::new(&exp.db_path), &sql, &params)).await
    }
}

/// The hashes recorded at an experiment's creation, path → SHA-256.
fn read_hashes(db: &Path) -> ControlResult<BTreeMap<String, String>> {
    chibio_store_read::DbReader::open(db).and_then(|r| r.experiment_script_hashes()).map_err(internal)
}
