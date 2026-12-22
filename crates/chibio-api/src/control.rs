//! Service-level contracts above the HAL: [`ReactorControl`] (one per reactor
//! process) and [`ControlService`] (the supervisor), with their DTOs and
//! [`ControlError`] (docs/design.md, "Supervisor", "Reactor process", "Time").
//!
//! # Common rules
//! * **Blocking, sync.** Same as the HAL traits: in-process calls block until
//!   done; over RPC every call has a deadline (docs/design.md, "Deadlines").
//! * **Never waits on a script.** No `ReactorControl` method waits for a
//!   script thread (docs/design.md, "The reactor"); deactivating a script only raises its stop flag
//!   (which ends a handler at its next runtime call) and releases its
//!   resources.
//! * **Thread-safety.** `Send + Sync`; any number of concurrent callers.

use std::collections::BTreeMap;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::data::{ExperimentFile, Record};
use crate::hal::{
    DeviceState, DeviceSummary, HalError, LedVersion, ReactorState, Spectrum, SpectrumRequest, Temperatures,
};
use crate::ids::{Band, DeviceId, ManualSession, Output, Slot};
use crate::safety::HeaterLock;
use crate::time::TimeStatus;
use crate::vars::{VarMeta, VarName, Value, VarType};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors of [`ReactorControl`] and [`ControlService`]. Serialised as
/// `{"kind": "...", ...}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlError {
    /// No such device / experiment / script / file.
    #[error("not found: {what}")]
    NotFound { what: String },
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },
    #[error("unknown variable {name:?}")]
    UnknownVariable { name: String },
    /// Not writable through the API (sensor, info, exported without
    /// `writable`, …).
    #[error("{name} is read-only: {reason}")]
    ReadOnly { name: String, reason: String },
    /// A manual write to a resource a script owns. The UI shows
    /// "controlled by `<owner>`".
    #[error("{resource} is controlled by {owner}")]
    ResourceBusy { resource: String, owner: String },
    /// Outside the variable's range (for setpoints: after clamping to the
    /// safety cap).
    /// `unit` is the variable's display unit, used in the message.
    #[error("{name} {}", crate::vars::range_text(*min, *max, unit.as_deref()))]
    OutOfRange {
        name: String,
        value: f64,
        min: Option<f64>,
        max: Option<f64>,
        #[serde(default)]
        unit: Option<String>,
    },
    #[error("{name} must be {}, not {}", expected.phrase(), got.phrase())]
    TypeMismatch { name: String, expected: VarType, got: VarType },
    /// The operation is not allowed in the current lifecycle state.
    #[error("invalid state: {message}")]
    InvalidState { message: String },
    /// The operation needs a current experiment.
    #[error("no current experiment")]
    NoExperiment,
    /// `create_experiment` while one is current.
    #[error("experiment {folder} is still current")]
    ExperimentActive { folder: String },
    /// `create_experiment` without `confirm_time` while the clock is
    /// unconfirmed.
    #[error("the clock is unconfirmed; confirm the time first")]
    ClockUnconfirmed,
    /// A script failed to load or validate (syntax, top-level rules,
    /// ownership conflicts, …).
    #[error("script {script}: {message}")]
    Script { script: String, message: String },
    /// A HAL error, passed through.
    #[error("HAL: {error}")]
    Hal { error: HalError },
    /// The callee (or the transport) is not reachable.
    #[error("unavailable: {message}")]
    Unavailable { message: String },
    #[error("timeout: {message}")]
    Timeout { message: String },
    /// File-system error.
    #[error("I/O: {message}")]
    Io { message: String },
    #[error("internal error: {message}")]
    Internal { message: String },
}

impl From<HalError> for ControlError {
    fn from(error: HalError) -> Self {
        ControlError::Hal { error }
    }
}

/// Result alias for service operations.
pub type ControlResult<T> = Result<T, ControlError>;

// ---------------------------------------------------------------------------
// Reactor process DTOs
// ---------------------------------------------------------------------------

/// What a reactor process does (design.md 6.3; its `status`).
///
/// ```text
/// Idle ──join──► Loaded ──resume × 0..n, run──► Running ⇄ Paused
///  ▲               │                               │
///  └──── stop ─────┴────────────── stop ───────────┘
/// ```
/// A new process starts `Idle`. The phase itself is the manager's to read
/// ([`ReactorControl::lifecycle_state`]); the `status/` keys carry none of
/// it, only a pause's reason.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RunState {
    /// No experiment: manual control only.
    Idle,
    /// Joined: scripts checked and compiled, nothing runs; waits for the
    /// resume chunks and `run`.
    Loaded,
    /// The scripts run: they can be switched on and off.
    Running,
    /// Running, but the device is Faulted/Absent or the HAL is unreachable:
    /// the active scripts are paused with their state kept; resumes by itself
    /// when the device is Ready (in any slot). Deactivation still works.
    Paused { reason: String },
}

/// The phase of a reactor's lifecycle (design.md 6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecyclePhase {
    /// No experiment.
    Idle,
    /// Joined: compiled, taking resume chunks, nothing runs.
    Loaded,
    /// The scripts run (also while paused).
    Running,
}

/// The answer of [`ReactorControl::lifecycle_state`]: not streamed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LifecycleState {
    pub phase: LifecyclePhase,
    /// The experiment's folder name, outside `Idle`.
    pub experiment: Option<String>,
    /// The join generation, outside `Idle`.
    pub generation: Option<u64>,
}

/// One script of a join: its name, its file in the experiment's copy of
/// the library and the SHA-256 recorded at the copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRow {
    pub name: String,
    /// Path under `<experiment>/scripts/`.
    pub path: String,
    /// Lowercase hex SHA-256.
    pub sha256: String,
}

/// `join` (design.md 6.3): the experiment, a random generation and the
/// scripts (read from the experiment's copy and checked against their
/// hashes). No script is switched on by the join (docs/datasink.md 5.3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JoinRequest {
    pub experiment: ExperimentRef,
    /// Random per join: never repeats across manager restarts.
    pub generation: u64,
    pub scripts: Vec<ScriptRow>,
    /// The experiment's current boot (its `time_base` row): experiment
    /// time is `CLOCK_BOOTTIME` (s) plus this offset (`exp - boot` of the
    /// row; docs/design.md, "Experiment time and the time base").
    pub time_offset_s: f64,
    /// That row's segment (one per boot of the experiment).
    pub segment: u32,
}

/// `resume` (design.md 6.3): one chunk of the stored state, a plain slice of
/// its entries (at least one).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResumeChunk {
    /// The experiment's folder name.
    pub experiment: String,
    pub generation: u64,
    pub index: u32,
    pub entries: Vec<crate::stream::Entry>,
}

/// `run` (design.md 6.3): `chunks = 0` is a first start, else a resume from
/// chunks `0..chunks`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRequest {
    /// The experiment's folder name.
    pub experiment: String,
    pub generation: u64,
    pub chunks: u32,
    /// The experiment's id (the datalogger's `open_experiment` answer):
    /// from `run` to `stop` every value the reactor writes and every event
    /// it makes is tagged with it (docs/design.md 6.10).
    pub experiment_id: crate::ids::ExperimentId,
}

/// `stop`'s answer (design.md 6.3, 7.10): the values `stop` wrote that its
/// adapters thread will report after it returns (the outputs it released,
/// tagged with the run's experiment id), as `var/hw.*` entries without
/// metadata. Only values that changed at the stop: each is certain to
/// reach the datalogger (or the datalogger has it already). Empty when the
/// reactor ran nothing. The manager's end waits until its live view shows
/// them before its `flush` with sync.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StopReport {
    pub pending: Vec<crate::stream::Entry>,
}

/// One handler run.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HandlerRun {
    pub handler: String,
    /// Experiment time of the start (s): the reactor has no wall clock.
    pub started_exp_s: f64,
    pub duration_s: f64,
    pub ok: bool,
}

/// A script error with location.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptErrorInfo {
    pub message: String,
    pub handler: Option<String>,
    /// 1-based source position, if known.
    pub line: Option<u32>,
    pub column: Option<u32>,
    /// Experiment time of the failure (s).
    pub at_exp_s: f64,
}

/// Script health (docs/design.md, "The script runtime").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ScriptState {
    /// Loaded, but the reactor has not joined the experiment yet (or the
    /// runtime is stopped).
    Loaded,
    /// Joined, but the script is switched off: it holds no resources, runs
    /// no handlers and receives no events. Its `persist` and variables are kept.
    Inactive,
    /// Active and waiting for its next event.
    Idle,
    /// Running a handler (possibly inside a measurement).
    /// `since_exp_s`: experiment time of the run's start.
    InHandler { handler: String, since_exp_s: f64 },
}

/// One timer of a script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerStatus {
    pub handler: String,
    /// `Some` for `every`, `None` for a pending `after`.
    pub period_s: Option<f64>,
    /// Experiment time when next due.
    pub next_due_exp_s: f64,
}

/// Status of one attached script.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptStatus {
    pub name: String,
    pub state: ScriptState,
    /// SHA-256 of the snapshot.
    pub sha256: String,
    /// Raw resource namespaces it owns (`own([...])`).
    pub owns: Vec<String>,
    /// Its variables and events, in declaration order.
    pub variables: Vec<VarName>,
    pub timers: Vec<TimerStatus>,
    pub last_run: Option<HandlerRun>,
    /// Diagnostic only: set while the script's last run failed (also a run
    /// terminated at its deadline, or a wedged script that was restarted);
    /// cleared by the next successful run. The script stays active.
    pub last_error: Option<ScriptErrorInfo>,
    /// How often the script's thread ran 50 ms without a pause and was
    /// paused for 1 s (docs/design.md 11.6), since
    /// the reactor process started the run.
    #[serde(default)]
    pub rt_throttles: u64,
}

/// One script to attach.
///
/// A script is named by its path, never sent as source text (user,
/// 2026-12-15: scripts are never sent over the command queue). The path is
/// relative to the experiment's copy of the script library
/// (`<experiment>/scripts/`, made when the experiment was created), as the
/// supervisor's `library` lists it while the experiment is current, e.g.
/// `std/thermostat.rhai`. The reactor reads the file there and checks it
/// against the SHA-256 the experiment database recorded at the copy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptSpec {
    /// Script name = namespace of its variables; `[a-z][a-z0-9_]*`, not a
    /// reserved namespace.
    pub name: String,
    /// Path under `<experiment>/scripts/`.
    pub path: String,
}

/// The scripts of a reactor in the experiment. Fixed at the join. There are no
/// initial values: inputs are set while the script is inactive, before switching it on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunConfig {
    pub scripts: Vec<ScriptSpec>,
}

impl RunConfig {
    /// The standard set (docs/controlscripts.md, "The standard scripts").
    pub fn standard() -> Self {
        let lib = |name: &str| ScriptSpec { name: name.to_string(), path: format!("std/{name}.rhai") };
        RunConfig { scripts: ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence"].map(lib).into() }
    }
}

/// One script file of the library as the supervisor lists it
/// (docs/rpc-methods.md, supervisor `library`): only where it is, so the
/// list stays small; [`ScriptInfo`] has the declarations. The library's
/// system scripts come first, then the user's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntry {
    /// Path under the library root (`std/thermostat.rhai`), as
    /// [`ScriptSpec::path`] takes it.
    pub path: String,
    /// The script's name when attached: the file's stem (`thermostat`).
    pub name: String,
    /// The file's modification time; a cached [`ScriptInfo`] older than this
    /// is stale.
    pub mtime: EpochMs,
}

/// The declarations of one library script (docs/rpc-methods.md, supervisor
/// `script_info`), loaded without attaching anything
/// (docs/controlscripts.md, "Declarations"). `path` and `name` are in the
/// caller's [`LibraryEntry`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptInfo {
    /// Display title (`describe(#{ title })`); the name if not given.
    pub title: String,
    /// What the script does (`describe(#{ description })`).
    pub description: String,
    /// Part of the standard set (`describe(#{ standard: true })`).
    pub standard: bool,
    /// Scripts that must be attached with it (`needs([...])`).
    pub needs: Vec<String>,
    /// Raw resource namespaces it owns (`own([...])`).
    pub owns: Vec<String>,
    /// Its variables and events, in declaration order, with full metadata.
    pub variables: Vec<VarMeta>,
    /// Set if the file could not be loaded (the other fields besides
    /// `title` are then empty); the message names the problem.
    #[serde(default)]
    pub error: Option<String>,
}

/// One finding of [`ReactorControl::validate_config`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigIssue {
    /// The script it concerns, if one.
    pub script: Option<String>,
    /// Ready to display.
    pub message: String,
}

/// Result of [`ReactorControl::validate_config`]. `join` refuses a
/// configuration with errors; warnings do not stop it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigCheck {
    pub errors: Vec<ConfigIssue>,
    pub warnings: Vec<ConfigIssue>,
}

/// The experiment a reactor process takes part in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentRef {
    /// Folder name under `experiments/`.
    pub folder: String,
    /// Absolute path of the experiment folder.
    pub path: String,
    /// The experiment's name as typed.
    pub name: String,
}

/// The status of a reactor process: its adapters thread publishes it as `status/…` keys (one per part; design.md 6.10).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReactorStatus {
    pub device_id: DeviceId,
    pub slot: Option<Slot>,
    /// Last known HAL state; `None` if the HAL was never reached.
    pub hal_state: Option<ReactorState>,
    pub led_version: Option<LedVersion>,
    pub boot_epoch: u64,
    pub heater_lock: Option<HeaterLock>,
    pub run_state: RunState,
    pub scripts: Vec<ScriptStatus>,
    /// Current experiment time and segment, while running.
    pub t_exp: Option<f64>,
    pub segment: Option<u32>,
    /// Recent problems for the UI banner (newest last, ≤ 20).
    pub alerts: Vec<String>,
}

/// Longest history query: names per call and points per series.
pub const HISTORY_MAX_NAMES: usize = 64;
pub const HISTORY_MAX_POINTS: u32 = 10_000;

fn default_max_points() -> u32 {
    500
}

/// A history query (docs/design.md, "Variable history and live updates"): downsampled series of recorded
/// variables over a `t_exp` range (experiment time, seconds).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryQuery {
    /// The variables (numeric, boolean as 0/1; others and unknown names give
    /// empty series). At most [`HISTORY_MAX_NAMES`].
    #[serde(default)]
    pub names: Vec<String>,
    /// Start of the range; default 0.
    #[serde(default)]
    pub from_t_exp: Option<f64>,
    /// End of the range; default *now* (the newest sample, committed or not).
    #[serde(default)]
    pub to_t_exp: Option<f64>,
    /// The range is cut into this many equal buckets (1..=[`HISTORY_MAX_POINTS`],
    /// default 500); each non-empty bucket is one point.
    #[serde(default = "default_max_points")]
    pub max_points: u32,
}

impl Default for HistoryQuery {
    fn default() -> Self {
        HistoryQuery { names: Vec::new(), from_t_exp: None, to_t_exp: None, max_points: default_max_points() }
    }
}

/// One bucket of one variable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RangePoint {
    /// Mean `t_exp` of the samples in the bucket (seconds).
    pub t_exp: f64,
    /// Real time of `t_exp` (from the experiment's `time_base` table);
    /// `None` where it can't be translated.
    pub t_real: Option<EpochMs>,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    /// Samples in the bucket.
    pub n: u32,
}

/// The points of one variable, ordered by time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RangeSeries {
    pub name: String,
    pub points: Vec<RangePoint>,
}

/// The answer to a [`HistoryQuery`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryRange {
    /// The range that was served (corrected `t_exp`, seconds).
    pub from_t_exp: f64,
    pub to_t_exp: f64,
    /// Width of a bucket: `(to - from) / max_points`.
    pub bucket_s: f64,
    /// One entry per requested name, in the order requested.
    pub series: Vec<RangeSeries>,
    /// The highest record `seq` of the device that the result includes
    /// (committed or not). Live records (the datalogger's stream) with a higher
    /// `seq` continue the series exactly.
    pub last_seq: u64,
}

/// Most points (summed over the series) in one page of the manager's
/// `history` (design.md 7.8).
pub const HISTORY_PAGE_POINTS: u32 = 5000;

/// Where the next page of a `history` query starts (design.md 7.8): the
/// first page's bucket grid and `last_seq`, and the first bucket of the
/// next page. Pass it back unchanged, with the same query.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryCursor {
    /// The grid: the whole query's range and bucket count.
    pub from_t_exp: f64,
    pub to_t_exp: f64,
    pub max_points: u32,
    /// The first page's `last_seq`: no page includes a later row.
    pub last_seq: u64,
    /// The next page's first bucket.
    pub bucket: u32,
}

/// One page of the manager's `history`: the points of buckets
/// `[bucket, next.bucket)` of the grid (`range.from_t_exp`,
/// `range.to_t_exp`, `range.bucket_s` are the whole query's), filled
/// forward; `next` is `None` on the last page. `range.last_seq` is the
/// same on every page of a query: `watch_next` continues after it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub range: HistoryRange,
    pub next: Option<HistoryCursor>,
}

/// The answer of the manager's `query` (6.5): column names and rows, each
/// value as JSON (integers, reals, text; blobs as arrays of bytes; NULL as
/// `null`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
}

/// One value of a variable at a time, from a `sample` record
/// (live updates for a client that charts the history; derived from the
/// datalogger's records by the reader).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableUpdate {
    /// `seq` of the record the value comes from.
    pub seq: u64,
    pub t_exp: f64,
    /// Real time of `t_exp`; `None` where it can't be translated.
    pub t_real: Option<EpochMs>,
    pub name: String,
    pub value: crate::vars::Value,
}

/// A batch of live variable updates, oldest first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VariableUpdates {
    pub updates: Vec<VariableUpdate>,
    /// Continue with `after_seq = last_seq`: the highest `seq` examined (the
    /// newest record of the stream when nothing matched).
    pub last_seq: u64,
    /// Records after `after_seq` had already left the in-memory tail: the
    /// client should reload the history (`history`).
    pub truncated: bool,
}

/// Raw record selection (paging through the data stream), forward or
/// backward, optionally filtered (docs/design.md, "Records").
///
/// * **Forward** (`before_seq` is `None`): records with `seq > after_seq`,
///   oldest first.
/// * **Backward** (`before_seq` is `Some(n)`): records with `seq < n`, newest
///   first; `Some(0)` starts at the newest. To page on, pass the `seq` of the
///   last (oldest) record of the page; an empty page means there are no older
///   matches. `after_seq` must be 0 then (`InvalidArgument`).
/// * A filtered page holds at most `limit` matching records; it is short only
///   at the end of the stream.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordQuery {
    /// Return records with `seq > after_seq` (forward).
    pub after_seq: u64,
    /// At most this many (1–1000).
    pub limit: u32,
    /// Backward direction, see above.
    #[serde(default)]
    pub before_seq: Option<u64>,
    #[serde(default)]
    pub filter: RecordFilter,
}

/// Which records a [`RecordQuery`] returns. A record must match every list
/// that is not empty (and be in one entry of that list).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordFilter {
    /// Record kinds: `sample`, `event`.
    #[serde(default)]
    pub kinds: Vec<String>,
    /// Event names (`script_deactivated`, ...); only event records have one.
    #[serde(default)]
    pub events: Vec<String>,
    /// The record's `source` (a script name, `runtime`, `manual`, `hal`, ...).
    #[serde(default)]
    pub sources: Vec<String>,
}

impl RecordFilter {
    /// Record kind names accepted in [`kinds`](Self::kinds).
    pub const KINDS: [&'static str; 2] = ["sample", "event"];

    /// No restriction.
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty() && self.events.is_empty() && self.sources.is_empty()
    }

    /// `Err(message)` for an unknown kind.
    pub fn validate(&self) -> Result<(), String> {
        match self.kinds.iter().find(|k| !Self::KINDS.contains(&k.as_str())) {
            Some(k) => Err(format!("unknown record kind {k:?} (one of {})", Self::KINDS.join(", "))),
            None => Ok(()),
        }
    }

    /// Whether `r` passes the filter.
    pub fn matches(&self, r: &Record) -> bool {
        use crate::data::RecordBody;
        if !self.kinds.is_empty() && !self.kinds.iter().any(|k| k == r.kind()) {
            return false;
        }
        if !self.events.is_empty() {
            match &r.body {
                RecordBody::Event { event, .. } if self.events.contains(event) => {}
                _ => return false,
            }
        }
        self.sources.is_empty() || self.sources.contains(&r.source)
    }
}

/// A page of records, including not-yet-flushed ones.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RecordPage {
    pub records: Vec<Record>,
    /// Highest `seq` that exists right now.
    pub last_seq: u64,
}

/// The legacy number of laser readings averaged for one OD value
/// (`app.py` `runExperiment`: four `MeasureOD` calls, 0.25 s apart).
pub const OD_READINGS: u32 = 4;

fn od_readings() -> u32 {
    OD_READINGS
}

/// A manual measurement (runs on the API thread, directly against the HAL;
/// always allowed).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MeasureRequest {
    Temperatures,
    Spectrum { request: SpectrumRequest },
    /// The mean of `n` raw laser readings (docs/controlscripts.md, "Measurements"). `n` defaults to
    /// [`OD_READINGS`] (legacy `runExperiment` averages 4 readings) when
    /// left out of the JSON.
    Od {
        #[serde(default = "od_readings")]
        n: u32,
    },
    /// `measure_fp(led, bands, gain)`: up to three bands.
    Fp { led: Output, bands: Vec<Band>, gain: u8 },
}

/// Result of a manual measurement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MeasureResult {
    Temperatures { temperatures: Temperatures },
    Spectrum { spectrum: Spectrum },
    /// `raw`: the mean raw laser reading.
    Od { raw: f64 },
    /// The counts of the bands, in the order of the request.
    Fp { counts: Vec<f64> },
}

/// Liveness information.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PingInfo {
    pub device_id: Option<DeviceId>,
    pub pid: u32,
    pub version: String,
    pub uptime_s: f64,
}

/// Whether a device has a reactor process (design.md 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Presence {
    /// A reactor process for the device started (or restarted) and answers.
    Present,
    /// The device's reactor process ended.
    Gone,
}

/// Supervisor → manager (`reactor_presence`, one-way): the newest presence
/// of a device's reactor process. No process number: the manager asks the
/// reactor's lifecycle state, so a repeated notice is harmless.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceNotice {
    pub device: DeviceId,
    pub presence: Presence,
}

// ---------------------------------------------------------------------------
// ReactorControl
// ---------------------------------------------------------------------------

/// The API of one reactor process (`chibio-reactor --device <id>`), used by
/// the web service, `chibioctl` and the supervisor.
pub trait ReactorControl: Send + Sync {
    /// Liveness (used by the supervisor's periodic ping).
    fn ping(&self) -> ControlResult<PingInfo>;

    /// Sets any key of the reactor's keyed state (design.md 6.10; a
    /// debugging aid), ignoring direction and owner: a variable
    /// (`var/<name>`, validated by type and range), a script field
    /// (`script/<script>/<field>`, by the field's type) or a `run/` key the
    /// runtime keeps (`run/active/…`, `run/timer/…`, `run/last_run/…`).
    /// Returns the value as stored.
    ///
    /// * An actuator variable (`Raw`, `RawConfig`): `InvalidArgument`, use
    ///   [`manual_set`](Self::manual_set).
    /// * A key with nothing behind it (`status/…`, an unknown key):
    ///   `NotFound`.
    /// * An event variable takes `true` (its button).
    /// * In `Loaded`: `InvalidState` (`run` restores the values).
    fn set_value(&self, key: &str, value: crate::stream::PlainValue) -> ControlResult<crate::stream::PlainValue>;

    /// Manual control of a raw variable (`hw.heater.duty`, `hw.pump1.dir`,
    /// `hw.led_v.scale`, …; docs/design.md, "Manual control"), on behalf of a manual
    /// `session` (an id the client chooses; the first call creates it).
    /// Plain on/off/value: there is no duration.
    ///
    /// * Unowned resource: the session takes it (and the reactor keeps the
    ///   output applied while the session is alive). `led_v` takes `led_b`
    ///   and `led_i` too.
    /// * Owned by a script, or by another manual session: `ResourceBusy`
    ///   naming the holder (`script:<name>` / `manual:<session>`).
    /// * Not a raw variable: `InvalidArgument` (use `set_value`).
    /// * `hw.heater.*`: `InvalidArgument`; the heater is driven only by a
    ///   script (no manual heater, as in legacy).
    /// * Validates like `set_value`. Renews the session.
    ///
    /// The session lives while it is renewed (this call, `manual_keepalive`);
    /// after `manual_session_ttl` (default 10 s) without renewal the reactor
    /// releases all its resources and the outputs go safe. Records
    /// `variable_set` (with the session), and `manual_released` on release.
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value>;

    /// Gives a raw resource namespace (e.g. `"heater"`) back from the
    /// session: its outputs go to their safe value. No-op if `session` does
    /// not own it (another session's or a script's resource is not touched).
    /// Urgent: never dropped for a passed deadline.
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()>;

    /// Renews `session` (every resource it holds) and returns the raw
    /// resource namespaces it holds now. An unknown or expired session (also
    /// after a reactor restart) is not an error: it holds nothing, the list
    /// is empty, and nothing is created. A client that expects resources and
    /// gets fewer knows it lost them. Urgent: not dropped for a passed
    /// deadline.
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>>;

    /// The reactor's phase, experiment and generation (design.md 6.3), from
    /// a snapshot under a leaf lock: never waits for a lifecycle call.
    fn lifecycle_state(&self) -> ControlResult<LifecycleState>;

    /// `Idle` → `Loaded` (design.md 6.3): ends every manual session, reads
    /// each script from `<experiment>/scripts/<path>`, checks its SHA-256
    /// and compiles the set. A missing file, a hash mismatch or a compile
    /// error refuses it (`Script`) and the reactor stays `Idle`. Not in
    /// `Idle`: `InvalidState`.
    fn join(&self, request: JoinRequest) -> ControlResult<()>;

    /// In `Loaded`: stores one chunk of the stored state; nothing is
    /// applied before [`run`](Self::run). A wrong phase, experiment or
    /// generation: `InvalidState`.
    fn resume(&self, chunk: ResumeChunk) -> ControlResult<()>;

    /// `Loaded` → `Running` (design.md 6.3): a first start (`chunks = 0`) or a
    /// resume from chunks `0..chunks`, each received exactly once (else
    /// `InvalidState`, staying `Loaded`). A first start starts every script
    /// inactive; a resume switches on the scripts the chunks name as
    /// active (`run/active`). Every loaded script's thread starts and sends
    /// its keys; nothing waits for the datalogger (the manager confirms the
    /// run with `flush` with sync, docs/design.md 6.3); then handlers start,
    /// each active script with its `lifecycle("started")`.
    fn run(&self, request: RunRequest) -> ControlResult<()>;

    /// From any phase to `Idle` (design.md 6.3): scripts switched off and
    /// their threads ended (each sends its last values and events), manual
    /// sessions ended, leases released, the script keys cleared from the
    /// live view. Nothing waits for the datalogger (the manager follows with
    /// `flush` with sync). In
    /// `Idle`: `Ok` (an empty report). Another experiment or generation:
    /// `InvalidState`. Answers what the adapters thread will still report
    /// of the stop ([`StopReport`]).
    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<StopReport>;

    /// Adds a script to the running reactor (docs/design.md 7.4; the
    /// manager's `add_script`, which sends it after checking the member and
    /// the experiment's copy). Only while `Running` (also paused) in
    /// `experiment` with `generation` (else `InvalidState`). The file is
    /// read from `<experiment>/scripts/<path>` and checked against its
    /// SHA-256 as at the join; the script is checked with the running set as
    /// at the join (a name already attached, a missing `needs`, `own()` and
    /// `on(updated(..))` of unknown variables: `Script` or
    /// `InvalidArgument`), compiled, its variables declared. It starts
    /// **inactive**; nothing else changes: the other scripts go on as they
    /// are; its thread sends its keys, the lifecycle lane a `script_added`
    /// event. Later resumes include it because the manager adds it to the
    /// member's scripts (its own record).
    fn add_script(&self, experiment: &str, generation: u64, script: ScriptRow) -> ControlResult<()>;

    /// Switches a script on. Only while running and not paused
    /// (`InvalidState`); unknown name → `NotFound`. Runs the script's
    /// `lifecycle("check")` (a refusal is `ControlError::Script` with the
    /// script's message), then takes its resources (`ResourceBusy` naming
    /// the owner if another active script holds one; `manual` yields), then
    /// starts it and runs its `lifecycle("enabled")` (an error refuses the
    /// switch-on: `ControlError::Script`, nothing kept but what its
    /// hardware did); then `lifecycle("started")`, and `every` handlers are
    /// due at once. The switch-on is durable once the script thread's
    /// `run/active` is committed by the datalogger: a crash of the reactor
    /// before brings the script back off. Clears a failure.
    /// Idempotent for an active script.
    fn activate_script(&self, name: &str) -> ControlResult<()>;

    /// Switches a script off: its handler is interrupted, one-shots
    /// and queued events dropped, its resources released (outputs go safe);
    /// `state` and variables are kept. Accepted while running, also while
    /// paused. Idempotent.
    fn deactivate_script(&self, name: &str) -> ControlResult<()>;

    /// Switches every script off ("stop" of one reactor, urgent). The reactor
    /// stays in the experiment. Accepted while running; in `Idle` and
    /// `Loaded` a no-op.
    fn deactivate_all(&self) -> ControlResult<()>;

    /// A manual measurement (atomic HAL operation, `exclusive_optics` for OD
    /// and FP). Its result is also recorded as a `manual` sample if a run is
    /// active.
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult>;
}

// ---------------------------------------------------------------------------
// Supervisor DTOs
// ---------------------------------------------------------------------------

/// State of a child process.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProcessState {
    Starting,
    Running { pid: u32 },
    /// Waiting to be respawned (with back-off).
    Restarting { attempt: u32, next_in_s: f64, last_exit: String },
    Stopped,
}

/// One reactor in the supervisor's published system state.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReactorEntry {
    pub device_id: DeviceId,
    pub slot: Option<Slot>,
    /// Readable name in the current experiment.
    pub name: Option<String>,
    /// From the HAL's device list (`Absent` if it isn't in a slot).
    pub hal_state: DeviceState,
    pub process: ProcessState,
    /// Unix socket of its `ReactorControl` (docs/design.md, "Communication").
    pub socket: String,
    /// Last known lifecycle (from the last ping/status), if any.
    pub run_state: Option<RunState>,
}

// ---------------------------------------------------------------------------
// The manager's script calls (docs/rpc-methods.md, "Manager", queries;
// docs/design.md 7.4)
// ---------------------------------------------------------------------------

/// `sysconfig()`: the system-wide settings, nothing per experiment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SysConfig {
    /// The data root (`state/`, `experiments/`).
    pub data_root: String,
    /// The user's script library.
    pub library_root: String,
    /// The system scripts, searched before the user's library.
    pub system_library_root: Option<String>,
    /// The library as paths under its roots, the system scripts first.
    pub library: Vec<LibraryEntry>,
}

/// One script of the library (`scripts()`): where it is and its
/// declarations, parsed on the call. A script that does not load has
/// [`ScriptInfo::error`] set.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LibraryScript {
    pub path: String,
    pub name: String,
    pub info: ScriptInfo,
}

/// A file of an experiment's copy of the library with its recorded hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptHash {
    /// Path under `<experiment>/scripts/`.
    pub path: String,
    /// Lowercase hex SHA-256 recorded at the copy.
    pub sha256: String,
}

/// `experiment_config(experiment)`: where an experiment's files are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentConfig {
    /// Absolute path of the experiment's folder.
    pub folder: String,
    /// Absolute path of its database.
    pub database: String,
    /// Absolute path of its copy of the library.
    pub scripts_dir: String,
    pub scripts: Vec<ScriptHash>,
}

/// `experiment_scripts(experiment, include_sources)`: one file of the
/// experiment's copy with the declarations stored at the creation
/// ([`ScriptInfo::error`] set if it did not load then).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentScriptFile {
    pub path: String,
    pub sha256: String,
    pub info: ScriptInfo,
    /// The copy's text, with a warning comment line on top if it differs
    /// from the recorded hash; only with `include_sources`.
    pub source: Option<String>,
}

/// An experiment as reported by the supervisor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentInfo {
    /// The experiment's metadata.
    #[serde(flatten)]
    pub file: ExperimentFile,
    /// Absolute folder path.
    pub path: String,
    /// Absolute path of the experiment database (`<path>/experiment.sqlite`).
    pub db_path: String,
    /// Whether this is the current experiment.
    pub current: bool,
}

/// Arguments of [`ControlService::create_experiment`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CreateExperiment {
    /// 1–200 characters, as typed.
    pub name: String,
    /// The client's current time (the browser's `Date.now()`). Used only
    /// while the clock is not trusted: the manager then sets the system
    /// clock to it and marks it confirmed for this boot (`confirm_time`)
    /// before it creates the experiment. Without it an untrusted clock
    /// refuses the create (`ClockUnconfirmed`).
    pub confirm_time: Option<EpochMs>,
    /// See [`ExperimentFile::default_config`].
    pub default_config: Option<RunConfig>,
    /// The chosen devices with the scripts of their first start
    /// (design.md 7.12); the manager adds the hashes from the experiment's
    /// copy of the library.
    #[serde(default)]
    pub members: Vec<MemberSpec>,
}

/// A member of an experiment (`create_experiment`, `add_device`): the
/// device and the scripts of its first start (all inactive).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MemberSpec {
    pub device: DeviceId,
    pub scripts: Vec<ScriptSpec>,
}


/// How an experiment stands (`experiments()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExperimentCondition {
    /// Ended and not current.
    Complete,
    /// The current experiment.
    Current,
    /// A temporary folder, or an experiment without an end that isn't
    /// current.
    HalfCreated,
    /// With the "ending" mark and no end, or ended but still current.
    HalfEnded,
}

/// One experiment in `experiments()`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentEntry {
    pub info: ExperimentInfo,
    pub condition: ExperimentCondition,
}

/// The state of an experiment ([`ControlService::experiment_state`]): the
/// reactors that joined, with their scripts and every variable as last saved.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentState {
    pub experiment: ExperimentInfo,
    /// In the order they joined.
    pub reactors: Vec<ReactorSavedState>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReactorSavedState {
    pub device: DeviceId,
    /// Experiment time of the checkpoint the values are from; `None`:
    /// never saved.
    pub saved_at_exp: Option<f64>,
    /// Real time of `saved_at_exp`.
    pub saved_at: Option<EpochMs>,
    /// The standard scripts first.
    pub scripts: Vec<ExperimentScript>,
    /// The variables that belong to no script (`hw.*`).
    pub variables: BTreeMap<VarName, Value>,
}

/// A script of a reactor in an experiment.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentScript {
    pub name: String,
    /// Display title; the name if it has none.
    pub title: String,
    pub description: String,
    /// Its file in the experiment's copy of the library, relative to
    /// `<experiment>/scripts/`.
    pub path: String,
    /// SHA-256 (lowercase hex) of that file as copied.
    pub sha256: String,
    /// Absolute path of that file. The source text itself is not part of
    /// the answer, which travels over the command queue (scripts never do):
    /// readers that show it read this file.
    pub file: String,
    /// When it was switched on, oldest first.
    pub runs: Vec<ScriptRun>,
    /// Its exported variables, in declaration order.
    pub variables: Vec<SavedVariable>,
    /// Its variables that are not exported (the script's `state`).
    pub state: serde_json::Map<String, serde_json::Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedVariable {
    pub name: VarName,
    pub value: Value,
    /// `None` in experiments recorded before it was saved.
    pub meta: Option<VarMeta>,
}

/// A time during which a script was switched on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptRun {
    pub on: ScriptTime,
    /// `None`: it is still on, or the end was not recorded.
    pub off: Option<ScriptTime>,
    /// Who switched it off (the `by` of `script_deactivated`).
    pub off_by: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptTime {
    /// Experiment time, seconds.
    pub t_exp: f64,
    /// Real time of `t_exp` (from the experiment's `time_base` table).
    pub t_real: Option<EpochMs>,
}

/// Where the next page of a device's CSV export ([`ExportPage`]) starts:
/// the rows after the row `after` in time order (`t_exp`, ties by `seq`),
/// none above `last_seq`, with `columns` and the values filled forward so
/// far. Pass it back unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportCursor {
    /// The first page's last committed row: no page includes a later one.
    pub last_seq: u64,
    /// The `seq` of the last row sent (0: none yet).
    pub after: u64,
    /// The variable columns (after the fixed ones), fixed by the first page.
    pub columns: Vec<String>,
    /// Each variable's last value up to `after` (filled forward), as its
    /// CSV cell text (exact, unlike a float through JSON).
    pub last: BTreeMap<String, String>,
}

/// One page of a device's CSV export (the manager's `export_page`): the
/// CSV text of a bounded number of rows (the first page starts with the
/// header line); `next` is `None` on the last page. Concatenated, the pages
/// are the device's CSV file (`chibio_manager::download`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExportPage {
    /// The file name, `<label>.csv`, as `export` names it.
    pub file: String,
    pub csv: String,
    pub rows: u64,
    pub next: Option<ExportCursor>,
}

// ---------------------------------------------------------------------------
// ControlService
// ---------------------------------------------------------------------------

/// The supervisor's calls (docs/rpc-methods.md, "Supervisor", phase B):
/// the manager forwards them; the experiment lifecycle is the manager's.
pub trait ControlService: Send + Sync {
    /// HAL scan now; spawns processes for new devices. Deadline 60 s.
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>>;

    /// Manager, at its start: the supervisor sends every running reactor's
    /// presence once more (`reactor_presence`, retried until it goes
    /// through). Returns at once (one-way in phase B).
    fn presence_ping(&self) -> ControlResult<()>;

    /// Kills and respawns the device's reactor process (after force-releasing
    /// its leases).
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()>;

    fn time_status(&self) -> ControlResult<TimeStatus>;

    /// Sets the system clock to `now` and marks the clock
    /// `UserConfirmed` for this boot (a no-op while it is trusted). The
    /// datalogger then anchors the experiment's current boot in real
    /// time. Rejects implausible times (`InvalidArgument`).
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus>;

    /// Passes through `HalAdmin::reset_fault`.
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()>;

    /// Passes through `HalAdmin::reset_heater_lock` (a user action).
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn od_measurement_defaults_to_the_legacy_reading_count() {
        let r: MeasureRequest = serde_json::from_str(r#"{"kind": "od"}"#).unwrap();
        assert_eq!(r, MeasureRequest::Od { n: 4 });
        let r: MeasureRequest = serde_json::from_str(r#"{"kind": "od", "n": 9}"#).unwrap();
        assert_eq!(r, MeasureRequest::Od { n: 9 });
    }

    #[test]
    fn validation_messages_read_as_sentences() {
        let e = ControlError::OutOfRange {
            name: "probe.interval_s".into(),
            value: 2.0,
            min: Some(6.0),
            max: Some(3600.0),
            unit: Some("s".into()),
        };
        assert_eq!(e.to_string(), "probe.interval_s must be between 6 and 3600 s");
        let e = ControlError::OutOfRange { name: "x.y".into(), value: 9.0, min: None, max: Some(1.5), unit: None };
        assert_eq!(e.to_string(), "x.y must be at most 1.5");
        let e = ControlError::TypeMismatch { name: "x.y".into(), expected: VarType::Int, got: VarType::String };
        assert_eq!(e.to_string(), "x.y must be a whole number, not text");
        // JSON without `unit` still reads.
        let e: ControlError =
            serde_json::from_str(r#"{"kind": "out_of_range", "name": "a.b", "value": 5.0, "min": 0.0, "max": 1.0}"#)
                .unwrap();
        assert_eq!(e.to_string(), "a.b must be between 0 and 1");
    }
}
