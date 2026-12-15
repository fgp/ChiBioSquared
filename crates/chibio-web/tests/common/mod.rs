//! Test support: fake supervisor, reactor processes and HAL served on the
//! command queue as the stack serves its tables, the real manager in front
//! of them (in this process), and helpers to call the web router
//! in-process.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chibio_api::EpochMs;
use chibio_api::control::*;
use chibio_web::library::LibraryScript;
use chibio_api::data::{ExperimentFile, Record, RecordBody};
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::safety::SafetyConfig;
use chibio_api::time::{ClockTrust, TimeSource, TimeStatus};
use chibio_api::vars::*;
use chibio_clock::SystemClock;
use chibio_cq::Server;
use chibio_cq::services::datalogger::{ReactorDatalogger, SendFailure, SupervisorDatalogger};
use chibio_datalogger::db::SupervisorDb;
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_store_read::{AppendBatch, ExperimentMeta, StatePublish, SystemPublish};
use chibio_cq::services::{hal as hal_wire, manager as manager_wire, reactor as reactor_wire, supervisor as supervisor_wire};
use chibio_manager::local::LocalConfig;
use chibio_manager::server::{Manager, ManagerConfig};
use serde_json::{Value as Json, json};
use tower::ServiceExt;

pub mod stdvars;

pub fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}
pub fn vn(s: &str) -> VarName {
    VarName::new(s).unwrap()
}

/// Reactor on slot M0 / M2 of the fake stack.
pub const A: &str = "49163623021729157794";
pub const B: &str = "12296622731729157794";

// ---------------------------------------------------------------------------
// Fake reactor
// ---------------------------------------------------------------------------
//
// Its variables are the **real** ones: the standard variables of the reactor
// process plus the declarations of the real `scripts/std/*.rhai`, loaded with
// the real script host (see `stdvars`). Like the real process it declares the
// script variables only when a run is first started (`start`), validates
// `configure` with the real host, fixes the configuration after the first
// start, and applies `initial_values` at that start.

pub struct ReactorState_ {
    pub vars: Vec<VarEntry>,
    pub run_state: RunState,
    pub experiment: Option<ExperimentRef>,
    pub alerts: Vec<String>,
    pub scripts: Vec<ScriptStatus>,
    pub heater_lock: Option<chibio_api::safety::HeaterLock>,
    pub log: Vec<String>,
    pub configured: Option<RunConfig>,
    pub delay: Duration,
    /// `status` takes this long.
    pub status_delay: Duration,
    /// The scripts of the run were loaded (first start done).
    pub started_once: bool,
    /// `start` fails with `ClockUnconfirmed` (first start, untrusted clock).
    pub clock_unconfirmed: bool,
    /// `VarSnapshot::version`; bumped by every write.
    pub var_version: u64,
    /// Calls of `status` / `variables` (the stream must make none).
    pub status_calls: u64,
    pub variables_calls: u64,
}

pub struct FakeReactor {
    pub id: DeviceId,
    pub slot: Slot,
    pub st: Mutex<ReactorState_>,
}

fn entry_of(m: VarMeta) -> VarEntry {
    let value = m.default.clone();
    VarEntry { meta: m, value, updated: None }
}

fn busy(name: &str, owner: &Owner) -> ControlError {
    let ns = name.split('.').nth(1).unwrap_or(name).to_string();
    ControlError::ResourceBusy { resource: ns, owner: owner.to_string() }
}

/// `set_variable` on a list of entries, with the real store's rules (read-only
/// kinds, ownership, type, range). `manual`: a `manual_set` of that session,
/// which takes free raw resources; without it raw variables are read-only.
fn set_in(vars: &mut [VarEntry], name: &VarName, value: Value, manual: Option<&ManualSession>) -> ControlResult<Value> {
    let e = vars
        .iter_mut()
        .find(|e| &e.meta.name == name)
        .ok_or_else(|| ControlError::UnknownVariable { name: name.to_string() })?;
    use VarKind::*;
    match e.meta.kind {
        Sensor | Info => return Err(ControlError::ReadOnly { name: name.to_string(), reason: "sensor".into() }),
        Raw | RawConfig => {
            let Some(m) = manual else {
                return Err(ControlError::ReadOnly { name: name.to_string(), reason: "raw: use manual_set".into() });
            };
            match &e.meta.owner {
                Owner::Script(_) => return Err(busy(name.as_str(), &e.meta.owner)),
                Owner::Manual(o) if o != m => return Err(busy(name.as_str(), &e.meta.owner)),
                _ => {}
            }
        }
        _ if manual.is_some() => {
            return Err(ControlError::InvalidArgument { message: format!("{name} is not raw: use set_variable") });
        }
        Output => {
            return Err(ControlError::ReadOnly { name: name.to_string(), reason: "output".into() });
        }
        _ => {}
    }
    let stored = match (e.meta.ty, &value) {
        (VarType::Float, Value::Int(i)) => Value::Float(*i as f64),
        (t, v) if v.var_type() == t => value.clone(),
        (t, v) => {
            return Err(ControlError::TypeMismatch { name: name.to_string(), expected: t, got: v.var_type() });
        }
    };
    if let Some(x) = stored.as_f64() {
        let (min, max) = (e.meta.min, e.meta.max);
        if min.is_some_and(|m| x < m) || max.is_some_and(|m| x > m) {
            return Err(ControlError::OutOfRange { name: name.to_string(), value: x, min, max, unit: e.meta.unit.clone() });
        }
    }
    if let Some(m) = manual {
        e.meta.owner = Owner::Manual(m.clone());
    }
    e.value = stored.clone();
    e.updated = Some(EpochMs(1_796_743_900_000));
    Ok(stored)
}

fn script_statuses(config: &RunConfig, decls: &std::collections::BTreeMap<String, stdvars::Decl>) -> Vec<ScriptStatus> {
    config
        .scripts
        .iter()
        .map(|s| {
            let d = &decls[&s.name];
            ScriptStatus {
                name: s.name.clone(),
                state: ScriptState::Idle,
                sha256: "00".into(),
                owns: d.owns.clone(),
                exports: d.vars.iter().map(|m| m.name.clone()).collect(),
                timers: vec![],
                last_run: None,
                last_error: None,
            }
        })
        .collect()
}

impl FakeReactor {
    pub fn new(id: &str, slot: Slot) -> Arc<Self> {
        let r = Arc::new(FakeReactor {
            id: dev(id),
            slot,
            st: Mutex::new(ReactorState_ {
                vars: vec![],
                run_state: RunState::Idle { error: None },
                experiment: None,
                alerts: vec![],
                scripts: vec![],
                heater_lock: None,
                log: vec![],
                configured: None,
                delay: Duration::ZERO,
                status_delay: Duration::ZERO,
                started_once: false,
                clock_unconfirmed: false,
                var_version: 1,
                status_calls: 0,
                variables_calls: 0,
            }),
        });
        // Most tests start from a reactor whose standard scripts are loaded
        // (as after a start); `unload` gives the state before the first start.
        r.load(&stdvars::config_of(&["thermostat", "chemostat", "od", "turbidostat"])).expect("standard scripts load");
        // Realistic sensor / calibration values.
        for (n, v) in [
            ("hw.temp.internal", 30.5),
            ("hw.temp.external", 21.0),
            ("hw.temp.ir", 36.25),
        ] {
            r.force(n, Value::Float(v));
        }
        r.force("od.value", Value::Float(0.512));
        r
    }

    /// Declares the variables of the scripts of `config` (the first start).
    pub fn load(&self, config: &RunConfig) -> ControlResult<()> {
        let metas = stdvars::metas(config)?;
        let decls = stdvars::validate(config)?;
        let mut st = self.st.lock().unwrap();
        st.vars = metas.into_iter().map(entry_of).collect();
        st.scripts = script_statuses(config, &decls);
        Ok(())
    }

    /// The state before the first start of a run: only the standard variables
    /// exist, the scripts are not loaded, the configuration can still change.
    pub fn unload(&self) {
        let mut st = self.st.lock().unwrap();
        st.vars = stdvars::standard().into_iter().map(entry_of).collect();
        st.scripts.clear();
        st.started_once = false;
        st.configured = None;
        drop(st);
        for (n, v) in [("hw.temp.internal", 30.5), ("hw.temp.external", 21.0), ("hw.temp.ir", 36.25)] {
            self.force(n, Value::Float(v));
        }
    }

    /// Sets a value without any check or timestamp.
    pub fn force(&self, name: &str, v: Value) {
        let mut st = self.st.lock().unwrap();
        st.var_version += 1;
        st.vars.iter_mut().find(|e| e.meta.name.as_str() == name).unwrap_or_else(|| panic!("no {name}")).value = v;
    }

    pub fn has(&self, name: &str) -> bool {
        self.st.lock().unwrap().vars.iter().any(|e| e.meta.name.as_str() == name)
    }

    pub fn value(&self, name: &str) -> Value {
        self.st.lock().unwrap().vars.iter().find(|e| e.meta.name.as_str() == name).unwrap_or_else(|| panic!("no {name}")).value.clone()
    }

    pub fn owner(&self, name: &str) -> Owner {
        self.st.lock().unwrap().vars.iter().find(|e| e.meta.name.as_str() == name).unwrap().meta.owner.clone()
    }

    pub fn log(&self) -> Vec<String> {
        self.st.lock().unwrap().log.clone()
    }

    pub fn configured(&self) -> Option<RunConfig> {
        self.st.lock().unwrap().configured.clone()
    }

    pub fn set_value(&self, name: &str, v: Value, updated: i64) {
        let mut st = self.st.lock().unwrap();
        st.var_version += 1;
        let e = st.vars.iter_mut().find(|e| e.meta.name.as_str() == name).unwrap();
        e.value = v;
        e.updated = Some(EpochMs(updated));
    }

    /// What the reactor publishes to the datalogger: its whole state.
    pub fn state_publish(&self) -> StatePublish {
        let status = self.status_of();
        let st = self.st.lock().unwrap();
        StatePublish {
            device: self.id.clone(),
            version: st.var_version,
            full: true,
            variables: st.vars.clone(),
            status: Some(status),
            script_states: vec![],
        }
    }

    /// A delta with the variables `names` only.
    pub fn vars_publish(&self, names: &[&str]) -> StatePublish {
        let st = self.st.lock().unwrap();
        StatePublish {
            device: self.id.clone(),
            version: st.var_version,
            full: false,
            variables: st.vars.iter().filter(|e| names.contains(&e.meta.name.as_str())).cloned().collect(),
            status: None,
            script_states: vec![],
        }
    }

    /// A delta with the status only.
    pub fn status_publish(&self) -> StatePublish {
        let status = self.status_of();
        StatePublish {
            device: self.id.clone(),
            version: self.st.lock().unwrap().var_version,
            full: false,
            variables: vec![],
            status: Some(status),
            script_states: vec![],
        }
    }

    /// The script library with its declarations (the supervisor's, after
    /// WP5; the same for every reactor).
    pub fn library_scripts(&self) -> Vec<LibraryScript> {
        stdvars::STD_SCRIPTS
            .iter()
            .map(|(name, path)| {
                let d = &stdvars::all_decls()[*name];
                LibraryScript {
                    name: name.to_string(),
                    path: path.to_string(),
                    title: name.to_string(),
                    description: String::new(),
                    standard: true,
                    needs: if *name == "od" { vec!["chemostat".into(), "thermostat".into()] } else { vec![] },
                    owns: d.owns.clone(),
                    exports: d.vars.clone(),
                    error: None,
                }
            })
            .collect()
    }

    fn status_of(&self) -> ReactorStatus {
        let st = self.st.lock().unwrap();
        ReactorStatus {
            device_id: self.id.clone(),
            name: None,
            slot: Some(self.slot),
            hal_state: Some(ReactorState::Ready),
            led_version: Some(LedVersion::V2),
            boot_epoch: 1,
            heater_lock: st.heater_lock.clone(),
            run_state: st.run_state.clone(),
            experiment: st.experiment.clone(),
            joined: st.started_once,
            run_config: st.configured.clone(),
            scripts: st.scripts.clone(),
            t_exp: None,
            segment: None,
            t_tentative: false,
            last_checkpoint: None,
            last_flushed_seq: 0,
            alerts: st.alerts.clone(),
        }
    }
}

impl ReactorControl for FakeReactor {
    fn ping(&self) -> ControlResult<PingInfo> {
        Ok(PingInfo { device_id: Some(self.id.clone()), pid: 1, version: "0.1.0".into(), uptime_s: 1.0 })
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        // The answer is read first, then delayed: a slow reply is stale.
        let d = {
            let mut st = self.st.lock().unwrap();
            st.status_calls += 1;
            st.status_delay
        };
        let st = self.status_of();
        std::thread::sleep(d);
        Ok(st)
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        let d = self.st.lock().unwrap().delay;
        std::thread::sleep(d);
        let mut st = self.st.lock().unwrap();
        st.variables_calls += 1;
        Ok(VarSnapshot { version: st.var_version, taken_at: EpochMs(1_796_743_800_000), vars: st.vars.clone() })
    }
    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("set {name} {value:?}"));
        st.var_version += 1;
        set_in(&mut st.vars, name, value, None)
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("manual_set {session} {name} {value:?}"));
        st.var_version += 1;
        set_in(&mut st.vars, name, value, Some(session))
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("release {session} {resource}"));
        let me = Owner::Manual(session.clone());
        for e in &mut st.vars {
            if e.meta.owner == me && e.meta.name.group() == Some(resource) {
                e.meta.owner = Owner::None;
            }
        }
        st.var_version += 1;
        Ok(())
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("keepalive {session}"));
        let me = Owner::Manual(session.clone());
        let mut held: Vec<String> =
            st.vars.iter().filter(|e| e.meta.owner == me).map(|e| e.meta.name.group().unwrap().to_string()).collect();
        held.dedup();
        Ok(held)
    }
    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        self.st.lock().unwrap().log.push(format!("validate {}", config.scripts.len()));
        let mut check = ConfigCheck::default();
        let names: Vec<&str> = config.scripts.iter().map(|s| s.name.as_str()).collect();
        if names.contains(&"od") && !names.contains(&"chemostat") {
            check.errors.push(ConfigIssue { script: Some("od".into()), message: "od needs chemostat".into() });
        }
        if let Err(e) = stdvars::validate(&config) {
            check.errors.push(ConfigIssue { script: None, message: e.to_string() });
        }
        Ok(check)
    }
    fn script_state(&self, script: &str) -> ControlResult<serde_json::Map<String, Json>> {
        if script == "thermostat" {
            Ok(json!({"integral": 0.5}).as_object().unwrap().clone())
        } else {
            Err(ControlError::NotFound { what: format!("script {script}") })
        }
    }
    fn join(&self, config: RunConfig) -> ControlResult<()> {
        {
            let st = self.st.lock().unwrap();
            if st.experiment.is_none() {
                return Err(ControlError::NoExperiment);
            }
            if st.started_once {
                return Err(ControlError::InvalidState { message: "already joined".into() });
            }
            if st.clock_unconfirmed {
                return Err(ControlError::ClockUnconfirmed);
            }
        }
        let names: Vec<String> = config.scripts.iter().map(|s| s.name.clone()).collect();
        if names.iter().any(|n| n == "od") && !names.iter().any(|n| n == "chemostat") {
            return Err(ControlError::InvalidArgument { message: "od needs chemostat".into() });
        }
        self.load(&config)?; // the real script host
        let mut st = self.st.lock().unwrap();
        for sc in &mut st.scripts {
            sc.state = ScriptState::Inactive;
        }
        st.started_once = true;
        st.configured = Some(config);
        st.run_state = RunState::Joined;
        st.log.push(format!("join {}", names.join("+")));
        Ok(())
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        if !st.started_once {
            return Err(ControlError::InvalidState { message: "not joined".into() });
        }
        let owns = st.scripts.iter().find(|s| s.name == name).ok_or_else(|| ControlError::NotFound { what: format!("script {name}") })?.owns.clone();
        for ns in &owns {
            let busy = st.vars.iter().find(|e| e.meta.name.as_str().starts_with(&format!("{ns}.")) && matches!(&e.meta.owner, Owner::Script(o) if o != name));
            if let Some(e) = busy {
                return Err(ControlError::ResourceBusy { resource: ns.clone(), owner: e.meta.owner.to_string() });
            }
        }
        for e in &mut st.vars {
            if owns.iter().any(|ns| e.meta.name.as_str().starts_with(&format!("{ns}."))) && matches!(e.meta.kind, VarKind::Raw | VarKind::RawConfig) {
                e.meta.owner = Owner::Script(name.to_string());
            }
        }
        st.scripts.iter_mut().find(|s| s.name == name).unwrap().state = ScriptState::Idle;
        st.var_version += 1;
        st.log.push(format!("activate {name}"));
        Ok(())
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        let sc = st.scripts.iter_mut().find(|s| s.name == name).ok_or_else(|| ControlError::NotFound { what: format!("script {name}") })?;
        sc.state = ScriptState::Inactive;
        let me = Owner::Script(name.to_string());
        for e in &mut st.vars {
            if e.meta.owner == me {
                e.meta.owner = Owner::None;
            }
        }
        st.var_version += 1;
        st.log.push(format!("deactivate {name}"));
        Ok(())
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        let names: Vec<String> = self.st.lock().unwrap().scripts.iter().map(|s| s.name.clone()).collect();
        for n in names {
            self.deactivate_script(&n)?;
        }
        self.st.lock().unwrap().log.push("all_off".into());
        Ok(())
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.st.lock().unwrap().log.push(format!("measure {request:?}"));
        Ok(match request {
            MeasureRequest::Temperatures => MeasureResult::Temperatures {
                temperatures: Temperatures { internal: Some(31.0), external: Some(22.0), ir: Some(35.5), ir_glitch: false },
            },
            MeasureRequest::Spectrum { request } => MeasureResult::Spectrum {
                spectrum: Spectrum {
                    readings: request
                        .bands
                        .iter()
                        .enumerate()
                        .map(|(i, b)| BandReading { band: *b, counts: 100 * (i as u16 + 1) })
                        .collect(),
                    gain: request.gain,
                    steps: request.steps,
                    saturated: false,
                    slot: self.slot,
                    boot_epoch: 1,
                },
            },
            MeasureRequest::Od { .. } => MeasureResult::Od { raw: 30000.0 },
            MeasureRequest::Fp { bands, .. } => MeasureResult::Fp {
                counts: (1..=bands.len()).map(|i| 1000.0 / i as f64).collect(),
            },
        })
    }
    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        self.st.lock().unwrap().experiment = Some(experiment);
        Ok(())
    }
    fn leave_experiment(&self) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        st.experiment = None;
        st.run_state = RunState::Idle { error: None };
        // The next experiment configures and loads its scripts afresh.
        st.started_once = false;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Fake supervisor
// ---------------------------------------------------------------------------

pub struct SupState {
    pub entries: Vec<ReactorEntry>,
    pub time: TimeStatus,
    pub experiment: Option<ExperimentInfo>,
    pub ended: Vec<ExperimentInfo>,
    pub names: BTreeMap<DeviceId, String>,
    pub log: Vec<String>,
    pub export_dir: PathBuf,
    pub export_files: Vec<String>,
    pub hal_up: bool,
}

/// The datalogger of the stack; replaced when it "restarts".
pub type DsSlot = Arc<Mutex<Arc<Datalogger>>>;

pub struct FakeSupervisor {
    pub st: Mutex<SupState>,
    pub reactors: Vec<Arc<FakeReactor>>,
    /// As the real supervisor: a new experiment gets its database and is
    /// opened in the datalogger; an ended one is closed.
    pub ds: DsSlot,
}

/// The experiment's copy of the library in the fake supervisor's
/// experiments: (path, text).
pub const COPIED_SCRIPTS: [(&str, &str); 2] =
    [("lab/mine.rhai", "// mine\nown([]);\n"), ("std/thermostat.rhai", "// thermostat\nown([\"heater\"]);\n")];

/// Creates an experiment's database and its copy of the library
/// ([`COPIED_SCRIPTS`], recorded with their hashes), as the supervisor does.
pub fn create_db(path: &Path, folder: &str, name: &str, created: i64) {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let scripts: Vec<chibio_store_read::ScriptFile> = COPIED_SCRIPTS
        .iter()
        .map(|(p, text)| {
            let f = chibio_store_read::scripts_dir(dir).join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(&f, text).unwrap();
            chibio_store_read::ScriptFile {
                path: p.to_string(),
                sha256: chibio_store_read::sha256_hex(text.as_bytes()),
                info: Err("not described (test)".into()),
            }
        })
        .collect();
    let meta = ExperimentMeta {
        folder: folder.into(),
        name: name.into(),
        created: EpochMs(created),
        created_clock: ClockTrust::UserConfirmed,
        ended: None,
        notes: String::new(),
        default_config: None,
    };
    drop(SupervisorDb::create(path, &meta, &scripts).unwrap());
}

pub const NOW: i64 = 1_796_743_800_000; // 2026-12-08T15:30:00Z

impl FakeSupervisor {
    /// The reactor list the supervisor publishes to the datalogger.
    pub fn reactor_entries(&self) -> Vec<ReactorEntry> {
        let st = self.st.lock().unwrap();
        let mut v = st.entries.clone();
        for e in &mut v {
            e.name = st.names.get(&e.device_id).cloned();
        }
        v
    }

    /// The health the supervisor publishes to the datalogger.
    pub fn system_health(&self) -> SystemHealth {
        let entries = self.reactor_entries();
        let st = self.st.lock().unwrap();
        SystemHealth {
            hal_process: ProcessState::Running { pid: 10 },
            hal: st.hal_up.then(|| HalHealth {
                healthy: true,
                bus: Some(BusHealth::ok()),
                watchdog: Some(WatchdogStatus { enabled: false, kicking: false, kicks: 0, stopped_reason: None }),
                slots: vec![],
                next: None,
            }),
            hal_info: st.hal_up.then(|| HalInfo {
                backend: BackendKind::Sim,
                version: "0.1.0".into(),
                started_at: EpochMs(NOW),
                safety: SafetyConfig::default(),
            }),
            reactors: entries,
            time: st.time.clone(),
            experiment: st.experiment.clone(),
            supervisor_uptime_s: 5.0,
            version: "0.1.0".into(),
        }
    }

    fn log(&self, s: String) {
        self.st.lock().unwrap().log.push(s);
    }
    pub fn calls(&self) -> Vec<String> {
        self.st.lock().unwrap().log.clone()
    }
    fn info(&self, name: &str, created: i64, path: &Path, ended: Option<i64>, current: bool) -> ExperimentInfo {
        let folder = format!("{}_{}", chibio_api::time::folder_timestamp(EpochMs(created)), name);
        ExperimentInfo {
            file: ExperimentFile {
                name: name.into(),
                folder: folder.clone(),
                created: EpochMs(created),
                created_clock: ClockTrust::UserConfirmed,
                devices: vec![],
                reactor_names: BTreeMap::new(),
                ended: ended.map(EpochMs),
                notes: String::new(),
                default_config: None,
            },
            db_path: chibio_datalogger::db::db_path(&path.join(&folder)).to_string_lossy().into_owned(),
            path: path.join(&folder).to_string_lossy().into_owned(),
            current,
        }
    }
}

impl ControlService for FakeSupervisor {
    // The web asks the supervisor through `ScriptLibrary` (`TestLibrary` in
    // the tests); answer from the first reactor's library all the same.
    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        let r = self.reactors.first().ok_or(ControlError::NotFound { what: "library".into() })?;
        Ok(r.library_scripts().into_iter().map(|s| LibraryEntry { path: s.path, name: s.name, mtime: EpochMs(NOW) }).collect())
    }
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        let r = self.reactors.first().ok_or(ControlError::NotFound { what: path.into() })?;
        r.library_scripts()
            .into_iter()
            .find(|s| s.path == path)
            .map(|s| ScriptInfo {
                title: s.title,
                description: s.description,
                standard: s.standard,
                needs: s.needs,
                owns: s.owns,
                exports: s.exports,
                error: s.error,
            })
            .ok_or(ControlError::NotFound { what: path.into() })
    }
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        self.log("rescan".into());
        Ok(vec![])
    }
    fn presence_ping(&self) -> ControlResult<()> {
        Ok(())
    }
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        self.log(format!("restart {device}"));
        Ok(())
    }
    fn time_status(&self) -> ControlResult<TimeStatus> {
        Ok(self.st.lock().unwrap().time.clone())
    }
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("confirm_time {}", now.0));
        if now.0 < 1_600_000_000_000 {
            return Err(ControlError::InvalidArgument { message: "implausible time".into() });
        }
        st.time = TimeStatus {
            trust: ClockTrust::UserConfirmed,
            now,
            unconfirmed_since: None,
            newest_commit_wall: None,
            ntp_synchronized: false,
            last_confirmation: Some((now, TimeSource::User)),
        };
        Ok(st.time.clone())
    }
    fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        if st.experiment.is_none() {
            return Err(ControlError::NoExperiment);
        }
        match name {
            Some(n) => st.names.insert(device.clone(), n),
            None => st.names.remove(device),
        };
        let names = st.names.clone();
        if let Some(e) = st.experiment.as_mut() {
            e.file.reactor_names = names;
        }
        Ok(())
    }
    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        let mut st = self.st.lock().unwrap();
        st.log.push(format!("create_experiment {:?} {:?}", request.name, request.confirm_time));
        if let Some(e) = &st.experiment {
            return Err(ControlError::ExperimentActive { folder: e.file.folder.clone() });
        }
        if st.time.trust == ClockTrust::Unconfirmed {
            match request.confirm_time {
                None => return Err(ControlError::ClockUnconfirmed),
                Some(t) => {
                    st.time = TimeStatus {
                        trust: ClockTrust::UserConfirmed,
                        now: t,
                        unconfirmed_since: None,
                        newest_commit_wall: None,
                        ntp_synchronized: false,
                        last_confirmation: Some((t, TimeSource::User)),
                    }
                }
            }
        }
        let created = st.time.now.0;
        let dir = st.export_dir.clone();
        drop(st);
        let mut info = self.info(&request.name, created, &dir, None, true);
        info.file.default_config = request.default_config;
        create_db(Path::new(&info.db_path), &info.file.folder, &info.file.name, created);
        let ds = self.ds.lock().unwrap().clone();
        if let Some(open) = ds.health().experiment {
            ds.close_experiment(&open).unwrap();
        }
        ds.open_experiment(&info.file.folder).unwrap();
        for r in &self.reactors {
            r.join_experiment(ExperimentRef {
                folder: info.file.folder.clone(),
                path: info.path.clone(),
                name: info.file.name.clone(),
            })?;
        }
        self.st.lock().unwrap().experiment = Some(info.clone());
        Ok(info)
    }
    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        Ok(self.st.lock().unwrap().experiment.clone())
    }
    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        let st = self.st.lock().unwrap();
        let mut v: Vec<ExperimentInfo> = st.experiment.iter().cloned().collect();
        v.extend(st.ended.iter().cloned());
        Ok(v)
    }
    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        let mut st = self.st.lock().unwrap();
        if st.experiment.as_ref().is_some_and(|e| e.file.folder == experiment) {
            return Err(ControlError::InvalidState { message: "current".into() });
        }
        let n = st.ended.len();
        st.ended.retain(|e| e.file.folder != experiment);
        if st.ended.len() == n { Err(ControlError::NotFound { what: experiment }) } else { Ok(()) }
    }
    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        let st = self.st.lock().unwrap();
        let experiment = match &experiment {
            None => st.experiment.clone().ok_or(ControlError::NoExperiment)?,
            Some(f) => st.experiment.iter().chain(&st.ended).find(|e| &e.file.folder == f).cloned().ok_or_else(|| {
                ControlError::NotFound { what: format!("experiment {f}") }
            })?,
        };
        Ok(ExperimentState { experiment, reactors: vec![] })
    }
    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        if notes.len() > 64 * 1024 {
            return Err(ControlError::InvalidArgument { message: "notes longer than 64 KiB".into() });
        }
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        let e = match &experiment {
            None => st.experiment.as_mut().ok_or(ControlError::NoExperiment)?,
            Some(f) => st
                .experiment
                .iter_mut()
                .chain(st.ended.iter_mut())
                .find(|e| &e.file.folder == f)
                .ok_or_else(|| ControlError::NotFound { what: format!("experiment {f}") })?,
        };
        e.file.notes = notes;
        Ok(e.clone())
    }
    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        let cur = self.st.lock().unwrap().experiment.clone().ok_or(ControlError::NoExperiment)?;
        for r in &self.reactors {
            r.leave_experiment()?;
        }
        let ds = self.ds.lock().unwrap().clone();
        ds.close_experiment(&cur.file.folder).unwrap();
        let mut st = self.st.lock().unwrap();
        let mut done = cur;
        done.current = false;
        done.file.ended = Some(EpochMs(NOW + 1000));
        st.experiment = None;
        st.ended.push(done.clone());
        Ok(done)
    }
    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        let st = self.st.lock().unwrap();
        let folder = request
            .experiment
            .clone()
            .or_else(|| st.experiment.as_ref().map(|e| e.file.folder.clone()))
            .ok_or(ControlError::NoExperiment)?;
        let dir = st.export_dir.join(&folder).join("export");
        std::fs::create_dir_all(&dir).map_err(|e| ControlError::Io { message: e.to_string() })?;
        let ids: Vec<String> = match &request.devices {
            Some(d) => d.iter().map(|d| d.to_string()).collect(),
            None => st.export_files.clone(),
        };
        let mut files = vec![];
        for id in ids {
            let p = dir.join(format!("{id}.csv"));
            std::fs::write(&p, "exp_time,od_measured\n0,0.5\n60,0.6\n").map_err(|e| ControlError::Io { message: e.to_string() })?;
            files.push(p.to_string_lossy().into_owned());
        }
        Ok(ExportResult { rows: 2 * files.len() as u64, files })
    }
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        self.log(format!("reset_fault {device}"));
        Ok(())
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        self.log(format!("reset_heater_lock {device}"));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The stack
// ---------------------------------------------------------------------------

/// The stack: fake supervisor, reactors and HAL served on the command
/// queue (their external sockets), the **real** manager in front of them
/// (in this process; the web's commands go through it), and a **real**
/// datalogger (`chibio-datalogger`, served on the command queue) with real
/// experiment databases in the temp dir. The fakes feed the datalogger the
/// way the reactors and the supervisor do: `append`, `publish` and
/// `publish_system` from a [`Feeder`] thread.
pub struct Stack {
    pub dir: tempfile::TempDir,
    pub app: Router,
    pub state: Arc<chibio_web::AppState>,
    pub sup: Arc<FakeSupervisor>,
    pub a: Arc<FakeReactor>,
    pub b: Arc<FakeReactor>,
    /// The reactors' servers, by device (a test may stop one).
    pub reactor_servers: Mutex<BTreeMap<DeviceId, Server>>,
    /// The manager (a test may stop and restart it).
    pub manager: Mutex<Option<Manager>>,
    _fixed_servers: Vec<Server>,
    pub ds: DsSlot,
    pub ds_cfg: DataloggerConfig,
    server: Mutex<Option<Server>>,
    /// The open experiment of a stopped datalogger.
    stopped: Mutex<Option<String>>,
    stream_buffer: Option<usize>,
    pub feeder: Feeder,
}

/// The experiment the datalogger has open when a stack starts (the fake
/// supervisor reports none: the stream works without one).
pub const BOOT: &str = "2026-12-08T15-00-00_boot";

/// How long the live thread lingers, and its reconnect back-off, in tests.
pub const LINGER: Duration = Duration::from_millis(300);
pub const BACKOFF: Duration = Duration::from_millis(100);

type FeedOp = Box<dyn FnOnce(&ReactorDatalogger, &SupervisorDatalogger) + Send>;

/// One thread that sends everything the fakes send to the datalogger: one
/// connection, so the datalogger receives it in order (as a reactor's
/// `ds-send` thread), and it stays open, so the devices stay connected.
pub struct Feeder {
    tx: Mutex<std::sync::mpsc::Sender<(FeedOp, std::sync::mpsc::Sender<()>)>>,
}

impl Feeder {
    fn new(sock: PathBuf) -> Feeder {
        let (tx, rx) = std::sync::mpsc::channel::<(FeedOp, std::sync::mpsc::Sender<()>)>();
        std::thread::spawn(move || {
            let reactor = ReactorDatalogger::new(&sock, "fake-reactors");
            let sup = SupervisorDatalogger::new(&sock, "fake-supervisor");
            for (op, done) in rx {
                op(&reactor, &sup);
                let _ = done.send(());
            }
        });
        Feeder { tx: Mutex::new(tx) }
    }

    /// Runs `op` on the feeder thread and waits for it.
    pub fn run(&self, op: impl FnOnce(&ReactorDatalogger, &SupervisorDatalogger) + Send + 'static) {
        let (done, wait) = std::sync::mpsc::channel();
        self.tx.lock().unwrap().send((Box::new(op), done)).unwrap();
        wait.recv().unwrap();
    }
}

/// A sample record: `od.value` = seq / 10 at `t_exp` = seq.
pub fn sample(seq: u64) -> Record {
    Record {
        seq,
        body: RecordBody::Sample { values: BTreeMap::from([("od.value".to_string(), Value::Float(seq as f64 / 10.0))]) },
        source: "od".into(),
        slot: Some(Slot::M0),
        t_wall: EpochMs(NOW + seq as i64 * 1000),
        t_exp: seq as f64,
        t_tentative: false,
        segment: 0,
    }
}

/// Retries `f` until it is true, at most 10 s.
pub fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(std::time::Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------------------
// Fake HAL: the three calls the manager's interim `reactors` and `health`
// make (`devices`, `health`, `hal_info`), from the fake supervisor's
// entries; `hal_up` false: unavailable.
// ---------------------------------------------------------------------------

pub struct FakeHal {
    pub sup: Arc<FakeSupervisor>,
}

impl chibio_cq::Service for FakeHal {
    fn spec(&self, command: u16, _body: &[u8]) -> Option<chibio_cq::MethodSpec> {
        [hal_wire::devices::ID, hal_wire::health::ID, hal_wire::hal_info::ID]
            .contains(&command)
            .then_some(chibio_cq::MethodSpec { class: chibio_cq::Class::Inline, kind: chibio_cq::MethodKind::Read })
    }

    fn handle(&self, req: chibio_cq::Request, responder: chibio_cq::Responder) {
        let st = self.sup.st.lock().unwrap();
        if !st.hal_up {
            let e = HalError::Unavailable { message: "the HAL is down (test)".into() };
            return responder.err(&chibio_cq::encode(&e).unwrap());
        }
        let body = match req.command {
            hal_wire::devices::ID => chibio_cq::encode(
                &st.entries
                    .iter()
                    .map(|e| DeviceSummary {
                        device_id: e.device_id.clone(),
                        slot: e.slot.unwrap(),
                        state: e.hal_state,
                        led_version: None,
                    })
                    .collect::<Vec<_>>(),
            ),
            hal_wire::health::ID => chibio_cq::encode(&HalHealth {
                healthy: true,
                bus: Some(BusHealth::ok()),
                watchdog: Some(WatchdogStatus { enabled: false, kicking: false, kicks: 0, stopped_reason: None }),
                slots: vec![],
                next: None,
            }),
            _ => chibio_cq::encode(&HalInfo {
                backend: BackendKind::Sim,
                version: "0.1.0".into(),
                started_at: EpochMs(NOW),
                safety: SafetyConfig::default(),
            }),
        };
        responder.ok(&body.unwrap());
    }
}

fn entry_for(r: &FakeReactor, socket: &Path) -> ReactorEntry {
    ReactorEntry {
        device_id: r.id.clone(),
        slot: Some(r.slot),
        name: None,
        hal_state: DeviceState::Ready,
        process: ProcessState::Running { pid: 100 },
        socket: socket.to_string_lossy().into_owned(),
        run_state: Some(RunState::Idle { error: None }),
    }
}

pub fn unconfirmed() -> TimeStatus {
    TimeStatus {
        trust: ClockTrust::Unconfirmed,
        now: EpochMs(946_684_800_000), // the device believes it is 2000-01-01
        unconfirmed_since: Some(EpochMs(946_684_000_000)),
        newest_commit_wall: None,
        ntp_synchronized: false,
        last_confirmation: None,
    }
}

pub fn synced() -> TimeStatus {
    TimeStatus {
        trust: ClockTrust::Synced,
        now: EpochMs(NOW),
        unconfirmed_since: None,
        newest_commit_wall: None,
        ntp_synchronized: true,
        last_confirmation: None,
    }
}

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

impl Stack {
    /// Two reactors (M0 and M2), a synced clock, no experiment.
    pub fn new() -> Stack {
        Stack::with_time(synced())
    }

    pub fn with_time(time: TimeStatus) -> Stack {
        Stack::with_options(time, None)
    }

    /// With the datalogger's per-subscriber send buffer set (a small one
    /// drops a slow subscriber quickly).
    pub fn with_stream_buffer(bytes: usize) -> Stack {
        Stack::with_options(synced(), Some(bytes))
    }

    pub fn with_options(time: TimeStatus, stream_buffer: Option<usize>) -> Stack {
        let dir = tempfile::tempdir().unwrap();
        // The datalogger: never commits by itself (the tests commit), so its
        // window holds everything.
        let ds_cfg = DataloggerConfig { commit_interval: Duration::from_secs(3600), ..DataloggerConfig::new(dir.path().join("data")) };
        create_db(&ds_cfg.db_path(BOOT), BOOT, "boot", NOW);
        let ds = Datalogger::new(SystemClock::shared(), ds_cfg.clone());
        ds.open_experiment(BOOT).unwrap();
        let ds: DsSlot = Arc::new(Mutex::new(ds));
        let a = FakeReactor::new(A, Slot::M0);
        let b = FakeReactor::new(B, Slot::M2);
        let mut entries = vec![];
        let mut reactor_servers = BTreeMap::new();
        for r in [&a, &b] {
            let sock_path = reactor_wire::ext_socket_path(dir.path(), &r.id);
            let ctl: Arc<dyn ReactorControl> = r.clone();
            let b = reactor_wire::server_builder().ext_listener(&sock_path);
            reactor_servers.insert(r.id.clone(), reactor_wire::serve(b, Arc::new(reactor_wire::SyncReactor::new(ctl))).unwrap());
            entries.push(entry_for(r, &sock_path));
        }
        let sup = Arc::new(FakeSupervisor {
            st: Mutex::new(SupState {
                entries,
                time,
                experiment: None,
                ended: vec![],
                names: BTreeMap::new(),
                log: vec![],
                export_dir: ds_cfg.data_root.join("experiments"),
                export_files: vec![A.to_string(), B.to_string()],
                hal_up: true,
            }),
            reactors: vec![a.clone(), b.clone()],
            ds: ds.clone(),
        });
        let sup_sock = supervisor_wire::ext_socket_path(dir.path());
        let ctl: Arc<dyn ControlService> = sup.clone();
        let builder = supervisor_wire::server_builder().ext_listener(&sup_sock);
        let sup_server = supervisor_wire::serve(builder, Arc::new(supervisor_wire::SyncSupervisor::new(ctl))).unwrap();
        let hal_server = hal_wire::server_builder()
            .ext_listener(hal_wire::ext_socket_path(dir.path()))
            .start(Arc::new(FakeHal { sup: sup.clone() }))
            .unwrap();
        let cfg = chibio_web::Config { linger: LINGER, backoff: BACKOFF, ..chibio_web::Config::in_dir(dir.path()) };
        let ds_sock = cfg.datalogger_socket.clone();
        let state = chibio_web::AppState::new(cfg);
        let s = Stack {
            app: chibio_web::router(state.clone()),
            state,
            sup,
            a,
            b,
            reactor_servers: Mutex::new(reactor_servers),
            manager: Mutex::new(None),
            _fixed_servers: vec![sup_server, hal_server],
            ds,
            ds_cfg,
            server: Mutex::new(None),
            stopped: Mutex::new(None),
            stream_buffer,
            feeder: Feeder::new(ds_sock),
            dir,
        };
        s.serve_datalogger();
        s.start_manager();
        // What the supervisor and the reactors publish once they run, and a
        // few records of A.
        s.publish_system();
        s.publish(s.a.state_publish());
        s.publish(s.b.state_publish());
        s.append(A, 1..=5);
        s
    }

    /// Starts the manager (in this process) and tells it, as the
    /// supervisor does, that both reactors are present.
    pub fn start_manager(&self) {
        let cfg = ManagerConfig {
            socket_dir: self.dir.path().to_path_buf(),
            local: LocalConfig {
                data_root: self.ds_cfg.data_root.clone(),
                script_dir: repo_root().join("scripts"),
                system_script_dir: None,
            },
            workers: 2,
        };
        *self.manager.lock().unwrap() = Some(Manager::start(cfg).unwrap());
        let c = manager_wire::Client::new(manager_wire::socket_path(self.dir.path()), "test");
        for r in [&self.a, &self.b] {
            c.reactor_presence(PresenceNotice { device: r.id.clone(), presence: Presence::Present }).unwrap();
        }
        let m = self.manager.lock().unwrap();
        let m = m.as_ref().unwrap();
        wait_until("the presence notices", || m.presence().snapshot().len() == 2);
    }

    /// Stops the manager (as if it was killed: its connections end).
    pub fn stop_manager(&self) {
        if let Some(m) = self.manager.lock().unwrap().take() {
            m.shutdown();
        }
    }

    /// Stops the reactor process of `device` (its server).
    pub fn stop_reactor(&self, device: &str) {
        if let Some(srv) = self.reactor_servers.lock().unwrap().remove(&dev(device)) {
            srv.shutdown();
        }
    }

    fn serve_datalogger(&self) {
        let mut b = chibio_datalogger::serve::server_builder(self.dir.path());
        if let Some(n) = self.stream_buffer {
            b = b.stream_buffer(n);
        }
        let ds = self.datalogger();
        *self.server.lock().unwrap() = Some(chibio_datalogger::serve::serve(b, ds).unwrap());
    }

    /// The datalogger (the current one: it may have restarted).
    pub fn datalogger(&self) -> Arc<Datalogger> {
        self.ds.lock().unwrap().clone()
    }

    /// The experiment the datalogger has open.
    pub fn ds_folder(&self) -> String {
        self.datalogger().health().experiment.expect("an open experiment")
    }

    /// The datalogger crashes (what it holds uncommitted is lost) and a new
    /// one starts on the same data and sockets, with the same experiment.
    pub fn restart_datalogger(&self) {
        self.stop_datalogger();
        self.start_datalogger();
    }

    /// The datalogger stops serving (it crashed).
    pub fn stop_datalogger(&self) {
        *self.stopped.lock().unwrap() = Some(self.ds_folder());
        self.server.lock().unwrap().take().unwrap().shutdown();
    }

    /// A new datalogger starts with the experiment the stopped one had open.
    pub fn start_datalogger(&self) {
        let folder = self.stopped.lock().unwrap().take().expect("stopped");
        let ds = Datalogger::new(SystemClock::shared(), self.ds_cfg.clone());
        ds.open_experiment(&folder).unwrap();
        *self.ds.lock().unwrap() = ds;
        self.serve_datalogger();
    }

    /// The supervisor publishes its health and reactor list.
    pub fn publish_system(&self) {
        let health = self.sup.system_health();
        let system = SystemPublish { reactors: health.reactors.clone(), health };
        self.feeder.run(move |_, sup| sup.publish_system(&system).unwrap());
    }

    /// A reactor publishes (part of) its state.
    pub fn publish(&self, p: StatePublish) {
        self.feeder.run(move |r, _| r.publish(&p).unwrap());
    }

    /// Device `d` appends samples `seqs` to the open experiment; returns
    /// once the datalogger has them.
    pub fn append(&self, d: &str, seqs: std::ops::RangeInclusive<u64>) {
        let last = *seqs.end();
        let folder = self.ds_folder();
        let device = dev(d);
        let records: Vec<Record> = seqs.map(sample).collect();
        self.feeder.run(move |r, _| {
            for chunk in records.chunks(50) {
                let batch = AppendBatch { device: device.clone(), folder: folder.clone(), records: chunk.to_vec(), checkpoint: None };
                // A full buffer (a datalogger busy with a slow subscriber):
                // as a reactor, keep the batch and retry.
                loop {
                    match r.append(&batch) {
                        Ok(()) => break,
                        Err(SendFailure::Busy) => std::thread::sleep(Duration::from_millis(1)),
                        Err(e) => panic!("append: {e}"),
                    }
                }
            }
        });
        self.wait_last_seq(d, last);
    }

    /// Waits until the datalogger has seen `seq` of `d`.
    pub fn wait_last_seq(&self, d: &str, seq: u64) {
        wait_until(&format!("{d} at seq {seq}"), || {
            self.datalogger().health().devices.iter().any(|h| h.device.as_str() == d && h.last_seq >= seq)
        });
    }

    /// Commits what the datalogger holds.
    pub fn commit(&self) {
        self.datalogger().commit_now().unwrap();
    }

    pub async fn call(&self, method: &str, uri: &str, body: Option<Json>) -> (StatusCode, Json) {
        let (s, bytes) = self.raw(method, uri, body).await;
        let v = if bytes.is_empty() { Json::Null } else { serde_json::from_slice(&bytes).unwrap_or(Json::Null) };
        (s, v)
    }

    pub async fn raw(&self, method: &str, uri: &str, body: Option<Json>) -> (StatusCode, Vec<u8>) {
        let (s, _, b) = self.raw_h(method, uri, body).await;
        (s, b)
    }

    pub async fn raw_h(
        &self,
        method: &str,
        uri: &str,
        body: Option<Json>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&b).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self.app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, bytes)
    }

    pub async fn get(&self, uri: &str) -> (StatusCode, Json) {
        self.call("GET", uri, None).await
    }
    pub async fn post(&self, uri: &str, body: Option<Json>) -> (StatusCode, Json) {
        self.call("POST", uri, body).await
    }
    pub async fn put(&self, uri: &str, body: Json) -> (StatusCode, Json) {
        self.call("PUT", uri, Some(body)).await
    }
}

// ---------------------------------------------------------------------------
// Server-Sent Events client
// ---------------------------------------------------------------------------

pub struct Sse {
    body: std::pin::Pin<Box<dyn futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
    buf: String,
    /// This connection's manual-control session (its first event).
    pub session: String,
}

impl Sse {
    /// Opens `uri` as an event stream and reads its `session` event.
    pub async fn open(s: &Stack, uri: &str) -> Sse {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = s.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        let mut c = Sse { body: Box::pin(resp.into_body().into_data_stream()), buf: String::new(), session: String::new() };
        let (ev, d) = c.next(Duration::from_secs(3)).await;
        assert_eq!(ev, "session", "{d}");
        c.session = d["session"].as_str().unwrap().to_string();
        c
    }

    /// The next event (`event`, parsed `data`), skipping keep-alive comments;
    /// panics after `wait`.
    pub async fn next(&mut self, wait: Duration) -> (String, Json) {
        use futures::StreamExt;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(i) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..i + 2).collect();
                let (mut ev, mut data) = (String::from("message"), String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        ev = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.strip_prefix(' ').unwrap_or(v));
                    }
                }
                if data.is_empty() {
                    continue; // comment / keep-alive
                }
                return (ev, serde_json::from_str(&data).unwrap());
            }
            let chunk = tokio::time::timeout_at(deadline, self.body.next())
                .await
                .expect("no event in time")
                .expect("stream ended")
                .unwrap();
            self.buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    /// The next event named `name` (others are skipped).
    pub async fn next_named(&mut self, name: &str, wait: Duration) -> Json {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let (ev, d) = self.next(left).await;
            if ev == name {
                return d;
            }
        }
    }
}
