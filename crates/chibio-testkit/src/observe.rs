//! What a rig reports at every observation, and the context conditions are
//! evaluated in. Everything here is tier-agnostic: the in-process rig fills
//! it from the coordinators and the simulator, `StackRig` from RPC
//! calls (`ReactorControl`, `HalClient`, the sim snapshot).
//!
//! Times in an [`Observation`] are *rig* seconds (since the rig started).
//! The runner reports them shifted so that t = 0 is the end of the
//! preamble (the preamble then has negative times).

use chibio_api::backend::PumpDrive;
use chibio_api::control::ReactorStatus;
use chibio_api::data::{Record, RecordBody};
use chibio_api::hal::{HalHealth, ReactorInfo};
use chibio_api::ids::{Output, PumpId};
use chibio_api::vars::{Value, VarSnapshot};

/// Ground truth from the simulator (T1 directly, T2/T3 via `sim_snapshot`;
/// `None` on real hardware).
#[derive(Clone, Debug)]
pub struct Truth {
    pub temp_c: f64,
    pub ambient_c: f64,
    pub od: f64,
    pub volume_ml: f64,
    /// Total volume that overflowed so far (ml).
    pub overflow_ml: f64,
    pub powered: bool,
    /// Effective level of every output.
    pub outputs: Vec<(Output, f64)>,
    /// H-bridge state of the pumps 1..4.
    pub pumps: [PumpDrive; 4],
}

impl Truth {
    pub fn level(&self, o: Output) -> f64 {
        self.outputs.iter().find(|(x, _)| *x == o).map(|(_, l)| *l).unwrap_or(0.0)
    }

    pub fn pump_on(&self, p: PumpId) -> bool {
        self.pumps[p as usize] != PumpDrive::Off
    }

    /// A raw resource namespace (`heater`, `pump1`, ...) is really off.
    pub fn is_off(&self, namespace: &str) -> bool {
        for (ns, res) in chibio_api::RAW_RESOURCES {
            if *ns == namespace {
                return res.iter().all(|r| match r {
                    chibio_api::Resource::Output(o) => self.level(*o) <= 1e-9,
                    chibio_api::Resource::Pump(p) => !self.pump_on(*p),
                });
            }
        }
        true
    }
}

/// The optical state around one spectrometer shot (a probe in the backend,
/// in-process only; T2 has none).
#[derive(Clone, Debug)]
pub struct ShotTrace {
    pub reactor: usize,
    /// Rig time of the start of the shot.
    pub t: f64,
    pub stir_start: f64,
    pub stir_end: f64,
    /// Optical outputs (LEDs, UV, laser) on at the start / end of the shot.
    pub optical_start: Vec<Output>,
    pub optical_end: Vec<Output>,
}

/// A record with the (scenario) time it was produced at and its reactor.
#[derive(Clone, Debug)]
pub struct ObsRecord {
    pub t: f64,
    pub reactor: usize,
    pub record: Record,
}

/// A line of the log of the system under test: in-process the captured
/// `tracing` records of the rig's coordinators, in a process stack the
/// processes' text log lines (`chibio_cq::logging`, the fallback without
/// a journal). Scripts' failed runs and log lines are only here (no
/// records).
#[derive(Clone, Debug)]
pub struct ObsLog {
    /// Rig time of the observation that first saw the line.
    pub t: f64,
    /// The reactor (from the line's `device` field); `None` in-process
    /// (one log for all reactors) and for lines of other processes.
    pub reactor: Option<usize>,
    pub level: tracing::Level,
    pub target: String,
    pub fields: Vec<(String, String)>,
    pub message: String,
}

impl ObsLog {
    pub fn field(&self, name: &str) -> Option<&str> {
        self.fields.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
    }

    /// The script the line is about (field `script`).
    pub fn script(&self) -> Option<&str> {
        self.field("script")
    }

    /// A failed handler run of a script (`chibio_control::runtime::FAILURE_TARGET`).
    pub fn is_script_failure(&self) -> bool {
        self.target == chibio_control::runtime::FAILURE_TARGET
    }

    /// A script's own log line (`log`, `log_warn`, `log_error`).
    pub fn is_script_log(&self) -> bool {
        self.target == chibio_script::LOG_TARGET
    }

    /// A script's `log_error` line.
    pub fn is_script_error_log(&self) -> bool {
        self.is_script_log() && self.level == tracing::Level::ERROR
    }
}

/// One reactor at one observation.
#[derive(Clone, Debug)]
pub struct ReactorObs {
    pub index: usize,
    pub device: String,
    pub status: ReactorStatus,
    pub vars: VarSnapshot,
    /// The HAL's view (leases, outputs with TTLs, pumps, state, boot epoch).
    pub hal: Option<ReactorInfo>,
    pub truth: Option<Truth>,
}

/// Process-level data of T2/T3 rigs (V11, V12); `None` in-process.
#[derive(Clone, Debug, Default)]
pub struct ProcessObs {
    pub pids: Vec<(String, u32)>,
    pub rss_kb: Vec<(String, u64)>,
    pub watchdog_kicks: Option<u64>,
    pub hal_healthy: Option<bool>,
}

/// Everything the checks look at, at one instant.
#[derive(Clone, Debug)]
pub struct Observation {
    /// Rig time in seconds (since the rig started; the report shifts it so
    /// that t = 0 is the end of the preamble).
    pub t: f64,
    pub reactors: Vec<ReactorObs>,
    /// Records created since the previous observation (all reactors, in
    /// order per reactor).
    pub new_records: Vec<ObsRecord>,
    /// Spectrum shots completed since the previous observation.
    pub shots: Vec<ShotTrace>,
    pub hal: Option<HalHealth>,
    pub process: Option<ProcessObs>,
    /// Log lines since the previous observation (INFO and more severe).
    pub new_logs: Vec<ObsLog>,
}

/// Script events that are not records themselves but can be derived from
/// one: `od.measured` is the history row with `od.value` that a
/// measurement of the `od` script writes (a measurement with exactly the
/// previous value writes none). Returns the names a record stands for.
pub fn derived_events(r: &Record) -> Vec<String> {
    let mut out = Vec::new();
    match &r.body {
        RecordBody::Event { event, .. } => out.push(event.clone()),
        // A history row with the OD script's recorded value (phase B: rows
        // come from checkpoints, one per change of a `record` variable).
        RecordBody::Sample { values } if values.contains_key("od.value") => {
            out.push("od.measured".to_string());
        }
        _ => {}
    }
    out
}

/// What a condition sees: the observation, the records of the evaluated
/// window and the reactor it is bound to.
pub struct CondCtx<'a> {
    pub obs: &'a Observation,
    /// All records so far (rig time).
    pub log: &'a [ObsRecord],
    /// All log lines so far.
    pub logs: &'a [ObsLog],
    /// Event conditions look at records with `since < t <= obs.t`.
    pub since: f64,
    /// The reactor the condition is bound to (`Cond::on`).
    pub reactor: usize,
}

impl<'a> CondCtx<'a> {
    pub fn reactor_obs(&self, r: usize) -> Option<&'a ReactorObs> {
        self.obs.reactors.get(r)
    }

    pub fn var(&self, r: usize, name: &str) -> Option<&'a Value> {
        self.reactor_obs(r)?.vars.get(name)
    }

    pub fn var_f64(&self, r: usize, name: &str) -> Option<f64> {
        self.var(r, name)?.as_f64()
    }

    /// Did an event named `name` occur on reactor `r` in the window?
    pub fn event_in_window(&self, r: usize, name: &str) -> bool {
        self.log
            .iter()
            .rev()
            .take_while(|o| o.t > self.since)
            .any(|o| o.reactor == r && o.t <= self.obs.t && derived_events(&o.record).iter().any(|e| e == name))
    }
}

// ---------------------------------------------------------------------------
// A reactor's keyed state (the manager's `state`, design.md 7.8) as the
// status and variables the observations carry
// ---------------------------------------------------------------------------

/// The status from a device's `status/…` keys; `phase` (the reactor's
/// `lifecycle_state`) and `status/paused` give the run state. The parts
/// the keys leave out (experiment time, script timers and last runs) are
/// empty.
pub fn status_from_keys(
    device: &chibio_api::ids::DeviceId,
    entries: &[chibio_api::stream::Entry],
    phase: Option<chibio_api::control::LifecyclePhase>,
) -> ReactorStatus {
    use chibio_api::control::{LifecyclePhase, RunState};
    use chibio_api::stream::PlainValue;
    let mut obj = serde_json::Map::new();
    let mut scripts = Vec::new();
    let mut paused = None;
    for e in entries {
        let (Some(part), Some(v)) = (e.key.strip_prefix("status/"), e.value.as_ref()) else { continue };
        if part.starts_with("script/") {
            let mut j = v.to_json();
            if let Some(m) = j.as_object_mut() {
                m.entry("timers").or_insert(serde_json::Value::Array(Vec::new()));
                m.entry("last_run").or_insert(serde_json::Value::Null);
            }
            match serde_json::from_value(j) {
                Ok(s) => scripts.push(s),
                Err(err) => eprintln!("observe: {}: {err}", e.key),
            }
        } else if part == "paused" {
            if let PlainValue::String(r) = v {
                paused = Some(r.clone());
            }
        } else if part != "join_error" {
            obj.insert(part.to_string(), v.to_json());
        }
    }
    obj.insert("device_id".into(), serde_json::Value::String(device.to_string()));
    obj.entry("alerts").or_insert(serde_json::Value::Array(Vec::new()));
    obj.entry("boot_epoch").or_insert(0.into());
    obj.insert("scripts".into(), serde_json::Value::Array(Vec::new()));
    obj.insert("run_state".into(), serde_json::to_value(RunState::Idle).unwrap_or_default());
    let mut st: ReactorStatus = match serde_json::from_value(serde_json::Value::Object(obj)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("observe: the status keys of {device}: {e}");
            ReactorStatus {
                device_id: device.clone(),
                slot: None,
                hal_state: None,
                led_version: None,
                boot_epoch: 0,
                heater_lock: None,
                run_state: RunState::Idle,
                scripts: Vec::new(),
                t_exp: None,
                segment: None,
                alerts: Vec::new(),
            }
        }
    };
    st.scripts = scripts;
    st.run_state = match (phase, paused) {
        (Some(LifecyclePhase::Running), Some(reason)) => RunState::Paused { reason },
        (Some(LifecyclePhase::Running), None) => RunState::Running,
        (Some(LifecyclePhase::Loaded), _) => RunState::Loaded,
        _ => RunState::Idle,
    };
    st
}

/// The variables from a device's `var/…` keys (their metadata as far as
/// the keys carry it: no default, the current value instead).
pub fn vars_from_keys(entries: &[chibio_api::stream::Entry]) -> VarSnapshot {
    use chibio_api::stream::{KeyKind, keys};
    use chibio_api::vars::{Owner, VarEntry, VarKind, VarMeta, VarName, VarType};
    let mut vars = Vec::new();
    for e in entries {
        let (Some(name), Some(v)) = (keys::var_name(&e.key), e.value.as_ref()) else { continue };
        let (Ok(name), Some(value)) = (VarName::new(name), v.as_scalar()) else { continue };
        let m = e.meta.clone().unwrap_or_else(|| chibio_api::stream::Meta::new(KeyKind::Input { persist: false }));
        let ty = m.ty.unwrap_or(match &value {
            Value::Bool(_) => VarType::Bool,
            Value::Int(_) => VarType::Int,
            Value::Float(_) => VarType::Float,
            _ => VarType::String,
        });
        let persist = matches!(m.kind, KeyKind::Input { persist: true } | KeyKind::Output { persist: true });
        let kind = m.direction.unwrap_or(VarKind::Info);
        vars.push(VarEntry {
            meta: VarMeta {
                name,
                kind,
                ty,
                unit: m.unit,
                min: m.min,
                max: m.max,
                default: value.clone(),
                writable: matches!(kind, VarKind::Input | VarKind::Bidirectional),
                record: m.record,
                persist,
                role: m.role,
                owner: m.owner.unwrap_or(Owner::Runtime),
                controlled_by: m.controlled_by,
                description: m.description,
                label: m.label,
                group: m.group,
                advanced: m.advanced,
                choices: m.choices,
                step: m.step,
                precision: m.precision,
                plot: m.plot,
                range: m.range,
                overview: m.overview,
            },
            value,
        });
    }
    vars.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    VarSnapshot { version: 0, vars }
}
