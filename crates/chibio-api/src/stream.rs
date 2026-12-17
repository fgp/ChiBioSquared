//! The phase B data stream's wire types (docs/proposal-rpc-redesign.md
//! 5.1–5.2; docs/rpc-methods.md, "Datalogger" and "Key types"):
//!
//! * what the senders send: keyed [`Entry`]s in a [`ValueBatch`] (method
//!   `value`), [`EventRecord`]s in an [`EventBatch`] (method `event`) and
//!   [`CheckpointArgs`] (method `checkpoint`). The senders number, stamp
//!   and name nothing: no device, `seq` or times;
//! * what the datalogger stores and streams: the numbered and stamped
//!   [`Record`], the [`StreamItem`]s of a subscription ([`ListenRequest`]),
//!   [`FlushReport`] and [`DataloggerLiveness`];
//! * the key namespaces ([`keys`]).
//!
//! The datalogger's methods use them since WP13b1. The bounds are in [`crate::limits`]; splitting lists
//! into messages below `MAX_MESSAGE` is in `chibio-cq` (`batch`).
//!
//! Choices where the design leaves a field type open:
//! * values are [`PlainValue`] (a type of its own: `vars::Value` holds
//!   scalars only and is matched exhaustively by its callers);
//! * event `data` is JSON (`serde_json::Value`), as in the stored records;
//! * monotonic times (`t_mono`) are raw `CLOCK_MONOTONIC` nanoseconds
//!   (`i64`, like the cq header's deadline); wall times are [`EpochMs`];
//!   `boot_id` is the kernel's boot ID as a string;
//! * `t_exp` and `segment` are `Option`: an idle reactor has no time base
//!   and no segment (5.1, "The time base");
//! * a `Values` / `Events` stream item carries its entries / records
//!   directly, not a nested batch.

use std::collections::BTreeMap;
use std::fmt;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::ids::{DeviceId, Slot};
use crate::limits::{BoundError, MAX_EVENT_TEXT, MAX_KEY_BYTES, MAX_META_TEXT, MAX_VALUE_BYTES};
use crate::vars::{Owner, Value, VarKind, VarName, VarRole, VarType};

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// The key namespaces of a reactor's state and of the system state
/// (proposal 5.1). Keys are plain strings; these build and classify them.
/// The exact `run/` sub-keys' ids (timer and pending ids) and the `status/`,
/// `hal/`, `system/` and `datalogger/` parts are chosen by the packages that
/// write them (proposal 14).
pub mod keys {
    use super::*;

    /// A declared variable: `var/<name>`.
    pub const VAR: &str = "var/";
    /// One `persist` or `state` field of a script: `script/<script>/<field>`.
    pub const SCRIPT: &str = "script/";
    /// The run part: `run/…`.
    pub const RUN: &str = "run/";
    /// The reactor's status, one key per part; shown, never resumed.
    pub const STATUS: &str = "status/";
    /// System state: the HAL's health, published by the supervisor.
    pub const HAL: &str = "hal/";
    /// System state: the supervisor's own.
    pub const SYSTEM: &str = "system/";
    /// System state: the datalogger's own health, in its stream.
    pub const DATALOGGER: &str = "datalogger/";

    /// The experiment the reactor runs in (set at `run`, removed at `stop`).
    pub const RUN_EXPERIMENT: &str = "run/experiment";
    /// The join generation (random per join).
    pub const RUN_GENERATION: &str = "run/generation";
    /// The slot.
    pub const RUN_SLOT: &str = "run/slot";
    /// The segment.
    pub const RUN_SEGMENT: &str = "run/segment";
    /// The time base: the experiment time at a monotonic instant, and the
    /// boot ID.
    pub const RUN_TIME_BASE: &str = "run/time_base";
    /// Only in resume chunks (proposal 6.4).
    pub const RUN_CONTINUE_EXP: &str = "run/continue_exp";
    /// The join is complete (`true`): set in the commit of a first start,
    /// after the scripts switched on at the start ran `lifecycle(check)`
    /// and `lifecycle(enabled)`. A stored state without it is not a join:
    /// the manager starts the reactor afresh (docs/controlscripts.md,
    /// "Lifecycle events").
    pub const RUN_JOINED: &str = "run/joined";

    /// `var/<name>`.
    pub fn var(name: &VarName) -> String {
        format!("{VAR}{name}")
    }
    /// `script/<script>/<field>`.
    pub fn script(script: &str, field: &str) -> String {
        format!("{SCRIPT}{script}/{field}")
    }
    /// `run/active/<script>`.
    pub fn run_active(script: &str) -> String {
        format!("run/active/{script}")
    }
    /// `run/timer/<script>/<id>`.
    pub fn run_timer(script: &str, id: &str) -> String {
        format!("run/timer/{script}/{id}")
    }
    /// `run/last_run/<script>/<handler>`.
    pub fn run_last_run(script: &str, handler: &str) -> String {
        format!("run/last_run/{script}/{handler}")
    }
    /// `run/config/<script>`: path and SHA-256, set at a first start.
    pub fn run_config(script: &str) -> String {
        format!("run/config/{script}")
    }
    /// `status/<part>`.
    pub fn status(part: &str) -> String {
        format!("{STATUS}{part}")
    }

    /// The namespace of a key.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Namespace {
        /// `var/…`
        Var,
        /// `script/…`
        Script,
        /// `run/…`
        Run,
        /// `status/…`
        Status,
        /// `hal/…`
        Hal,
        /// `system/…`
        System,
        /// `datalogger/…`
        Datalogger,
    }

    impl Namespace {
        /// Restored at a resume (`var/`, `script/`, `run/`); never
        /// `status/` or the system state.
        pub fn is_resumed(self) -> bool {
            matches!(self, Namespace::Var | Namespace::Script | Namespace::Run)
        }
    }

    /// The namespace of `key`, `None` for an unknown prefix.
    pub fn namespace(key: &str) -> Option<Namespace> {
        [
            (VAR, Namespace::Var),
            (SCRIPT, Namespace::Script),
            (RUN, Namespace::Run),
            (STATUS, Namespace::Status),
            (HAL, Namespace::Hal),
            (SYSTEM, Namespace::System),
            (DATALOGGER, Namespace::Datalogger),
        ]
        .into_iter()
        .find_map(|(p, ns)| key.strip_prefix(p).filter(|rest| !rest.is_empty()).map(|_| ns))
    }

    /// The variable name of a `var/` key.
    pub fn var_name(key: &str) -> Option<&str> {
        key.strip_prefix(VAR)
    }

    /// `key` is at most [`MAX_KEY_BYTES`].
    pub fn check(key: &str) -> Result<(), BoundError> {
        BoundError::check("key", key.len(), MAX_KEY_BYTES)
    }
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// A value of the keyed state: plain data, a scalar, an array or a map
/// (proposal 5.1). Serialised untagged, so MessagePack and JSON carry it as
/// the plain value; there is no null (an [`Entry`] without a value removes
/// its key). At most [`MAX_VALUE_BYTES`] encoded ([`Self::check`]).
///
/// MessagePack carries non-finite floats; JSON doesn't (`serde_json`
/// writes them as `null`). On its tarpc side the manager refuses them with
/// an error: in a reply `Internal`, in a request `InvalidArgument` (its
/// generated clients check before sending; proposal 4.7).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PlainValue {
    /// A bool.
    Bool(bool),
    /// An integer.
    Int(i64),
    /// A float.
    Float(f64),
    /// A string.
    String(String),
    /// An array.
    Array(Vec<PlainValue>),
    /// A map with string keys.
    Map(BTreeMap<String, PlainValue>),
}

/// Length of a MessagePack str/array/map header for `n` elements or bytes.
fn header_len(n: usize, fix: usize, has8: bool) -> usize {
    if n < fix {
        1
    } else if has8 && n < 256 {
        2
    } else if n < 65536 {
        3
    } else {
        5
    }
}

fn str_len(s: &str) -> usize {
    header_len(s.len(), 32, true) + s.len()
}

fn int_len(i: i64) -> usize {
    match i {
        -32..=127 => 1,
        -128..=-33 | 128..=255 => 2,
        -32768..=-129 | 256..=65535 => 3,
        -2147483648..=-32769 | 65536..=4294967295 => 5,
        _ => 9,
    }
}

impl PlainValue {
    /// The size of its MessagePack encoding (the cq codec's), without
    /// encoding it.
    pub fn encoded_len(&self) -> usize {
        match self {
            PlainValue::Bool(_) => 1,
            PlainValue::Int(i) => int_len(*i),
            PlainValue::Float(_) => 9,
            PlainValue::String(s) => str_len(s),
            PlainValue::Array(a) => header_len(a.len(), 16, false) + a.iter().map(Self::encoded_len).sum::<usize>(),
            PlainValue::Map(m) => {
                header_len(m.len(), 16, false) + m.iter().map(|(k, v)| str_len(k) + v.encoded_len()).sum::<usize>()
            }
        }
    }

    /// At most [`MAX_VALUE_BYTES`] encoded.
    pub fn check(&self) -> Result<(), BoundError> {
        BoundError::check("value", self.encoded_len(), MAX_VALUE_BYTES)
    }

    /// The value of a JSON value: `None` for `null`; `null`s inside arrays
    /// and maps are left out; a number that is no `i64` becomes a float.
    pub fn from_json(j: &serde_json::Value) -> Option<PlainValue> {
        Some(match j {
            serde_json::Value::Null => return None,
            serde_json::Value::Bool(b) => PlainValue::Bool(*b),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => PlainValue::Int(i),
                None => PlainValue::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => PlainValue::String(s.clone()),
            serde_json::Value::Array(a) => PlainValue::Array(a.iter().filter_map(PlainValue::from_json).collect()),
            serde_json::Value::Object(m) => PlainValue::Map(
                m.iter().filter_map(|(k, v)| PlainValue::from_json(v).map(|v| (k.clone(), v))).collect(),
            ),
        })
    }

    /// As JSON (a non-finite float becomes `null`).
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            PlainValue::Bool(b) => serde_json::Value::Bool(*b),
            PlainValue::Int(i) => serde_json::Value::from(*i),
            PlainValue::Float(f) => serde_json::Number::from_f64(*f).map_or(serde_json::Value::Null, serde_json::Value::Number),
            PlainValue::String(s) => serde_json::Value::String(s.clone()),
            PlainValue::Array(a) => serde_json::Value::Array(a.iter().map(PlainValue::to_json).collect()),
            PlainValue::Map(m) => serde_json::Value::Object(m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect()),
        }
    }

    /// The scalar of a declared variable's type, if it is one.
    pub fn as_scalar(&self) -> Option<Value> {
        Some(match self {
            PlainValue::Bool(b) => Value::Bool(*b),
            PlainValue::Int(i) => Value::Int(*i),
            PlainValue::Float(f) => Value::Float(*f),
            PlainValue::String(s) => Value::String(s.clone()),
            PlainValue::Array(_) | PlainValue::Map(_) => return None,
        })
    }
}

impl From<Value> for PlainValue {
    fn from(v: Value) -> Self {
        match v {
            Value::Bool(b) => PlainValue::Bool(b),
            Value::Int(i) => PlainValue::Int(i),
            Value::Float(f) => PlainValue::Float(f),
            Value::String(s) => PlainValue::String(s),
        }
    }
}

impl From<f64> for PlainValue {
    fn from(x: f64) -> Self {
        PlainValue::Float(x)
    }
}
impl From<i64> for PlainValue {
    fn from(x: i64) -> Self {
        PlainValue::Int(x)
    }
}
impl From<bool> for PlainValue {
    fn from(x: bool) -> Self {
        PlainValue::Bool(x)
    }
}
impl From<&str> for PlainValue {
    fn from(x: &str) -> Self {
        PlainValue::String(x.to_string())
    }
}
impl From<String> for PlainValue {
    fn from(x: String) -> Self {
        PlainValue::String(x)
    }
}

impl fmt::Display for PlainValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlainValue::Bool(b) => write!(f, "{b}"),
            PlainValue::Int(i) => write!(f, "{i}"),
            PlainValue::Float(x) => write!(f, "{x}"),
            PlainValue::String(s) => write!(f, "{s:?}"),
            PlainValue::Array(a) => {
                f.write_str("[")?;
                for (i, v) in a.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{v}")?;
                }
                f.write_str("]")
            }
            PlainValue::Map(m) => {
                f.write_str("{")?;
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{k:?}: {v}")?;
                }
                f.write_str("}")
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Entries and metadata
// ---------------------------------------------------------------------------

/// What a key is, for the semantics the reactor applies (proposal 5.1:
/// deactivation resets, resume).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyKind {
    /// An input variable; with `persist: false` it goes back to its
    /// default after a restart of the reactor process
    /// (docs/controlscripts.md 2.1).
    Input {
        /// Kept across a restart of the reactor process.
        persist: bool,
    },
    /// An output (or bidirectional) variable; with `persist: false` it goes
    /// back to its default when its script is switched off.
    Output {
        /// Kept across a deactivation.
        persist: bool,
    },
    /// A script's `persist` field.
    Persist,
    /// A script's `state` field: reset at a deactivation.
    State,
    /// A `run/` key.
    Run,
    /// A `status/` key (or system state): shown, never resumed.
    Status,
}

/// A key's metadata (proposal 5.1): sent in the first set after a new
/// connection and when it changes; other entries carry only the value. It
/// holds no value of its own (no current value, no default). Its free texts
/// together are at most [`MAX_META_TEXT`] ([`Self::text_bytes`]).
///
/// Besides the fields the design names (type, owner, role, direction, unit,
/// description, record, kind) it carries the display fields of a declared
/// variable (docs/controlscripts.md 2.1), so the web can build controls
/// from it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    /// The key's kind.
    pub kind: KeyKind,
    /// A declared variable's type; `None` for script fields and `run/` or
    /// `status/` keys (any plain data).
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<VarType>,
    /// Who writes a variable: its [`VarKind`] (`raw`, `raw_config`,
    /// `sensor`, `info`, `input`, `output`, `bidirectional`, `event`).
    /// `set_value` refuses `raw` and `raw_config`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<VarKind>,
    /// The variable's current owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<Owner>,
    /// The script that owns this variable of another script.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controlled_by: Option<String>,
    /// A semantic role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<VarRole>,
    /// Only for `var/` keys: the variable gets history rows.
    #[serde(default)]
    pub record: bool,
    /// Display unit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// A sentence for the UI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Short display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Grouping within a script's panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The chart that shows the variable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plot: Option<String>,
    /// Inclusive range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// Inclusive range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// Step of a numeric input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// Decimals shown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<u32>,
    /// The allowed values (empty: any). Counted into the texts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
    /// Kept out of the main controls.
    #[serde(default)]
    pub advanced: bool,
    /// Shown on the overview.
    #[serde(default)]
    pub overview: bool,
}

impl Meta {
    /// Metadata of `kind` with every other field empty.
    pub fn new(kind: KeyKind) -> Meta {
        Meta {
            kind,
            ty: None,
            direction: None,
            owner: None,
            controlled_by: None,
            role: None,
            record: false,
            unit: None,
            description: None,
            label: None,
            group: None,
            plot: None,
            min: None,
            max: None,
            step: None,
            precision: None,
            choices: Vec::new(),
            advanced: false,
            overview: false,
        }
    }

    /// The metadata of a declared variable.
    pub fn of_var(m: &crate::vars::VarMeta) -> Meta {
        let kind = match m.kind {
            VarKind::Output | VarKind::Bidirectional | VarKind::Raw | VarKind::RawConfig => {
                KeyKind::Output { persist: m.persist }
            }
            _ => KeyKind::Input { persist: m.persist },
        };
        Meta {
            kind,
            ty: Some(m.ty),
            direction: Some(m.kind),
            owner: Some(m.owner.clone()),
            controlled_by: m.controlled_by.clone(),
            role: m.role,
            record: m.record,
            unit: m.unit.clone(),
            description: m.description.clone(),
            label: m.label.clone(),
            group: m.group.clone(),
            plot: m.plot.clone(),
            min: m.min,
            max: m.max,
            step: m.step,
            precision: m.precision,
            choices: m.choices.clone(),
            advanced: m.advanced,
            overview: m.overview,
        }
    }

    /// Its free texts together, in bytes: unit, description, label, group,
    /// plot, `controlled_by`, the owner's string form, and each choice
    /// (its display length, at least 9 bytes, the most a number encodes
    /// to). Bounded by [`MAX_META_TEXT`]; everything else is fixed size.
    pub fn text_bytes(&self) -> usize {
        let texts = [&self.unit, &self.description, &self.label, &self.group, &self.plot, &self.controlled_by];
        let owner = self.owner.as_ref().map_or(0, |o| o.to_string().len());
        let choices: usize = self.choices.iter().map(|c| c.to_string().len().max(9)).sum();
        texts.iter().map(|t| t.as_ref().map_or(0, String::len)).sum::<usize>() + owner + choices
    }

    /// Its texts are at most [`MAX_META_TEXT`].
    pub fn check(&self) -> Result<(), BoundError> {
        BoundError::check("metadata texts", self.text_bytes(), MAX_META_TEXT)
    }
}

static WRITE_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The next write version of this process (one counter for all its
/// structures, never 0): taken where a value is written, under the lock
/// that guards it, so that a later write of a key always has the higher
/// [`Entry::version`].
pub fn next_version() -> u64 {
    WRITE_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// One keyed entry of a reactor's state or of the system state (proposal
/// 5.1). Without a value it removes the key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The key ([`keys`]), at most [`MAX_KEY_BYTES`].
    pub key: String,
    /// The value; `None` removes the key.
    pub value: Option<PlainValue>,
    /// The sender's store write version (one counter per process, removals
    /// included): the datalogger keeps the entry with the highest version
    /// per key. 0 where nothing numbers (a resume chunk's stored entries).
    #[serde(default)]
    pub version: u64,
    /// The metadata, in the first set after a new connection and when it
    /// changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
}

impl Entry {
    /// An entry setting `key` to `value`, version 0, without metadata.
    pub fn set(key: impl Into<String>, value: impl Into<PlainValue>) -> Entry {
        Entry { key: key.into(), value: Some(value.into()), version: 0, meta: None }
    }

    /// An entry removing `key`, version 0.
    pub fn remove(key: impl Into<String>) -> Entry {
        Entry { key: key.into(), value: None, version: 0, meta: None }
    }

    /// The same entry with `version`.
    pub fn at(mut self, version: u64) -> Entry {
        self.version = version;
        self
    }

    /// Key, value and metadata are within their bounds.
    pub fn check(&self) -> Result<(), BoundError> {
        keys::check(&self.key)?;
        if let Some(v) = &self.value {
            v.check()?;
        }
        if let Some(m) = &self.meta {
            m.check()?;
        }
        Ok(())
    }
}

/// `value`: changed entries (after a new connection all of them, in
/// slices, split between any two entries). No device: it comes from the
/// connection; from the supervisor this is the system state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ValueBatch {
    /// In the order changed.
    pub entries: Vec<Entry>,
}

/// The arguments of `checkpoint(commit, sync)`: everything sent before it
/// gives a consistent state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointArgs {
    /// Commit exactly this state now.
    pub commit: bool,
    /// Also force it to flash; implies `commit`.
    pub sync: bool,
}

impl CheckpointArgs {
    /// Whether the datalogger commits at this checkpoint (`commit` or
    /// `sync`).
    pub fn commits(self) -> bool {
        self.commit || self.sync
    }
}

// ---------------------------------------------------------------------------
// Events and records
// ---------------------------------------------------------------------------

/// `source` of a reactor runtime's own events (e.g. `records_lost`).
pub const SOURCE_REACTOR: &str = "reactor";
/// `source` of the datalogger's own events.
pub const SOURCE_DATALOGGER: &str = "datalogger";
/// `source` of the supervisor's events (no device).
pub const SOURCE_SYSTEM: &str = "system";

/// One event record as a sender makes it: no device, `seq` or times; the
/// datalogger adds them, giving the stored [`Record`]. Its free texts are
/// cut where it is made, together at most [`MAX_EVENT_TEXT`]
/// ([`Self::text_bytes`]). Event names are those of
/// [`data::events`](crate::data::events).
///
/// The sender says how the datalogger treats it
/// ([`transactional`](Self::transactional)); the datalogger never guesses
/// from the source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// A script name, `"runtime"`, `"manual"`, `"hal"`, [`SOURCE_REACTOR`],
    /// [`SOURCE_DATALOGGER`], [`SOURCE_SYSTEM`], …
    pub source: String,
    /// The event's name.
    pub event: String,
    /// The event's fields.
    #[serde(default)]
    pub data: serde_json::Value,
    /// `false` (immediate): numbered, relayed and stored as soon as the
    /// datalogger reads it. `true` (transactional): it waits with its
    /// connection's keys and is numbered, relayed and stored at that
    /// connection's next checkpoint; a connection that ends without one
    /// drops it, like its keys. A script handler run's events are
    /// transactional (its run ends with a checkpoint), every other event
    /// is immediate.
    pub transactional: bool,
}

fn json_text_bytes(v: &serde_json::Value) -> usize {
    match v {
        serde_json::Value::String(s) => s.len(),
        serde_json::Value::Array(a) => a.iter().map(json_text_bytes).sum(),
        serde_json::Value::Object(m) => m.iter().map(|(k, v)| k.len() + json_text_bytes(v)).sum(),
        _ => 0,
    }
}

impl EventRecord {
    /// An immediate event.
    pub fn immediate(source: impl Into<String>, event: impl Into<String>, data: serde_json::Value) -> EventRecord {
        EventRecord { source: source.into(), event: event.into(), data, transactional: false }
    }

    /// A transactional event (one of a script handler run).
    pub fn transactional(source: impl Into<String>, event: impl Into<String>, data: serde_json::Value) -> EventRecord {
        EventRecord { source: source.into(), event: event.into(), data, transactional: true }
    }

    /// Its texts together: source, event name, and every string and map
    /// key in `data`.
    pub fn text_bytes(&self) -> usize {
        self.source.len() + self.event.len() + json_text_bytes(&self.data)
    }

    /// Its texts are at most [`MAX_EVENT_TEXT`].
    pub fn check(&self) -> Result<(), BoundError> {
        BoundError::check("event texts", self.text_bytes(), MAX_EVENT_TEXT)
    }
}

/// The `data` of a `records_lost` event (source [`SOURCE_REACTOR`]
/// or [`SOURCE_DATALOGGER`]): how many were lost, if known, the time
/// range, if known, and the range of `seq` numbers that were given to
/// lost records (a gap in the device's numbers), if any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordsLostData {
    /// The number of records dropped (unknown after a datalogger restart).
    pub count: Option<u64>,
    /// Wall time of the first lost record, if known.
    pub from: Option<EpochMs>,
    /// Wall time of the last lost record, if known.
    pub to: Option<EpochMs>,
    /// The lowest `seq` given to a lost record (the datalogger's failed
    /// commits); `None` if the lost records had no numbers yet.
    pub first_seq: Option<u64>,
    /// The highest `seq` given to a lost record.
    pub last_seq: Option<u64>,
}

/// `event`: event records in the order made, split between events.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EventBatch {
    /// In the order made.
    pub records: Vec<EventRecord>,
}

/// A stored event record: an [`EventRecord`] numbered and stamped by the
/// datalogger. The device is not in it: the database row and the `Events`
/// item carry it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The datalogger's number, per device.
    pub seq: u64,
    /// As sent.
    pub source: String,
    /// As sent.
    pub event: String,
    /// As sent.
    #[serde(default)]
    pub data: serde_json::Value,
    /// The datalogger's wall time when it read the event.
    pub t_wall: EpochMs,
    /// The datalogger's `CLOCK_MONOTONIC` time (ns) when it read the event.
    pub t_mono: i64,
    /// The kernel's boot ID at `t_mono`.
    pub boot_id: String,
    /// Experiment time (s), from the device's time base; `None` without one.
    pub t_exp: Option<f64>,
    /// `t_wall` is tentative (the clock wasn't trusted).
    pub t_tentative: bool,
    /// The device's segment; `None` without a run.
    pub segment: Option<u32>,
    /// The device's slot.
    pub slot: Option<Slot>,
}

impl Record {
    /// The event as its sender made it.
    pub fn event_record(&self) -> EventRecord {
        EventRecord::immediate(self.source.clone(), self.event.clone(), self.data.clone())
    }
}

// ---------------------------------------------------------------------------
// The subscription
// ---------------------------------------------------------------------------

/// `listen`: the one command of a subscription. Every stream carries the
/// state snapshot.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ListenRequest {
    /// `None`: every device.
    pub devices: Option<Vec<DeviceId>>,
    /// Per device, the last `seq` the client has; the backlog starts above
    /// it.
    pub after: BTreeMap<DeviceId, u64>,
}

/// One device at the start of a stream, after [`StreamItem::Start`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceStart {
    /// The device.
    pub device: DeviceId,
    /// The lowest `seq` the board holds (`last_seq + 1` if none).
    pub first_seq_held: u64,
    /// The highest `seq` given, committed or not.
    pub last_seq: u64,
    /// Everything up to it is in the database.
    pub committed_seq: u64,
    /// The device's reactor is connected (else its state is stale).
    pub connected: bool,
    /// The board holds everything above the client's `after`; if not, read
    /// the database up to `committed_seq` first.
    pub covered: bool,
}

/// A checkpoint as the datalogger relays it: the values before it are
/// consistent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointItem {
    /// The device.
    pub device: DeviceId,
    /// The highest `seq` given to the device before it.
    pub seq: u64,
    /// The datalogger's wall time when it read the checkpoint.
    pub t_wall: EpochMs,
    /// Its `CLOCK_MONOTONIC` time (ns) then.
    pub t_mono: i64,
    /// As sent.
    pub commit: bool,
    /// As sent.
    pub sync: bool,
}

/// One history value: a `record` variable changed at a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    /// The device.
    pub device: DeviceId,
    /// The history row's `seq` (the datalogger's).
    pub seq: u64,
    /// The checkpoint's wall time.
    pub t_wall: EpochMs,
    /// The checkpoint's experiment time.
    pub t_exp: Option<f64>,
    /// `t_wall` is tentative.
    pub t_tentative: bool,
    /// From the state.
    pub segment: Option<u32>,
    /// From the state.
    pub slot: Option<Slot>,
    /// The variable.
    pub var: VarName,
    /// Its value; `None` where its key was removed (readers stop filling
    /// forward).
    pub value: Option<Value>,
}

/// What a subscription receives, in order (proposal 5.2): `Reset`, `Start`,
/// one `DeviceStart` per device, the state snapshot (`Values`,
/// `Checkpoint`), the backlog (`Events`, `History`), then live items. Every
/// item is below `MAX_MESSAGE`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StreamItem {
    /// First on every stream: everything uncommitted seen before may come
    /// again or be replaced.
    Reset,
    /// Once: the datalogger's incarnation (random per start).
    Start {
        /// Random per start of the datalogger.
        incarnation: u64,
    },
    /// One device's position.
    DeviceStart(DeviceStart),
    /// Changed entries of a device; without a device, the system state.
    Values {
        /// `None`: the system state.
        device: Option<DeviceId>,
        /// Split between entries.
        entries: Vec<Entry>,
    },
    /// Event records of a device in `seq` order; without a device, the
    /// `system` events.
    Events {
        /// `None`: the `system` events.
        device: Option<DeviceId>,
        /// Split between records.
        records: Vec<Record>,
    },
    /// A device's checkpoint.
    Checkpoint(CheckpointItem),
    /// One history value.
    History(HistoryItem),
    /// Everything of the device up to `committed_seq` is in the database.
    Committed {
        /// The device.
        device: DeviceId,
        /// The highest committed `seq`.
        committed_seq: u64,
    },
    /// The device's reactor connected (its state starts over: a full set
    /// and a checkpoint follow) or its link dropped (stale).
    Connection {
        /// The device.
        device: DeviceId,
        /// Connected, or stale.
        connected: bool,
    },
}

// ---------------------------------------------------------------------------
// flush and health
// ---------------------------------------------------------------------------

/// One device in a [`FlushReport`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlushState {
    /// Everything read before the barrier is committed.
    Committed,
    /// No checkpoint of the device's coordinator since its state started
    /// over (the datalogger's start, a restarted reactor): nothing written.
    NoState,
}

/// The answer of `flush`: at most
/// [`MAX_BOARD_DEVICES`](crate::limits::MAX_BOARD_DEVICES) devices listed,
/// the rest counted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlushReport {
    /// Per device.
    pub devices: BTreeMap<DeviceId, FlushState>,
    /// Devices not listed.
    pub more: u32,
}

/// The datalogger's `health`: liveness only; its health data are
/// `datalogger/…` keys in its stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataloggerLiveness {
    /// Random per start.
    pub incarnation: u64,
    /// Nothing is wrong.
    pub healthy: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_and_namespaces() {
        let v = VarName::new("thermostat.target").unwrap();
        assert_eq!(keys::var(&v), "var/thermostat.target");
        assert_eq!(keys::var_name("var/thermostat.target"), Some("thermostat.target"));
        assert_eq!(keys::script("od", "integral"), "script/od/integral");
        assert_eq!(keys::run_timer("od", "t1"), "run/timer/od/t1");
        assert_eq!(keys::run_last_run("od", "tick"), "run/last_run/od/tick");
        assert_eq!(keys::run_active("od"), "run/active/od");
        assert_eq!(keys::run_config("od"), "run/config/od");
        assert_eq!(keys::status("phase"), "status/phase");
        assert_eq!(keys::namespace(keys::RUN_EXPERIMENT), Some(keys::Namespace::Run));
        assert_eq!(keys::namespace("hal/healthy"), Some(keys::Namespace::Hal));
        assert_eq!(keys::namespace("datalogger/x"), Some(keys::Namespace::Datalogger));
        assert_eq!(keys::namespace("var/"), None);
        assert_eq!(keys::namespace("other/x"), None);
        assert!(keys::Namespace::Script.is_resumed());
        assert!(!keys::Namespace::Status.is_resumed());
        assert!(keys::check(&"a".repeat(MAX_KEY_BYTES)).is_ok());
        assert!(keys::check(&"a".repeat(MAX_KEY_BYTES + 1)).is_err());
    }

    #[test]
    fn checkpoint_sync_implies_commit() {
        assert!(!CheckpointArgs::default().commits());
        assert!(CheckpointArgs { commit: false, sync: true }.commits());
        assert!(CheckpointArgs { commit: true, sync: false }.commits());
    }

    #[test]
    fn text_bounds() {
        let mut m = Meta::new(KeyKind::Output { persist: true });
        m.description = Some("x".repeat(500));
        m.owner = Some(Owner::Script("od".into())); // "script:od" = 9
        assert_eq!(m.text_bytes(), 509);
        m.choices = vec![Value::Int(1)];
        assert_eq!(m.text_bytes(), 518);
        assert!(m.check().is_err());
        let e = EventRecord::transactional("od", "script_log", serde_json::json!({"message": "hi", "n": [1, "ab"]}));
        assert_eq!(e.text_bytes(), 2 + 10 + 7 + 2 + 1 + 2);
        assert!(e.check().is_ok());
        let big = Entry::set("var/a.b", PlainValue::String("x".repeat(MAX_VALUE_BYTES)));
        assert!(big.check().is_err());
    }

    #[test]
    fn json_round_trips() {
        let mut m = Meta::new(KeyKind::Input { persist: false });
        m.ty = Some(VarType::Float);
        m.direction = Some(VarKind::Input);
        m.owner = Some(Owner::Runtime);
        m.min = Some(0.0);
        m.choices = vec![Value::Int(1)];
        let entries = vec![
            Entry { key: "var/a.b".into(), value: Some(PlainValue::Float(1.0)), version: 7, meta: Some(m) },
            Entry::set(
                "script/a/h",
                PlainValue::Map(
                    [("x".to_string(), PlainValue::Array(vec![PlainValue::Int(-3), PlainValue::Bool(true)]))].into(),
                ),
            ),
            Entry::remove("run/timer/a/t"),
        ];
        let b = ValueBatch { entries };
        let j = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<ValueBatch>(&j).unwrap(), b);

        let item = StreamItem::Events {
            device: None,
            records: vec![Record {
                seq: 3,
                source: SOURCE_SYSTEM.into(),
                event: "fault".into(),
                data: serde_json::json!({"x": 1}),
                t_wall: EpochMs(5),
                t_mono: 7,
                boot_id: "b".into(),
                t_exp: None,
                t_tentative: true,
                segment: None,
                slot: Some(Slot::M3),
            }],
        };
        let j = serde_json::to_string(&item).unwrap();
        assert_eq!(serde_json::from_str::<StreamItem>(&j).unwrap(), item);
    }
}
