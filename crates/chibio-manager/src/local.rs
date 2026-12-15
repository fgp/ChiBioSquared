//! The manager's own calls on `control.json.sock` (proposal 6.3): the
//! script calls (`sysconfig`, `scripts`, `experiment_config`,
//! `experiment_scripts`, `validate_config`), parsed with `chibio-script`
//! and read with `chibio-store-read`, and two interim calls that replace
//! the supervisor's former `list_reactors` and `health` until the keyed
//! state (WP13c): [`Local::reactors`], [`Local::health`].
//!
//! The experiments themselves are still the supervisor's (until WP13b3):
//! an experiment is looked up with its `current_experiment` and
//! `list_experiments`, by folder name.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chibio_api::control::{
    ConfigCheck, ControlError, ControlResult, ExperimentConfig, ExperimentInfo, ExperimentScriptFile, LibraryScript,
    PingInfo, Presence, ProcessState, ReactorEntry, RunConfig, ScriptHash, ScriptInfo, SysConfig, SystemHealth,
};
use chibio_api::hal::{DeviceState, HalError, HalHealth, HalInfo};
use chibio_api::ids::DeviceId;
use chibio_api::Slot;
use chibio_cq::MonoNs;
use chibio_cq::services::{hal as hal_wire, reactor as reactor_wire, supervisor as supervisor_wire};
use chibio_script::library::{ScriptLibrary, error_text};
use chibio_script::{Inspector, check};

use crate::forward::{Forwarder, Target};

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
}

/// The presence of the reactor processes, as the supervisor's notices
/// told it (proposal 7). Minimal until the lifecycle uses it (WP13b3):
/// the newest presence per device.
#[derive(Default)]
pub struct PresenceRecord {
    state: Mutex<BTreeMap<DeviceId, Presence>>,
}

impl PresenceRecord {
    /// Records a notice.
    pub fn note(&self, device: DeviceId, presence: Presence) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).insert(device, presence);
    }

    /// Every device with its newest presence.
    pub fn snapshot(&self) -> BTreeMap<DeviceId, Presence> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// See the module docs.
pub struct Local {
    cfg: LocalConfig,
    socket_dir: PathBuf,
    library: Arc<ScriptLibrary>,
    inspector: Arc<Inspector>,
    fwd: Arc<Forwarder>,
    presence: Arc<PresenceRecord>,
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
        exports: Vec::new(),
        error: Some(error),
    }
}

/// Runs blocking work (compiles, file and database reads) off the
/// runtime's workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> ControlResult<T> + Send + 'static) -> ControlResult<T> {
    tokio::task::spawn_blocking(f).await.map_err(internal)?
}

impl Local {
    pub fn new(cfg: LocalConfig, socket_dir: PathBuf, fwd: Arc<Forwarder>, presence: Arc<PresenceRecord>) -> Local {
        let library = ScriptLibrary::with_system(cfg.system_script_dir.clone(), cfg.script_dir.clone());
        Local {
            cfg,
            socket_dir,
            library,
            inspector: Arc::new(Inspector::new()),
            fwd,
            presence,
            started: Instant::now(),
        }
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

    async fn sup<Req: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        name: &'static str,
        id: u16,
        req: Req,
        deadline: MonoNs,
    ) -> ControlResult<T> {
        self.fwd.call(Target::Supervisor, name, id, false, &req, deadline).await
    }

    /// The experiment `experiment` (a folder name), or the current one.
    async fn experiment(&self, deadline: MonoNs, experiment: Option<String>) -> ControlResult<ExperimentInfo> {
        use supervisor_wire::{current_experiment as cur, list_experiments as list};
        match experiment {
            None => self
                .sup::<_, Option<ExperimentInfo>>(cur::NAME, cur::ID, cur::Request {}, deadline)
                .await?
                .ok_or(ControlError::NoExperiment),
            Some(folder) => self
                .sup::<_, Vec<ExperimentInfo>>(list::NAME, list::ID, list::Request {}, deadline)
                .await?
                .into_iter()
                .find(|e| e.file.folder == folder)
                .ok_or_else(|| ControlError::NotFound { what: format!("experiment {folder}") }),
        }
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
        let exp = self.experiment(deadline, experiment).await?;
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
        let exp = self.experiment(deadline, experiment).await?;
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
        let Some(experiment) = experiment else {
            let lib = self.library.clone();
            return blocking(move || Ok(lib.check_config(&config).check)).await;
        };
        let exp = self.experiment(deadline, Some(experiment)).await?;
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
                    let source = chibio_store_read::read_script(&dir, &spec.path, sha256).map_err(fail)?;
                    Ok(((), source))
                },
                |name, src, others| inspector.inspect(name, src, others),
            )
            .check)
        })
        .await
    }

    // -----------------------------------------------------------------
    // Interim (WP13c replaces them with the keyed state)

    async fn hal<Req: serde::Serialize, T: serde::de::DeserializeOwned>(
        &self,
        name: &'static str,
        id: u16,
        req: Req,
        deadline: MonoNs,
    ) -> Result<T, HalError> {
        self.fwd.call(Target::Hal, name, id, false, &req, deadline).await
    }

    /// The reactors: the HAL's devices and the devices the presence notices
    /// named, in slot order. A device's process is `Running` if its reactor answers a
    /// ping, `Starting` if it is present but does not answer, `Stopped`
    /// if it is gone or was never announced.
    pub async fn reactors(&self, deadline: MonoNs) -> ControlResult<Vec<ReactorEntry>> {
        use hal_wire::devices;
        use supervisor_wire::current_experiment as cur;
        let devices = self
            .hal::<_, Vec<chibio_api::hal::DeviceSummary>>(devices::NAME, devices::ID, devices::Request {}, deadline)
            .await
            .unwrap_or_default();
        let names = self
            .sup::<_, Option<ExperimentInfo>>(cur::NAME, cur::ID, cur::Request {}, deadline)
            .await
            .ok()
            .flatten()
            .map(|e| e.file.reactor_names)
            .unwrap_or_default();
        let presence = self.presence.snapshot();
        let all: BTreeSet<DeviceId> = devices.iter().map(|d| d.device_id.clone()).chain(presence.keys().cloned()).collect();
        let entries = all.into_iter().map(|device| {
            let hal = devices.iter().find(|d| d.device_id == device);
            let slot = hal.map(|d| d.slot);
            let hal_state = hal.map_or(DeviceState::Absent, |d| d.state);
            let name = names.get(&device).cloned();
            let present = presence.get(&device) == Some(&Presence::Present);
            async move {
                let process = if present {
                    use reactor_wire::ping;
                    let r: ControlResult<PingInfo> = self
                        .fwd
                        .call(Target::Reactor(device.clone()), ping::NAME, ping::ID, false, &ping::Request {}, deadline)
                        .await;
                    match r {
                        Ok(p) => ProcessState::Running { pid: p.pid },
                        Err(_) => ProcessState::Starting,
                    }
                } else {
                    ProcessState::Stopped
                };
                ReactorEntry {
                    slot,
                    name,
                    hal_state,
                    process,
                    socket: reactor_wire::ext_socket_path(&self.socket_dir, &device).display().to_string(),
                    run_state: None,
                    device_id: device,
                }
            }
        });
        let mut list = futures::future::join_all(entries).await;
        // In slot order, as the HAL lists them; devices without a slot last.
        list.sort_by(|a, b| (a.slot.is_none(), a.slot, &a.device_id).cmp(&(b.slot.is_none(), b.slot, &b.device_id)));
        Ok(list)
    }

    /// A health summary: the HAL's (`hal_info`, every page of `health`),
    /// the supervisor's time and current experiment, the reactors. The
    /// HAL's process state is `Running` (pid unknown here: 0) if it
    /// answered, `Stopped` if not; the uptime and version are the
    /// manager's.
    pub async fn health(&self, deadline: MonoNs) -> ControlResult<SystemHealth> {
        use supervisor_wire::{current_experiment as cur, time_status as ts};
        let hal_info: Option<HalInfo> = self
            .hal(hal_wire::hal_info::NAME, hal_wire::hal_info::ID, hal_wire::hal_info::Request {}, deadline)
            .await
            .ok();
        let hal = self.hal_health(deadline).await;
        let time = self.sup(ts::NAME, ts::ID, ts::Request {}, deadline).await?;
        let experiment = self.sup::<_, Option<ExperimentInfo>>(cur::NAME, cur::ID, cur::Request {}, deadline).await?;
        Ok(SystemHealth {
            hal_process: if hal_info.is_some() { ProcessState::Running { pid: 0 } } else { ProcessState::Stopped },
            hal,
            hal_info,
            reactors: self.reactors(deadline).await?,
            time,
            experiment,
            supervisor_uptime_s: self.started.elapsed().as_secs_f64(),
            version: VERSION.to_string(),
        })
    }

    /// Every page of the HAL's `health` in one; `None` if a page fails.
    async fn hal_health(&self, deadline: MonoNs) -> Option<HalHealth> {
        use hal_wire::health;
        let mut h: HalHealth = self.hal(health::NAME, health::ID, health::Request { from: None }, deadline).await.ok()?;
        for _ in 0..Slot::ALL.len() {
            let Some(from) = h.next.take() else { break };
            let page: HalHealth =
                self.hal(health::NAME, health::ID, health::Request { from: Some(from) }, deadline).await.ok()?;
            h.slots.extend(page.slots);
            h.next = page.next;
        }
        Some(h)
    }
}

/// The hashes recorded at an experiment's creation, path → SHA-256.
fn read_hashes(db: &Path) -> ControlResult<BTreeMap<String, String>> {
    chibio_store_read::DbReader::open(db).and_then(|r| r.experiment_script_hashes()).map_err(internal)
}
