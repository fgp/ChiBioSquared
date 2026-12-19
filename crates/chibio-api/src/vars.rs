//! Device-variable store DTOs (docs/design.md, "The variable store";
//! docs/controlscripts.md, "Device variables").
//!
//! The store itself (one per reactor process) is not part of the
//! contract; these are the types it exposes through `ReactorControl` and
//! persists in checkpoints.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::ParseError;
use crate::ids::ManualSession;

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// The namespace of the device's variables.
pub const DEVICE_NAMESPACE: &str = "hw";

/// A variable name: `<script>.<name>` (`thermostat.target`) for the variables
/// of a script, `hw.<group>.<name>` (`hw.heater.duty`, `hw.temp.ir`) or
/// `hw.<name>` (`hw.id`) for those of the device (docs/controlscripts.md,
/// "Namespaces").
///
/// Every part matches `[a-z][a-z0-9_]{0,31}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct VarName(String);

/// Checks one identifier part (namespace, variable name or script name):
/// `[a-z][a-z0-9_]{0,31}`.
pub fn is_identifier(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= 32
        && b[0].is_ascii_lowercase()
        && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

impl VarName {
    /// Validates `ns.name`.
    pub fn new(s: impl Into<String>) -> Result<Self, ParseError> {
        let s = s.into();
        let parts: Vec<&str> = s.split('.').collect();
        let ok = match parts[..] {
            [_, _] => true,
            [ns, _, _] => ns == DEVICE_NAMESPACE,
            _ => false,
        };
        if ok && parts.iter().all(|p| is_identifier(p)) {
            Ok(VarName(s))
        } else {
            Err(ParseError::new("VarName", &s))
        }
    }

    /// Builds from parts.
    pub fn from_parts(ns: &str, name: &str) -> Result<Self, ParseError> {
        VarName::new(format!("{ns}.{name}"))
    }

    /// The namespace (before the first dot): a script's name, or `hw`.
    pub fn namespace(&self) -> &str {
        self.0.split_once('.').map(|(a, _)| a).unwrap_or("")
    }

    /// The group of a device variable: `heater` for `hw.heater.duty`.
    pub fn group(&self) -> Option<&str> {
        let (ns, rest) = self.0.split_once('.')?;
        let (group, _) = rest.split_once('.')?;
        (ns == DEVICE_NAMESPACE).then_some(group)
    }

    /// The name (after the last dot).
    pub fn name(&self) -> &str {
        self.0.rsplit_once('.').map(|(_, b)| b).unwrap_or("")
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for VarName {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        VarName::new(s)
    }
}

impl From<VarName> for String {
    fn from(v: VarName) -> String {
        v.0
    }
}

impl FromStr for VarName {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        VarName::new(s)
    }
}

impl fmt::Display for VarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// Values and types
// ---------------------------------------------------------------------------

/// A variable's type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VarType {
    Float,
    Int,
    Bool,
    String,
}

/// A variable value. Serialised untagged: `true`, `3`, `0.5`, `"text"`.
///
/// Coercion on write (the only one): an `Int` is accepted for a `Float`
/// variable and stored as `Float`; a `Float` with an integral value is
/// accepted for an `Int` variable. Non-finite floats are always rejected.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Value {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

impl Value {
    /// The value's own type.
    pub fn var_type(&self) -> VarType {
        match self {
            Value::Bool(_) => VarType::Bool,
            Value::Int(_) => VarType::Int,
            Value::Float(_) => VarType::Float,
            Value::String(_) => VarType::String,
        }
    }

    /// Numeric value as `f64` (ints converted), else `None`.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Bool(b) => write!(f, "{b}"),
            Value::Int(i) => write!(f, "{i}"),
            Value::Float(x) => write!(f, "{x}"),
            Value::String(s) => write!(f, "{s:?}"),
        }
    }
}

impl From<f64> for Value {
    fn from(x: f64) -> Self {
        Value::Float(x)
    }
}
impl From<i64> for Value {
    fn from(x: i64) -> Self {
        Value::Int(x)
    }
}
impl From<bool> for Value {
    fn from(x: bool) -> Self {
        Value::Bool(x)
    }
}
impl From<&str> for Value {
    fn from(x: &str) -> Self {
        Value::String(x.to_string())
    }
}

// ---------------------------------------------------------------------------
// Metadata
// ---------------------------------------------------------------------------

/// Semantic roles that trigger store-enforced rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum VarRole {
    /// A temperature setpoint (°C). The store clamps the declared `min`/`max`
    /// into `[MIN_SETPOINT_C, MAX_SETPOINT_C]` (0 to 65, hard-coded in
    /// [`safety`](crate::safety)) and rejects writes outside it, from scripts and from
    /// the API alike (docs/hal.md, "Safety limits"). Must be a `Float`.
    TemperatureSetpoint,
}

/// What kind of variable this is (determines who may write it).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VarKind {
    /// Desired value of a raw actuator resource (e.g. `hw.heater.duty`). Written
    /// by the resource's owner (a script or `manual`); the runtime keeps the
    /// hardware matching it while the owner is healthy.
    Raw,
    /// Configuration of a raw resource (e.g. `hw.led_v.scale`).
    /// Written by the resource's owner.
    RawConfig,
    /// A measured value maintained by the runtime (e.g. `hw.temp.ir`). Read-only.
    Sensor,
    /// Device information (`hw.id`, `hw.slot`, …). Read-only.
    Info,
    /// A script's variable (`export`) with `direction: "input"`: set by the
    /// user, through the API; read-only for scripts.
    Input,
    /// A script's variable with `direction: "output"`: set by that script.
    Output,
    /// A script's variable with `direction: "bidirectional"`: set by the user
    /// and by every script of the reactor.
    Bidirectional,
    /// Declared by a script with `declare_variable(.., #{ type: "event" })`: no variable,
    /// but a button. Writing `true` through the API publishes the event of
    /// this name, if the script is active; nothing is stored.
    Event,
}

/// Who may write a variable now.
///
/// String form: `"runtime"`, `"none"`, `"manual:<session>"`, `"script:<name>"`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Owner {
    /// Maintained by the runtime (sensors, info). Nobody else writes it.
    Runtime,
    /// A raw resource nobody owns. A `manual_set` makes the writing session
    /// take it.
    None,
    /// A manual-control session (docs/design.md, "Manual control"). Lives only while
    /// the session is renewed.
    Manual(ManualSession),
    /// A script, by name.
    Script(String),
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Owner::Runtime => f.write_str("runtime"),
            Owner::None => f.write_str("none"),
            Owner::Manual(m) => write!(f, "manual:{m}"),
            Owner::Script(s) => write!(f, "script:{s}"),
        }
    }
}

impl FromStr for Owner {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        match s {
            "runtime" => Ok(Owner::Runtime),
            "none" => Ok(Owner::None),
            _ => match (s.strip_prefix("script:"), s.strip_prefix("manual:")) {
                (Some(n), _) if is_identifier(n) => Ok(Owner::Script(n.to_string())),
                (_, Some(m)) => ManualSession::new(m)
                    .map(Owner::Manual)
                    .map_err(|_| ParseError::new("Owner", s)),
                _ => Err(ParseError::new("Owner", s)),
            },
        }
    }
}

string_serde!(Owner);

/// Metadata of one variable (docs/design.md, "The variable store"). Exposed through the API so a UI can be
/// generated from it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VarMeta {
    pub name: VarName,
    pub kind: VarKind,
    #[serde(rename = "type")]
    pub ty: VarType,
    /// Display unit, e.g. `"°C"`, `"s"`, `""`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Inclusive range for `Float`/`Int` (after setpoint clamping).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    pub default: Value,
    /// Writable through the API / UI (`ReactorControl::set_value`).
    pub writable: bool,
    /// Included in sample records.
    pub record: bool,
    /// Saved in checkpoints and restored on resume. The outputs of an active
    /// script always are: `false` resets them when it is switched off.
    pub persist: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<VarRole>,
    /// Current owner.
    pub owner: Owner,
    /// The script that owns this variable of another script (`own([...])`):
    /// until it is switched off, only it and the declaring script may write it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub controlled_by: Option<String>,
    /// Human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Short display name ("OD target"); the UI falls back to the variable's
    /// own name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Grouping within a script's panel ("Pumps", "FP 1").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Kept out of the main controls (internal values such as counters).
    #[serde(default, skip_serializing_if = "is_false")]
    pub advanced: bool,
    /// The allowed values of a `String` or `Int` variable (empty: any).
    /// Enforced on every write, the declared default included.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub choices: Vec<Value>,
    /// Step of a numeric input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// Number of decimals shown when a number is displayed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub precision: Option<u32>,
    /// The chart that shows the variable ("OD", "Pumps"); variables with the
    /// same name share one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plot: Option<String>,
    /// The y range `[lo, hi]` that its chart shows at least (it grows to
    /// values outside); without one the chart scales to the data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<[f64; 2]>,
    /// One of the few values that sum up the reactor (the overview page, the
    /// top of the dashboard).
    #[serde(default, skip_serializing_if = "is_false")]
    pub overview: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// The only metadata field a user may override today (design.md 7.14).
pub const META_RECORD: &str = "record";

/// A user's override of one variable's metadata, on top of what its script
/// declared (design.md 7.14). The experiment keeps one per variable; a
/// field that is `None` leaves the declaration alone, and an override whose
/// fields are all `None` is no override at all.
///
/// Only `record` can be overridden today. An unknown key is refused, as it
/// is in a script's own `declare_variable(..)` metadata.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetaOverride {
    /// Give the variable a history although its script does not
    /// (`record: true`). `Some(false)` is refused for a variable whose
    /// script declares `record: true`: a declaration is never taken away.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<bool>,
}

impl MetaOverride {
    /// Nothing is overridden: the entry can be dropped.
    pub fn is_empty(&self) -> bool {
        self == &MetaOverride::default()
    }
}

/// `"must be between 6 and 3600 s"`, `"must be at least 0 °C"`,
/// `"must be at most 35 °C"` (the unit is left out when unknown or empty).
pub fn range_text(min: Option<f64>, max: Option<f64>, unit: Option<&str>) -> String {
    let u = match unit {
        Some(u) if !u.is_empty() => format!(" {u}"),
        _ => String::new(),
    };
    match (min, max) {
        (Some(a), Some(b)) => format!("must be between {a} and {b}{u}"),
        (Some(a), None) => format!("must be at least {a}{u}"),
        (None, Some(b)) => format!("must be at most {b}{u}"),
        (None, None) => "is out of range".to_string(),
    }
}

/// `"must be one of: turbidostat, chemostat, off"`.
pub fn choices_text(choices: &[Value]) -> String {
    let list: Vec<String> = choices
        .iter()
        .map(|c| match c {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .collect();
    format!("must be one of: {}", list.join(", "))
}

impl VarType {
    /// For messages: "a number", "a whole number", "true or false", "text".
    pub fn phrase(self) -> &'static str {
        match self {
            VarType::Float => "a number",
            VarType::Int => "a whole number",
            VarType::Bool => "true or false",
            VarType::String => "text",
        }
    }
}

/// One variable with its value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VarEntry {
    pub meta: VarMeta,
    pub value: Value,
}

/// A consistent snapshot of the whole store, taken under one short lock.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VarSnapshot {
    /// Grows with every store write (the process's write version,
    /// [`crate::stream::next_version`]); lets pollers skip unchanged
    /// snapshots.
    pub version: u64,
    /// Sorted by name.
    pub vars: Vec<VarEntry>,
}

impl VarSnapshot {
    /// The value of `name`, if present.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.vars.iter().find(|e| e.meta.name.as_str() == name).map(|e| &e.value)
    }

    /// All values as a map.
    pub fn values(&self) -> BTreeMap<VarName, Value> {
        self.vars.iter().map(|e| (e.meta.name.clone(), e.value.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var_names() {
        let v = VarName::new("thermostat.target").unwrap();
        assert_eq!((v.namespace(), v.name()), ("thermostat", "target"));
        assert!(VarName::new("hw.led_a.level").is_ok());
        let v = VarName::new("hw.led_a.level").unwrap();
        assert_eq!((v.namespace(), v.group(), v.name()), ("hw", Some("led_a"), "level"));
        assert_eq!(VarName::new("hw.id").unwrap().group(), None);
        for bad in ["heater", "a.b.c", "hw.a.b.c", "hw..x", "Heater.duty", ".x", "x.", "1a.b"] {
            assert!(VarName::new(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn values_untagged() {
        let v: Vec<Value> = serde_json::from_str(r#"[true, 3, 0.5, "x"]"#).unwrap();
        assert_eq!(v, vec![Value::Bool(true), Value::Int(3), Value::Float(0.5), Value::String("x".into())]);
        assert_eq!(serde_json::to_string(&Value::Float(1.0)).unwrap(), "1.0");
    }

    #[test]
    fn owner_strings() {
        for o in [Owner::Runtime, Owner::None, Owner::Manual(ManualSession::new("s-1").unwrap()), Owner::Script("cycle".into())] {
            let j = serde_json::to_string(&o).unwrap();
            assert_eq!(serde_json::from_str::<Owner>(&j).unwrap(), o);
        }
        assert_eq!(Owner::Script("cycle".into()).to_string(), "script:cycle");
    }
}
