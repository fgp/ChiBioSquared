//! The device variable store (docs/design.md, "The variable store";
//! docs/controlscripts.md, "Device variables").
//!
//! One [`Store`] per reactor process, shared (as `Arc<Store>`) by script
//! threads, API threads, the recorder and the raw adapters.
//!
//! # Model
//! * A variable is a [`VarMeta`] plus a value. Names are `<ns>.<name>`.
//! * **Reads** are cheap: the store is one `RwLock`; [`Store::snapshot`] and
//!   [`Store::get_many`] copy under a single short read lock, so they are
//!   consistent.
//! * **Writes** go through [`Store::write`] with a [`Writer`] identifying who
//!   writes (a script, the API, a manual session, or the runtime itself). The
//!   store validates, in this order: existence, writer permission and
//!   ownership, type (with the contract's only coercion, int to float and
//!   integral float to int; non-finite floats are rejected), range. Errors are
//!   the `ControlError` variants of the contract.
//! * **Ownership** is per resource namespace (`heater`, `pump1`, ...), see
//!   [`Store::claim`] / [`Store::release`]. Exclusive; a manual session
//!   yields to scripts (a script's claim takes the namespace from it), but
//!   sessions do not take over from each other (`ResourceBusy`); a manual
//!   write to an unowned raw variable makes the session take the namespace. Changing the owner of a namespace resets its
//!   `Raw` variables to their defaults (so hardware goes safe and a script
//!   starts from 0) and keeps `RawConfig` values.
//!   A script can also claim single bidirectional variables of other scripts
//!   ([`VarMeta::controlled_by`]): then only it and the declaring script may
//!   write them, and the release puts back the value from before the claim.
//! * **Setpoint cap**: every variable with
//!   `role = temperature_setpoint` has its *effective* `min`/`max` clamped into
//!   `[MIN_SETPOINT_C, MAX_SETPOINT_C]`, whatever the declaring script says.
//!   Writes outside are rejected with `OutOfRange`.
//! * **Change hooks**: [`Store::subscribe`] registers a callback that gets a
//!   [`StoreEvent`] after every value or ownership change. Callbacks run on the
//!   writing thread *after* the store lock is released, so they may call back
//!   into the store; they must be quick and must not block (adapters just
//!   raise a wake-up `Signal`).
//!
//! # Decisions
//! * A manual write to a `RawConfig` variable (e.g. `hw.led_v.scale`) also makes
//!   the session take the namespace, like a write to `hw.led_v.level`.
//! * A manual session taking `led_v` also takes `led_b` and `led_i` (all or nothing),
//!   because the virtual LED mixes into them.
//! * Values of `persist` variables are restored with [`Store::restore`]
//!   (a resume, from the stored state).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use chibio_api::ids::ExperimentId;
use chibio_api::{ManualSession, RAW_RESOURCES};
use chibio_api::control::{ControlError, ControlResult};
use chibio_api::safety::{MAX_SETPOINT_C, MIN_SETPOINT_C};
use chibio_api::vars::{
    DEVICE_NAMESPACE,
    Owner, Value, VarEntry, VarKind, VarMeta, VarName, VarRole, VarSnapshot, VarType,
};

/// Who is writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Writer<'a> {
    /// A script (by name): may write what it owns (raw variables of owned
    /// namespaces, its own variables).
    Script(&'a str),
    /// The API / UI (`ReactorControl::set_value`): variables, options and
    /// calibration. Raw variables are rejected (`ReadOnly`, pointing to
    /// `manual_set`).
    Api,
    /// Manual control (`ReactorControl::manual_set`) by a session: raw
    /// variables only; takes unowned namespaces for the session.
    Manual(&'a ManualSession),
    /// The runtime itself (adapters, measurements, calibration action, the
    /// resume's restore): may write anything, still validating type and range.
    Runtime,
}

/// A change notification (see [`Store::subscribe`]).
#[derive(Clone, Debug, PartialEq)]
pub enum StoreEvent {
    /// A value was written (also by resets when the owner changes).
    Value {
        name: VarName,
        old: Value,
        new: Value,
    },
    /// The owner of a raw namespace changed, or the script that controls
    /// a variable of another script (`namespace` is then the variable).
    Owner { namespace: String, owner: Owner },
    /// A variable's metadata changed without a write (its `record`
    /// override, docs/datasink.md 2).
    Meta { name: VarName },
    /// Variables were declared or removed.
    Layout,
}

/// Callback type of [`Store::subscribe`].
pub type Hook = Arc<dyn Fn(&StoreEvent) + Send + Sync>;

struct Slot {
    meta: VarMeta,
    value: Value,
    /// Written since it was declared (a sensor has no value before its
    /// first sample). The reactor keeps no wall-clock times.
    written: bool,
    /// The value from before the claim, while `meta.controlled_by` is set.
    saved: Option<Value>,
    /// The scripts that have claimed the variable so far. They may write it
    /// only while they own it: a handler may still be ending after its
    /// script was switched off.
    claimed: Vec<String>,
    /// When the value or metadata last changed: boot time in µs
    /// (docs/datasink.md 5.5, review G12), the key's stamp on the stream.
    stamp: u64,
    /// The experiment the reactor ran when the value or metadata last
    /// changed (design.md 6.10): the change's tag on the stream, taken
    /// like the stamp.
    experiment: Option<ExperimentId>,
    /// The user's `record` override (design.md 7.14), applied to
    /// `meta.record`; the declared value is in `declared_record`.
    record_override: Option<bool>,
    /// The variable had an override at some point: its
    /// `var/<v>/meta.record` key exists (null once the override is gone).
    override_seen: bool,
    declared_record: bool,
}

struct Inner {
    vars: BTreeMap<VarName, Slot>,
    version: u64,
    /// The experiment the reactor runs ([`Store::set_experiment`],
    /// [`Store::join_experiment`]): every change is tagged with it.
    experiment: Option<ExperimentId>,
}

/// The source of the stores' stamps (boot time in µs).
pub type StampSource = Arc<dyn Fn() -> u64 + Send + Sync>;

/// One variable as its owner sends it (docs/datasink.md 2): the effective
/// metadata (with the `record` override), the value, whether it was ever
/// written, its stamp and its override key.
#[derive(Clone, Debug)]
pub struct VarState {
    pub meta: VarMeta,
    pub value: Value,
    pub written: bool,
    pub stamp: u64,
    /// The experiment of its last change.
    pub experiment: Option<ExperimentId>,
    /// `Some`: the `var/<v>/meta.record` key exists, with this value (`None`: null).
    pub record_override: Option<Option<bool>>,
}

/// The variable store. See the module docs.
pub struct Store {
    inner: RwLock<Inner>,
    hooks: Mutex<Vec<Hook>>,
    stamps: std::sync::OnceLock<StampSource>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store").finish_non_exhaustive()
    }
}

/// The raw resource (`heater`) of a device variable (`hw.heater.duty`).
fn resource(n: &VarName) -> &str {
    n.group().unwrap_or("")
}

fn raw_namespace(ns: &str) -> bool {
    RAW_RESOURCES.iter().any(|(n, _)| *n == ns)
}

impl Slot {
    /// Clamps the range of a setpoint into the cap.
    fn cap_range(&mut self) {
        if self.meta.role == Some(VarRole::TemperatureSetpoint) {
            let clamp = |x: f64| x.clamp(MIN_SETPOINT_C, MAX_SETPOINT_C);
            self.meta.min = Some(clamp(self.meta.min.unwrap_or(MIN_SETPOINT_C)));
            self.meta.max = Some(clamp(self.meta.max.unwrap_or(MAX_SETPOINT_C)));
        }
    }
}

/// Validates and coerces `value` for `meta` (type, finiteness, range).
fn validate(meta: &VarMeta, value: Value) -> ControlResult<Value> {
    let name = meta.name.to_string();
    let v = match (meta.ty, value) {
        (VarType::Float, Value::Float(x)) => Value::Float(x),
        (VarType::Float, Value::Int(i)) => Value::Float(i as f64),
        (VarType::Int, Value::Int(i)) => Value::Int(i),
        (VarType::Int, Value::Float(x)) => {
            if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.0e15 {
                Value::Int(x as i64)
            } else if x.is_finite() {
                return Err(ControlError::TypeMismatch {
                    name,
                    expected: VarType::Int,
                    got: VarType::Float,
                });
            } else {
                return Err(ControlError::InvalidArgument {
                    message: format!("'{name}': non-finite value {x}"),
                });
            }
        }
        (VarType::Bool, v @ Value::Bool(_)) => v,
        (VarType::String, v @ Value::String(_)) => v,
        (expected, got) => {
            return Err(ControlError::TypeMismatch {
                name,
                expected,
                got: got.var_type(),
            });
        }
    };
    if let Value::Float(x) = v {
        if !x.is_finite() {
            return Err(ControlError::InvalidArgument {
                message: format!("'{name}': non-finite value {x}"),
            });
        }
    }
    if !meta.choices.is_empty() && !meta.choices.contains(&v) {
        return Err(ControlError::InvalidArgument {
            message: format!("{name} {}", chibio_api::vars::choices_text(&meta.choices)),
        });
    }
    if let Some(x) = v.as_f64() {
        let below = meta.min.is_some_and(|m| x < m);
        let above = meta.max.is_some_and(|m| x > m);
        if below || above {
            return Err(ControlError::OutOfRange {
                name,
                value: x,
                min: meta.min,
                max: meta.max,
                unit: meta.unit.clone(),
            });
        }
    }
    Ok(v)
}

impl Store {
    /// A new, empty store.
    pub fn new() -> Arc<Store> {
        Arc::new(Store {
            inner: RwLock::new(Inner {
                vars: BTreeMap::new(),
                version: 0,
                experiment: None,
            }),
            hooks: Mutex::new(Vec::new()),
            stamps: std::sync::OnceLock::new(),
        })
    }

    /// Sets where the stamps of writes come from (the reactor's clock,
    /// boot time in µs). Without one every stamp is 0. Once.
    pub fn set_stamp_source(&self, f: StampSource) {
        let _ = self.stamps.set(f);
    }

    /// A stamp for now.
    pub fn stamp_now(&self) -> u64 {
        self.stamps.get().map_or(0, |f| f())
    }

    /// From now on every change is tagged with experiment `id` (`None`:
    /// outside any experiment; design.md 6.10). Re-tags nothing: a resume
    /// and the leaving of an experiment. Wakes no owner: the caller does.
    pub fn set_experiment(&self, id: Option<ExperimentId>) {
        let mut g = self.lock();
        if g.experiment == id {
            return;
        }
        g.experiment = id;
        g.version = chibio_api::stream::next_version();
    }

    /// A first join: from now on every change is tagged with experiment
    /// `id`, and every variable is re-tagged with it, so that what the
    /// reactor brings into the run (the device's identity and calibration,
    /// values set before) belongs to it (design.md 6.10). Wakes no owner:
    /// the caller does.
    pub fn join_experiment(&self, id: ExperimentId) {
        let mut g = self.lock();
        g.experiment = Some(id);
        for s in g.vars.values_mut() {
            s.experiment = Some(id);
        }
        g.version = chibio_api::stream::next_version();
    }

    /// The experiment changes are tagged with.
    pub fn experiment(&self) -> Option<ExperimentId> {
        self.read().experiment
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(|e| e.into_inner())
    }

    fn lock(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(|e| e.into_inner())
    }

    // ---- hooks -----------------------------------------------------------

    /// Registers a change hook (for the life of the store).
    pub fn subscribe(&self, hook: Hook) {
        self.hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
    }

    fn emit(&self, events: Vec<StoreEvent>) {
        if events.is_empty() {
            return;
        }
        let hooks: Vec<Hook> = self
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for e in &events {
            for h in &hooks {
                h(e);
            }
        }
    }

    // ---- declaration -------------------------------------------------------

    /// Declares a variable. The value starts at `meta.default`. For a
    /// `temperature_setpoint` role (must be a `Float`) the range and the default
    /// are clamped into the setpoint cap. Errors: `InvalidArgument` (duplicate
    /// name, bad role/type, default of the wrong type or outside its range).
    pub fn declare(&self, meta: VarMeta) -> ControlResult<()> {
        self.declare_many(vec![meta])
    }

    /// Declares several variables atomically (all or none).
    pub fn declare_many(&self, metas: Vec<VarMeta>) -> ControlResult<()> {
        let mut g = self.lock();
        let mut new: Vec<Slot> = Vec::new();
        for meta in metas {
            let name = meta.name.to_string();
            let bad = |m: String| ControlError::InvalidArgument {
                message: format!("declaring '{name}': {m}"),
            };
            if g.vars.contains_key(&meta.name) || new.iter().any(|s| s.meta.name == meta.name) {
                return Err(bad("already declared".into()));
            }
            if meta.role == Some(VarRole::TemperatureSetpoint) && meta.ty != VarType::Float {
                return Err(bad("a temperature_setpoint must be a float".into()));
            }
            if let (Some(lo), Some(hi)) = (meta.min, meta.max) {
                if lo > hi {
                    return Err(bad(format!("min {lo} > max {hi}")));
                }
            }
            if !meta.choices.is_empty() {
                if !matches!(meta.ty, VarType::String | VarType::Int) {
                    return Err(bad("choices are only allowed for strings and ints".into()));
                }
                if let Some(c) = meta.choices.iter().find(|c| c.var_type() != meta.ty) {
                    return Err(bad(format!("choice {c} is not a {:?}", meta.ty)));
                }
            }
            let mut slot = Slot {
                value: meta.default.clone(),
                written: false,
                saved: None,
                claimed: Vec::new(),
                stamp: self.stamp_now(),
                experiment: g.experiment,
                record_override: None,
                override_seen: false,
                declared_record: meta.record,
                meta,
            };
            slot.cap_range();
            // For setpoints the default is clamped ("regardless of declaration").
            let mut dv = slot.meta.default.clone();
            if slot.meta.role == Some(VarRole::TemperatureSetpoint) {
                if let (Some(x), Some(lo), Some(hi)) = (dv.as_f64(), slot.meta.min, slot.meta.max) {
                    dv = Value::Float(x.clamp(lo, hi));
                }
            }
            let dv = validate(&slot.meta, dv).map_err(|e| bad(format!("invalid default: {e}")))?;
            slot.value = dv.clone();
            slot.meta.default = dv;
            new.push(slot);
        }
        for s in new {
            g.vars.insert(s.meta.name.clone(), s);
        }
        g.version = chibio_api::stream::next_version();
        drop(g);
        self.emit(vec![StoreEvent::Layout]);
        Ok(())
    }


    /// Removes every variable of namespace `ns` (a script's variables at the end
    /// of a run). The device's namespace cannot be removed.
    pub fn remove_namespace(&self, ns: &str) -> ControlResult<()> {
        if ns == DEVICE_NAMESPACE {
            return Err(ControlError::InvalidArgument {
                message: format!("'{ns}' is the device's namespace"),
            });
        }
        let mut g = self.lock();
        let before = g.vars.len();
        g.vars.retain(|k, _| k.namespace() != ns);
        let changed = g.vars.len() != before;
        if changed {
            g.version = chibio_api::stream::next_version();
        }
        drop(g);
        if changed {
            self.emit(vec![StoreEvent::Layout]);
        }
        Ok(())
    }

    // ---- reads ---------------------------------------------------------------

    fn parse(name: &str) -> ControlResult<VarName> {
        VarName::new(name).map_err(|_| ControlError::UnknownVariable {
            name: name.to_string(),
        })
    }

    fn unknown(name: &str) -> ControlError {
        ControlError::UnknownVariable {
            name: name.to_string(),
        }
    }

    /// The value of `name`.
    pub fn get(&self, name: &str) -> ControlResult<Value> {
        let n = Self::parse(name)?;
        self.read()
            .vars
            .get(&n)
            .map(|s| s.value.clone())
            .ok_or_else(|| Self::unknown(name))
    }

    /// The value of `name` and whether it was written (`false`: never
    /// written since it was declared, e.g. a sensor before its first sample).
    pub fn get_entry(&self, name: &str) -> ControlResult<(Value, bool)> {
        let n = Self::parse(name)?;
        self.read()
            .vars
            .get(&n)
            .map(|s| (s.value.clone(), s.written))
            .ok_or_else(|| Self::unknown(name))
    }

    /// `get` as `f64` (ints converted); `None` if missing or not numeric.
    pub fn get_f64(&self, name: &str) -> Option<f64> {
        self.get(name).ok().and_then(|v| v.as_f64())
    }

    /// Values of several variables read under one lock (consistent).
    pub fn get_many(&self, names: &[&str]) -> ControlResult<Vec<Value>> {
        let g = self.read();
        names
            .iter()
            .map(|n| {
                let vn = Self::parse(n)?;
                g.vars
                    .get(&vn)
                    .map(|s| s.value.clone())
                    .ok_or_else(|| Self::unknown(n))
            })
            .collect()
    }

    /// Metadata of `name` (with the effective, clamped range and the current owner).
    pub fn meta(&self, name: &str) -> ControlResult<VarMeta> {
        let n = Self::parse(name)?;
        self.read()
            .vars
            .get(&n)
            .map(|s| s.meta.clone())
            .ok_or_else(|| Self::unknown(name))
    }

    /// Whether a variable exists.
    pub fn contains(&self, name: &str) -> bool {
        VarName::new(name)
            .map(|n| self.read().vars.contains_key(&n))
            .unwrap_or(false)
    }

    /// The owner of namespace `ns` (that of its first variable); `None` if the
    /// namespace has no variables.
    pub fn owner_of(&self, ns: &str) -> Option<Owner> {
        owner_in(&self.read(), ns)
    }

    /// The script that owns `what`: a raw namespace, or a script's variable.
    pub fn script_owner_of(&self, what: &str) -> Option<String> {
        if what.contains('.') {
            return self.meta(what).ok()?.controlled_by;
        }
        match self.owner_of(what) {
            Some(Owner::Script(s)) => Some(s),
            _ => None,
        }
    }

    /// A consistent snapshot of everything (one short read lock).
    pub fn snapshot(&self) -> VarSnapshot {
        let g = self.read();
        VarSnapshot {
            version: g.version,
            vars: g
                .vars
                .values()
                .map(|s| VarEntry {
                    meta: s.meta.clone(),
                    value: s.value.clone(),
                })
                .collect(),
        }
    }

    // ---- writes ----------------------------------------------------------------

    /// Writes `name` as `writer`. Returns the stored (coerced) value.
    ///
    /// Errors: `UnknownVariable`, `ReadOnly` (not writable by this writer, or
    /// not owned by this script), `ResourceBusy` (API write to a namespace a
    /// script owns), `TypeMismatch`, `OutOfRange`, `InvalidArgument`
    /// (non-finite).
    pub fn write(&self, name: &str, value: Value, writer: Writer<'_>) -> ControlResult<Value> {
        let mut out = self.write_many(vec![(name.to_string(), value)], writer)?;
        Ok(out.pop().expect("one write"))
    }

    /// Checks a write without performing it (the checks of [`write`](Self::write)).
    /// Returns the value as it would be stored (coerced).
    pub fn check_write(&self, name: &str, value: Value, writer: Writer<'_>) -> ControlResult<Value> {
        let n = Self::parse(name)?;
        let g = self.lock();
        Self::check_locked(&g, &n, name, value, writer).map(|(v, _)| v)
    }

    /// Several writes by one writer, all or nothing: every write is checked
    /// first; if one fails, none is applied. The values change in one step
    /// (one version increment, one batch of events). Returns the stored values.
    pub fn write_many(&self, writes: Vec<(String, Value)>, writer: Writer<'_>) -> ControlResult<Vec<Value>> {
        let stamp = self.stamp_now();
        self.write_many_stamped(writes, writer, stamp)
    }

    /// [`write_many`](Self::write_many) with the writes stamped `stamp`
    /// (a handler run's writes carry the run's stamp, docs/datasink.md 5.5).
    pub fn write_many_stamped(&self, writes: Vec<(String, Value)>, writer: Writer<'_>, stamp: u64) -> ControlResult<Vec<Value>> {
        let mut events = Vec::new();
        let mut stored = Vec::with_capacity(writes.len());
        {
            let mut g = self.lock();
            let exp = g.experiment;
            let mut checked = Vec::with_capacity(writes.len());
            let mut claims: Vec<String> = Vec::new();
            for (name, value) in writes {
                let n = Self::parse(&name)?;
                let (v, claim_ns) = Self::check_locked(&g, &n, &name, value, writer)?;
                if claim_ns && !claims.iter().any(|c| c == resource(&n)) {
                    claims.push(resource(&n).to_string());
                }
                checked.push((n, v));
            }
            if checked.is_empty() {
                return Ok(stored);
            }
            if !claims.is_empty() {
                // All checks passed: the session takes the namespaces (and
                // the companions of led_v), atomically with the writes.
                let Writer::Manual(s) = writer else {
                    unreachable!("only manual writes claim")
                };
                self.claim_locked(&mut g, &claims, &Owner::Manual(s.clone()), &mut events, true)?;
            }
            for (n, v) in checked {
                let slot = g.vars.get_mut(&n).expect("checked above");
                let old = std::mem::replace(&mut slot.value, v.clone());
                slot.written = true;
                slot.stamp = stamp;
                slot.experiment = exp;
                events.push(StoreEvent::Value {
                    name: n,
                    old,
                    new: v.clone(),
                });
                stored.push(v);
            }
            g.version = chibio_api::stream::next_version();
        }
        self.emit(events);
        Ok(stored)
    }

    /// The checks of a write: returns the coerced value and whether the
    /// writer (the API) takes the namespace with it.
    fn check_locked(
        g: &Inner,
        n: &VarName,
        name: &str,
        value: Value,
        writer: Writer<'_>,
    ) -> ControlResult<(Value, bool)> {
        let slot = g.vars.get(n).ok_or_else(|| Self::unknown(name))?;
        let meta = &slot.meta;
        let ro = |reason: String| ControlError::ReadOnly {
            name: name.to_string(),
            reason,
        };
        let mut claim_ns = false;
        match writer {
            Writer::Runtime => {}
            Writer::Script(s) => match meta.kind {
                VarKind::Raw | VarKind::RawConfig | VarKind::Output | VarKind::Bidirectional => {
                    // (Any script may write a bidirectional variable, like the API.)
                    let open = meta.kind == VarKind::Bidirectional;
                    if !open && meta.owner != Owner::Script(s.to_string()) {
                        return Err(ro(format!(
                            "not owned by this script (owner: {})",
                            meta.owner
                        )));
                    }
                    if open && meta.owner != Owner::Script(s.to_string()) {
                        match &meta.controlled_by {
                            Some(o) if o != s => return Err(ro(format!("owned by script:{o}"))),
                            None if slot.claimed.iter().any(|c| c == s) => {
                                return Err(ro("not owned by this script (any more)".into()));
                            }
                            _ => {}
                        }
                    }
                }
                VarKind::Input => {
                    return Err(ro("an input and read-only for scripts".into()));
                }
                VarKind::Event => return Err(ro("an event".into())),
                VarKind::Sensor => return Err(ro("a sensor".into())),
                VarKind::Info => return Err(ro("device information".into())),
            },
            Writer::Manual(s) => match meta.kind {
                VarKind::Raw | VarKind::RawConfig => {
                    if !meta.writable {
                        return Err(ro("not writable".into()));
                    }
                    match &meta.owner {
                        Owner::Script(_) => {
                            return Err(ControlError::ResourceBusy {
                                resource: resource(n).to_string(),
                                owner: meta.owner.to_string(),
                            });
                        }
                        Owner::Manual(o) if o != s => {
                            return Err(ControlError::ResourceBusy {
                                resource: resource(n).to_string(),
                                owner: meta.owner.to_string(),
                            });
                        }
                        Owner::Manual(_) => {}
                        Owner::None | Owner::Runtime => claim_ns = true,
                    }
                }
                _ => {
                    return Err(ControlError::InvalidArgument {
                        message: format!("{name} is not a raw variable: use set_value"),
                    });
                }
            },
            Writer::Api => match meta.kind {
                VarKind::Event => return Err(ro("an event".into())),
                VarKind::Sensor => return Err(ro("a sensor".into())),
                VarKind::Info => return Err(ro("device information".into())),
                VarKind::Raw | VarKind::RawConfig => {
                    return Err(ro(
                        "a raw output: manual control goes through manual_set (with a manual \
                         session), not set_value"
                            .into(),
                    ));
                }
                VarKind::Output => return Err(ro("an output of its script".into())),
                VarKind::Input | VarKind::Bidirectional => {
                    if let Some(o) = &meta.controlled_by {
                        return Err(ControlError::ResourceBusy {
                            resource: name.to_string(),
                            owner: format!("script:{o}"),
                        });
                    }
                }
            },
        }
        Ok((validate(meta, value)?, claim_ns))
    }

    // ---- ownership ----------------------------------------------------------------

    /// Takes ownership of raw namespaces for `owner` (a script, or a manual
    /// session), all or nothing. A script may also take variables of others
    /// (`chemostat.pump1_rate`).
    ///
    /// * Unowned or manually owned namespaces can be taken by a script (manual
    ///   yields); another script's namespaces cannot (`Script` error naming the
    ///   owner). Taking an already-owned namespace again is a no-op.
    /// * `led_v` requires `led_b` and `led_i` in the same claim or already owned
    ///   by `owner`.
    /// * Raw values of a namespace whose owner changes are reset to their
    ///   defaults.
    pub fn claim(&self, namespaces: &[&str], owner: &Owner) -> ControlResult<()> {
        let mut events = Vec::new();
        {
            let mut g = self.lock();
            let nss: Vec<String> = namespaces.iter().map(|s| s.to_string()).collect();
            self.claim_locked(&mut g, &nss, owner, &mut events, false)?;
        }
        self.emit(events);
        Ok(())
    }

    fn claim_locked(
        &self,
        g: &mut Inner,
        namespaces: &[String],
        owner: &Owner,
        events: &mut Vec<StoreEvent>,
        take_companions: bool,
    ) -> ControlResult<()> {
        if !matches!(owner, Owner::Manual(_) | Owner::Script(_)) {
            return Err(ControlError::InvalidArgument {
                message: format!("cannot claim for owner {owner}"),
            });
        }
        let err = |m: String| match owner {
            Owner::Script(s) => ControlError::Script {
                script: s.clone(),
                message: m,
            },
            _ => ControlError::InvalidArgument { message: m },
        };
        let mut set: Vec<String> = Vec::new();
        let mut vars: Vec<VarName> = Vec::new();
        for ns in namespaces {
            if let (Owner::Script(s), true) = (owner, ns.contains('.')) {
                let n = Self::parse(ns)?;
                let slot = g.vars.get(&n).ok_or_else(|| Self::unknown(ns))?;
                if slot.meta.kind != VarKind::Bidirectional {
                    return Err(err(format!("'{ns}' is not a bidirectional variable")));
                }
                if let Some(o) = slot.meta.controlled_by.as_ref().filter(|o| *o != s) {
                    return Err(err(format!("'{ns}' is already owned by script:{o}")));
                }
                if !vars.contains(&n) {
                    vars.push(n);
                }
                continue;
            }
            if !raw_namespace(ns) {
                return Err(err(format!("'{ns}' is not a raw resource namespace")));
            }
            if !set.contains(ns) {
                set.push(ns.clone());
            }
        }
        if set.iter().any(|n| n == "led_v") {
            for need in ["led_b", "led_i"] {
                if !set.iter().any(|n| n == need) {
                    if take_companions {
                        set.push(need.to_string());
                    } else if owner_in(g, need).as_ref() != Some(owner) {
                        return Err(err(format!(
                            "owning 'led_v' requires owning '{need}' as well"
                        )));
                    }
                }
            }
        }
        for ns in &set {
            match owner_in(g, ns) {
                None => return Err(err(format!("no variables declared for '{ns}'"))),
                Some(Owner::Script(o)) if &Owner::Script(o.clone()) != owner => {
                    return Err(match owner {
                        Owner::Manual(_) => ControlError::ResourceBusy {
                            resource: ns.clone(),
                            owner: format!("script:{o}"),
                        },
                        _ => err(format!("'{ns}' is already owned by script:{o}")),
                    });
                }
                Some(Owner::Manual(o)) if matches!(owner, Owner::Manual(_)) && &Owner::Manual(o.clone()) != owner => {
                    return Err(ControlError::ResourceBusy {
                        resource: ns.clone(),
                        owner: format!("manual:{o}"),
                    });
                }
                _ => {}
            }
        }
        for ns in set {
            if owner_in(g, &ns).as_ref() != Some(owner) {
                self.set_owner_locked(g, &ns, owner.clone(), events);
            }
        }
        if let Owner::Script(s) = owner {
            let exp = g.experiment;
            for n in vars {
                let slot = g.vars.get_mut(&n).expect("checked above");
                if slot.meta.controlled_by.is_some() {
                    continue; // by this script
                }
                slot.meta.controlled_by = Some(s.clone());
                slot.stamp = self.stamp_now();
                slot.experiment = exp;
                slot.saved = Some(slot.value.clone());
                if !slot.claimed.contains(s) {
                    slot.claimed.push(s.clone());
                }
                g.version = chibio_api::stream::next_version();
                events.push(StoreEvent::Owner { namespace: n.to_string(), owner: owner.clone() });
            }
        }
        Ok(())
    }

    fn set_owner_locked(
        &self,
        g: &mut Inner,
        ns: &str,
        owner: Owner,
        events: &mut Vec<StoreEvent>,
    ) {
        let stamp = self.stamp_now();
        let exp = g.experiment;
        for slot in g
            .vars
            .values_mut()
            .filter(|s| resource(&s.meta.name) == ns)
        {
            slot.meta.owner = owner.clone();
            slot.stamp = stamp;
            slot.experiment = exp;
            if slot.meta.kind == VarKind::Raw && slot.value != slot.meta.default {
                let old = std::mem::replace(&mut slot.value, slot.meta.default.clone());
                slot.written = true;
                events.push(StoreEvent::Value {
                    name: slot.meta.name.clone(),
                    old,
                    new: slot.value.clone(),
                });
            }
        }
        g.version = chibio_api::stream::next_version();
        events.push(StoreEvent::Owner {
            namespace: ns.to_string(),
            owner,
        });
    }

    /// Releases namespace `ns` if `owner` owns it (otherwise a no-op, `false`).
    /// Its raw values reset to their defaults.
    pub fn release(&self, ns: &str, owner: &Owner) -> bool {
        let mut events = Vec::new();
        let done;
        {
            let mut g = self.lock();
            done = raw_namespace(ns) && owner_in(&g, ns).as_ref() == Some(owner);
            if done {
                self.set_owner_locked(&mut g, ns, Owner::None, &mut events);
            }
        }
        self.emit(events);
        done
    }

    /// Releases everything owned by `owner` (end or failure of a script).
    /// Returns the namespaces and variables released.
    pub fn release_all(&self, owner: &Owner) -> Vec<String> {
        let mut owned: Vec<String> = RAW_RESOURCES
            .iter()
            .map(|(n, _)| n.to_string())
            .filter(|n| self.owner_of(n).as_ref() == Some(owner))
            .collect();
        for ns in &owned {
            self.release(ns, owner);
        }
        if let Owner::Script(s) = owner {
            owned.extend(self.release_vars(s));
        }
        owned
    }

    /// Releases the variables of other scripts that `script` owns: they go
    /// back to the values from before.
    fn release_vars(&self, script: &str) -> Vec<String> {
        let mut events = Vec::new();
        let mut released = Vec::new();
        {
            let mut g = self.lock();
            let exp = g.experiment;
            for slot in g.vars.values_mut() {
                if slot.meta.controlled_by.as_deref() != Some(script) {
                    continue;
                }
                slot.meta.controlled_by = None;
                slot.stamp = self.stamp_now();
                slot.experiment = exp;
                let saved = slot.saved.take().and_then(|v| validate(&slot.meta, v).ok());
                if let Some(v) = saved.filter(|v| *v != slot.value) {
                    let old = std::mem::replace(&mut slot.value, v.clone());
                    slot.written = true;
                    events.push(StoreEvent::Value { name: slot.meta.name.clone(), old, new: v });
                }
                let namespace = slot.meta.name.to_string();
                released.push(namespace.clone());
                events.push(StoreEvent::Owner { namespace, owner: Owner::None });
            }
            if !released.is_empty() {
                g.version = chibio_api::stream::next_version();
            }
        }
        self.emit(events);
        released
    }

    // ---- the owners' view (docs/datasink.md 2) ------------------------------------

    /// The variables of namespace `ns` (`hw`, a script's), as their owner
    /// sends them, under one read lock.
    pub fn vars_of(&self, ns: &str) -> Vec<VarState> {
        let g = self.read();
        g.vars
            .values()
            .filter(|s| s.meta.name.namespace() == ns)
            .map(|s| VarState {
                meta: s.meta.clone(),
                value: s.value.clone(),
                written: s.written,
                stamp: s.stamp,
                experiment: s.experiment,
                record_override: s.override_seen.then_some(s.record_override),
            })
            .collect()
    }

    /// Sets the user's `record` override of `name` (design.md 7.14;
    /// `None`: back to the declaration) and wakes the variable's owner
    /// ([`StoreEvent::Meta`]). Returns the effective `record`.
    pub fn set_record_override(&self, name: &str, record: Option<bool>) -> ControlResult<bool> {
        let n = Self::parse(name)?;
        let r = {
            let mut g = self.lock();
            let exp = g.experiment;
            let stamp = self.stamp_now();
            let slot = g.vars.get_mut(&n).ok_or_else(|| Self::unknown(name))?;
            slot.record_override = record;
            slot.override_seen |= record.is_some();
            slot.meta.record = record.unwrap_or(slot.declared_record);
            slot.stamp = stamp;
            slot.experiment = exp;
            let r = slot.meta.record;
            g.version = chibio_api::stream::next_version();
            r
        };
        self.emit(vec![StoreEvent::Meta { name: n }]);
        Ok(r)
    }

    /// The declared `record` of `name` (without the user's override).
    pub fn declared_record(&self, name: &str) -> ControlResult<bool> {
        let n = Self::parse(name)?;
        self.read().vars.get(&n).map(|s| s.declared_record).ok_or_else(|| Self::unknown(name))
    }

    /// Every `record` override of namespace `ns` goes back to the
    /// declaration (`hw.*` at `stop`, docs/datasink.md 2).
    pub fn clear_record_overrides(&self, ns: &str) {
        let names: Vec<VarName> = {
            let g = self.read();
            g.vars.values().filter(|s| s.meta.name.namespace() == ns && s.record_override.is_some()).map(|s| s.meta.name.clone()).collect()
        };
        for n in names {
            let _ = self.set_record_override(n.as_str(), None);
        }
    }

    // ---- persistence helpers -----------------------------------------------------

    /// What a resume restores: the values of all `persist` variables and of
    /// the scripts' outputs ([`reset_when_off`]), and what the variables that a
    /// script owns go back to (one read lock). Tests only (a restart without
    /// the data stream); a resume reads the stored state.
    #[cfg(test)]
    pub fn persisted_values(&self) -> (BTreeMap<VarName, Value>, BTreeMap<VarName, Value>) {
        let g = self.read();
        let values = g.vars.values().filter(|s| s.meta.persist || reset_when_off(&s.meta));
        let saved = g.vars.values().filter_map(|s| Some((s.meta.name.clone(), s.saved.clone()?)));
        (values.map(|s| (s.meta.name.clone(), s.value.clone())).collect(), saved.collect())
    }

    /// After [`restore`](Self::restore): `saved` is what the variables that a
    /// script owns go back to (the restored value, if not listed). Those that
    /// no script owns any more go back at once.
    pub fn restore_saved(&self, saved: &BTreeMap<VarName, Value>) {
        let mut g = self.lock();
        for slot in g.vars.values_mut().filter(|s| s.meta.controlled_by.is_some()) {
            slot.saved = Some(saved.get(&slot.meta.name).unwrap_or(&slot.value).clone());
        }
        let free: Vec<_> = saved
            .iter()
            .filter(|(n, _)| g.vars.get(*n).is_some_and(|s| s.meta.controlled_by.is_none()))
            .collect();
        drop(g);
        for (n, v) in free {
            let _ = self.write(n.as_str(), v.clone(), Writer::Runtime);
        }
    }

    /// Restores values (checkpoint resume), bypassing ownership but still
    /// validating type and range (so a restored setpoint is capped). Returns
    /// the names that were skipped (unknown or invalid).
    pub fn restore(&self, values: &BTreeMap<VarName, Value>) -> Vec<VarName> {
        let mut skipped = Vec::new();
        for (n, v) in values {
            if self.write(n.as_str(), v.clone(), Writer::Runtime).is_err() {
                skipped.push(n.clone());
            }
        }
        skipped
    }
}

/// An output (or bidirectional variable) with `persist: false`: it goes back
/// to its default when its script is switched off, but survives a restart of
/// the process.
pub fn reset_when_off(m: &VarMeta) -> bool {
    matches!(m.kind, VarKind::Output | VarKind::Bidirectional) && !m.persist
}

fn owner_in(g: &Inner, ns: &str) -> Option<Owner> {
    g.vars
        .values()
        .find(|s| resource(&s.meta.name) == ns)
        .map(|s| s.meta.owner.clone())
}

/// The store is what scripts read and write.
impl chibio_script::Vars for Store {
    fn get_entry(&self, name: &str) -> ControlResult<(Value, bool)> {
        Store::get_entry(self, name)
    }

    fn get(&self, name: &str) -> ControlResult<Value> {
        Store::get(self, name)
    }

    fn check_write(
        &self,
        name: &str,
        value: Value,
        script: &str,
    ) -> ControlResult<Value> {
        Store::check_write(self, name, value, Writer::Script(script))
    }

    fn owner_of(&self, ns: &str) -> Option<Owner> {
        Store::owner_of(self, ns)
    }
}

#[cfg(test)]
mod tests;
