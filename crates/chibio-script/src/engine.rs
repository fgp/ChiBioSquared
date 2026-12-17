//! One script's Rhai engine: limits, the registered API, the device-variable
//! resolver, the `state` namespace and the load phase (docs/controlscripts.md;
//! docs/design.md, "The script runtime").
//!
//! # How device variables work
//! * [`Engine::on_var`] resolves a namespace name (`heater`, `temp`,
//!   `thermostat`, …, and `state`) to a small handle object, **as a shared
//!   value**: Rhai marks every resolver result read-only, but for shared
//!   values it checks the inner value, which stays writable. That is what
//!   makes `hw.heater.duty = 0.3` work.
//! * The resolver is engine-level, so it works in helper functions too. It
//!   skips names that are in scope (a local `let temp = 5;` shadows the
//!   namespace) and variables Rhai already resolved to a scope slot.
//! * `hw.heater.duty` has no property getter, so Rhai falls back to the string
//!   indexer registered on the handle type: reads go to the variables
//!   ([`Vars`](crate::Vars), the reactor's store), writes are checked there
//!   with this script as the writer (ownership, type and range checks become
//!   ordinary script errors) and applied when the run commits.
//!
//! # Budgets and stopping
//! The progress callback, called on every operation, checks the stop flag, the
//! number of operations and the run's deadline. All three end the run with
//! `ErrorTerminated`, which `try`/`catch` in a script cannot swallow.
//!
//! # Constants
//! Top-level `const`s are kept in the per-script scope (visible directly in
//! handlers), registered as a global module of the engine (visible directly
//! in helpers), and re-declared at the start of every handler call so
//! `global::NAME` works as in plain Rhai.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chibio_api::RAW_RESOURCES;
use chibio_api::control::ControlError;
use chibio_api::data::events;
use chibio_api::ids::{Band, Output};
use chibio_api::vars::{
    DEVICE_NAMESPACE,
    Owner, Value, VarKind, VarMeta, VarName, VarRole, VarType, is_identifier,
};
use chibio_clock::{MonoTime, Signal};
use rhai::packages::{
    BasicArrayPackage, BasicMapPackage, BasicMathPackage, BitFieldPackage, CorePackage,
    LogicPackage, MoreStringPackage, Package,
};
use rhai::{
    AST, Array, Dynamic, Engine, EvalAltResult, ImmutableString, Map, Module, Position, Scope,
    Shared,
};

use crate::ScriptEnv;
use crate::request::Request;
use crate::convert::{dynamic_to_json, dynamic_to_value, num, type_name, value_to_dynamic};
use crate::state::{Kind, StateStore};

type RResult<T> = Result<T, Box<EvalAltResult>>;

/// A declared event (`every(p)` / `after(d)` / `event("src.name")`).
#[derive(Clone, Debug, PartialEq)]
pub enum EventSpec {
    /// With the option `clear_events`: its runs first drop the script's older events.
    Every { period: f64, clear_events: bool },
    After(f64),
    /// A named event of this reactor, by full name `<source>.<name>`
    /// (docs/controlscripts.md, "Event sources").
    Event(String),
    /// `on(lifecycle(..), "handler")`: a step of the script's switch-on or
    /// start (docs/controlscripts.md, "Lifecycle events"). At most one
    /// handler per kind.
    Lifecycle(Lifecycle),
}

/// The lifecycle events of a script (docs/controlscripts.md, "Lifecycle
/// events"), in the order they run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    /// At a switch-on only: a read-only run that may refuse it by throwing.
    Check,
    /// Once per switch-on, after `Check`: a normal run; an error refuses
    /// the switch-on.
    Enabled,
    /// Every time the script starts running: after `Enabled` at a
    /// switch-on, alone at a resume after a restart of the reactor.
    Started,
}

impl Lifecycle {
    pub fn name(self) -> &'static str {
        match self {
            Lifecycle::Check => "check",
            Lifecycle::Enabled => "enabled",
            Lifecycle::Started => "started",
        }
    }
}

/// The internal name of the event "condition `full` is released".
pub fn released_event(full: &str) -> String {
    format!("{full}:released")
}

/// The internal name of the event "this script's hold of condition `full` has expired".
pub fn expired_event(full: &str) -> String {
    format!("{full}:expired")
}

/// The names the resolver turns into namespaces: the device namespace and
/// the scripts `names`.
pub fn namespaces(names: &[String]) -> Arc<HashSet<String>> {
    let device = std::iter::once(DEVICE_NAMESPACE.to_string());
    Arc::new(device.chain(names.iter().cloned()).collect())
}

/// The internal name of the event "variable `full` has been written".
pub fn updated_event(full: &str) -> String {
    format!("{full}:updated")
}

/// Most `emit` / `emit_after` calls in one run (docs/controlscripts.md, "Limits, deadlines and failures").
pub const MAX_EMITS_PER_RUN: usize = 100;
/// Longest `emit_after` delay (s).
pub const MAX_EMIT_DELAY_S: f64 = 86_400.0;
/// Event names the runtime reserves (docs/controlscripts.md, "Event sources").
const RESERVED_EVENTS: [&str; 2] = ["failed", "stopped"];

/// What a script's top level declared.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Declarations {
    /// Exports (`<script>.<name>`), in declaration order.
    pub vars: Vec<VarMeta>,
    /// Owned raw namespaces.
    pub owns: Vec<String>,
    /// `on(event, handler)` at the top level, in declaration order.
    pub events: Vec<(EventSpec, String)>,
    /// `declare_event("name")`: the plain events this script emits (also the
    /// `done` events of its timed actions).
    pub declared_events: Vec<String>,
    /// `declare_condition("name")`: the events of this script that can be held.
    pub conditions: Vec<String>,
    /// Scripts that must be attached too (`needs([...])`).
    pub needs: Vec<String>,
    /// `describe(#{ title, description, standard })`.
    pub title: Option<String>,
    pub description: Option<String>,
    pub standard: bool,
}

/// A one-shot or event that a run has asked for.
pub struct Later {
    /// The handler, or the full name of the event.
    pub name: String,
    /// From the start of the run.
    pub delay_s: f64,
    /// The handler's arguments after `info`.
    pub args: Vec<serde_json::Value>,
}

/// Bookkeeping of the handler run in progress.
#[derive(Default)]
pub struct RunInfo {
    /// When the run started, also in experiment time.
    pub started: MonoTime,
    pub exp_now: f64,
    /// Absolute deadline of the run (None: loading / not in a run).
    pub deadline: Option<MonoTime>,
    pub handler: String,
    /// `on(after(..))` calls made by this run (by handler).
    /// The due experiment time is computed when the run commits, so a time
    /// shift in between cannot make it early.
    pub pending_after: Vec<Later>,
    /// Device-variable writes of this run (checked, coerced), in the order
    /// of their last write. Applied all at once when the run commits.
    pub pending_writes: Vec<(String, Value)>,
    /// `emit` / `emit_after` calls of this run (by full name). Published when
    /// the run commits.
    pub pending_emits: Vec<Later>,
    /// `pump_run` / `pulse` calls of this run, issued when it commits.
    pub pending_actions: Vec<ActionReq>,
    /// `measure` calls of this run, started when it commits.
    pub pending_measurements: Vec<Request>,
    /// The conditions (full names) that this run may hold.
    pub holdable: BTreeSet<String>,
    /// This script's conditions (full names) that were not released yet when the run started.
    pub held: BTreeSet<String>,
    /// `hold` (for so many seconds) and `release` (`None`) calls of this run.
    pub pending_holds: Vec<(String, Option<f64>)>,
    /// `deactivate()` was called: the script switches itself off when the
    /// run has committed.
    pub deactivate: bool,
}

/// The effects of a handler run, applied together when it commits.
#[derive(Default)]
pub struct RunEffects {
    pub afters: Vec<Later>,
    pub writes: Vec<(String, Value)>,
    pub emits: Vec<Later>,
    pub actions: Vec<ActionReq>,
    pub measurements: Vec<Request>,
    pub holds: Vec<(String, Option<f64>)>,
    pub deactivate: bool,
}

/// A `pump_run` / `pulse` call (docs/controlscripts.md, "Timed actions").
#[derive(Clone, Debug)]
pub struct ActionReq {
    /// The resource namespace (`pump2`, `led_d`, `uv`, …).
    pub ns: String,
    pub action: chibio_api::hal::TimedAction,
    pub duration: Duration,
    /// The completion event's name (without the script prefix).
    pub done: Option<String>,
    /// The event's arguments.
    pub args: Vec<serde_json::Value>,
}

/// State shared between a script's engine (native functions) and its
/// thread / the host.
pub struct ScriptCtx {
    pub name: String,
    pub owner: Owner,
    pub env: Arc<ScriptEnv>,
    namespaces: Arc<HashSet<String>>,
    loading: AtomicBool,
    pub decl: Mutex<Declarations>,
    pub state: Mutex<StateStore>,
    /// Set to stop the script.
    pub stop: AtomicBool,
    /// Raised on stop: interrupts a native call that waits (the reactor's
    /// tests: `test_block`).
    pub stop_sig: Signal,
    /// Wakes the idle thread (stop, resume, new timers, time shift).
    pub wake: Signal,
    /// A `lifecycle(check)` run: the script may only read (no
    /// hardware, no writes, no events, no `state` changes).
    check_mode: AtomicBool,
    pub run: Mutex<RunInfo>,
    /// Script function name → arities.
    fns: Mutex<HashMap<String, Vec<usize>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn rt(msg: impl Into<String>) -> Box<EvalAltResult> {
    EvalAltResult::ErrorRuntime(Dynamic::from(msg.into()), Position::NONE).into()
}

fn terminated(msg: impl Into<String>) -> Box<EvalAltResult> {
    EvalAltResult::ErrorTerminated(Dynamic::from(msg.into()), Position::NONE).into()
}

/// Message of a store error as a script sees it (docs/controlscripts.md, "Checked writes").
pub fn var_error(e: &ControlError) -> String {
    match e {
        ControlError::UnknownVariable { name } => format!("unknown variable '{name}'"),
        ControlError::ReadOnly { name, reason } => format!("'{name}' is {reason}"),
        ControlError::OutOfRange { name, value, .. } => format!("'{name}' = {value}: {}", {
            let s = e.to_string();
            s.strip_prefix(name.as_str()).unwrap_or(&s).trim().to_string()
        }),
        ControlError::TypeMismatch { .. } => e.to_string(),
        ControlError::InvalidArgument { message } => message.clone(),
        e => e.to_string(),
    }
}

impl ScriptCtx {
    fn new(name: &str, env: Arc<ScriptEnv>, namespaces: Arc<HashSet<String>>) -> Self {
        ScriptCtx {
            name: name.to_string(),
            owner: Owner::Script(name.to_string()),
            env,
            namespaces,
            loading: AtomicBool::new(true),
            decl: Mutex::new(Declarations::default()),
            state: Mutex::new(StateStore::new_loading()),
            stop: AtomicBool::new(false),
            stop_sig: Signal::new(),
            wake: Signal::new(),
            check_mode: AtomicBool::new(false),
            run: Mutex::new(RunInfo::default()),
            fns: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_loading(&self) -> bool {
        self.loading.load(Ordering::Relaxed)
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Clears the stop flag and signals of an earlier activation.
    pub fn reset_for_activation(&self) {
        self.stop.store(false, Ordering::SeqCst);
        self.stop_sig.clear();
        self.wake.clear();
    }

    pub fn set_check_mode(&self, on: bool) {
        self.check_mode.store(on, Ordering::SeqCst);
    }

    pub fn in_check(&self) -> bool {
        self.check_mode.load(Ordering::SeqCst)
    }

    /// The handler of `on(lifecycle(kind), ..)`, if declared.
    pub fn lifecycle_handler(&self, kind: Lifecycle) -> Option<String> {
        lock(&self.decl)
            .events
            .iter()
            .find(|(e, _)| *e == EventSpec::Lifecycle(kind))
            .map(|(_, h)| h.clone())
    }

    /// Requests a stop: every runtime call and the progress callback fail
    /// from now on.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stop_sig.raise();
        self.wake.raise();
    }

    /// Whether a script function `name` can be a handler: `(info, ..)`.
    pub fn has_handler(&self, name: &str) -> bool {
        (1..=1 + MAX_ARGS).any(|n| self.has_fn(name, n))
    }

    /// The number of arguments to call handler `name` with when it is sent
    /// `n`: it may take fewer, or more (which are then `()`).
    pub fn handler_arity(&self, name: &str, n: usize) -> usize {
        if self.has_fn(name, n) {
            return n;
        }
        (1..=1 + MAX_ARGS).rev().find(|n| self.has_fn(name, *n)).unwrap_or(n)
    }

    /// Whether a script function `name` with `arity` parameters exists.
    pub fn has_fn(&self, name: &str, arity: usize) -> bool {
        lock(&self.fns)
            .get(name)
            .is_some_and(|v| v.contains(&arity))
    }

    /// Resets the per-run counters at the start of a run (or of loading).
    /// `exp_now`: the experiment time of the run, what `now()` returns.
    pub fn begin_run(&self, handler: &str, exp_now: f64) {
        let mut r = lock(&self.run);
        r.started = self.env.clock.now();
        r.exp_now = exp_now;
        r.deadline = Some(r.started + self.env.limits.max_run);
        r.handler = handler.to_string();
        r.pending_after.clear();
        r.pending_writes.clear();
        r.pending_emits.clear();
        r.pending_actions.clear();
        r.pending_measurements.clear();
        r.holdable.clear();
        r.held.clear();
        r.pending_holds.clear();
        r.deactivate = false;
    }

    /// Ends a run; returns its effects (`on(after(..))` calls, device
    /// variable writes, records), to be applied if the run commits.
    pub fn end_run(&self) -> RunEffects {
        let mut r = lock(&self.run);
        r.deadline = None;
        RunEffects {
            afters: std::mem::take(&mut r.pending_after),
            writes: std::mem::take(&mut r.pending_writes),
            emits: std::mem::take(&mut r.pending_emits),
            actions: std::mem::take(&mut r.pending_actions),
            measurements: std::mem::take(&mut r.pending_measurements),
            holds: std::mem::take(&mut r.pending_holds),
            deactivate: std::mem::take(&mut r.deactivate),
        }
    }

    /// The declared events and handlers (`on(..)` at the top level).
    pub fn decl_events(&self) -> Vec<(EventSpec, String)> {
        lock(&self.decl).events.clone()
    }

    /// A warning in this script's log (also outside its runs).
    pub fn log_warn_now(&self, msg: &str) {
        self.log("warn", msg);
    }

    /// An error in this script's log (also outside its runs).
    pub fn log_error_now(&self, msg: &str) {
        self.log("error", msg);
    }

    pub fn check_stop(&self) -> RResult<()> {
        if self.stopped() {
            Err(terminated("script stopped"))
        } else {
            Ok(())
        }
    }

    /// The current run's deadline message, if it is exceeded.
    fn deadline_exceeded(&self) -> Option<String> {
        let r = lock(&self.run);
        let d = r.deadline?;
        (self.env.clock.now() >= d).then(|| {
            format!(
                "handler '{}' ran longer than {} s",
                r.handler,
                self.env.limits.max_run.as_secs_f64()
            )
        })
    }

    /// Entry check of runtime-only functions.
    pub fn runtime_call(&self, what: &str) -> RResult<()> {
        self.check_stop()?;
        if self.in_check() && what != "now" {
            return Err(rt(format!(
                "{what}() is not allowed in lifecycle(check) (it may only read variables)"
            )));
        }
        if self.is_loading() {
            return Err(rt(format!(
                "{what}() is not available at the top level (only in functions)"
            )));
        }
        match self.deadline_exceeded() {
            Some(m) => Err(terminated(m)),
            None => Ok(()),
        }
    }

    fn progress(&self, ops: u64) -> Option<Dynamic> {
        if let Some(throttle) = self.env.throttle {
            throttle(&self.name);
        }
        if self.stopped() {
            return Some("script stopped".into());
        }
        let max = self.env.limits.max_operations;
        if ops > max {
            return Some(format!("too many operations (more than {max} in one run)").into());
        }
        // (Not on every operation: it takes a lock.)
        if ops % 1024 == 0 {
            return self.deadline_exceeded().map(Into::into);
        }
        None
    }

    fn hw(&self) -> RResult<()> {
        if self.env.hardware {
            Ok(())
        } else {
            Err(rt("no hardware is attached to this runtime"))
        }
    }

    fn log(&self, level: &str, msg: &str) {
        match level {
            "warn" => tracing::warn!(script = %self.name, "{msg}"),
            "error" => tracing::error!(script = %self.name, "{msg}"),
            _ => tracing::info!(script = %self.name, "{msg}"),
        }
        if level != "info" && !self.is_loading() {
            // Texts are cut where they are made (proposal 4.2).
            let mut msg = msg.to_string();
            chibio_api::limits::cut_text(&mut msg, chibio_api::limits::MAX_EVENT_TEXT / 2);
            (self.env.events)(
                &self.name,
                events::SCRIPT_LOG,
                serde_json::json!({"script": self.name, "level": level, "message": msg}),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Handle types
// ---------------------------------------------------------------------------

/// A namespace of variables (`thermostat`, `hw`) or a group of device variables
/// (`hw.heater`, `hw.temp`) as seen by Rhai.
#[derive(Clone)]
pub struct NsHandle {
    ns: ImmutableString,
    ctx: Arc<ScriptCtx>,
}

/// The `state` and `persist` namespaces.
#[derive(Clone)]
pub struct StateHandle(Arc<ScriptCtx>, Kind);

const SAMPLED: [&str; 3] = ["internal", "external", "ir"];

/// Whether `hw.<s>` is a group of variables.
fn is_device_group(s: &str) -> bool {
    s == "temp" || RAW_RESOURCES.iter().any(|(n, _)| *n == s)
}

fn ns_get(h: &mut NsHandle, key: &str) -> RResult<Dynamic> {
    h.ctx.check_stop()?;
    let full = format!("{}.{key}", h.ns);
    if h.ns == DEVICE_NAMESPACE && is_device_group(key) {
        return Ok(Dynamic::from(NsHandle { ns: full.into(), ctx: h.ctx.clone() }));
    }
    if let Some(v) = pending_write(&h.ctx, &full) {
        return Ok(value_to_dynamic(&v));
    }
    let (v, written) = h
        .ctx
        .env
        .vars
        .get_entry(&full)
        .map_err(|e| rt(var_error(&e)))?;
    if h.ns == "hw.temp" && SAMPLED.contains(&key) && !written {
        return Err(rt(format!(
            "'{full}' has no value yet (no successful sample)"
        )));
    }
    Ok(value_to_dynamic(&v))
}

fn ns_set(h: &mut NsHandle, key: &str, value: Dynamic) -> RResult<()> {
    h.ctx.check_stop()?;
    let full = format!("{}.{key}", h.ns);
    // `hw.heater.duty = x` makes Rhai write `hw.heater` back as well.
    if value.read_lock::<NsHandle>().is_some_and(|v| v.ns == full) {
        return Ok(());
    }
    if h.ctx.in_check() {
        return Err(rt(format!(
            "writing '{full}' is not allowed in lifecycle(check) (it may only read variables)"
        )));
    }
    if h.ctx.is_loading() {
        return Err(rt(format!(
            "writing '{full}' is not allowed at the top level (only in functions)"
        )));
    }
    let v = dynamic_to_value(&value.flatten_clone()).ok_or_else(|| {
        rt(format!(
            "'{full}': cannot store a {} in a device variable",
            type_name(&value)
        ))
    })?;
    chibio_api::stream::PlainValue::from(v.clone())
        .check()
        .map_err(|e| rt(format!("'{full}': {e}")))?;
    // Checked now (errors at this line); applied when the run commits.
    let v = h
        .ctx
        .env
        .vars
        .check_write(&full, v, &h.ctx.name)
        .map_err(|e| rt(var_error(&e)))?;
    let mut r = lock(&h.ctx.run);
    r.pending_writes.retain(|(n, _)| *n != full);
    r.pending_writes.push((full, v));
    Ok(())
}

/// The value this run has written to `full` (not yet committed), if any.
fn pending_write(c: &ScriptCtx, full: &str) -> Option<Value> {
    lock(&c.run)
        .pending_writes
        .iter()
        .find(|(n, _)| n == full)
        .map(|(_, v)| v.clone())
}

fn state_get(h: &mut StateHandle, key: &str) -> RResult<Dynamic> {
    h.0.check_stop()?;
    lock(&h.0.state).get(h.1, key).map_err(rt)
}

fn state_set(h: &mut StateHandle, key: &str, value: Dynamic) -> RResult<()> {
    h.0.check_stop()?;
    if h.0.in_check() {
        return Err(rt("state and persist cannot be changed in lifecycle(check)"));
    }
    lock(&h.0.state).set(h.1, key, value).map_err(rt)
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

fn meta_from_map(script: &str, name: &str, m: &Map) -> Result<VarMeta, String> {
    let what = "export";
    if !is_identifier(name) {
        return Err(format!(
            "{what}(\"{name}\"): names must match [a-z][a-z0-9_]{{0,31}}"
        ));
    }
    let full = format!("{script}.{name}");
    let bad = |m: String| format!("{what} '{full}': {m}");
    let event = match m.get("type") {
        None => false,
        Some(t) => match t.clone().into_string().as_deref() {
            Ok("variable") => false,
            Ok("event") => true,
            _ => return Err(bad("'type' must be \"variable\" or \"event\"".into())),
        },
    };
    if event {
        if RESERVED_EVENTS.contains(&name) {
            return Err(bad(format!("'{name}' is reserved for the runtime")));
        }
        for k in m.keys() {
            if !["type", "description", "label", "group", "advanced"].contains(&k.as_str()) {
                return Err(bad(format!("'{k}' does not go with an event")));
            }
        }
    }
    for k in m.keys() {
        if ![
            "type",
            "default",
            "unit",
            "min",
            "max",
            "direction",
            "record",
            "persist",
            "role",
            "description",
            "label",
            "group",
            "advanced",
            "choices",
            "step",
            "precision",
            "plot",
            "overview",
        ]
        .contains(&k.as_str())
        {
            return Err(bad(format!("unknown key '{k}'")));
        }
    }
    let get_bool = |k: &str, d: bool| -> Result<bool, String> {
        match m.get(k) {
            None => Ok(d),
            Some(v) => v.as_bool().map_err(|_| bad(format!("'{k}' must be a bool"))),
        }
    };
    let get_str = |k: &str| -> Result<Option<String>, String> {
        match m.get(k) {
            None => Ok(None),
            Some(v) if v.is_string() => Ok(Some(v.clone().into_string().unwrap_or_default())),
            Some(_) => Err(bad(format!("'{k}' must be a string"))),
        }
    };
    let get_num = |k: &str| -> Result<Option<f64>, String> {
        match m.get(k) {
            None => Ok(None),
            Some(v) => num(v)
                .filter(|x| x.is_finite())
                .map(Some)
                .ok_or_else(|| bad(format!("'{k}' must be a finite number"))),
        }
    };
    let role = match get_str("role")?.as_deref() {
        None => None,
        Some("temperature_setpoint") => Some(VarRole::TemperatureSetpoint),
        Some(r) => return Err(bad(format!("unknown role '{r}'"))),
    };
    let no = Dynamic::from_bool(false);
    let d = m
        .get("default")
        .or(event.then_some(&no))
        .ok_or_else(|| bad("'default' is required".into()))?;
    let mut default = dynamic_to_value(d).ok_or_else(|| {
        bad(format!(
            "'default' must be a float, int, bool or string, not a {}",
            type_name(d)
        ))
    })?;
    if role == Some(VarRole::TemperatureSetpoint) {
        if let Value::Int(i) = default {
            default = Value::Float(i as f64);
        }
    }
    let ty = default.var_type();
    let (min, max) = (get_num("min")?, get_num("max")?);
    if (min.is_some() || max.is_some()) && !matches!(ty, VarType::Float | VarType::Int) {
        return Err(bad("'min'/'max' are only allowed for numbers".into()));
    }
    let choices: Vec<Value> = match m.get("choices") {
        None => Vec::new(),
        Some(c) => {
            let arr = c
                .clone()
                .into_typed_array::<Dynamic>()
                .map_err(|_| bad("'choices' must be an array".into()))?;
            let mut out = Vec::new();
            for x in &arr {
                let v = dynamic_to_value(x)
                    .ok_or_else(|| bad("'choices' holds strings or ints".into()))?;
                if v.var_type() != ty || !matches!(ty, VarType::String | VarType::Int) {
                    return Err(bad(format!(
                        "'choices' must hold strings or ints of the variable's type, not {v}"
                    )));
                }
                out.push(v);
            }
            if out.is_empty() {
                return Err(bad("'choices' must not be empty".into()));
            }
            out
        }
    };
    let step = get_num("step")?;
    if step.is_some_and(|x| x <= 0.0) {
        return Err(bad("'step' must be positive".into()));
    }
    if (step.is_some() || m.contains_key("precision")) && !matches!(ty, VarType::Float | VarType::Int) {
        return Err(bad("'step'/'precision' are only allowed for numbers".into()));
    }
    let precision = match m.get("precision") {
        None => None,
        Some(v) => match v.as_int() {
            Ok(p) if (0..=9).contains(&p) => Some(p as u32),
            _ => return Err(bad("'precision' must be an integer 0..9".into())),
        },
    };
    let plot = get_str("plot")?;
    if plot.is_some() && !matches!(ty, VarType::Float | VarType::Int) {
        return Err(bad("'plot' is only allowed for numbers".into()));
    }
    let kind = if event {
        VarKind::Event
    } else {
        match get_str("direction")?.as_deref() {
            None | Some("output") => VarKind::Output,
            Some("input") => VarKind::Input,
            Some("bidirectional") => VarKind::Bidirectional,
            _ => {
                return Err(bad(
                    "'direction' must be \"input\", \"output\" or \"bidirectional\"".into(),
                ));
            }
        }
    };
    Ok(VarMeta {
        name: VarName::from_parts(script, name).map_err(|e| bad(e.to_string()))?,
        kind,
        ty,
        unit: get_str("unit")?,
        min,
        max,
        default,
        writable: kind != VarKind::Output,
        record: get_bool("record", false)?,
        persist: get_bool("persist", !event)?,
        role,
        owner: Owner::Script(script.to_string()),
        controlled_by: None,
        description: get_str("description")?,
        label: get_str("label")?,
        group: get_str("group")?,
        advanced: get_bool("advanced", false)?,
        choices,
        step,
        precision,
        plot,
        overview: get_bool("overview", false)?,
    })
}

fn declare_var(ctx: &ScriptCtx, name: &str, meta: &Map) -> RResult<()> {
    ctx.check_stop()?;
    if !ctx.is_loading() {
        return Err(rt("export() is only allowed at the top level"));
    }
    let m = meta_from_map(&ctx.name, name, meta).map_err(rt)?;
    // The bounds of the keyed state (proposal 4.2).
    chibio_api::stream::keys::check(&chibio_api::stream::keys::var(&m.name))
        .and_then(|()| chibio_api::stream::Meta::of_var(&m).check())
        .map_err(|e| rt(format!("export(\"{name}\"): {e}")))?;
    let mut d = lock(&ctx.decl);
    if d.vars.iter().any(|v| v.name == m.name) {
        return Err(rt(format!("'{}' is declared twice", m.name)));
    }
    if m.kind == VarKind::Event && (d.conditions.iter().any(|c| c == name) || d.declared_events.iter().any(|c| c == name)) {
        return Err(rt(format!("'{}' is a declared event already", m.name)));
    }
    d.vars.push(m);
    Ok(())
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

fn packages() -> &'static [Shared<Module>] {
    static P: OnceLock<Vec<Shared<Module>>> = OnceLock::new();
    P.get_or_init(|| {
        // The standard package minus time (scripts get time only through
        // `now()`) and blobs (not plain data).
        vec![
            CorePackage::new().as_shared_module(),
            LogicPackage::new().as_shared_module(),
            BitFieldPackage::new().as_shared_module(),
            BasicMathPackage::new().as_shared_module(),
            BasicArrayPackage::new().as_shared_module(),
            BasicMapPackage::new().as_shared_module(),
            MoreStringPackage::new().as_shared_module(),
        ]
    })
}

/// Most arguments of an event or one-shot, and their largest size,
/// serialised (docs/controlscripts.md 3.1; they wait in memory).
pub const MAX_ARGS: usize = 4;
pub const MAX_ARGS_BYTES: usize = 2 * 1024;

/// The arguments of an event or one-shot: plain data, kept as JSON.
fn event_args(what: &str, args: &[Dynamic]) -> RResult<Vec<serde_json::Value>> {
    if args.len() > MAX_ARGS {
        return Err(rt(format!("{what}: at most {MAX_ARGS} arguments")));
    }
    let mut out = Vec::new();
    let mut bytes = 0;
    for (k, a) in args.iter().enumerate() {
        let j = dynamic_to_json(a, &format!("argument {}", k + 1)).map_err(|e| rt(format!("{what}: {e}")))?;
        bytes += j.to_string().len();
        out.push(j);
    }
    if bytes > MAX_ARGS_BYTES {
        return Err(rt(format!("{what}: the arguments have {bytes} bytes, at most {MAX_ARGS_BYTES} are allowed")));
    }
    Ok(out)
}

/// Registers `$f(&ctx, fixed parameters.., args: Vec<Dynamic>)` as a script
/// function with 0 to [`MAX_ARGS`] further arguments.
macro_rules! register_variadic {
    ($engine:ident, $ctx:ident, $name:literal, $f:expr, $fixed:tt) => {
        register_variadic!(@one $engine, $ctx, $name, $f, $fixed, ());
        register_variadic!(@one $engine, $ctx, $name, $f, $fixed, (a));
        register_variadic!(@one $engine, $ctx, $name, $f, $fixed, (a, b));
        register_variadic!(@one $engine, $ctx, $name, $f, $fixed, (a, b, d));
        register_variadic!(@one $engine, $ctx, $name, $f, $fixed, (a, b, d, e));
    };
    (@one $engine:ident, $ctx:ident, $name:literal, $f:expr, ($($p:ident: $t:ty),*), ($($a:ident),*)) => {{
        let c = $ctx.clone();
        $engine.register_fn($name, move |$($p: $t,)* $($a: Dynamic),*| $f(&c, $($p,)* vec![$($a),*]));
    }};
}

pub fn bands_of(a: &Array) -> RResult<Vec<Band>> {
    a.iter()
        .map(|b| {
            let s = b.clone().into_string().map_err(|t| {
                rt(format!("bands must be strings like \"nm510\", not {t}"))
            })?;
            s.parse::<Band>()
                .map_err(|_| rt(format!("unknown band '{s}'")))
        })
        .collect()
}

pub fn small_int(d: i64, what: &str) -> RResult<u8> {
    u8::try_from(d).map_err(|_| rt(format!("{what} = {d} out of range")))
}

fn register_api(engine: &mut Engine, ctx: &Arc<ScriptCtx>) {
    // ---- types and namespaces ----
    engine.register_type_with_name::<NsHandle>("Namespace");
    engine.register_type_with_name::<StateHandle>("State");
    engine.register_type_with_name::<EventSpec>("Event");
    engine.register_indexer_get_set(ns_get, ns_set);
    engine.register_indexer_get_set(state_get, state_set);

    let c = ctx.clone();
    #[allow(deprecated)] // `on_var` is "volatile", not deprecated (pinned rhai).
    engine.on_var(move |name, index, ectx| {
        if index > 0 {
            return Ok(None); // a local already resolved to a scope slot
        }
        let kind = match name {
            "state" => Some(Kind::Session),
            "persist" => Some(Kind::Persist),
            _ => None,
        };
        if kind.is_none() && !c.namespaces.contains(name) {
            return Ok(None);
        }
        if ectx.scope().contains(name) {
            return Ok(None); // shadowed by a local / top-level constant
        }
        let h = if let Some(kind) = kind {
            Dynamic::from(StateHandle(c.clone(), kind))
        } else {
            Dynamic::from(NsHandle {
                ns: name.into(),
                ctx: c.clone(),
            })
        };
        Ok(Some(h.into_shared()))
    });

    let c = ctx.clone();
    engine.on_progress(move |ops| c.progress(ops));
    let c = ctx.clone();
    engine.on_print(move |s| c.log("info", s));
    let c = ctx.clone();
    engine.on_debug(move |s, _, pos| c.log("info", &format!("{s} ({pos})")));

    // ---- declarations ----
    let c = ctx.clone();
    engine.register_fn("export", move |name: &str, meta: Map| {
        declare_var(&c, name, &meta)
    });
    let c = ctx.clone();
    engine.register_fn("own", move |list: Array| -> RResult<()> {
        c.check_stop()?;
        if !c.is_loading() {
            return Err(rt("own() is only allowed at the top level"));
        }
        let mut d = lock(&c.decl);
        for x in list {
            let ns = x
                .into_string()
                .map_err(|t| rt(format!("own([...]) takes names, not {t}")))?;
            if let Some((script, _)) = ns.split_once('.') {
                // A variable of another script (that it can be owned is
                // checked once all scripts are loaded).
                if script == DEVICE_NAMESPACE || script == c.name || VarName::new(&ns).is_err() {
                    return Err(rt(format!("own(): '{ns}' is not a variable of another script")));
                }
            } else if !RAW_RESOURCES.iter().any(|(n, _)| *n == ns) {
                return Err(rt(format!("own(): '{ns}' is not a raw resource namespace")));
            }
            if !d.owns.contains(&ns) {
                d.owns.push(ns);
            }
        }
        Ok(())
    });
    let c = ctx.clone();
    engine.register_fn("needs", move |list: Array| -> RResult<()> {
        c.check_stop()?;
        if !c.is_loading() {
            return Err(rt("needs() is only allowed at the top level"));
        }
        let mut d = lock(&c.decl);
        for x in list {
            let n = x
                .into_string()
                .map_err(|t| rt(format!("needs([...]) takes script names, not {t}")))?;
            if !is_identifier(&n) {
                return Err(rt(format!("needs(): '{n}' is not a script name")));
            }
            if n == c.name {
                return Err(rt("needs(): a script cannot need itself"));
            }
            if !d.needs.contains(&n) {
                d.needs.push(n);
            }
        }
        Ok(())
    });
    let c = ctx.clone();
    engine.register_fn("describe", move |m: Map| -> RResult<()> {
        c.check_stop()?;
        if !c.is_loading() {
            return Err(rt("describe() is only allowed at the top level"));
        }
        let mut d = lock(&c.decl);
        for (k, v) in &m {
            match k.as_str() {
                "title" | "description" => {
                    if !v.is_string() {
                        return Err(rt(format!("describe(): '{k}' must be a string")));
                    }
                    let s = v.clone().into_string().unwrap_or_default();
                    if k == "title" { d.title = Some(s) } else { d.description = Some(s) }
                }
                "standard" => {
                    d.standard = v
                        .as_bool()
                        .map_err(|_| rt("describe(): 'standard' must be a bool"))?;
                }
                other => return Err(rt(format!("describe(): unknown key '{other}'"))),
            }
        }
        Ok(())
    });
    let c = ctx.clone();
    engine.register_fn("every", move |p: Dynamic| -> RResult<EventSpec> {
        c.check_stop()?;
        let min = c.env.limits.min_period_s;
        match num(&p) {
            Some(x) if x.is_finite() && x >= min => Ok(EventSpec::Every { period: x, clear_events: false }),
            _ => Err(rt(format!("every(p): p must be a number ≥ {min}, got {p}"))),
        }
    });
    let c = ctx.clone();
    engine.register_fn("after", move |d: Dynamic| -> RResult<EventSpec> {
        c.check_stop()?;
        match num(&d) {
            Some(x) if x.is_finite() && x >= 0.0 => Ok(EventSpec::After(x)),
            _ => Err(rt(format!("after(d): d must be a number ≥ 0, got {d}"))),
        }
    });
    engine.register_type_with_name::<Lifecycle>("Lifecycle");
    engine.register_fn("lifecycle", |k: Lifecycle| -> EventSpec { EventSpec::Lifecycle(k) });
    let c = ctx.clone();
    engine.register_fn("event", move |full: &str| -> RResult<EventSpec> {
        c.check_stop()?;
        match full.split_once('.') {
            Some((src, name)) if is_identifier(src) && is_identifier(name) => {
                Ok(EventSpec::Event(full.to_string()))
            }
            _ => Err(rt(format!(
                "event(\"{full}\"): the full name \"<script>.<name>\" is expected"
            ))),
        }
    });
    let c = ctx.clone();
    engine.register_fn("updated", move |full: &str| -> RResult<EventSpec> {
        c.check_stop()?;
        match VarName::new(full) {
            Ok(_) => Ok(EventSpec::Event(updated_event(full))),
            Err(_) => Err(rt(format!(
                "updated(\"{full}\"): the full name of a variable is expected"
            ))),
        }
    });
    // ---- declared events and conditions (docs/controlscripts.md, "Events" and "Conditions") ----
    fn declare(c: &ScriptCtx, what: &str, name: &str, condition: bool) -> RResult<()> {
        c.check_stop()?;
        if !c.is_loading() {
            return Err(rt(format!("{what}() is only allowed at the top level")));
        }
        if !is_identifier(name) || RESERVED_EVENTS.contains(&name) {
            return Err(rt(format!("{what}(): '{name}' is not a valid event name")));
        }
        let mut d = lock(&c.decl);
        if d.conditions.iter().any(|n| n == name) || d.declared_events.iter().any(|n| n == name) {
            return Err(rt(format!("{what}(\"{name}\"): '{name}' is declared twice")));
        }
        let full = format!("{}.{name}", c.name);
        if d.vars.iter().any(|v| v.kind == VarKind::Event && v.name.as_str() == full) {
            return Err(rt(format!("{what}(\"{name}\"): '{full}' is an exported event already")));
        }
        if condition {
            d.conditions.push(name.to_string());
        } else {
            d.declared_events.push(name.to_string());
        }
        Ok(())
    }
    let c = ctx.clone();
    engine.register_fn("declare_event", move |name: &str| declare(&c, "declare_event", name, false));
    let c = ctx.clone();
    engine.register_fn("declare_condition", move |name: &str| declare(&c, "declare_condition", name, true));
    let c = ctx.clone();
    engine.register_fn("released", move |name: &str| -> RResult<EventSpec> {
        c.check_stop()?;
        if !is_identifier(name) {
            return Err(rt(format!(
                "released(\"{name}\"): the short name of a condition of this script is expected"
            )));
        }
        Ok(EventSpec::Event(released_event(&format!("{}.{name}", c.name))))
    });
    let c = ctx.clone();
    engine.register_fn("expired", move |full: &str| -> RResult<EventSpec> {
        c.check_stop()?;
        match VarName::new(full) {
            Ok(_) => Ok(EventSpec::Event(expired_event(full))),
            Err(_) => Err(rt(format!(
                "expired(\"{full}\"): the full name of a condition is expected"
            ))),
        }
    });
    let c = ctx.clone();
    engine.register_fn("hold", move |full: &str, secs: Dynamic| -> RResult<()> {
        c.runtime_call("hold")?;
        let s = num(&secs)
            .filter(|s| s.is_finite() && *s > 0.0 && *s <= MAX_EMIT_DELAY_S)
            .ok_or_else(|| rt(format!("hold: seconds must be a number in (0, 86400], got {secs}")))?;
        let mut r = lock(&c.run);
        if !r.holdable.contains(full) {
            return Err(rt(format!(
                "hold(\"{full}\"): only possible in a handler of that condition (by its full name), \
                 or while holding it already"
            )));
        }
        r.pending_holds.push((full.to_string(), Some(s)));
        Ok(())
    });
    let c = ctx.clone();
    engine.register_fn("is_held", move |name: &str| -> RResult<bool> {
        c.runtime_call("is_held")?;
        if !lock(&c.decl).conditions.iter().any(|n| n == name) {
            return Err(rt(format!("is_held(\"{name}\"): there is no such declare_condition(..) in this script")));
        }
        Ok(lock(&c.run).held.contains(&format!("{}.{name}", c.name)))
    });
    let c = ctx.clone();
    engine.register_fn("release", move |full: &str| -> RResult<()> {
        c.runtime_call("release")?;
        lock(&c.run).pending_holds.push((full.to_string(), None));
        Ok(())
    });
    fn emit(c: &ScriptCtx, what: &str, d: f64, name: &str, args: &[Dynamic]) -> RResult<()> {
        c.runtime_call(what)?;
        if !is_identifier(name) {
            return Err(rt(format!(
                "{what}: event name '{name}' must match [a-z][a-z0-9_]{{0,31}}"
            )));
        }
        if RESERVED_EVENTS.contains(&name) {
            return Err(rt(format!("{what}: '{name}' is reserved for the runtime")));
        }
        {
            let decl = lock(&c.decl);
            if !decl.declared_events.iter().any(|n| n == name) && !decl.conditions.iter().any(|n| n == name) {
                return Err(rt(format!(
                    "{what}: '{name}' is not declared: declare_event(\"{name}\") or declare_condition(\"{name}\") at the top level"
                )));
            }
        }
        if !(d.is_finite() && (0.0..=MAX_EMIT_DELAY_S).contains(&d)) {
            return Err(rt(format!(
                "emit_after(d, ..): d must be in [0, {MAX_EMIT_DELAY_S}], got {d}"
            )));
        }
        let args = event_args(what, args)?;
        let mut r = lock(&c.run);
        if r.pending_emits.len() >= MAX_EMITS_PER_RUN {
            return Err(rt(format!("more than {MAX_EMITS_PER_RUN} events emitted in one run")));
        }
        r.pending_emits.push(Later { name: format!("{}.{name}", c.name), delay_s: d, args });
        Ok(())
    }
    fn emit_now(c: &ScriptCtx, name: &str, args: Vec<Dynamic>) -> RResult<()> {
        emit(c, "emit", 0.0, name, &args)
    }
    register_variadic!(engine, ctx, "emit", emit_now, (name: &str));

    fn emit_after(c: &ScriptCtx, d: Dynamic, name: &str, args: Vec<Dynamic>) -> RResult<()> {
        let x = num(&d).ok_or_else(|| rt(format!("emit_after(d, ..): d must be a number, got {d}")))?;
        emit(c, "emit_after", x, name, &args)
    }

    // ---- timed actions (HAL-timed; docs/controlscripts.md, "Timed actions") ----
    fn action(
        c: &ScriptCtx,
        what: &str,
        ns: &str,
        level: Option<Dynamic>,
        secs: Dynamic,
        opts: Option<Map>,
    ) -> RResult<()> {
        use chibio_api::hal::TimedAction;
        use chibio_api::ids::{Direction, PumpId};
        c.runtime_call(what)?;
        c.hw()?;
        let pump = what == "pump_run";
        let target: Option<TimedAction> = if pump {
            match ns {
                "pump1" => Some(PumpId::P1),
                "pump2" => Some(PumpId::P2),
                "pump3" => Some(PumpId::P3),
                "pump4" => Some(PumpId::P4),
                _ => None,
            }
            .map(|p| TimedAction::Pump { pump: p, direction: Direction::Forward })
        } else {
            let o: Option<Output> = match ns {
                "uv" => Some(Output::Uv),
                "laser" => Some(Output::Laser650),
                _ => ns
                    .strip_prefix("led_")
                    .filter(|l| l.len() == 1 && ("a"..="i").contains(l))
                    .and_then(|l| format!("LED{}", l.to_ascii_uppercase()).parse().ok()),
            };
            o.map(|o| TimedAction::Pulse { output: o, level: 0.0 })
        };
        let Some(mut act) = target else {
            let ok = if pump { "pump1..pump4" } else { "led_a..led_i, uv or laser" };
            return Err(rt(format!("{what}: '{ns}' is not a timed resource ({ok})")));
        };
        if c.env.vars.owner_of(ns) != Some(c.owner.clone()) {
            return Err(rt(format!("{what}: '{ns}' is not owned by this script (own([\"{ns}\"]))")));
        }
        let var = if pump { format!("hw.{ns}.dir") } else { format!("hw.{ns}.level") };
        let cur = match pending_write(c, &var) {
            Some(v) => v,
            None => c.env.vars.get(&var).map_err(|e| rt(var_error(&e)))?,
        };
        if cur.as_f64().is_some_and(|x| x != 0.0) {
            return Err(rt(format!(
                "{what}: {var} must be 0 (it and a timed action would fight over {ns})"
            )));
        }
        let d = num(&secs)
            .filter(|d| d.is_finite() && (*d > 0.0 || pump && *d == 0.0) && *d <= MAX_EMIT_DELAY_S)
            .ok_or_else(|| {
                let from = if pump { "[0" } else { "(0" };
                rt(format!("{what}: seconds must be a number in {from}, 86400], got {secs}"))
            })?;
        if let (TimedAction::Pulse { level: l, .. }, Some(v)) = (&mut act, &level) {
            *l = num(v)
                .filter(|x| x.is_finite() && *x > 0.0 && *x <= 1.0)
                .ok_or_else(|| rt(format!("pulse: level must be in (0, 1], got {v}")))?;
        }
        let (mut done, mut args) = (None, None);
        for (k, v) in opts.unwrap_or_default() {
            match (k.as_str(), &mut act) {
                ("dir", TimedAction::Pump { direction, .. }) => {
                    *direction = match num(&v) {
                        Some(1.0) => Direction::Forward,
                        Some(-1.0) => Direction::Reverse,
                        _ => return Err(rt(format!("pump_run: dir must be 1 or -1, got {v}"))),
                    }
                }
                ("done", _) => {
                    let n = v.clone().into_string().map_err(|_| rt(format!("{what}: done must be a string")))?;
                    if !is_identifier(&n) || RESERVED_EVENTS.contains(&n.as_str()) {
                        return Err(rt(format!("{what}: '{n}' is not a valid event name")));
                    }
                    if lock(&c.decl).conditions.contains(&n) {
                        return Err(rt(format!("{what}: done: '{n}' is a condition, it must be emitted")));
                    }
                    if !lock(&c.decl).declared_events.contains(&n) {
                        return Err(rt(format!(
                            "{what}: done: '{n}' is not declared: declare_event(\"{n}\") at the top level"
                        )));
                    }
                    done = Some(n);
                }
                ("args", _) => {
                    let a = v
                        .try_cast::<Array>()
                        .ok_or_else(|| rt(format!("{what}: args must be an array")))?;
                    args = Some(event_args(what, &a)?);
                }
                _ => return Err(rt(format!("{what}: unknown option '{k}'"))),
            }
        }
        if args.is_some() && done.is_none() {
            return Err(rt(format!("{what}: args go with the event done: \"..\"")));
        }
        let mut r = lock(&c.run);
        if r.pending_actions.len() + r.pending_emits.len() >= MAX_EMITS_PER_RUN {
            return Err(rt(format!("more than {MAX_EMITS_PER_RUN} events / actions in one run")));
        }
        r.pending_actions.push(ActionReq {
            ns: ns.to_string(),
            action: act,
            duration: Duration::from_secs_f64(d),
            done,
            args: args.unwrap_or_default(),
        });
        Ok(())
    }
    let c = ctx.clone();
    engine.register_fn("pump_run", move |ns: &str, s: Dynamic| action(&c, "pump_run", ns, None, s, None));
    let c = ctx.clone();
    engine.register_fn("pump_run", move |ns: &str, s: Dynamic, o: Map| {
        action(&c, "pump_run", ns, None, s, Some(o))
    });
    let c = ctx.clone();
    engine.register_fn("pulse", move |ns: &str, l: Dynamic, s: Dynamic| {
        action(&c, "pulse", ns, Some(l), s, None)
    });
    let c = ctx.clone();
    engine.register_fn("pulse", move |ns: &str, l: Dynamic, s: Dynamic, o: Map| {
        action(&c, "pulse", ns, Some(l), s, Some(o))
    });
    register_variadic!(engine, ctx, "emit_after", emit_after, (secs: Dynamic, name: &str));
    fn on(c: &ScriptCtx, mut ev: EventSpec, handler: &str, mut args: Vec<Dynamic>) -> RResult<()> {
        c.check_stop()?;
        if c.is_loading() {
            if let EventSpec::Every { clear_events, .. } = &mut ev {
                if let Some(o) = args.pop() {
                    let o = o.try_cast::<Map>().ok_or_else(|| rt("on(every(..)): the options must be a map"))?;
                    for (k, v) in o {
                        if k != "clear_events" {
                            return Err(rt(format!("on(every(..)): unknown option '{k}'")));
                        }
                        *clear_events = v
                            .as_bool()
                            .map_err(|_| rt("on(every(..)): 'clear_events' must be a bool"))?;
                    }
                }
            }
            if !args.is_empty() {
                return Err(rt("on(..) with arguments is only allowed in a handler"));
            }
            if let EventSpec::After(_) = ev {
                // A one-shot at the top level would be re-armed or lost at
                // a restart: a sequence starts in `lifecycle(started)`.
                return Err(rt(format!(
                    "on(after(..), \"{handler}\") is not allowed at the top level (only in a handler): \
                     start a sequence in on(lifecycle(started), ..)"
                )));
            }
            let mut d = lock(&c.decl);
            if let EventSpec::Lifecycle(k) = ev {
                if d.events.iter().any(|(e, _)| *e == ev) {
                    return Err(rt(format!("on(lifecycle({}), ..) is declared twice", k.name())));
                }
            }
            d.events.push((ev, handler.to_string()));
            return Ok(());
        }
        if c.in_check() {
            return Err(rt("on(..) is not allowed in lifecycle(check)"));
        }
        match ev {
            EventSpec::Lifecycle(_) => Err(rt("on(lifecycle(..), ..) is only allowed at the top level")),
            EventSpec::Every { .. } => Err(rt("on(every(..)) is only allowed at the top level")),
            EventSpec::Event(_) => Err(rt("on(event(..)) is only allowed at the top level")),
            EventSpec::After(d) => {
                if !c.has_handler(handler) {
                    return Err(rt(format!(
                        "on(after(..), \"{handler}\"): no function {handler}(info, ..)"
                    )));
                }
                // Its last run becomes a key (`run/last_run/<script>/<handler>`).
                chibio_api::stream::keys::check(&chibio_api::stream::keys::run_last_run(&c.name, handler))
                    .map_err(|e| rt(format!("on(after(..), \"{handler}\"): {e}")))?;
                let args = event_args("on(after(..))", &args)?;
                lock(&c.run).pending_after.push(Later { name: handler.to_string(), delay_s: d, args });
                Ok(())
            }
        }
    }
    register_variadic!(engine, ctx, "on", on, (event: EventSpec, handler: &str));

    // ---- logging (also allowed at the top level) ----
    for (f, level) in [("log", "info"), ("log_warn", "warn"), ("log_error", "error")] {
        let c = ctx.clone();
        engine.register_fn(f, move |msg: Dynamic| -> RResult<()> {
            c.check_stop()?;
            c.log(level, &msg.to_string());
            Ok(())
        });
    }

    // ---- time ----
    // There is no `sleep`: a handler that must wait ends and continues in
    // another handler (`on(after(s), "next")`). Rhai's core package has a
    // `sleep` (a real thread sleep) with exact `f64` / `i64` signatures; these
    // replace it with an error.
    fn no_sleep(c: &ScriptCtx) -> RResult<()> {
        c.check_stop()?;
        Err(rt(
            "sleep() is not available: end the handler and continue with \
             on(after(s), \"next_handler\") (state carries the data)",
        ))
    }
    let c = ctx.clone();
    engine.register_fn("sleep", move |_s: f64| no_sleep(&c));
    let c = ctx.clone();
    engine.register_fn("sleep", move |_s: i64| no_sleep(&c));
    let c = ctx.clone();
    engine.register_fn("now", move || -> RResult<f64> {
        c.runtime_call("now")?;
        Ok(lock(&c.run).exp_now)
    });
    let c = ctx.clone();
    engine.register_fn("deactivate", move || -> RResult<()> {
        c.runtime_call("deactivate")?;
        // Takes effect when the run commits (its `state` first).
        lock(&c.run).deactivate = true;
        Ok(())
    });
    engine.register_fn("clamp", |x: Dynamic, lo: Dynamic, hi: Dynamic| -> RResult<f64> {
        match (num(&x), num(&lo), num(&hi)) {
            (Some(x), Some(lo), Some(hi)) if lo <= hi => Ok(x.clamp(lo, hi)),
            _ => Err(rt(format!("clamp({x}, {lo}, {hi}): numbers with lo ≤ hi expected"))),
        }
    });

    // ---- measurements (docs/controlscripts.md, "Measurements") ----
    fn measure(c: &ScriptCtx, request: Map, handler: &str) -> RResult<()> {
        c.runtime_call("measure")?;
        c.hw()?;
        if !c.has_fn(handler, 2) {
            return Err(rt(format!(
                "measure(.., \"{handler}\"): no function {handler}(info, result)"
            )));
        }
        let req = Request::parse(request, handler)?;
        let mut r = lock(&c.run);
        let n = r.pending_measurements.len() + r.pending_actions.len() + r.pending_emits.len();
        if n >= MAX_EMITS_PER_RUN {
            return Err(rt(format!("more than {MAX_EMITS_PER_RUN} events / actions in one run")));
        }
        r.pending_measurements.push(req);
        Ok(())
    }
    let c = ctx.clone();
    engine.register_fn("measure", move |r: Map, h: &str| measure(&c, r, h));
}

/// The bounds of a script's keys (proposal 4.2) at load: each declared
/// field's key and default, each `every` timer's and declared handler's
/// keys, and at most [`MAX_KEYS_PER_SCRIPT`](chibio_api::limits::MAX_KEYS_PER_SCRIPT)
/// of them (fields, timers, last runs).
fn check_keys(name: &str, decl: &Declarations, state: &crate::state::StateStore) -> Result<(), ScriptError> {
    use chibio_api::stream::keys;
    let fail = |e: chibio_api::limits::BoundError, what: &str| ScriptError::plain(format!("{what}: {e}"));
    let fields = state.fields();
    for f in &fields {
        keys::check(&keys::script(name, f)).map_err(|e| fail(e, &format!("the field {f}")))?;
    }
    state.check_fields().map_err(ScriptError::plain)?;
    let mut timers = 0;
    let mut handlers = BTreeSet::new();
    for (spec, h) in &decl.events {
        match spec {
            EventSpec::Every { .. } => {
                keys::check(&keys::run_timer(name, h)).map_err(|e| fail(e, &format!("on(every(..), \"{h}\")")))?;
                timers += 1;
            }
            EventSpec::After(_) => {}
            EventSpec::Event(_) | EventSpec::Lifecycle(_) => continue,
        }
        keys::check(&keys::run_last_run(name, h)).map_err(|e| fail(e, &format!("handler {h}")))?;
        handlers.insert(h.as_str());
    }
    let n = fields.len() + timers + handlers.len();
    let max = chibio_api::limits::MAX_KEYS_PER_SCRIPT;
    if n > max {
        return Err(ScriptError::plain(format!(
            "the script has {n} keys (fields, timers and handlers' last runs), at most {max} allowed"
        )));
    }
    Ok(())
}

/// Words Rhai reserves for future use that scripts may use as names.
const FREED_WORDS: &[&str] = &[
    "default", "go", "goto", "use", "case", "async", "await", "yield", "public", "protected",
    "package", "super", "var", "spawn", "thread", "sync", "shared", "static", "new", "match",
    "with", "module", "void", "null", "nil",
];

fn build_engine(ctx: &Arc<ScriptCtx>) -> Engine {
    let mut engine = Engine::new_raw();
    for m in packages() {
        engine.register_global_module(m.clone());
    }
    // No file access: `import` resolves nothing; no `eval`.
    engine.set_module_resolver(rhai::module_resolvers::DummyModuleResolver::new());
    engine.disable_symbol("eval");
    // `export` is a Rhai keyword and `default` (also `go`, `match`, …) are
    // reserved for future use; the script API needs them as plain names
    // (`export(name, #{ default: … })`). Modules are disabled, so map them
    // to identifiers in the tokenizer (needs rhai's `internals` feature).
    #[allow(deprecated)] // "volatile", not deprecated (pinned rhai).
    engine.on_parse_token(|token, _, _| match token {
        rhai::Token::Export => rhai::Token::Identifier(Box::new("export".into())),
        rhai::Token::Reserved(s) if FREED_WORDS.contains(&s.as_str()) => {
            rhai::Token::Identifier(s)
        }
        t => t,
    });
    let lim = &ctx.env.limits;
    engine.set_max_operations(0); // counted by the progress callback
    engine.set_max_call_levels(lim.max_call_depth);
    // (Rhai's release defaults; a debug build's are half of these.)
    engine.set_max_expr_depths(64, 32);
    engine.set_max_string_size(lim.max_string_len);
    engine.set_max_array_size(lim.max_collection_len);
    engine.set_max_map_size(lim.max_collection_len);
    register_api(&mut engine, ctx);
    if let Some(extend) = ctx.env.extend {
        extend(&mut engine, ctx);
    }
    // `on(lifecycle(check), "handler")`: the bare words `check`, `enabled`
    // and `started`.
    let mut m = Module::new();
    for k in [Lifecycle::Check, Lifecycle::Enabled, Lifecycle::Started] {
        m.set_var(k.name(), k);
    }
    engine.register_global_module(m.into());
    engine
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A script error: message and source position.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptError {
    pub message: String,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

impl std::fmt::Display for ScriptError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match (self.line, self.column) {
            (Some(l), Some(c)) => write!(f, "{} (line {l}, column {c})", self.message),
            (Some(l), None) => write!(f, "{} (line {l})", self.message),
            _ => f.write_str(&self.message),
        }
    }
}

impl ScriptError {
    pub fn plain(message: impl Into<String>) -> Self {
        ScriptError {
            message: message.into(),
            line: None,
            column: None,
        }
    }

    pub fn from_rhai(e: &EvalAltResult) -> Self {
        let mut e = e;
        let mut pos = e.position();
        let mut in_fn: Option<String> = None;
        while let EvalAltResult::ErrorInFunctionCall(name, _, inner, p) = e {
            if in_fn.is_none() && !name.starts_with("get$") && !name.starts_with("set$") {
                in_fn = Some(name.clone());
            }
            if !p.is_none() {
                pos = *p;
            }
            e = inner;
            if !e.position().is_none() {
                pos = e.position();
            }
        }
        let message = match e {
            EvalAltResult::ErrorRuntime(d, _) | EvalAltResult::ErrorTerminated(d, _) => {
                d.to_string()
            }
            other => {
                let mut s = other.to_string();
                if let Some(i) = s.rfind(" (line ") {
                    s.truncate(i);
                }
                s
            }
        };
        ScriptError {
            message,
            line: pos.line().map(|l| l as u32),
            column: pos.position().map(|c| c as u32),
        }
    }

    pub fn from_panic(p: Box<dyn std::any::Any + Send>) -> Self {
        let msg = panic_message(p);
        ScriptError::plain(format!("internal error (panic in a native function): {msg}"))
    }
}

/// What a caught panic says.
pub fn panic_message(p: Box<dyn std::any::Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// A loaded script, ready to run handlers.
pub struct Compiled {
    pub ctx: Arc<ScriptCtx>,
    pub engine: Engine,
    /// `const NAME = NAME;` for every constant, plus all functions.
    pub run_ast: AST,
    /// The top-level constants.
    pub scope: Scope<'static>,
    pub decl: Declarations,
}

impl Compiled {
    /// Calls a handler. Panics are caught.
    pub fn call(&mut self, handler: &str, args: Vec<Dynamic>) -> Result<(), ScriptError> {
        let opts = rhai::CallFnOptions::new()
            .eval_ast(true)
            .rewind_scope(true);
        let (engine, scope, ast) = (&self.engine, &mut self.scope, &self.run_ast);
        match catch_unwind(AssertUnwindSafe(|| {
            engine.call_fn_with_options::<Dynamic>(opts, scope, ast, handler, args)
        })) {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(ScriptError::from_rhai(&e)),
            Err(p) => Err(ScriptError::from_panic(p)),
        }
    }
}

/// Loads (compiles and runs the top level of) script `name`.
/// `namespaces` are the names the resolver turns into device namespaces.
pub fn load(
    name: &str,
    source: &str,
    env: &Arc<ScriptEnv>,
    namespaces: &Arc<HashSet<String>>,
) -> Result<Compiled, ScriptError> {
    if !chibio_api::data::is_valid_script_name(name) {
        return Err(ScriptError::plain(format!(
            "invalid script name '{name}' (must match [a-z][a-z0-9_]{{0,31}} and not be a reserved namespace)"
        )));
    }
    let ctx = Arc::new(ScriptCtx::new(name, env.clone(), namespaces.clone()));
    let mut engine = build_engine(&ctx);
    let ast = engine.compile(source).map_err(|e| {
        let p = e.position();
        ScriptError {
            message: format!("syntax error: {}", e.err_type()),
            line: p.line().map(|l| l as u32),
            column: p.position().map(|c| c as u32),
        }
    })?;
    {
        let mut fns = lock(&ctx.fns);
        for f in ast.iter_functions() {
            fns.entry(f.name.to_string()).or_default().push(f.params.len());
        }
    }
    let mut scope = Scope::new();
    ctx.begin_run("<top level>", 0.0);
    match catch_unwind(AssertUnwindSafe(|| engine.run_ast_with_scope(&mut scope, &ast))) {
        Ok(Ok(())) => {}
        Ok(Err(e)) => return Err(ScriptError::from_rhai(&e)),
        Err(p) => return Err(ScriptError::from_panic(p)),
    }
    let lets: Vec<String> = scope
        .iter_raw()
        .filter(|(_, is_const, _)| !is_const)
        .map(|(n, _, _)| n.to_string())
        .collect();
    if !lets.is_empty() {
        return Err(ScriptError::plain(format!(
            "top-level `let` is not allowed ({}): values there would not persist; \
             use `state.x = …` or `const`",
            lets.join(", ")
        )));
    }
    let decl = lock(&ctx.decl).clone();
    for (_, h) in &decl.events {
        if !ctx.has_handler(h) {
            let msg = if lock(&ctx.fns).contains_key(h) {
                format!("handler '{h}' must take the parameter info (and at most {MAX_ARGS} more)")
            } else {
                format!("handler '{h}' named in on(..) does not exist")
            };
            return Err(ScriptError::plain(msg));
        }
    }
    // Every condition has a handler for its release, and vice versa.
    let handled = |e: &str| decl.events.iter().any(|(s, _)| matches!(s, EventSpec::Event(n) if n == e));
    let mut known = Vec::new();
    for n in &decl.conditions {
        let e = released_event(&format!("{name}.{n}"));
        if !handled(&e) {
            return Err(ScriptError::plain(format!(
                "declare_condition(\"{n}\") has no handler: on(released(\"{n}\"), ..) is missing"
            )));
        }
        known.push(e);
    }
    for (s, h) in &decl.events {
        if let EventSpec::Event(n) = s {
            if n.ends_with(":released") && !known.contains(n) {
                return Err(ScriptError::plain(format!(
                    "on(released(..), \"{h}\"): there is no such declare_condition(..) in this script"
                )));
            }
        }
    }
    if decl.owns.iter().any(|n| n == "led_v") {
        for need in ["led_b", "led_i"] {
            if !decl.owns.iter().any(|n| n == need) {
                return Err(ScriptError::plain(format!(
                    "owning 'led_v' requires owning '{need}' as well"
                )));
            }
        }
    }
    // Constants: global module (helpers) + re-declaration per call (global::).
    let mut consts = Module::new();
    let mut src = String::new();
    for (n, _, v) in scope.iter_raw() {
        consts.set_var(n, v.clone());
        src.push_str(&format!("const {n} = {n};\n"));
    }
    engine.register_global_module(consts.into());
    let cast = engine
        .compile(&src)
        .map_err(|e| ScriptError::plain(format!("internal error compiling constants: {e}")))?;
    let run_ast = cast.merge(&ast.clone_functions_only());
    check_keys(name, &decl, &lock(&ctx.state))?;
    lock(&ctx.state).finish_loading();
    ctx.loading.store(false, Ordering::SeqCst);
    Ok(Compiled {
        ctx,
        engine,
        run_ast,
        scope,
        decl,
    })
}
