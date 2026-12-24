//! [`ScriptHost`]: the scripts of one reactor in the experiment, their
//! threads and the deadline monitor (docs/design.md, "The script runtime";
//! docs/controlscripts.md).
//!
//! `start` loads every script as **inactive** (slots with their `state`, no
//! ownership); [`activate`](ScriptHost::activate) /
//! [`deactivate`](ScriptHost::deactivate) switch scripts on and off one by
//! one. Only an active script owns resources, runs handlers and receives
//! events.
//!
//! **Every loaded script has a thread** from `start` until `stop`, active
//! or not (docs/datasink.md 2): it owns the script's keys and sends them
//! through its own sink ([`outlet`](super::outlet)), one report per step
//! (a handler run, a wake by a write of another thread). An inactive
//! script's thread runs no handlers; activation sets a flag and wakes it.
//! The script monitor owns `status/stalled/<s>`.
//!
//! Lifecycle events (docs/controlscripts.md, "Lifecycle events"): a
//! switch-on runs `lifecycle("check")` (read-only, on the caller's thread),
//! then `lifecycle("enabled")` on the script thread (the caller waits for
//! it: an error refuses the switch-on), then `lifecycle("started")`; a resume
//! runs only `started`. `started` runs before anything else of the script,
//! once the runtime is not paused.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use chibio_api::control::{
    ControlError, ControlResult, HandlerRun, ScriptErrorInfo, ScriptState, ScriptStatus,
};
use chibio_api::data::{TimerState, events};
use chibio_api::stream::{Entry, KeyKind, Meta, PlainValue, keys};
use chibio_api::vars::{Owner, Value, VarKind, VarMeta, VarName};
use crate::store::{reset_when_off, StoreEvent, Writer};
use chibio_clock::Signal;
use rhai::{Dynamic, Map};

use chibio_script::engine::{
    Compiled, Declarations, EventSpec, Lifecycle, Namespaces, ScriptCtx, ScriptError, load, namespaces,
    panic_message, updated_event, var_error,
};
use chibio_script::inspect::{ScriptInfo, inspect, script_err, sha256_hex};
use chibio_script::convert::json_to_dynamic;
use super::conditions;
use super::timers::{EPS, Emitted, Fire, Timers};
use super::outlet::{LoopTimers, Outlet, open_sink, stamp_of};
use super::{Env, EventKind, RuntimeEnv};

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// Lock order of this module (docs/design.md, "Lock order"):
//
//     ScriptHost.op < ScriptHost.inner < Slot.status < Slot.timers
//                   < { ctx.state, Timeline.base < clock }
//
// `status` may be held while taking `timers`, never the reverse. `timers` may
// be held while taking `ctx.state` (a handler's commit and its `after` timers,
// and `snapshot`, are one critical section) and `Timeline.base` (so a time
// shift can hold every `timers` lock). `Slot.phase` is taken alone. Script and
// monitor threads never take `op` or `inner`.

/// Saved runtime state: what a checkpoint holds for the scripts, and what
/// [`ScriptHost::start`] restores.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RestoreData {
    /// Committed `state` per script.
    pub states: BTreeMap<String, serde_json::Map<String, serde_json::Value>>,
    /// The `every` timers per script (experiment time). Pending one-shots
    /// and queued events are memory only (design.md 6.3): saved ones are
    /// ignored.
    pub timers: BTreeMap<String, Vec<TimerState>>,
    /// The active set: re-activated by `start` without `lifecycle("check")`
    /// and `lifecycle("enabled")` (only `lifecycle("started")` runs).
    pub active: Vec<String>,
    /// Per script and handler: experiment time of its last run (of inactive
    /// scripts too: `info.first` / `info.dt` survive a re-activation).
    pub last_runs: BTreeMap<String, BTreeMap<String, f64>>,
    /// Variable values to restore (the scripts' variables, desired
    /// outputs), written after ownership is taken. Unknown / invalid ones are
    /// skipped with a warning.
    pub values: BTreeMap<VarName, Value>,
    /// What the variables that a script owns go back to when it is switched off.
    pub saved: BTreeMap<VarName, Value>,
    /// The user's `record` overrides (design.md 7.14), set once the
    /// variables are declared, before the scripts' first reports.
    pub record: BTreeMap<VarName, bool>,
}

/// What [`ScriptHost::set_script_key`] sets.
#[derive(Clone, Copy, Debug)]
pub enum ScriptKey<'a> {
    Field(&'a str, &'a serde_json::Value),
    NextDue(&'a str, f64),
    LastRun(&'a str, f64),
}

/// Options of [`ScriptHost::start`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StartOptions {
    /// Experiment time now (s).
    pub t_exp: f64,
    /// Restore (resume after a restart): state, timers, the active set.
    pub restore: Option<RestoreData>,
    /// Start paused (no handler runs, `lifecycle("enabled")` of a switch-on
    /// excepted) until [`ScriptHost::resume`]: the reactor resumes the host
    /// once the run is set up (and the device is Ready).
    pub paused: bool,
}

struct SlotStatus {
    state: ScriptState,
    last_run: Option<HandlerRun>,
    /// Diagnostic: the last run failed (cleared by the next successful run).
    last_error: Option<ScriptErrorInfo>,
}

/// One script of the current run (shared by host, thread and monitor).
pub(super) struct Slot {
    pub(super) info: ScriptInfo,
    pub(super) ctx: Arc<ScriptCtx>,
    /// Lock order: `status` may be held while taking `timers`, never the
    /// reverse (an AB-BA deadlock froze the reactor process otherwise).
    /// `ctx.state` and `Timeline.base` may be taken while holding it.
    pub(super) timers: Mutex<Timers>,
    status: Mutex<SlotStatus>,
    /// What the script thread is doing, for the monitor's liveness check
    /// Taken alone, never with another lock held.
    phase: Mutex<Phase>,
    /// The script is switched on. Checked by event delivery **under the
    /// target's `timers` lock** (an atomic, so no lock order is involved):
    /// deactivation clears it first, so no event can arrive after it.
    active: AtomicBool,
    /// The switch-on is complete (`lifecycle("enabled")` ran; at once for a
    /// resume): only then does the script's thread report it active, so
    /// a checkpoint never holds a switch-on whose `enabled` did not run.
    switched_on: AtomicBool,
    /// The loaded script. Its thread holds the lock during a handler run;
    /// a switch-on's `lifecycle("check")` takes it on the caller's thread.
    compiled: Mutex<Option<Compiled>>,
    /// The script's thread (from `start` until `stop`).
    thread: Mutex<Option<JoinHandle<()>>>,
    /// The thread ends (`stop`).
    end: AtomicBool,
    /// A switch-on waits for `lifecycle("enabled")`: its result goes here.
    switch_on: Mutex<Option<std::sync::mpsc::Sender<Result<(), ScriptError>>>>,
    /// `lifecycle("started")` is due (after a switch-on or a resume).
    start_pending: AtomicBool,
    /// The script thread's throttle record (design.md 11.6): its pauses,
    /// shown in the status.
    rt: Arc<chibio_cq::rt::Throttle>,
}

/// The script thread's phase, with the monotonic time it began.
#[derive(Clone, Copy, Debug)]
enum Phase {
    /// In a handler run, or between two: must not last longer than
    /// `Limits::stall`.
    Busy(chibio_clock::MonoTime),
    /// Waiting for a timer due at this time (`None`: for an event, a resume
    /// or a stop): must wake within `Limits::stall` after it.
    Waiting(Option<chibio_clock::MonoTime>),
    /// The thread ended.
    Ended,
}


impl Slot {
    fn set_phase(&self, p: Phase, monitor: &Monitor) {
        *lock(&self.phase) = p;
        monitor.sig.raise();
    }
}

/// Marks the phase `Ended` when the script thread exits, also on a panic.
struct EndGuard<'a>(&'a Slot, &'a Monitor);

impl Drop for EndGuard<'_> {
    fn drop(&mut self) {
        self.0.set_phase(Phase::Ended, self.1);
    }
}

impl Slot {
    pub(super) fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    /// Active, and its switch-on complete: what `run/active` says.
    pub(super) fn is_on(&self) -> bool {
        self.is_active() && self.switched_on.load(Ordering::SeqCst)
    }

    fn new(info: ScriptInfo, c: Compiled, timers: Timers) -> Slot {
        Slot {
            rt: chibio_cq::rt::Throttle::new(format!("script:{}", info.name)),
            info,
            ctx: c.ctx.clone(),
            timers: Mutex::new(timers),
            phase: Mutex::new(Phase::Waiting(None)),
            status: Mutex::new(SlotStatus { state: ScriptState::Inactive, last_run: None, last_error: None }),
            active: AtomicBool::new(false),
            switched_on: AtomicBool::new(false),
            compiled: Mutex::new(Some(c)),
            thread: Mutex::new(None),
            end: AtomicBool::new(false),
            switch_on: Mutex::new(None),
            start_pending: AtomicBool::new(false),
        }
    }

    /// The script's status (timers only while active).
    pub(super) fn status(&self) -> ScriptStatus {
        let st = lock(&self.status);
        let timers = if self.is_active() { lock(&self.timers).status() } else { Vec::new() };
        ScriptStatus {
            name: self.info.name.clone(),
            state: st.state.clone(),
            sha256: self.info.sha256.clone(),
            owns: self.info.decl.owns.clone(),
            variables: exports_of(&self.info.decl),
            timers,
            last_run: st.last_run.clone(),
            last_error: st.last_error.clone(),
            rt_throttles: self.rt.throttles(),
        }
    }
}

struct Monitor {
    sig: Signal,
    stop: AtomicBool,
}

/// The slots of the current run as the threads see them: a snapshot is
/// taken where it is needed (each loop of a script thread, each round of
/// the monitor), so a script added while running (`add`) reaches them. A
/// leaf lock, held only to clone the snapshot.
type LiveSlots = Arc<Mutex<Arc<Vec<Arc<Slot>>>>>;

fn snapshot_of(live: &LiveSlots) -> Arc<Vec<Arc<Slot>>> {
    lock(live).clone()
}

#[derive(Default)]
struct Inner {
    loaded: Vec<(ScriptInfo, String)>,
    /// The namespaces of the current run (shared by its scripts).
    ns: Namespaces,
    slots: Arc<Vec<Arc<Slot>>>,
    monitor: Option<(Arc<Monitor>, JoinHandle<()>)>,
    running: bool,
    /// What this host declared in the store, per script namespace.
    declared: HashMap<String, Vec<VarMeta>>,
    /// The completion poller's stop flag and wake signal (with hardware).
    poller: Option<(Arc<AtomicBool>, Signal)>,
}

/// The script runtime of one reactor. See the module docs.
///
/// All methods take `&self`, are quick (except `stop`, which waits for the
/// threads to unwind) and never wait for a handler.
pub struct ScriptHost {
    env: Arc<Env>,
    /// Serialises `start`, `stop`, `activate` and `deactivate` (`stop` joins
    /// threads without holding `inner`): a `start` cannot interleave with a
    /// `stop` in progress, so the stop cannot release the new run's ownership
    /// (owner key = script name).
    op: Mutex<()>,
    inner: Mutex<Inner>,
    /// The slots of the current run, for the store's hook (which must not
    /// take `inner`: variables are written with it held) and for
    /// the script threads (which must not wait for the lifecycle lane). Always set together with
    /// `Inner.slots`.
    live: LiveSlots,
    /// Tests: fail the n-th (0-based) thread spawn of the next `start`.
    #[cfg(test)]
    pub(crate) fail_spawn: Mutex<Option<usize>>,
}

impl ScriptHost {
    pub fn new(env: RuntimeEnv) -> ScriptHost {
        let env = Env::new(env);
        let live: LiveSlots = Arc::default();
        // Every write of a variable is an event (`on(updated(..))`). The
        // hook lives as long as the store: weak references.
        let (e, l) = (Arc::downgrade(&env), Arc::downgrade(&live));
        // A write, an ownership or metadata change of a script's variable
        // wakes the script's thread, which sends the key (docs/datasink.md
        // 2: a non-owner writes only the store).
        env.store.subscribe(Arc::new(move |ev: &StoreEvent| {
            let (Some(env), Some(live)) = (e.upgrade(), l.upgrade()) else { return };
            let all = lock(&live).clone();
            let owner_ns = match ev {
                StoreEvent::Value { name, old, new } if old != new => Some(name.namespace().to_string()),
                StoreEvent::Value { .. } => None,
                StoreEvent::Meta { name } => Some(name.namespace().to_string()),
                StoreEvent::Owner { namespace, .. } => namespace.split_once('.').map(|(s, _)| s.to_string()),
                StoreEvent::Layout => None,
            };
            if let Some(slot) = owner_ns.and_then(|ns| all.iter().find(|s| s.info.name == ns)) {
                slot.ctx.wake.raise();
            }
            let StoreEvent::Value { name, new, .. } = ev else { return };
            if all.iter().any(|s| s.is_active()) {
                let value = serde_json::to_value(new).unwrap_or_default();
                publish(&all, &updated_event(name.as_str()), env.timeline.exp_now(), &[value]);
            }
        }));
        ScriptHost {
            env,
            op: Mutex::new(()),
            inner: Mutex::new(Inner::default()),
            live,
            #[cfg(test)]
            fail_spawn: Mutex::new(None),
        }
    }

    fn spawn_thread(
        &self,
        name: String,
        f: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        #[cfg(test)]
        {
            let mut n = lock(&self.fail_spawn);
            match n.as_mut() {
                Some(0) => {
                    *n = None;
                    return Err(std::io::Error::other("injected spawn failure"));
                }
                Some(k) => *k -= 1,
                None => {}
            }
        }
        // The spawner's log dispatcher: a test captures its runtime's logs.
        std::thread::Builder::new().name(name).spawn(chibio_cq::logging::inherit(f))
    }

    fn compile_all(
        &self,
        scripts: &[(String, String)],
    ) -> ControlResult<(Vec<(ScriptInfo, Compiled)>, Namespaces)> {
        let names: Vec<String> = scripts.iter().map(|(n, _)| n.clone()).collect();
        let ns = namespaces(&names);
        let mut out: Vec<(ScriptInfo, Compiled)> = Vec::new();
        for (name, src) in scripts {
            if out.iter().any(|(i, _)| &i.name == name) {
                return Err(script_err(name, "attached twice"));
            }
            let c = load(name, src, &self.env.script, &ns).map_err(|e| script_err(name, e))?;
            let info = ScriptInfo {
                name: name.clone(),
                sha256: sha256_hex(src),
                decl: c.decl.clone(),
            };
            out.push((info, c));
        }
        let infos: Vec<&ScriptInfo> = out.iter().map(|(i, _)| i).collect();
        self.check_set(&infos, &names)?;
        Ok((out, ns))
    }

    /// The checks of a set of scripts (`names`, their `infos`) that need
    /// the others' declarations.
    fn check_set(&self, infos: &[&ScriptInfo], names: &[String]) -> ControlResult<()> {
        // The variables of `on(updated(..))` must exist.
        for info in infos {
            for (spec, _) in &info.decl.events {
                let EventSpec::Event(e) = spec else { continue };
                let Some(var) = e.strip_suffix(":updated") else { continue };
                let declared = infos
                    .iter()
                    .any(|i| i.decl.vars.iter().any(|v| v.name.as_str() == var));
                let script = names.iter().any(|n| var.split_once('.').is_some_and(|(ns, _)| ns == n));
                let unknown = || matches!(self.env.store.get(var), Err(ControlError::UnknownVariable { .. }));
                if !declared && (script || unknown()) {
                    return Err(script_err(
                        &info.name,
                        format!("on(updated(\"{var}\"), ..): unknown variable '{var}'"),
                    ));
                }
            }
        }
        // So must the variables of other scripts that a script owns.
        for info in infos {
            for var in info.decl.owns.iter().filter(|o| o.contains('.')) {
                let mut vars = infos.iter().flat_map(|i| &i.decl.vars);
                match vars.find(|v| v.name.as_str() == var) {
                    Some(v) if v.kind == VarKind::Bidirectional => {}
                    Some(_) => {
                        return Err(script_err(&info.name, format!("own(): '{var}' is not bidirectional")));
                    }
                    // (A script that it needs is missing: the join reports that.)
                    None if info.decl.needs.iter().any(|n| var.starts_with(&format!("{n}.")) && !names.contains(n)) => {}
                    None => return Err(script_err(&info.name, format!("own(): unknown variable '{var}'"))),
                }
            }
        }
        Ok(())
    }

    /// Loads every script (top level), without side effects. Ownership
    /// conflicts are not checked: they are checked at each activation. `scripts`: `(name, source)`.
    pub fn validate(&self, scripts: &[(String, String)]) -> ControlResult<Vec<ScriptInfo>> {
        Ok(self
            .compile_all(scripts)?
            .0
            .into_iter()
            .map(|(i, _)| i)
            .collect())
    }

    /// Loads one script's top level alone, without side effects, to read its
    /// declarations (the script library, docs/controlscripts.md, "describe, needs and the script library"). `others`:
    /// the names of the other scripts it may refer to.
    pub fn inspect(&self, name: &str, src: &str, others: &[String]) -> ControlResult<ScriptInfo> {
        inspect(&self.env.script, name, src, others)
    }

    /// Validates and keeps the scripts for the next [`start`](Self::start).
    /// Not while running (`InvalidState`). Replaces scripts loaded earlier.
    pub fn load(&self, scripts: &[(String, String)]) -> ControlResult<Vec<ScriptInfo>> {
        let infos = self.validate(scripts)?;
        let mut g = lock(&self.inner);
        if g.running {
            return Err(ControlError::InvalidState {
                message: "scripts cannot be replaced while running".into(),
            });
        }
        g.loaded = infos
            .iter()
            .cloned()
            .zip(scripts.iter().map(|(_, s)| s.clone()))
            .collect();
        g.slots = Arc::default();
        *lock(&self.live) = Arc::default();
        Ok(infos)
    }

    /// The loaded scripts.
    pub fn scripts(&self) -> Vec<ScriptInfo> {
        lock(&self.inner).loaded.iter().map(|(i, _)| i.clone()).collect()
    }

    /// The loaded scripts' sources, by name.
    pub fn sources(&self) -> BTreeMap<String, String> {
        lock(&self.inner).loaded.iter().map(|(i, s)| (i.name.clone(), s.clone())).collect()
    }

    /// Adds a script to the running set (docs/design.md 7.4,
    /// `add_script`): compiled with the run's namespaces (the other scripts
    /// see its namespace from now on, as if it had been there at the
    /// start), checked with the others as at `start` (`on(updated(..))`
    /// and `own()` of unknown variables), its variables declared, and a slot
    /// added, **inactive** (its `state` at the defaults, no thread, no
    /// ownership). Nothing else changes: the other scripts go on. Only
    /// while running (`InvalidState`); a name loaded already is refused
    /// (`Script`). The caller checks the set as at the join first
    /// (`needs`, events).
    pub fn add(&self, name: &str, src: &str) -> ControlResult<ScriptInfo> {
        let _op = lock(&self.op);
        let (ns, mut infos) = {
            let g = lock(&self.inner);
            if !g.running {
                return Err(ControlError::InvalidState {
                    message: "the scripts are not started (the reactor has not joined)".into(),
                });
            }
            if g.loaded.iter().any(|(i, _)| i.name == name) {
                return Err(script_err(name, "attached already"));
            }
            (g.ns.clone(), g.loaded.iter().map(|(i, _)| i.clone()).collect::<Vec<_>>())
        };
        // Compiled without the host's locks (as at `start`).
        let fresh = ns.add(name);
        let undo = |e: ControlError| {
            if fresh {
                ns.remove(name);
            }
            e
        };
        let c = load(name, src, &self.env.script, &ns).map_err(|e| undo(script_err(name, e)))?;
        let info = ScriptInfo { name: name.to_string(), sha256: sha256_hex(src), decl: c.decl.clone() };
        infos.push(info.clone());
        let names: Vec<String> = infos.iter().map(|i| i.name.clone()).collect();
        let refs: Vec<&ScriptInfo> = infos.iter().collect();
        self.check_set(&refs, &names).map_err(undo)?;
        let store = &self.env.store;
        store.remove_namespace(name).map_err(|e| undo(script_err(name, e)))?;
        store
            .declare_many(info.decl.vars.clone())
            .map_err(|e| undo(script_err(name, var_error(&e))))?;
        lock(&c.ctx.state).reset_session();
        let slot = Arc::new(Slot::new(info.clone(), c, Timers::default()));
        let mut g = lock(&self.inner);
        g.declared.insert(name.to_string(), info.decl.vars.clone());
        g.loaded.push((info.clone(), src.to_string()));
        let mut all: Vec<Arc<Slot>> = g.slots.iter().cloned().collect();
        all.push(slot.clone());
        g.slots = Arc::new(all);
        *lock(&self.live) = g.slots.clone();
        let monitor = g.monitor.as_ref().map(|(m, _)| m.clone());
        drop(g);
        if let Some(m) = monitor {
            m.sig.raise();
            // Its thread (inactive) sends its keys.
            if let Err(message) = self.spawn_slot(&m, &slot) {
                tracing::error!(script = %name, "{message}");
            }
        }
        Ok(info)
    }

    /// Whether a run is active.
    pub fn is_running(&self) -> bool {
        lock(&self.inner).running
    }

    /// Starts the host: the reactor has joined the experiment. The top levels
    /// run again; variables are declared in the store; `state` and
    /// last-run history are restored; every script is **inactive** (no
    /// thread, no ownership) except those in `restore.active`, which are
    /// re-activated at once, without `lifecycle("check")` and
    /// `lifecycle("enabled")` (a resume): they take ownership (`manual`
    /// yields; a script whose resources are held by another one stays
    /// inactive, with a `script_deactivated` record), their timers are
    /// restored, then restored values are written and the threads start
    /// (each runs `lifecycle("started")` first, once not paused).
    ///
    /// The scripts are compiled without the host's locks: the real-time
    /// threads that read the host (`press`, `status`) never
    /// wait for a compile on the lifecycle lane.
    pub fn start(&self, opts: StartOptions) -> ControlResult<()> {
        let _op = lock(&self.op);
        let sources: Vec<(String, String)> = {
            let g = lock(&self.inner);
            if g.running {
                return Err(ControlError::InvalidState {
                    message: "already running".into(),
                });
            }
            g.loaded.iter().map(|(i, s)| (i.name.clone(), s.clone())).collect()
        };
        let (compiled, ns) = self.compile_all(&sources)?;
        let restore = opts.restore.clone().unwrap_or_default();
        let env = &self.env;
        let store = &env.store;

        // Variables. (`declared` is only touched under `op`.)
        for (info, _) in &compiled {
            let same = lock(&self.inner).declared.get(&info.name) == Some(&info.decl.vars);
            if !same {
                store
                    .remove_namespace(&info.name)
                    .map_err(|e| script_err(&info.name, e))?;
                store
                    .declare_many(info.decl.vars.clone())
                    .map_err(|e| script_err(&info.name, var_error(&e)))?;
                lock(&self.inner).declared.insert(info.name.clone(), info.decl.vars.clone());
            }
        }
        for (name, record) in &restore.record {
            if let Err(e) = store.set_record_override(name.as_str(), Some(*record)) {
                tracing::warn!(%name, "resume: record override not restored: {e}");
            }
        }

        // State, history, slots: all inactive.
        env.timeline.set(opts.t_exp);
        env.paused.store(opts.paused, Ordering::SeqCst);
        let mut slots = Vec::new();
        for (info, c) in compiled {
            let name = info.name.clone();
            if let Some(saved) = restore.states.get(&name) {
                for (field, why) in lock(&c.ctx.state).restore(saved) {
                    tracing::warn!(script = %name, field = %field, "state field dropped: {why}");
                    env.recorder.event(
                        EventKind::Immediate, "runtime",
                        events::STATE_FIELD_DROPPED,
                        serde_json::json!({"script": name, "field": field, "reason": why}),
                    );
                }
            }
            // An inactive script has its `state` at the defaults (a script
            // deactivated while the resume was pending).
            if !restore.active.contains(&name) {
                lock(&c.ctx.state).reset_session();
            }
            let mut timers = Timers::default();
            let from_timers = restore
                .timers
                .get(&name)
                .into_iter()
                .flatten()
                .filter_map(|s| s.last_run_exp_s.map(|l| (s.handler.clone(), l)));
            let from_runs = restore
                .last_runs
                .get(&name)
                .into_iter()
                .flatten()
                .map(|(h, l)| (h.clone(), *l));
            for (h, l) in from_timers.chain(from_runs) {
                let e = timers.last_run.entry(h).or_insert(l);
                *e = e.max(l);
            }
            slots.push(Arc::new(Slot::new(info, c, timers)));
        }
        let slots = Arc::new(slots);

        // The monitor (threads register as clock participants before `start`
        // returns, so a virtual-time driver never sees them missing).
        let monitor = Arc::new(Monitor {
            sig: Signal::new(),
            stop: AtomicBool::new(false),
        });
        let (reg_tx, reg_rx) = std::sync::mpsc::channel::<()>();
        // (The threads read the slots from `live`, set before they start.)
        *lock(&self.live) = slots.clone();
        let (env2, m2, l2) = (self.env.clone(), monitor.clone(), self.live.clone());
        let mh = self
            .spawn_thread("script-monitor".into(), move || {
                monitor_thread(env2, l2, m2, reg_tx)
            })
            .map_err(|e| {
                *lock(&self.live) = lock(&self.inner).slots.clone();
                ControlError::Internal { message: format!("spawning the monitor thread: {e}") }
            })?;
        let _ = reg_rx.recv();
        let mut poller = None;
        if self.env.hardware.is_some() {
            // Detached: it ends after its current long poll once stopped.
            let (stop, sig) = (Arc::new(AtomicBool::new(false)), Signal::new());
            let (reg_tx, reg_rx) = std::sync::mpsc::channel::<()>();
            let (env, all, st, sg) = (self.env.clone(), self.live.clone(), stop.clone(), sig.clone());
            match std::thread::Builder::new()
                .name("script-completions".into())
                .spawn(chibio_cq::logging::inherit(move || completion_thread(env, all, st, sg, reg_tx)))
            {
                Ok(_) => {
                    let _ = reg_rx.recv();
                    poller = Some((stop, sig));
                }
                Err(e) => tracing::error!("spawning the completion thread: {e}"),
            }
        }
        {
            let mut g = lock(&self.inner);
            g.slots = slots.clone();
            g.ns = ns;
            g.monitor = Some((monitor.clone(), mh));
            g.poller = poller;
            g.running = true;
        }

        // The active set: ownership first (a claim resets the namespace's
        // raw values), then the restored values, then the threads.
        let mut claimed = Vec::new();
        for slot in slots.iter() {
            let name = &slot.info.name;
            if !restore.active.contains(name) {
                continue;
            }
            match self.claim_for(slot) {
                Ok(()) => claimed.push(slot.clone()),
                Err(e) => {
                    tracing::error!(script = %name, "not re-activated: {e}");
                    env.recorder.event(
                        EventKind::Immediate, "runtime",
                        events::SCRIPT_DEACTIVATED,
                        serde_json::json!({"script": name, "by": "resume", "error": e.to_string()}),
                    );
                }
            }
        }
        // The outputs with `persist: false` of a script that stays inactive
        // start at their defaults.
        // Only what a restart keeps (`persist`, and the scripts' outputs
        // with `persist: false`, docs/controlscripts.md 2.1).
        let mut values = restore.values.clone();
        values.retain(|n, _| store.meta(n.as_str()).is_ok_and(|m| m.persist || crate::store::reset_when_off(&m)));
        for slot in slots.iter().filter(|s| !claimed.iter().any(|c| Arc::ptr_eq(c, s))) {
            for m in slot.info.decl.vars.iter().filter(|m| reset_when_off(m)) {
                values.remove(&m.name);
            }
        }
        for n in store.restore(&values) {
            tracing::warn!(variable = %n, "restored value skipped (unknown or invalid)");
        }
        store.restore_saved(&restore.saved);
        for slot in &claimed {
            let t = self.make_timers(slot, restore.timers.get(&slot.info.name), opts.t_exp);
            // A resume: only `started` runs.
            self.set_active(slot, t, true);
        }
        // Every script's thread, after the restore: the first thing each
        // sends is its full state (docs/datasink.md 2).
        for slot in slots.iter() {
            if let Err(message) = self.spawn_slot(&monitor, slot) {
                self.stop_locked();
                return Err(ControlError::Internal { message });
            }
        }
        Ok(())
    }

    /// Takes `slot`'s resources (`manual` yields; another script's are
    /// `ResourceBusy`, naming it).
    fn claim_for(&self, slot: &Slot) -> ControlResult<()> {
        let store = &self.env.store;
        let name = &slot.info.name;
        let owner = Owner::Script(name.clone());
        for ns in &slot.info.decl.owns {
            if let Some(o) = store.script_owner_of(ns) {
                if &o != name {
                    return Err(ControlError::ResourceBusy {
                        resource: ns.clone(),
                        owner: format!("script:{o}"),
                    });
                }
            }
        }
        let owns: Vec<&str> = slot.info.decl.owns.iter().map(String::as_str).collect();
        if owns.is_empty() {
            return Ok(());
        }
        store.claim(&owns, &owner).map_err(|e| match e {
            ControlError::Script { .. } => e,
            e => script_err(name, var_error(&e)),
        })
    }

    /// The timers of a script that is about to run: saved ones (a resume), or
    /// fresh ones (`every` handlers due at once), with the run history kept.
    fn make_timers(
        &self,
        slot: &Slot,
        saved: Option<&Vec<TimerState>>,
        now: f64,
    ) -> Timers {
        let c = lock(&slot.compiled);
        Self::make_timers_of(c.as_ref(), slot, saved, now)
    }

    fn make_timers_of(c: Option<&Compiled>, slot: &Slot, saved: Option<&Vec<TimerState>>, now: f64) -> Timers {
        let history = lock(&slot.timers).last_run.clone();
        let mut t = match c {
            Some(c) => build_timers(c, saved, now),
            None => Timers::default(),
        };
        for (h, l) in history {
            let e = t.last_run.entry(h).or_insert(l);
            *e = e.max(l);
        }
        t
    }

    /// `slot` becomes active with `timers` (ownership is taken already);
    /// `resumed`: its switch-on is complete (a resume), else its thread
    /// runs `lifecycle("enabled")` first.
    fn set_active(&self, slot: &Slot, timers: Timers, resumed: bool) {
        *lock(&slot.phase) = Phase::Waiting(None);
        {
            // `status` before `timers`.
            let mut st = lock(&slot.status);
            st.state = ScriptState::Idle;
            st.last_error = None;
            *lock(&slot.timers) = timers;
            slot.switched_on.store(resumed, Ordering::SeqCst);
            slot.start_pending.store(true, Ordering::SeqCst);
            slot.active.store(true, Ordering::SeqCst);
        }
        self.env.health.set_healthy(&slot.ctx.owner, true);
        slot.ctx.wake.raise();
    }

    /// Starts `slot`'s thread (from `start`, or `add` while running).
    fn spawn_slot(&self, monitor: &Arc<Monitor>, slot: &Arc<Slot>) -> Result<(), String> {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let (env, sl, all, monitor) = (self.env.clone(), slot.clone(), self.live.clone(), monitor.clone());
        let name = format!("script:{}", slot.info.name);
        match self.spawn_thread(name, move || script_thread(env, sl, all, monitor, tx)) {
            Ok(h) => {
                *lock(&slot.thread) = Some(h);
                let _ = rx.recv();
                Ok(())
            }
            Err(e) => {
                if slot.active.swap(false, Ordering::SeqCst) {
                    slot.switched_on.store(false, Ordering::SeqCst);
                    slot.ctx.request_stop();
                    self.env.health.set_healthy(&slot.ctx.owner, false);
                    self.env.store.release_all(&slot.ctx.owner);
                }
                lock(&slot.status).state = ScriptState::Inactive;
                Err(format!("spawning a script thread: {e}"))
            }
        }
    }

    /// The loaded script, waited for briefly: the thread of a script that
    /// was switched off may still be unwinding its last run.
    fn compiled_of<'a>(&self, slot: &'a Slot) -> ControlResult<MutexGuard<'a, Option<Compiled>>> {
        let t0 = std::time::Instant::now();
        loop {
            match slot.compiled.try_lock() {
                Ok(g) => return Ok(g),
                Err(std::sync::TryLockError::Poisoned(p)) => return Ok(p.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {}
            }
            if t0.elapsed() > Duration::from_secs(2) {
                return Err(ControlError::InvalidState {
                    message: format!("script '{}' is still stopping (it is in a HAL call); try again", slot.info.name),
                });
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Runs `lifecycle("check")`: a read-only run (no hardware, no writes, no
    /// events, no `state` changes); a throw refuses the switch-on with the
    /// script's message. On the caller's thread, without the host's locks.
    fn run_check(&self, slot: &Slot, c: &mut Compiled) -> ControlResult<()> {
        let Some(handler) = slot.ctx.lifecycle_handler(Lifecycle::Check) else {
            return Ok(());
        };
        let f = lifecycle_fire(&self.env, slot, handler.clone());
        let ctx = &slot.ctx;
        ctx.set_check_mode(true);
        ctx.begin_run(&handler, f.now);
        let res = c.call(&handler, args_of(ctx, &f));
        let _ = ctx.end_run();
        ctx.set_check_mode(false);
        res.map_err(|e| ControlError::Script {
            script: slot.info.name.clone(),
            message: e.message,
        })
    }

    /// Switches a script on (docs/controlscripts.md, "Lifecycle events"):
    /// `lifecycle("check")` runs first (nothing changes if it throws), then
    /// ownership is taken (`ResourceBusy` naming the owner, `manual`
    /// yields), then the script's thread starts with fresh timers (`every`
    /// handlers due at once; `state` and variables carry over) and runs
    /// `lifecycle("enabled")`, which this waits for: an error in it refuses
    /// the switch-on (its effects are discarded as for any failed run, the
    /// resources released). Then a `script_activated` record is written;
    /// `lifecycle("started")` follows on the thread, before anything else. A
    /// failed script is activated again, clearing the failure. Idempotent
    /// for an active one.
    ///
    /// Holds only `op` (the slots stay as they are) while the check and
    /// `enabled` run.
    pub fn activate(&self, name: &str) -> ControlResult<()> {
        let _op = lock(&self.op);
        let (slot, monitor) = {
            let g = lock(&self.inner);
            if !g.running {
                return Err(ControlError::InvalidState {
                    message: "the scripts are not started (the reactor has not joined)".into(),
                });
            }
            let slot = g
                .slots
                .iter()
                .find(|s| s.info.name == name)
                .cloned()
                .ok_or_else(|| ControlError::NotFound {
                    what: format!("script '{name}'"),
                })?;
            if slot.is_active() {
                return Ok(());
            }
            let monitor = g.monitor.as_ref().map(|(m, _)| m.clone()).ok_or_else(|| ControlError::Internal {
                message: "the scripts are not started".into(),
            })?;
            (slot, monitor)
        };
        // The thread may still end the last run of a deactivation.
        let mut cg = self.compiled_of(&slot)?;
        let c = cg.as_mut().ok_or_else(|| ControlError::Internal {
            message: format!("script '{}' is not available", slot.info.name),
        })?;
        // The stop of the last deactivation must not reach the check below
        // (it would die at its first `check_stop`) or the new handlers.
        slot.ctx.reset_for_activation();
        self.run_check(&slot, c)?;
        self.claim_for(&slot)?;
        let t = Self::make_timers_of(Some(c), &slot, None, self.env.timeline.exp_now());
        drop(cg);
        let thread_alive = || lock(&slot.thread).as_ref().is_some_and(|h| !h.is_finished());
        if !thread_alive() {
            self.env.store.release_all(&slot.ctx.owner);
            return Err(ControlError::Internal { message: format!("script '{name}': its thread is gone") });
        }
        let (tx, rx) = std::sync::mpsc::channel::<Result<(), ScriptError>>();
        *lock(&slot.switch_on) = Some(tx);
        self.set_active(&slot, t, false);
        let _ = monitor;
        // `lifecycle("enabled")` on the thread, which undoes the switch-on
        // if it fails.
        let r = loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => break Some(r),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if thread_alive() => {}
                Err(_) => break None,
            }
        };
        match r {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                return Err(ControlError::Script {
                    script: name.to_string(),
                    message: format!("lifecycle(\"enabled\"): {}", e.message),
                });
            }
            None => {
                return Err(ControlError::Internal {
                    message: format!("script '{name}': its thread ended before lifecycle(\"enabled\") did"),
                });
            }
        }
        self.env.recorder.event(
            EventKind::Immediate, "runtime",
            events::SCRIPT_ACTIVATED,
            serde_json::json!({"script": name, "by": "user"}),
        );
        Ok(())
    }

    /// Switches a script off: the stop flag ends a running handler,
    /// pending one-shots and queued events are dropped (at the next
    /// activation the timers start afresh), its resources are released
    /// (outputs go safe), its `state` and variables are kept. Never waits for
    /// the script's thread. Returns whether it was active (idempotent). `by`
    /// is the record's `by` (`user`, `experiment_end`).
    pub fn deactivate(&self, name: &str, by: &str) -> ControlResult<bool> {
        let _op = lock(&self.op);
        let g = lock(&self.inner);
        let slot = g
            .slots
            .iter()
            .find(|s| s.info.name == name)
            .ok_or_else(|| ControlError::NotFound {
                what: format!("script '{name}'"),
            })?;
        Ok(deactivate_slot(&self.env, slot, &g.slots, by, EventKind::Immediate))
    }

    /// Switches every active script off; returns their names.
    pub fn deactivate_all(&self, by: &str) -> Vec<String> {
        let _op = lock(&self.op);
        let g = lock(&self.inner);
        g.slots
            .iter()
            .filter(|s| deactivate_slot(&self.env, s, &g.slots, by, EventKind::Immediate))
            .map(|s| s.info.name.clone())
            .collect()
    }

    /// Publishes the declared event `<script>.<event>` (the user pressed its
    /// button). Like every event it waits while the runtime is paused.
    pub fn press(&self, script: &str, event: &str) -> ControlResult<()> {
        // (Deactivation takes `inner`, too: the script stays active meanwhile.)
        let g = lock(&self.inner);
        let active = g.running && g.slots.iter().any(|s| s.info.name == script && s.is_active());
        if !active {
            return Err(ControlError::InvalidState {
                message: format!("the script '{script}' is switched off"),
            });
        }
        publish(&g.slots, &format!("{script}.{event}"), self.env.timeline.exp_now(), &[]);
        Ok(())
    }

    /// The active scripts, in declaration order.
    pub fn active_scripts(&self) -> Vec<String> {
        lock(&self.inner)
            .slots
            .iter()
            .filter(|s| s.is_active())
            .map(|s| s.info.name.clone())
            .collect()
    }

    /// Stops everything (leaving the experiment, shutdown): every script's
    /// stop flag ends its handler at once, ownership is released (outputs go
    /// safe) at once, then the threads are waited for. Committed state and
    /// timers stay available for [`snapshot`](Self::snapshot), which still
    /// reports the active set as it was (a clean shutdown resumes with it).
    /// Idempotent.
    ///
    /// A script thread inside a HAL call (a timed action) is waited for until
    /// the call returns. Measurements in flight are cancelled, not waited for.
    pub fn stop(&self) {
        let _op = lock(&self.op);
        self.stop_locked();
    }

    fn stop_locked(&self) {
        let (threads, monitor, slots) = {
            let mut g = lock(&self.inner);
            if !g.running {
                return;
            }
            g.running = false;
            if let Some((stop, sig)) = g.poller.take() {
                stop.store(true, Ordering::SeqCst);
                sig.raise();
            }
            // Each script's ownership is released as soon as it is told to
            // stop, not after the joins: a slow script must not keep another
            // script's heater at its last value.
            // Late writes of a handler still unwinding are rejected by the
            // store's owner check.
            // Every release before any thread ends: a variable that goes
            // back is sent by its declaring script's thread, which must
            // still be there (review G5).
            for s in g.slots.iter() {
                s.ctx.request_stop();
                self.env.store.release_all(&s.ctx.owner);
                lock(&s.timers).cancel_measurements();
            }
            let mut threads = Vec::new();
            for s in g.slots.iter() {
                s.end.store(true, Ordering::SeqCst);
                s.ctx.wake.raise();
                threads.extend(lock(&s.thread).take());
            }
            (threads, g.monitor.take(), g.slots.clone())
        };
        for t in threads {
            let _ = t.join();
        }
        if let Some((m, h)) = monitor {
            m.stop.store(true, Ordering::SeqCst);
            m.sig.raise();
            let _ = h.join();
        }
        for s in slots.iter() {
            lock(&s.status).state = ScriptState::Loaded;
        }
    }

    /// Waits until the threads of the inactive scripts have ended their
    /// last run (they wait, idle). For tests; `deactivate` itself never
    /// waits.
    #[cfg(test)]
    pub(crate) fn join_inactive(&self) {
        let slots = lock(&self.inner).slots.clone();
        let t0 = std::time::Instant::now();
        for s in slots.iter().filter(|s| !s.is_active()) {
            while t0.elapsed() < Duration::from_secs(20) {
                let idle = s.compiled.try_lock().is_ok() && matches!(*lock(&s.phase), Phase::Waiting(_) | Phase::Ended);
                if idle {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// Stops (if running) and removes the scripts' variables from the store.
    pub fn unload(&self) {
        self.stop();
        let mut g = lock(&self.inner);
        for ns in g.declared.keys() {
            let _ = self.env.store.remove_namespace(ns);
        }
        g.declared.clear();
        g.loaded.clear();
        g.slots = Arc::default();
        *lock(&self.live) = Arc::default();
    }

    /// Pauses the run (device faulted / absent, HAL down): no new handler
    /// runs start; a run in progress finishes. State and timers are kept.
    pub fn pause(&self) {
        self.env.paused.store(true, Ordering::SeqCst);
    }

    /// Ends a pause: due handlers run once (`info.missed` counts the rest).
    pub fn resume(&self) {
        let g = lock(&self.inner);
        self.env.paused.store(false, Ordering::SeqCst);
        for s in g.slots.iter() {
            s.ctx.wake.raise();
        }
        if let Some((m, _)) = &g.monitor {
            m.sig.raise();
        }
    }

    /// Experiment time now (valid while running; frozen semantics are up to
    /// the reactor otherwise).
    pub fn t_exp(&self) -> f64 {
        self.env.timeline.exp_now()
    }

    /// Whether `script` is switched on (what its `run/active` says).
    #[cfg(test)]
    pub(crate) fn is_on(&self, script: &str) -> bool {
        lock(&self.inner).slots.iter().any(|s| s.info.name == script && s.is_on())
    }

    /// Status of every script (loaded scripts before the join).
    pub fn status(&self) -> Vec<ScriptStatus> {
        let g = lock(&self.inner);
        if g.slots.is_empty() {
            return g
                .loaded
                .iter()
                .map(|(i, _)| ScriptStatus {
                    name: i.name.clone(),
                    state: ScriptState::Loaded,
                    sha256: i.sha256.clone(),
                    owns: i.decl.owns.clone(),
                    variables: exports_of(&i.decl),
                    timers: Vec::new(),
                    last_run: None,
                    last_error: None,
                    rt_throttles: 0,
                })
                .collect();
        }
        g.slots.iter().map(|s| s.status()).collect()
    }

    /// The committed `state` of `script` (read-only, for the API).
    pub fn script_state(
        &self,
        script: &str,
    ) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        let g = lock(&self.inner);
        g.slots
            .iter()
            .find(|s| s.info.name == script)
            .map(|s| lock(&s.ctx.state).committed_json())
            .ok_or_else(|| ControlError::NotFound {
                what: format!("script '{script}' (not started)"),
            })
    }

    /// `set_value` on a script's key (design.md 6.3): a committed field
    /// (`script/<script>/<field>`), the next due time of an `every` timer
    /// (`run/timer/<script>/<handler>`, a map with `next_due_exp_s`), or a
    /// handler's last run (`run/last_run/<script>/<handler>`). The script's
    /// thread is woken (a timer may be due).
    pub fn set_script_key(&self, script: &str, what: ScriptKey<'_>) -> ControlResult<()> {
        let slot = {
            let g = lock(&self.inner);
            g.slots.iter().find(|s| s.info.name == script).cloned()
        };
        let slot = slot.ok_or_else(|| ControlError::NotFound { what: format!("script '{script}' (not started)") })?;
        let bad = |message: String| ControlError::InvalidArgument { message };
        match what {
            ScriptKey::Field(field, v) => {
                lock(&slot.ctx.state).set_committed(field, v).map_err(|e| {
                    if e.starts_with("no field") {
                        ControlError::NotFound { what: format!("{script}: {e}") }
                    } else {
                        bad(e)
                    }
                })?;
            }
            ScriptKey::NextDue(handler, due) => {
                let mut t = lock(&slot.timers);
                let timer = t
                    .timers
                    .iter_mut()
                    .find(|x| x.handler == handler && x.period.is_some() && x.event.is_none())
                    .ok_or_else(|| ControlError::NotFound { what: format!("{script}: no every timer {handler}") })?;
                timer.next_due = due;
            }
            ScriptKey::LastRun(handler, at) => {
                let mut t = lock(&slot.timers);
                t.last_run.insert(handler.to_string(), at);
            }
        }
        slot.ctx.wake.raise();
        Ok(())
    }

    /// What a resume would restore of the runtime, as [`RestoreData`]:
    /// committed states (never a working copy), the `every` timers of the
    /// active scripts, the last runs and the store's persisted values.
    /// Empty before the first start. Tests only (a restart without the data
    /// stream); a resume reads the stored state.
    #[cfg(test)]
    pub fn snapshot(&self) -> RestoreData {
        let g = lock(&self.inner);
        let (values, saved) = self.env.store.persisted_values();
        let mut r = RestoreData {
            values,
            saved,
            ..Default::default()
        };
        for s in g.slots.iter() {
            let n = s.info.name.clone();
            {
                // Atomic with a handler's commit and its `after` timers.
                let t = lock(&s.timers);
                r.states
                    .insert(n.clone(), lock(&s.ctx.state).committed_json());
                if s.is_on() {
                    r.active.push(n.clone());
                    r.timers.insert(n.clone(), t.persist().into_iter().filter(|x| x.period_s.is_some() && x.event.is_none()).collect());
                } else {
                    r.timers.insert(n.clone(), Vec::new());
                }
                if !t.last_run.is_empty() {
                    r.last_runs.insert(n.clone(), t.last_run.clone());
                }
            }
        }
        r
    }
}

impl Drop for ScriptHost {
    fn drop(&mut self) {
        self.stop();
    }
}

fn exports_of(d: &Declarations) -> Vec<VarName> {
    d.vars.iter().map(|m| m.name.clone()).collect()
}

/// A script's timers at its activation: the saved `every` timers keep
/// their schedule (a resume), the others are due at once (pending
/// one-shots are memory only, design.md 6.3; there are no top-level ones).
/// Saved last runs are kept.
fn build_timers(c: &Compiled, saved: Option<&Vec<TimerState>>, now: f64) -> Timers {
    let mut t = Timers::default();
    for (ev, h) in &c.decl.events {
        match ev {
            EventSpec::Every { period, clear_events } => {
                let due = saved
                    .and_then(|v| v.iter().find(|s| &s.handler == h && s.period_s.is_some() && s.event.is_none()))
                    .map_or(now, |s| s.next_due_exp_s);
                t.add_every(h, *period, due, *clear_events);
            }
            EventSpec::After(_) | EventSpec::Event(_) | EventSpec::Lifecycle(_) => {}
        }
    }
    for s in saved.into_iter().flatten() {
        if let Some(l) = s.last_run_exp_s {
            let e = t.last_run.entry(s.handler.clone()).or_insert(l);
            *e = e.max(l);
        }
    }
    t
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// Switches a script off: `active` is cleared first (event delivery checks
/// it under the `timers` lock), the stop flag ends a running handler,
/// ownership is released (outputs go safe), pending one-shots, queued events,
/// the completions of in-flight timed actions and the results of measurements
/// are dropped. `state` and
/// variables stay. Never waits for the script thread. Returns whether the
/// script was active.
/// `kind`: transactional when a handler run switches its script off
/// (`deactivate()`: part of that run's state change, committed with its
/// checkpoint), immediate from the lifecycle.
fn deactivate_slot(env: &Env, slot: &Slot, all: &[Arc<Slot>], by: &str, kind: EventKind) -> bool {
    if !slot.active.swap(false, Ordering::SeqCst) {
        return false;
    }
    slot.switched_on.store(false, Ordering::SeqCst);
    slot.ctx.request_stop();
    env.health.set_healthy(&slot.ctx.owner, false);
    let released = env.store.release_all(&slot.ctx.owner);
    {
        let mut st = lock(&slot.status);
        st.state = ScriptState::Inactive;
        let mut t = lock(&slot.timers);
        t.timers.clear();
        t.holds.clear();
        t.emitted.clear();
        t.cancel_measurements();
    }
    conditions::check(env, all);
    if let Some(hw) = &env.hardware {
        let name = &slot.info.name;
        lock(&hw.actions).pending.retain(|_, p| &p.script != name);
    }
    reset_memory(env, slot);
    tracing::info!(script = %slot.info.name, %by, "script deactivated");
    env.recorder.event(
        kind,
        "runtime",
        events::SCRIPT_DEACTIVATED,
        serde_json::json!({"script": slot.info.name, "by": by, "released": released}),
    );
    // Its thread sends `run/active = false` and the reset values.
    slot.ctx.wake.raise();
    true
}

/// At every deactivation (whatever the cause): the `state` map goes back to
/// its defaults, and so do the outputs (and bidirectional variables) with `persist: false`. The writes are
/// recorded like any other.
fn reset_memory(env: &Env, slot: &Slot) {
    lock(&slot.ctx.state).reset_session();
    for m in &slot.info.decl.vars {
        if reset_when_off(m) {
            let _ = env
                .store
                .write(m.name.as_str(), m.default.clone(), Writer::Runtime);
        }
    }
}

/// A failed run: the diagnostic "last run failed" on the script's status
/// (cleared by its next successful run; `status/script/<s>`) and a warning
/// in the log (with the script, handler, message, line and column as
/// fields). No record, no alert (docs/datasink.md 2): a failed run changes
/// no state. The script stays active; nothing
/// is released or reset.
fn report_failure(env: &Env, slot: &Slot, handler: &str, e: &ScriptError) {
    // Texts are cut where they are made (design.md 3.2).
    let mut message = e.message.clone();
    chibio_api::limits::cut_text(&mut message, chibio_api::limits::MAX_EVENT_TEXT / 2);
    let e = &ScriptError { message: message.clone(), ..e.clone() };
    lock(&slot.status).last_error = Some(ScriptErrorInfo {
        message: message.clone(),
        handler: Some(handler.to_string()),
        line: e.line,
        column: e.column,
        at_exp_s: env.timeline.exp_now(),
    });
    tracing::warn!(
        target: super::FAILURE_TARGET,
        script = %slot.info.name,
        %handler,
        // (Not `message`: that is the record's message, `MESSAGE` in the
        // journal.)
        error = %message,
        line = e.line,
        column = e.column,
        "handler failed: {e}"
    );
}

/// The monitor's verdict on one script thread in `phase` at `now`: why it
/// is wedged (`None`: it isn't), and when to look again. `grace`: the
/// phase's start and until when it is given grace, kept per slot.
fn judge(
    script: &str,
    phase: Phase,
    now: chibio_clock::MonoTime,
    stall: Duration,
    grace: &mut Option<(chibio_clock::MonoTime, chibio_clock::MonoTime)>,
) -> (Option<String>, Option<chibio_clock::MonoTime>) {
    match phase {
        Phase::Waiting(None) => (None, None),
        Phase::Ended => (Some("the script thread ended unexpectedly".to_string()), None),
        Phase::Busy(t) | Phase::Waiting(Some(t)) if now < t + stall => (None, Some(t + stall)),
        Phase::Busy(t) | Phase::Waiting(Some(t)) => match *grace {
            Some((g, until)) if g == t && now < until => (None, Some(until)),
            Some((g, _)) if g == t => (
                Some(format!(
                    "the script thread made no progress for {} s ({phase:?}), nor in the {} s of grace after the process was held up",
                    stall.as_secs_f64(),
                    STALL_GRACE.as_secs_f64()
                )),
                None,
            ),
            _ if now - (t + stall) > MONITOR_LATE => {
                tracing::warn!(
                    script,
                    "the script monitor ran {:.1} s late (the process was stopped or starved): {} s of grace",
                    (now - (t + stall)).as_secs_f64(),
                    STALL_GRACE.as_secs_f64()
                );
                *grace = Some((t, now + STALL_GRACE));
                (None, Some(now + STALL_GRACE))
            }
            _ => (
                Some(format!("the script thread made no progress for {} s ({phase:?})", stall.as_secs_f64())),
                None,
            ),
        },
    }
}

/// How late the monitor may find a deadline passed before it concludes
/// that it did not run itself (see [`monitor_thread`]).
const MONITOR_LATE: Duration = Duration::from_secs(1);
/// The grace a script thread gets after the monitor found itself held up.
const STALL_GRACE: Duration = Duration::from_secs(5);

enum Next {
    Run(Fire),
    /// Check the script's conditions (a hold expires).
    Check,
    /// Wait until this monotonic time (`None`: for an event).
    Wait(Option<chibio_clock::MonoTime>),
}

fn script_thread(
    env: Arc<Env>,
    slot: Arc<Slot>,
    live: LiveSlots,
    monitor: Arc<Monitor>,
    registered: std::sync::mpsc::Sender<()>,
) {
    let _rt = chibio_cq::rt::attach(&slot.rt, chibio_cq::rt::prio::REACTOR);
    let _p = env.clock.participant(&format!("script:{}", slot.info.name));
    let _end = EndGuard(&slot, &monitor);
    let out = Outlet::open(&env, &slot);
    {
        // `in_handler` of a long run (review G9).
        let (o, e, s) = (out.clone(), env.clone(), slot.clone());
        super::set_progress_hook(Some(Box::new(move || o.progress(&e, &s))));
    }
    let _ = registered.send(());
    // Its first report: the script's whole state (restored, at a resume).
    out.report(&env, &slot, None);
    loop {
        slot.set_phase(Phase::Busy(env.clock.now()), &monitor);
        slot.ctx.wake.clear();
        if slot.end.load(Ordering::SeqCst) {
            break;
        }
        out.timers.run_due();
        let all = snapshot_of(&live);
        let paused = env.paused.load(Ordering::SeqCst);
        // A switch-on: `lifecycle("enabled")` at once (also while paused: it
        // is part of the switch-on the caller waits for).
        // (Taken only once the slot is active: `activate` sets the switch-on
        // just before the flag, and a wake in between must not drop it.)
        let switch_on = {
            let mut g = lock(&slot.switch_on);
            if slot.is_active() { g.take() } else { None }
        };
        if let Some(tx) = switch_on {
            let r = match slot.ctx.lifecycle_handler(Lifecycle::Enabled) {
                Some(h) => {
                    let f = lifecycle_fire(&env, &slot, h);
                    run_compiled(&env, &slot, &all, f, &monitor, true, &out)
                }
                None => {
                    slot.switched_on.store(true, Ordering::SeqCst);
                    Ok(())
                }
            };
            if r.is_err() {
                undo_switch_on(&env, &slot, &all);
            }
            conditions::check(&env, &all);
            out.report(&env, &slot, None);
            let _ = tx.send(r);
            continue;
        }
        if slot.is_active() && !paused && slot.start_pending.swap(false, Ordering::SeqCst) {
            // `lifecycle("started")`: before anything else, once not paused.
            if let Some(h) = slot.ctx.lifecycle_handler(Lifecycle::Started) {
                let f = lifecycle_fire(&env, &slot, h);
                let _ = run_compiled(&env, &slot, &all, f, &monitor, false, &out);
                conditions::check(&env, &all);
                out.report(&env, &slot, None);
                continue;
            }
        }
        let mut cleared = false;
        let next = if !slot.is_active() || slot.ctx.stopped() {
            // An inactive script runs nothing: it sends its keys when woken.
            Next::Wait(None)
        } else {
            let mut t = lock(&slot.timers);
            let now = env.timeline.exp_now();
            let check = t.next_check();
            let clearing = t.due_clearing(now).is_some();
            match t.earliest() {
                _ if paused => Next::Wait(None),
                _ if check.is_some_and(|c| c <= now + EPS) => Next::Check,
                // `clear_events` (docs/controlscripts.md, "Starting afresh"): what is
                // older is dropped, not run.
                _ if clearing => {
                    t.drop_events();
                    let i = t.due_clearing(now).unwrap_or(0);
                    let due = t.timers[i].next_due;
                    cleared = true;
                    Next::Run(t.fire(i, now.max(due)))
                }
                Some((i, due)) if due <= now + EPS => Next::Run(t.fire(i, now.max(due))),
                // Converted here, under the `timers` lock: a time shift
                // (which holds it) cannot fall between the due time and the
                // timeline it is converted with (that gave a deadline in the
                // past, which the monitor read as a stalled thread).
                Some((_, due)) => {
                    Next::Wait(Some(env.timeline.mono_of(check.map_or(due, |c| c.min(due)))))
                }
                None => Next::Wait(check.map(|c| env.timeline.mono_of(c))),
            }
        };
        if let (true, Some(hw)) = (cleared, &env.hardware) {
            // Timed actions go on, but their ends are not reported.
            for p in lock(&hw.actions).pending.values_mut().filter(|p| p.script == slot.info.name) {
                p.done = None;
            }
        }
        match next {
            Next::Run(f) => {
                let _ = run_compiled(&env, &slot, &all, f, &monitor, false, &out);
                conditions::check(&env, &all);
                out.report(&env, &slot, None);
            }
            Next::Check => {
                conditions::check(&env, &all);
                out.report(&env, &slot, None);
            }
            Next::Wait(at) => {
                // What other threads changed (a write, an ownership).
                out.report(&env, &slot, None);
                slot.set_phase(Phase::Waiting(at), &monitor);
                env.clock.wait_until(out.timers.until(at), Some(&slot.ctx.wake));
            }
        }
    }
    out.close(&env, &slot);
    super::set_progress_hook(None);
}

/// [`run_guarded`] with the loaded script (held for the run).
fn run_compiled(
    env: &Arc<Env>,
    slot: &Arc<Slot>,
    all: &[Arc<Slot>],
    f: Fire,
    monitor: &Monitor,
    enabling: bool,
    out: &Outlet,
) -> Result<(), ScriptError> {
    let mut cg = lock(&slot.compiled);
    let Some(c) = cg.as_mut() else {
        return Err(ScriptError::plain("the script is not loaded"));
    };
    out.begin_run();
    let r = run_guarded(env, slot, all, c, f, monitor, enabling);
    out.end_run();
    r
}

/// One handler run; a panic outside the native functions (those are
/// caught where they are called) ends the run, not the thread. Whether it
/// succeeded.
fn run_guarded(
    env: &Arc<Env>,
    slot: &Arc<Slot>,
    all: &[Arc<Slot>],
    c: &mut Compiled,
    f: Fire,
    monitor: &Monitor,
    enabling: bool,
) -> Result<(), ScriptError> {
    let h = f.handler.clone();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_handler(env, slot, all, c, f, monitor, enabling)
    }));
    let r = match r {
        Ok(r) => r,
        Err(p) => {
            let msg = panic_message(p);
            slot.ctx.end_run();
            lock(&slot.ctx.state).rollback();
            let e = ScriptError { message: format!("panic in the runtime: {msg}"), line: None, column: None };
            report_failure(env, slot, &h, &e);
            lock(&slot.status).state = ScriptState::Idle;
            Err(e)
        }
    };
    lock(&slot.timers).handling = None;
    r
}

/// The `info` of a lifecycle handler: like a timer's that is due now.
fn lifecycle_fire(env: &Env, slot: &Slot, handler: String) -> Fire {
    let now = env.timeline.exp_now();
    Fire {
        handler,
        now,
        scheduled: now,
        dt: 0.0,
        missed: 0,
        first: lock(&slot.timers).last_run.is_empty(),
        event: None,
        args: Vec::new(),
        measured: None,
    }
}

/// A switch-on whose `lifecycle("enabled")` failed: the script goes back off
/// as if it had never been switched on (no `script_deactivated` record; the
/// run's effects were discarded already). Called by its own thread, which
/// then ends.
fn undo_switch_on(env: &Env, slot: &Slot, all: &[Arc<Slot>]) {
    if !slot.active.swap(false, Ordering::SeqCst) {
        return;
    }
    slot.switched_on.store(false, Ordering::SeqCst);
    slot.ctx.request_stop();
    env.health.set_healthy(&slot.ctx.owner, false);
    env.store.release_all(&slot.ctx.owner);
    {
        let mut st = lock(&slot.status);
        st.state = ScriptState::Inactive;
        let mut t = lock(&slot.timers);
        t.timers.clear();
        t.holds.clear();
        t.emitted.clear();
        t.cancel_measurements();
    }
    conditions::check(env, all);
    if let Some(hw) = &env.hardware {
        lock(&hw.actions).pending.retain(|_, p| p.script != slot.info.name);
    }
    slot.start_pending.store(false, Ordering::SeqCst);
    lock(&slot.ctx.state).reset_session();
    tracing::info!(script = %slot.info.name, "switch-on refused by lifecycle(\"enabled\")");
}

/// The arguments of the handler: `info` and what it was sent, as many as it
/// takes.
fn args_of(ctx: &ScriptCtx, f: &Fire) -> Vec<Dynamic> {
    let mut args = vec![Dynamic::from_map(info_map(f))];
    match &f.measured {
        Some(m) => args.push(Dynamic::from_map(m.result.clone())),
        None => args.extend(f.args.iter().map(json_to_dynamic)),
    }
    args.resize(ctx.handler_arity(&f.handler, args.len()), Dynamic::UNIT);
    args
}

fn info_map(f: &Fire) -> Map {
    let mut m = Map::new();
    m.insert("handler".into(), Dynamic::from(f.handler.clone()));
    // When it happened.
    m.insert("time".into(), Dynamic::from_float(f.scheduled));
    if let Some(r) = &f.measured {
        m.insert("error".into(), r.error.clone().map_or(Dynamic::UNIT, Dynamic::from));
        return m;
    }
    if let Some(e) = &f.event {
        // A named event (docs/controlscripts.md, "Event sources"): no timer fields.
        let source = e.split_once('.').map_or("", |(s, _)| s);
        m.insert("event".into(), Dynamic::from(e.clone()));
        m.insert("source".into(), Dynamic::from(source.to_string()));
        return m;
    }
    m.insert("scheduled".into(), Dynamic::from_float(f.scheduled));
    m.insert("dt".into(), Dynamic::from_float(f.dt));
    m.insert("missed".into(), Dynamic::from_int(f.missed));
    m.insert("first".into(), Dynamic::from_bool(f.first));
    m
}

/// Queues event `name` (full name) at experiment time `time` for each of
/// `target`'s handlers subscribed to it; whether there was one.
pub(super) fn deliver_into(
    t: &mut Timers,
    target: &Slot,
    name: &str,
    time: f64,
    args: &[serde_json::Value],
) -> bool {
    // Events for an inactive script are dropped (docs/design.md, "Lifecycle of experiments and scripts").
    // The caller holds `target`'s `timers` lock, which deactivation takes
    // after clearing the flag: nothing can arrive after it.
    if !target.is_active() {
        return false;
    }
    let mut any = false;
    for (spec, h) in &target.ctx.decl_events() {
        if matches!(spec, EventSpec::Event(n) if n == name) {
            t.add_event(h, name, time, args.to_vec());
            any = true;
        }
    }
    any
}

/// Publishes event `name` outside a script's commit (completion events):
/// each subscriber's queue is updated on its own.
fn publish(all: &[Arc<Slot>], name: &str, time: f64, args: &[serde_json::Value]) {
    for target in all {
        if !target.is_active() || target.ctx.stopped() {
            continue;
        }
        let any = deliver_into(&mut lock(&target.timers), target, name, time, args);
        if any {
            target.ctx.wake.raise();
        }
    }
}

/// Issues a committed run's `pump_run` / `pulse` calls (docs/controlscripts.md,
/// "Timed actions"). A call the HAL rejects is logged as the script's error and ends at
/// once (its `done` event is emitted), so the script's chain continues.
/// Starts a run's timed actions in call order. Once one fails to start, the
/// later ones are not started either (e.g. no medium if the waste pump did not
/// start); each of them is an error in the script's log, and its `done` event
/// occurs at once.
fn start_actions(env: &Env, slot: &Slot, all: &[Arc<Slot>], actions: Vec<chibio_script::engine::ActionReq>) {
    let Some(hw) = &env.hardware else { return };
    // The run may wait for the HAL here: its `in_handler` first (G9).
    super::progress_now();
    let script = &slot.info.name;
    let mut failed: Option<String> = None;
    // One deadline for the run's requests: the HAL starts none after it
    // (each waits for the HAL's answer without a timeout of its own).
    let deadline = env.clock.now() + crate::adapters::ACTION_START_DEADLINE;
    for a in actions {
        let what = if matches!(a.action, chibio_api::hal::TimedAction::Pump { .. }) { "pump_run" } else { "pulse" };
        if let Some(first) = &failed {
            slot.ctx.log_error_now(&format!("{what} on {}: not started, because {first} failed to start", a.ns));
            if let Some(d) = &a.done {
                publish(all, &format!("{script}.{d}"), env.timeline.exp_now(), &a.args);
            }
            continue;
        }
        // `pump_run(.., 0)` stops the pump: no run whose end would be reported.
        let tag = (!a.duration.is_zero()).then(|| {
            lock(&hw.actions).register(super::PendingAction {
                script: script.clone(),
                ns: a.ns.clone(),
                done: a.done.clone(),
                args: a.args.clone(),
                requested: a.duration.as_secs_f64(),
            })
        });
        let r = hw.adapters.start_action(&slot.ctx.owner, &a.action, a.duration, tag, deadline);
        if let (Some(tag), Err(_)) = (&tag, &r) {
            lock(&hw.actions).pending.remove(tag);
        }
        if let Err(e) = &r {
            slot.ctx.log_error_now(&format!("{what} on {}: {e}", a.ns));
            failed = Some(a.ns.clone());
        }
        if let (Some(d), true) = (&a.done, tag.is_none() || r.is_err()) {
            publish(all, &format!("{script}.{d}"), env.timeline.exp_now(), &a.args);
        }
    }
}

/// The end of a timed action: a warning in the script's log if it ended
/// early (not `completed`, nor `replaced` / `stopped` by the script itself), then its
/// `done` event.
fn finish_action(all: &[Arc<Slot>], p: &super::PendingAction, reason: &str, ran: f64, time: f64) {
    if !["completed", "replaced", "stopped"].contains(&reason) {
        if let Some(slot) = all.iter().find(|s| s.info.name == p.script) {
            slot.ctx.log_warn_now(&format!(
                "{} ended early ({reason}) after {ran:.1} s of {:.1} s",
                p.ns, p.requested
            ));
        }
    }
    if let Some(d) = &p.done {
        publish(all, &format!("{}.{d}", p.script), time, &p.args);
    }
}

/// How long one `wait_events` long poll may block.
const POLL_WAIT: Duration = Duration::from_secs(2);

/// Delivers the HAL's completions of this process's timed actions
/// (docs/design.md, "Adapters"): long-polls `wait_events` until stopped.
fn completion_thread(
    env: Arc<Env>,
    live: LiveSlots,
    stop: Arc<AtomicBool>,
    sig: Signal,
    registered: std::sync::mpsc::Sender<()>,
) {
    chibio_cq::rt::set_current("script-completions", chibio_cq::rt::prio::REACTOR);
    let _p = env.clock.participant("script-completions");
    let _ = registered.send(());
    let Some(hw) = env.hardware.clone() else { return };
    while !stop.load(Ordering::SeqCst) {
        let after = lock(&hw.actions).last_seq;
        let r = match hw.reactor.wait_events(after, POLL_WAIT) {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("wait_events: {e}");
                let at = env.clock.now() + Duration::from_secs(1);
                env.clock.wait_until(Some(at), Some(&sig));
                continue;
            }
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let now = env.timeline.exp_now();
        let mut ended = Vec::new();
        {
            let mut a = lock(&hw.actions);
            if a.instance.is_some_and(|i| i != r.instance_id) {
                // The HAL restarted: it switched everything off; what was in
                // flight has ended. Its new buffer starts over.
                for (_, p) in a.pending.drain() {
                    ended.push((p, "hal_restart".to_string(), 0.0, now));
                }
                a.last_seq = 0;
                a.instance = Some(r.instance_id);
            } else {
                a.instance = Some(r.instance_id);
                if r.truncated {
                    tracing::warn!("completion events were lost (HAL buffer overflow)");
                }
                for e in r.events {
                    a.last_seq = a.last_seq.max(e.seq);
                    if let Some(p) = a.pending.remove(&e.tag) {
                        let reason = serde_json::to_value(e.reason)
                            .ok()
                            .and_then(|v| v.as_str().map(str::to_string))
                            .unwrap_or_default();
                        ended.push((p, reason, e.ran.as_secs_f64(), now - e.age.as_secs_f64()));
                    }
                }
            }
            drop(a);
            let all = snapshot_of(&live);
            for (p, reason, ran, time) in ended {
                finish_action(&all, &p, &reason, ran, time);
            }
        }
    }
}

/// One handler run and its effects. `enabling`: the run of
/// `lifecycle("enabled")`; once it succeeded, the switch-on is complete
/// (before the run's keys are sent).
fn run_handler(
    env: &Arc<Env>,
    slot: &Arc<Slot>,
    all: &[Arc<Slot>],
    c: &mut Compiled,
    f: Fire,
    monitor: &Monitor,
    enabling: bool,
) -> Result<(), ScriptError> {
    let ctx = &slot.ctx;
    let start = env.clock.now();
    let started = env.timeline.exp_now();
    lock(&slot.status).state = ScriptState::InHandler {
        handler: f.handler.clone(),
        since_exp_s: started,
    };
    lock(&ctx.state).begin();
    ctx.begin_run(&f.handler, f.now);
    {
        let mut may: std::collections::BTreeSet<String> = lock(&slot.timers).holds.keys().cloned().collect();
        let held = lock(&slot.timers).emitted.keys().cloned().collect();
        may.extend(f.event.iter().filter(|e| conditions::is_condition(all, e)).cloned());
        let mut r = lock(&ctx.run);
        r.holdable = may;
        r.held = held;
    }
    slot.set_phase(Phase::Busy(start), monitor);
    let res = c.call(&f.handler, args_of(ctx, &f));
    slot.set_phase(Phase::Busy(env.clock.now()), monitor);
    let effects = ctx.end_run();
    let self_deactivate = effects.deactivate;
    // A run's effects apply together, and only if it succeeds: the state
    // (checked first), the device-variable writes (all or nothing, one store
    // step), the `after` timers and the records.
    // The state commit and the `after` timers are one critical section
    // against `snapshot` and `shift_exp_time` (both take `timers` first). An
    // `after` due time is computed here, in the timeline of the moment, from
    // how long ago it was requested.
    let res = res.and_then(|()| {
        // A run that a stop (deactivation) interrupted has no effects, even
        // if it got to its end.
        if ctx.stopped() {
            return Err(ScriptError::plain("script stopped"));
        }
        lock(&ctx.state)
            .check_size(env.limits.max_state_bytes)
            .map_err(ScriptError::plain)?;
        // The conditions that the run emits. (Only this thread emits them, so
        // this cannot change until the commit below.)
        let mut conds: Vec<&str> = Vec::new();
        for e in &effects.emits {
            if !conditions::is_condition(all, &e.name) {
                continue;
            }
            if conds.contains(&e.name.as_str()) || lock(&slot.timers).emitted.contains_key(&e.name) {
                return Err(ScriptError::plain(format!(
                    "emit: condition {} has not been released yet",
                    e.name
                )));
            }
            conds.push(&e.name);
        }
        // With events to publish, every script's timers are locked (in slot
        // order), so the publication is atomic with this commit for
        // `snapshot`.
        let me = all.iter().position(|s| Arc::ptr_eq(s, slot));
        let publish = !effects.emits.is_empty() && me.is_some();
        let lock_timers = || -> Vec<MutexGuard<'_, Timers>> {
            if publish { all.iter().map(|s| lock(&s.timers)).collect() } else { vec![lock(&slot.timers)] }
        };
        let own = if publish { me.unwrap_or(0) } else { 0 };
        if !ctx.stopped() {
            // One stamp for the run's writes (docs/datasink.md 5.5).
            env.store
                .write_many_stamped(effects.writes, crate::store::Writer::Script(&ctx.name), stamp_of(&*env.clock))
                .map_err(|e| ScriptError::plain(format!("applying the run's writes: {e}")))?;
        }
        let mut ts = lock_timers();
        lock(&ctx.state)
            .commit(env.limits.max_state_bytes)
            .map_err(ScriptError::plain)?;
        // One-shots and events count from the start of the run, as `now()` does.
        let exp = env.timeline.exp_now() - (env.clock.now() - start).as_secs_f64();
        for a in effects.afters {
            ts[own].add_after(&a.name, exp + a.delay_s, a.args);
        }
        let mut woken = Vec::new();
        if publish {
            for e in &effects.emits {
                let time = exp + e.delay_s;
                if conds.contains(&e.name.as_str()) {
                    let released = conditions::released_event(&e.name);
                    let handlers = ctx
                        .decl_events()
                        .into_iter()
                        .filter(|(s, _)| *s == EventSpec::Event(released.clone()))
                        .map(|(_, h)| h)
                        .collect();
                    for t in &mut ts {
                        t.holds.remove(&e.name);       // (left from an earlier activation)
                    }
                    // A release that the script has not handled yet (it was paused)
                    // belongs to the last time: it must not end this one.
                    ts[own].timers.retain(|x| x.event.as_ref() != Some(&released));
                    ts[own].emitted.insert(e.name.clone(), Emitted { time, handlers, check_at: None });
                }
                for (k, target) in all.iter().enumerate() {
                    if deliver_into(&mut ts[k], target, &e.name, time, &e.args) {
                        woken.push(k);
                    }
                }
            }
        }
        for (name, secs) in effects.holds {
            let t = &mut ts[own];
            match secs {
                // (It may have expired while the run wanted to extend it.)
                Some(s) if f.event.as_ref() == Some(&name) || t.holds.contains_key(&name) => {
                    t.holds.insert(name, exp + s);
                }
                Some(_) => {}
                None => {
                    t.holds.remove(&name);
                }
            }
        }
        drop(ts);
        for k in woken {
            all[k].ctx.wake.raise();
        }
        Ok(())
    });
    let ok = res.is_ok();
    if ok && !effects.actions.is_empty() {
        // Starting them counts like the run (`Limits::stall`): the HAL
        // answers in time or refuses a start past its deadline
        // (`ACTION_START_DEADLINE`); a HAL that answers nothing is the
        // stall rule's.
        slot.set_phase(Phase::Busy(env.clock.now()), monitor);
        start_actions(env, slot, all, effects.actions);
        slot.set_phase(Phase::Busy(env.clock.now()), monitor);
    }
    if ok && !self_deactivate {
        for req in effects.measurements {
            super::measure::start(env, slot, req);
        }
    }
    if ok && self_deactivate {
        // The run's state is committed: now the script switches itself off.
        deactivate_slot(env, slot, all, "self", EventKind::Transactional);
    }
    if ok && enabling && slot.is_active() {
        slot.switched_on.store(true, Ordering::SeqCst);
    }
    let duration_s = (env.clock.now() - start).as_secs_f64();
    match &res {
        Ok(()) => {
            // Lock order: `status` before `timers` (see `status()`); never
            // take `status` while holding `timers`.
            let mut st = lock(&slot.status);
            st.last_error = None;
        }
        Err(e) => {
            lock(&ctx.state).rollback();
            // (A stop that interrupted the run is not a failure.)
            if !ctx.stopped() {
                report_failure(env, slot, &f.handler, e);
            }
        }
    }
    let run = HandlerRun {
        handler: f.handler.clone(),
        started_exp_s: started,
        duration_s,
        ok,
    };
    {
        let mut st = lock(&slot.status);
        st.last_run = Some(run.clone());
        if slot.is_active() {
            st.state = ScriptState::Idle;
        }
    }
    env.recorder.run_finished(&slot.info.name, &run);
    res
}

/// The monitor: watches the script threads. One without progress for `stall`
/// (in a handler run, which ends itself much earlier unless it hangs in a
/// native call; or busy or late for a timer outside of one) is wedged: the
/// owner is marked unhealthy (its outputs are then no longer renewed and the
/// HAL's lease and TTL make them safe) and `Env::wedged` is called (the process
/// restarts).
///
/// A deadline found passed by more than [`MONITOR_LATE`] means the monitor
/// itself did not run on time: the whole process was stopped (`SIGSTOP`) or
/// starved, the script thread with it. It then gets [`STALL_GRACE`] from
/// now to show progress before it counts as wedged (soak finding,
/// 2026-12-16: a `SIGSTOP` of 30 s or more restarted the reactor).
///
/// It owns `status/stalled/<s>` (docs/datasink.md 2: a stalled script
/// cannot report its own stall): null, or why the script is wedged, sent
/// before the wedge hook runs.
fn monitor_thread(
    env: Arc<Env>,
    live: LiveSlots,
    m: Arc<Monitor>,
    registered: std::sync::mpsc::Sender<()>,
) {
    chibio_cq::rt::set_current("script-monitor", chibio_cq::rt::prio::REACTOR);
    let _p = env.clock.participant("script-monitor");
    let timers = LoopTimers::new(env.clock.clone());
    let sink = open_sink(&env, "monitor", &m.sig, &timers);
    let _ = registered.send(());
    let stall = env.limits.stall;
    // Per slot: why it is stalled (`None`: it isn't).
    let mut stalled: Vec<Option<String>> = Vec::new();
    let report = |slots: &[Arc<Slot>], stalled: &[Option<String>]| {
        let Some(sink) = &sink else { return };
        let stamp = stamp_of(&*env.clock);
        let experiment = env.store.experiment();
        let entries = slots
            .iter()
            .zip(stalled)
            .map(|(s, why)| Entry {
                key: keys::status(&format!("stalled/{}", s.info.name)),
                value: why.clone().map(PlainValue::String),
                meta: Some(Meta::new(KeyKind::Status)),
                stamp,
                experiment,
            })
            .collect();
        sink.report_changes(entries, Vec::new(), stamp);
    };
    // Per slot (slots are only ever appended): wedged, and the phase's
    // start time and until when it is given grace.
    let mut wedged: Vec<bool> = Vec::new();
    let mut grace: Vec<Option<(chibio_clock::MonoTime, chibio_clock::MonoTime)>> = Vec::new();
    loop {
        m.sig.clear();
        if m.stop.load(Ordering::SeqCst) {
            break;
        }
        timers.run_due();
        let slots = snapshot_of(&live);
        wedged.resize(slots.len(), false);
        grace.resize(slots.len(), None);
        stalled.resize(slots.len(), None);
        let now = env.clock.now();
        let mut earliest: Option<chibio_clock::MonoTime> = None;
        let mut consider = |t: chibio_clock::MonoTime| {
            if earliest.is_none_or(|e| t < e) {
                earliest = Some(t);
            }
        };
        for (k, s) in slots.iter().enumerate() {
            if !s.is_active() || s.ctx.stopped() {
                continue;
            }
            let phase = *lock(&s.phase);
            let (why, wake) = judge(&s.info.name, phase, now, stall, &mut grace[k]);
            if let Some(w) = wake {
                consider(w);
            }
            match why {
                Some(msg) if !wedged[k] => {
                    wedged[k] = true;
                    let handler = lock(&s.ctx.run).handler.clone();
                    let e = ScriptError { message: format!("script wedged: {msg}"), line: None, column: None };
                    report_failure(&env, s, &handler, &e);
                    env.health.set_healthy(&s.ctx.owner, false);
                    stalled[k] = Some(msg.clone());
                    report(&slots, &stalled);
                    (env.wedged)(&format!("script {}: {msg}", s.info.name));
                }
                None if wedged[k] => {
                    wedged[k] = false;
                    stalled[k] = None;
                    env.health.set_healthy(&s.ctx.owner, true);
                }
                _ => {}
            }
        }
        report(&slots, &stalled);
        env.clock.wait_until(timers.until(earliest), Some(&m.sig));
    }
    if let Some(s) = &sink {
        s.close();
    }
}

#[cfg(test)]
mod monitor_tests {
    use chibio_clock::MonoTime;

    use super::*;

    fn at(s: u64) -> MonoTime {
        MonoTime::ZERO + Duration::from_secs(s)
    }

    /// A whole-process stop (`SIGSTOP`) longer than the stall limit: the
    /// monitor finds the deadline passed long ago and gives the thread a
    /// grace instead of declaring it wedged (soak finding); a thread that
    /// makes no progress in the grace is still wedged. A punctual monitor
    /// judges at once.
    #[test]
    fn a_late_monitor_gives_grace_before_a_script_counts_as_wedged() {
        let stall = Duration::from_secs(30);
        let mut g = None;
        // Punctual: wedged at the deadline.
        assert!(judge("s", Phase::Busy(at(0)), at(30) + Duration::from_millis(500), stall, &mut g).0.is_some());
        // 60 s late (the process was stopped): grace, look again then.
        let (why, wake) = judge("s", Phase::Busy(at(0)), at(90), stall, &mut g);
        assert_eq!((why, wake), (None, Some(at(95))));
        assert_eq!(judge("s", Phase::Busy(at(0)), at(94), stall, &mut g), (None, Some(at(95))));
        // Progress (a new phase) ends the grace.
        assert_eq!(judge("s", Phase::Busy(at(93)), at(95), stall, &mut g), (None, Some(at(123))));
        // No progress within the grace: wedged.
        let mut g = None;
        judge("s", Phase::Waiting(Some(at(0))), at(90), stall, &mut g);
        let (why, _) = judge("s", Phase::Waiting(Some(at(0))), at(95), stall, &mut g);
        assert!(why.unwrap().contains("grace"));
    }
}
