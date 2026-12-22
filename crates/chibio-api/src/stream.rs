//! The phase B data stream's wire types (docs/design.md
//! 6.10, 7.7; docs/rpc-methods.md, "Datalogger" and "Key types"):
//!
//! * what the senders send: keyed [`Entry`]s in a [`ValueBatch`] (method
//!   `value`), [`EventRecord`]s in an [`EventBatch`] (method `event`),
//!   [`CheckpointArgs`] (method `checkpoint`) and a [`ClearPattern`]
//!   (method `clear`, docs/datasink.md, review G2). Each value, event and
//!   checkpoint carries its source stamp (boot time, docs/datasink.md
//!   5.5); the senders number and name nothing: no device or `seq`;
//! * what the datalogger stores and streams: the numbered and stamped
//!   [`Record`], the [`StreamItem`]s of a subscription ([`ListenRequest`]),
//!   and [`DataloggerLiveness`];
//! * the key namespaces ([`keys`]).
//!
//! The datalogger's methods use them since WP13b1. Splitting lists into
//! messages below `MAX_MESSAGE` is in `chibio-cq` (`batch`).
//!
//! Choices where the design leaves a field type open:
//! * values are [`PlainValue`] (a type of its own: `vars::Value` holds
//!   scalars only and is matched exhaustively by its callers);
//! * event `data` is JSON (`serde_json::Value`), as in the stored records;
//! * the only time on this stream is experiment time (`t_exp`, seconds,
//!   docs/design.md "Time"): nothing between the stack's processes knows
//!   the mapping to real time, which the manager adds for its clients
//!   (`t_real`, always `None` here);
//! * every value and event carries the experiment it belongs to
//!   (`experiment`, tagged by its writer; `None` outside any experiment);
//!   the datalogger stores only those of the experiment it has open;
//! * `t_exp` is `Option`: an item that is not stored (of no experiment,
//!   or of another than the open one) has none (docs/design.md 6.10);
//! * a `Values` / `Events` stream item carries its entries / records
//!   directly, not a nested batch.

use std::collections::BTreeMap;
use std::fmt;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::ids::{DeviceId, ExperimentId, Slot};
use crate::vars::{Owner, Value, VarKind, VarName, VarRole, VarType};

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// The key namespaces of a reactor's state and of the system state
/// (design.md 6.10). Keys are plain strings; these build and classify them.
/// The exact `run/` sub-keys' ids (timer and pending ids) and the `status/`,
/// `hal/`, `system/` and `datalogger/` parts are chosen by the packages that
/// write them (rpc-methods.md, "Key types").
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

    /// The slot (the adapters thread's).
    pub const RUN_SLOT: &str = "run/slot";

    /// The datalogger's sum of the updates its senders dropped
    /// (`CheckpointArgs::dropped`) since its start, in memory only
    /// (docs/datasink.md 5.4).
    pub const DATALOGGER_DROPPED_UPDATES: &str = "datalogger/dropped_updates";

    /// What separates a key from its metadata field: `<key>/meta.<field>`
    /// (design.md 7.14).
    pub const META: &str = "/meta.";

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
    /// The variable of `var/<name>`, `None` for anything else — a key with
    /// more after the name included (`var/<name>/meta.record`, design.md
    /// 7.14). Everything that asks "is this a variable's key" asks it this
    /// way, so no sub-key of a variable is ever taken for the variable.
    pub fn var_name(key: &str) -> Option<&str> {
        key.strip_prefix(VAR).filter(|rest| !rest.is_empty() && !rest.contains('/'))
    }

    /// `<key>/meta.<field>`: the metadata of the key it is appended to
    /// (design.md 7.14).
    pub fn meta(key: &str, field: &str) -> String {
        format!("{key}{META}{field}")
    }

    /// The key a metadata key qualifies and the field it carries, `None` if
    /// `key` is not one. A metadata key is never itself qualified, so a
    /// second suffix makes the key invalid rather than nesting.
    pub fn meta_key(key: &str) -> Option<(&str, &str)> {
        let (base, field) = key.split_once(META)?;
        (!base.is_empty() && !field.is_empty() && !field.contains('/')).then_some((base, field))
    }

    /// Whether `key` is metadata of another key, and so never a variable,
    /// never a history row, and never qualified itself.
    pub fn is_meta(key: &str) -> bool {
        key.contains(META)
    }

}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

/// A value of the keyed state: plain data, a scalar, an array or a map
/// (design.md 6.10). Serialised untagged, so MessagePack and JSON carry it as
/// the plain value. Null is not a `PlainValue`: an [`Entry`] without a value
/// sets its key to null (docs/datasink.md 1, review B3).
///
/// MessagePack carries non-finite floats; JSON doesn't (`serde_json`
/// writes them as `null`). On its tarpc side the manager refuses them with
/// an error: in a reply `Internal`, in a request `InvalidArgument` (its
/// generated clients check before sending; design.md 3.2).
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

/// What a key is, for the semantics the reactor applies (design.md 6.10:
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

/// A key's metadata (design.md 6.10): sent in the first set after a new
/// connection and when it changes; other entries carry only the value. It
/// holds no value of its own (no current value, no default).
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
    /// The y range its chart shows at least.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[f64; 2]>,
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
            range: None,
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
            range: m.range,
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
    /// to); everything else is fixed size. The datalogger's estimate of
    /// what it holds.
    pub fn text_bytes(&self) -> usize {
        let texts = [&self.unit, &self.description, &self.label, &self.group, &self.plot, &self.controlled_by];
        let owner = self.owner.as_ref().map_or(0, |o| o.to_string().len());
        let choices: usize = self.choices.iter().map(|c| c.to_string().len().max(9)).sum();
        texts.iter().map(|t| t.as_ref().map_or(0, String::len)).sum::<usize>() + owner + choices
    }

}

static WRITE_VERSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The next write version of this process (one counter for all its
/// structures, never 0): taken where a value is written, under the lock
/// that guards it, so that a later write always has the higher version
/// (the reactor's store, [`VarSnapshot`](crate::vars::VarSnapshot)). It
/// never travels on the data stream: there, per key, the last value
/// received wins (docs/datasink.md 5.1).
pub fn next_version() -> u64 {
    WRITE_VERSION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1
}

/// One keyed entry of a reactor's state or of the system state (design.md
/// 6.10). Each key has one sender, its owner; per key, the last value
/// received wins (docs/datasink.md 5.1). Without a value the key is null:
/// it stays, with no value (review B3); keys are never removed, except
/// from the live view by a [`ClearPattern`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// The key ([`keys`]).
    pub key: String,
    /// The value; `None` is null (the key stays, without a value).
    pub value: Option<PlainValue>,
    /// The metadata, in the first set after a new connection and when it
    /// changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Meta>,
    /// When the value was written, stamped by the key's owner: boot time
    /// (`CLOCK_BOOTTIME`, [`Clock::boot_ns`](chibio_clock::Clock::boot_ns))
    /// in microseconds (docs/datasink.md 5.5). 0 where nothing stamps.
    #[serde(default)]
    pub stamp: u64,
    /// The experiment the value belongs to, tagged by its writer when it
    /// was written (like the stamp): the run's id while the reactor runs
    /// one, `None` outside any experiment (docs/design.md 6.10). The
    /// datalogger stores the value only if this is the id of the
    /// experiment it has open, and passes it on to its live view, the
    /// manager to its clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<ExperimentId>,
}

impl Entry {
    /// An entry setting `key` to `value`, without metadata, stamp or
    /// experiment.
    pub fn set(key: impl Into<String>, value: impl Into<PlainValue>) -> Entry {
        Entry { key: key.into(), value: Some(value.into()), meta: None, stamp: 0, experiment: None }
    }

    /// An entry setting `key` to null, without metadata, stamp or
    /// experiment.
    pub fn null(key: impl Into<String>) -> Entry {
        Entry { key: key.into(), value: None, meta: None, stamp: 0, experiment: None }
    }

    /// The same entry with source stamp `stamp` (boot time, µs).
    pub fn stamped(mut self, stamp: u64) -> Entry {
        self.stamp = stamp;
        self
    }

    /// The same entry tagged with `experiment`.
    pub fn in_experiment(mut self, experiment: Option<ExperimentId>) -> Entry {
        self.experiment = experiment;
        self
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

/// The arguments of `checkpoint(stamp, dropped)`: everything sent before
/// it on its connection gives a consistent state. A checkpoint never
/// commits: only the datalogger decides when (docs/datasink.md 5.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointArgs {
    /// When the state became consistent, stamped by the sender: boot time
    /// in microseconds (docs/datasink.md 5.5); the time of the history row
    /// it makes and of its transactional events. 0 where nothing stamps
    /// (then the time the datalogger read it).
    #[serde(default)]
    pub stamp: u64,
    /// The updates the sender dropped since the last checkpoint that went
    /// out: events beyond its cap and values overwritten before they
    /// could be sent (docs/datasink.md 5.4).
    #[serde(default)]
    pub dropped: u64,
}

/// The answer of the datalogger's `open_experiment` (docs/design.md 7.3,
/// 8.1): the experiment's id, read from its database, and this boot's row
/// of its time base, which the datalogger wrote first if there was none.
/// The manager sends them with every join (`JoinRequest::time_offset_s`,
/// `segment`) and `run` (`RunRequest::experiment_id`); it never writes or
/// computes a time base row itself.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpenedExperiment {
    pub id: ExperimentId,
    /// This boot's segment.
    pub segment: u32,
    /// `exp - boot` of this boot's row: experiment time = boot time (s)
    /// plus this.
    pub time_offset_s: f64,
}

/// The keys a `clear` removes from a device's live view
/// (docs/datasink.md, review G2): every key that starts with one of
/// `prefixes` and with none of `except`. Simple prefixes serve both uses
/// of the design (all script keys of a device: [`script_keys`](Self::script_keys)).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClearPattern {
    /// A key matches if it starts with one of these.
    pub prefixes: Vec<String>,
    /// ... and with none of these.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
}

impl ClearPattern {
    /// Whether `key` matches.
    pub fn matches(&self, key: &str) -> bool {
        self.prefixes.iter().any(|p| key.starts_with(p.as_str())) && !self.except.iter().any(|p| key.starts_with(p.as_str()))
    }

    /// Every script key of a device: the variables of every script
    /// (`var/<script>.*`, with their metadata keys: every `var/` key but
    /// `var/hw.`), `script/`, `run/timer/`, `run/last_run/`, `run/active/`,
    /// `status/script/`, `status/stalled/` (sent at a reactor process's
    /// start and at `stop`, review G2).
    pub fn script_keys() -> ClearPattern {
        let prefixes = [keys::VAR, keys::SCRIPT, "run/timer/", "run/last_run/", "run/active/", "status/script/", "status/stalled/"];
        ClearPattern { prefixes: prefixes.iter().map(|p| p.to_string()).collect(), except: vec![format!("{}hw.", keys::VAR)] }
    }
}

// ---------------------------------------------------------------------------
// Events and records
// ---------------------------------------------------------------------------

/// `source` of the datalogger's own events.
pub const SOURCE_DATALOGGER: &str = "datalogger";
/// `source` of the supervisor's events (no device).
pub const SOURCE_SYSTEM: &str = "system";

/// One event record as a sender makes it: no device, `seq` or times; the
/// datalogger adds them, giving the stored [`Record`]. Its free texts are
/// cut where it is made
/// ([`MAX_EVENT_TEXT`](crate::limits::MAX_EVENT_TEXT)). Event names are those of
/// [`data::events`](crate::data::events).
///
/// The sender says how the datalogger treats it
/// ([`transactional`](Self::transactional)); the datalogger never guesses
/// from the source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EventRecord {
    /// A script name, `"runtime"`, `"manual"`, `"hal"`,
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
    /// drops it, like its keys. Set by the call site: transactional only
    /// for part of a successful handler run's state change (today a
    /// script's `deactivate()`; the run ends with a checkpoint), every
    /// other event (logs and script errors included) is immediate.
    pub transactional: bool,
    /// When it happened, stamped by its sender: boot time in microseconds
    /// (docs/datasink.md 5.5). 0 where nothing stamps.
    #[serde(default)]
    pub stamp: u64,
    /// The experiment it belongs to, tagged when it was made (like
    /// [`Entry::experiment`]); `None` outside any experiment. Stored only
    /// in the experiment of that id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<ExperimentId>,
}

impl EventRecord {
    /// An immediate event.
    pub fn immediate(source: impl Into<String>, event: impl Into<String>, data: serde_json::Value) -> EventRecord {
        EventRecord { source: source.into(), event: event.into(), data, transactional: false, stamp: 0, experiment: None }
    }

    /// A transactional event (part of a handler run's state change).
    pub fn transactional(source: impl Into<String>, event: impl Into<String>, data: serde_json::Value) -> EventRecord {
        EventRecord { source: source.into(), event: event.into(), data, transactional: true, stamp: 0, experiment: None }
    }

    /// The same event with source stamp `stamp` (boot time, µs).
    pub fn stamped(mut self, stamp: u64) -> EventRecord {
        self.stamp = stamp;
        self
    }

    /// The same event tagged with `experiment`.
    pub fn in_experiment(mut self, experiment: Option<ExperimentId>) -> EventRecord {
        self.experiment = experiment;
        self
    }
}

/// The `data` of a `records_lost` event (source [`SOURCE_DATALOGGER`]): how many were lost, if known, the time
/// range, if known, and the range of `seq` numbers that were given to
/// lost records (a gap in the device's numbers), if any.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordsLostData {
    /// The number of records dropped (unknown after a datalogger restart).
    pub count: Option<u64>,
    /// Experiment time of the first lost record, if known.
    pub from: Option<f64>,
    /// Experiment time of the last lost record, if known.
    pub to: Option<f64>,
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
    /// The datalogger's number, per device: only for a stored event (its
    /// experiment is the open one), so stored numbers have no gaps but for
    /// loss (design.md 7.6); `None` for one that is only relayed.
    #[serde(default)]
    pub seq: Option<u64>,
    /// As sent.
    pub source: String,
    /// As sent.
    pub event: String,
    /// As sent.
    #[serde(default)]
    pub data: serde_json::Value,
    /// Experiment time (s) of the event's source stamp (a transactional
    /// one: its checkpoint's), from the current boot's `time_base` row;
    /// `None` for an event that is not stored (its experiment is not the
    /// open one).
    pub t_exp: Option<f64>,
    /// Real time of `t_exp`: only in the manager's answers to its clients
    /// (translated from the experiment's `time_base` table); always `None`
    /// on the datalogger's stream.
    #[serde(default)]
    pub t_real: Option<EpochMs>,
    /// The device's slot.
    pub slot: Option<Slot>,
    /// The experiment the event was tagged with by its sender
    /// ([`EventRecord::experiment`]; the datalogger's own: the open
    /// experiment's); `None` outside any experiment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<ExperimentId>,
}

impl Record {
    /// The event as its sender made it.
    pub fn event_record(&self) -> EventRecord {
        EventRecord::immediate(self.source.clone(), self.event.clone(), self.data.clone()).in_experiment(self.experiment)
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

/// A checkpoint of one of a device's connections as the datalogger relays
/// it: that connection's values before it are applied (each owner's part
/// is consistent as of its own last checkpoint, docs/datasink.md 5.1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckpointItem {
    /// The device.
    pub device: DeviceId,
    /// The highest `seq` given to the device before it.
    pub seq: u64,
    /// Experiment time of the checkpoint's stamp; `None` if it applied
    /// nothing that is stored (nothing of the open experiment).
    pub t_exp: Option<f64>,
}

/// One history value: a `record` variable changed at a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    /// The device.
    pub device: DeviceId,
    /// The history row's `seq` (the datalogger's); `None` for a row that
    /// is only relayed, not stored (see [`Record::seq`]).
    #[serde(default)]
    pub seq: Option<u64>,
    /// The experiment time of the checkpoint that made the row (its
    /// sender's stamp).
    pub t_exp: Option<f64>,
    /// Real time of `t_exp`: only in the manager's answers (see
    /// [`Record::t_real`]).
    #[serde(default)]
    pub t_real: Option<EpochMs>,
    /// From the state.
    pub slot: Option<Slot>,
    /// The variable.
    pub var: VarName,
    /// Its value; `None` where it was set to null (a gap: readers stop
    /// filling forward).
    pub value: Option<Value>,
    /// The experiment the value was tagged with ([`Entry::experiment`]);
    /// `None` outside any experiment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment: Option<ExperimentId>,
}

/// What a subscription receives, in order (design.md 7.7): `Reset`, `Start`,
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
    /// Keys a `clear` removed from the device's live view (relayed at the
    /// clearing connection's checkpoint, before its values): only the live
    /// view, never the stored state (docs/datasink.md, review G2).
    Cleared {
        /// The device.
        device: DeviceId,
        /// Split between keys.
        keys: Vec<String>,
    },
    /// One history value.
    History(HistoryItem),
    /// Everything of the device up to `committed_seq` is in the database.
    Committed {
        /// The device.
        device: DeviceId,
        /// The highest committed `seq`.
        committed_seq: u64,
    },
    /// The device's first sender connection opened (none was open), or its
    /// last one ended (its state is stale). Nothing starts over: each
    /// owner's keys stay until it sends them again (docs/datasink.md 5.1).
    Connection {
        /// The device.
        device: DeviceId,
        /// Connected, or stale.
        connected: bool,
    },
}

// ---------------------------------------------------------------------------
// health
// ---------------------------------------------------------------------------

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
    fn a_variables_sub_key_is_not_the_variable() {
        // What keeps a variable's metadata out of the history and out of
        // every "is this a variable" test (design.md 7.14).
        assert_eq!(keys::var_name("var/od.spread"), Some("od.spread"));
        assert_eq!(keys::var_name("var/od.spread/meta.record"), None);
        assert_eq!(keys::var_name("var/"), None);
        assert_eq!(keys::var_name("script/od/x"), None);
    }

    #[test]
    fn metadata_keys_qualify_the_key_before_them() {
        assert_eq!(keys::meta("var/od.spread", "record"), "var/od.spread/meta.record");
        assert_eq!(keys::meta_key("var/od.spread/meta.record"), Some(("var/od.spread", "record")));
        // A script field's metadata would parse the same way.
        assert_eq!(keys::meta_key("script/od/hist/meta.record"), Some(("script/od/hist", "record")));
        // Never a variable, never a history row, never qualified itself.
        assert!(keys::is_meta("var/od.spread/meta.record"));
        assert!(!keys::is_meta("var/od.spread"));
        assert_eq!(keys::meta_key("var/od.spread"), None);
        assert_eq!(keys::meta_key("var/od.spread/meta.record/meta.record"), None);
        assert_eq!(keys::meta_key("/meta.record"), None);
        assert_eq!(keys::meta_key("var/od.spread/meta."), None);
    }

    #[test]
    fn keys_and_namespaces() {
        let v = VarName::new("thermostat.target").unwrap();
        assert_eq!(keys::var(&v), "var/thermostat.target");
        assert_eq!(keys::var_name("var/thermostat.target"), Some("thermostat.target"));
        assert_eq!(keys::script("od", "integral"), "script/od/integral");
        assert_eq!(keys::run_timer("od", "t1"), "run/timer/od/t1");
        assert_eq!(keys::run_last_run("od", "tick"), "run/last_run/od/tick");
        assert_eq!(keys::run_active("od"), "run/active/od");
        assert_eq!(keys::status("phase"), "status/phase");
        assert_eq!(keys::namespace(keys::RUN_SLOT), Some(keys::Namespace::Run));
        assert_eq!(keys::namespace("hal/healthy"), Some(keys::Namespace::Hal));
        assert_eq!(keys::namespace("datalogger/x"), Some(keys::Namespace::Datalogger));
        assert_eq!(keys::namespace("var/"), None);
        assert_eq!(keys::namespace("other/x"), None);
        assert!(keys::Namespace::Script.is_resumed());
        assert!(!keys::Namespace::Status.is_resumed());
    }

    #[test]
    fn the_script_keys_pattern() {
        let p = ClearPattern::script_keys();
        for k in [
            "var/od.x",
            "var/od.x/meta.record",
            "script/od/integral",
            "run/timer/od/t",
            "run/last_run/od/tick",
            "run/active/od",
            "status/script/od",
            "status/stalled/od",
        ] {
            assert!(p.matches(k), "{k}");
        }
        for k in ["var/hw.temp.ir", "var/hw.led_v.scale/meta.record", "run/slot", "status/hal_state", "status/paused", "hal/x"] {
            assert!(!p.matches(k), "{k}");
        }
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
            Entry { key: "var/a.b".into(), value: Some(PlainValue::Float(1.0)), meta: Some(m), stamp: 12, experiment: None },
            Entry::set(
                "script/a/h",
                PlainValue::Map(
                    [("x".to_string(), PlainValue::Array(vec![PlainValue::Int(-3), PlainValue::Bool(true)]))].into(),
                ),
            ),
            Entry::null("status/paused"),
        ];
        let b = ValueBatch { entries };
        let j = serde_json::to_string(&b).unwrap();
        assert_eq!(serde_json::from_str::<ValueBatch>(&j).unwrap(), b);

        let item = StreamItem::Events {
            device: None,
            records: vec![Record {
                seq: Some(3),
                source: SOURCE_SYSTEM.into(),
                event: "fault".into(),
                data: serde_json::json!({"x": 1}),
                t_exp: Some(7.5),
                t_real: None,
                slot: Some(Slot::M3),
                experiment: Some(ExperimentId::from_bits(0xfeed)),
            }],
        };
        let j = serde_json::to_string(&item).unwrap();
        assert_eq!(serde_json::from_str::<StreamItem>(&j).unwrap(), item);
    }
}
