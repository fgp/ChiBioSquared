//! The Rhai script runtime (docs/controlscripts.md is the user-facing
//! API; docs/design.md, "The script runtime").
//!
//! # Pieces
//! * [`ScriptHost`] — the API the coordinator uses: load scripts
//!   from source strings (validating them and the ownership conflicts),
//!   start / stop / pause / restore them, status and committed `state` per
//!   script, and a [`RestoreData`] snapshot for checkpoints.
//! * One **thread per script** runs its handlers in due order; handlers of
//!   one script never overlap. A **monitor thread** watches that none of them
//!   gets stuck.
//! * Handlers never wait. A **measurement** runs on a thread of its own
//!   (`measure.rs`) and hands its result to a handler.
//! * Each script has its own Rhai engine ([`chibio_script::engine`]):
//!   limits, the load phase, device variables through a resolver + shared
//!   handles, `state`. The engine queues a run's effects; this runtime
//!   applies them when the run commits.
//!
//! # Time
//! Every wait goes through the [`Clock`] (script threads and the monitor are
//! `VirtualClock` participants). Timers run on **experiment time** `t_exp`
//! (seconds): the coordinator passes `t_exp` at start, and the host derives
//! it from the monotonic clock afterwards ([`ScriptHost::t_exp`]). There is
//! no wall clock: scripts get `now()` only.
//!
//! # Liveness
//! A failed run (error, time or operation limit) is diagnostic only: the
//! script stays active and its handlers keep being invoked. A script thread
//! that makes no progress is wedged: the monitor marks its owner unhealthy and
//! calls `RuntimeEnv::wedged` (default: the process exits and is respawned).
//! Panics in native functions are caught and become script errors.

mod conditions;
mod host;
mod measure;
mod outlet;
mod recorder;
mod timers;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::hal::Reactor;
use chibio_clock::{Clock, MonoTime};

use crate::adapters::measure::Measure;
use crate::adapters::{HealthRegistry, RawAdapters};
use crate::store::Store;

pub use chibio_script::{Declarations, EventSpec, Limits, ScriptInfo};
use chibio_script::ScriptEnv;
pub use host::{RestoreData, ScriptHost, ScriptKey, StartOptions};
pub use outlet::{IN_HANDLER_AFTER, LoopTimers, SinkOpener, stamp_of, var_entries};
pub use recorder::{EventKind, MemoryRecorder, NullRecorder, Recorded, Recorder, ThreadRecorder, take_thread_events};

/// What measurements and timed actions run against.
pub struct Hardware {
    pub measure: Measure,
    pub adapters: Arc<RawAdapters>,
    pub reactor: Arc<dyn Reactor>,
    /// Timed actions in flight (`pump_run` / `pulse`), by tag.
    pub(crate) actions: Mutex<Actions>,
}

/// The timed actions this process started and not yet saw end
/// (docs/controlscripts.md, "Timed actions"). Not persisted: after a reactor process restart
/// their completions are not delivered (the HAL still stops them).
#[derive(Default)]
pub(crate) struct Actions {
    pub next_tag: u64,
    pub pending: HashMap<u64, PendingAction>,
    /// The HAL's `instance_id` and the last completion `seq` seen.
    pub instance: Option<u64>,
    pub last_seq: u64,
}

pub(crate) struct PendingAction {
    pub script: String,
    /// The resource namespace (`pump2`, `led_d`, `uv`, …).
    pub ns: String,
    /// The event to emit when it ends (`<script>.<done>`).
    pub done: Option<String>,
    /// The event's arguments.
    pub args: Vec<serde_json::Value>,
    /// Requested duration (s).
    pub requested: f64,
}

impl Actions {
    pub fn register(&mut self, a: PendingAction) -> u64 {
        self.next_tag += 1;
        let t = self.next_tag;
        self.pending.insert(t, a);
        t
    }
}

impl Hardware {
    /// Measurement functions on `reactor`, reporting `boot_epoch`s to the
    /// adapters (so a power loss seen by a measurement triggers a re-apply).
    pub fn new(
        reactor: Arc<dyn Reactor>,
        clock: Arc<dyn Clock>,
        adapters: Arc<RawAdapters>,
    ) -> Arc<Hardware> {
        let a = adapters.clone();
        let measure = Measure::new(reactor.clone(), clock)
            .with_epoch_observer(Arc::new(move |e| a.observe_boot_epoch(e)));
        Arc::new(Hardware {
            measure,
            adapters,
            reactor,
            actions: Mutex::new(Actions::default()),
        })
    }
}

/// Everything the runtime needs from its surroundings.
pub struct RuntimeEnv {
    pub store: Arc<Store>,
    pub clock: Arc<dyn Clock>,
    /// The adapters' liveness registry (script owners are marked here).
    pub health: Arc<HealthRegistry>,
    /// `None`: measurements and timed actions fail with a script error.
    pub hardware: Option<Arc<Hardware>>,
    pub recorder: Arc<dyn Recorder>,
    pub limits: Limits,
    /// Called (once per wedged script, from the monitor thread) with a
    /// description when a script thread is wedged and cannot be cancelled.
    /// The default logs and exits the process (non-zero) so that the
    /// supervisor respawns it and the run resumes from the checkpoint.
    pub wedged: Arc<dyn Fn(&str) + Send + Sync>,
    /// How the script threads and the monitor open their sinks
    /// (docs/datasink.md 2); `None`: they send nothing (tests).
    pub data: Option<SinkOpener>,
}

/// Exit code of a reactor process that restarts itself because a script
/// thread is wedged.
pub const EXIT_WEDGED: i32 = 70;

/// The `tracing` target of a script's failed run (a warning with the fields
/// `script`, `handler`, `error` (the bare message), `line`, `column`). A failure goes to the
/// process log (the journal), the script's status and the alerts; there is
/// no record. A script's own log lines have the target
/// [`chibio_script::LOG_TARGET`].
pub const FAILURE_TARGET: &str = "script_failure";

impl RuntimeEnv {
    /// An environment without hardware, recording nothing, default limits.
    pub fn new(store: Arc<Store>, clock: Arc<dyn Clock>, health: Arc<HealthRegistry>) -> Self {
        RuntimeEnv {
            store,
            clock,
            health,
            hardware: None,
            recorder: Arc::new(NullRecorder),
            limits: Limits::default(),
            wedged: Arc::new(|what| {
                tracing::error!("{what}: restarting the process");
                std::process::exit(EXIT_WEDGED);
            }),
            data: None,
        }
    }

    pub fn with_data(mut self, open: SinkOpener) -> Self {
        self.data = Some(open);
        self
    }

    pub fn with_wedged(mut self, f: Arc<dyn Fn(&str) + Send + Sync>) -> Self {
        self.wedged = f;
        self
    }

    pub fn with_hardware(mut self, hw: Arc<Hardware>) -> Self {
        self.hardware = Some(hw);
        self
    }

    pub fn with_recorder(mut self, r: Arc<dyn Recorder>) -> Self {
        self.recorder = r;
        self
    }

    pub fn with_limits(mut self, l: Limits) -> Self {
        self.limits = l;
        self
    }
}

/// Experiment time ↔ monotonic time.
pub(crate) struct Timeline {
    clock: Arc<dyn Clock>,
    /// `(mono, t_exp)` at the same instant.
    base: Mutex<(MonoTime, f64)>,
}

impl Timeline {
    fn base(&self) -> (MonoTime, f64) {
        *self.base.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set(&self, t_exp: f64) {
        *self.base.lock().unwrap_or_else(|e| e.into_inner()) = (self.clock.now(), t_exp);
    }

    pub fn exp_now(&self) -> f64 {
        let (m, e) = self.base();
        e + (self.clock.now() - m).as_secs_f64()
    }

    pub fn mono_of(&self, t: f64) -> MonoTime {
        let (m, e) = self.base();
        // (Rounding is absorbed by the `EPS` slack of the due check.)
        m + Duration::from_secs_f64((t - e).max(0.0))
    }
}

/// The shared environment (internal).
pub(crate) struct Env {
    /// What the scripts' engines see.
    pub script: Arc<ScriptEnv>,
    pub store: Arc<Store>,
    pub clock: Arc<dyn Clock>,
    pub health: Arc<HealthRegistry>,
    pub hardware: Option<Arc<Hardware>>,
    pub recorder: Arc<dyn Recorder>,
    pub limits: Limits,
    pub wedged: Arc<dyn Fn(&str) + Send + Sync>,
    pub data: Option<SinkOpener>,
    pub timeline: Timeline,
    pub paused: AtomicBool,
}

impl Env {
    fn new(e: RuntimeEnv) -> Arc<Env> {
        let script = Arc::new(ScriptEnv {
            clock: e.clock.clone(),
            limits: e.limits.clone(),
            vars: e.store.clone(),
            hardware: e.hardware.is_some(),
            #[cfg(not(test))]
            extend: None,
            #[cfg(test)]
            extend: Some(register_test_block),
            throttle: Some(throttle),
        });
        Arc::new(Env {
            script,
            timeline: Timeline {
                clock: e.clock.clone(),
                base: Mutex::new((e.clock.now(), 0.0)),
            },
            store: e.store,
            clock: e.clock,
            health: e.health,
            hardware: e.hardware,
            recorder: e.recorder,
            limits: e.limits,
            wedged: e.wedged,
            data: e.data,
            paused: AtomicBool::new(false),
        })
    }
}

/// The scripts' progress callback (between two Rhai operations, no lock
/// held): a script thread that ran its real-time budget (50 ms) without a
/// pause sleeps 1 s here (design.md 11.6, [`chibio_cq::rt::throttle_point`]).
///
/// It also calls the thread's progress hook (every [`PROGRESS_EVERY`]
/// calls): a script thread's `in_handler` (review G9).
fn throttle(script: &str) {
    let n = PROGRESS_TICKS.with(|t| {
        let n = t.get().wrapping_add(1);
        t.set(n);
        n
    });
    if n % PROGRESS_EVERY == 0 {
        progress_now();
    }
    if let Some(n) = chibio_cq::rt::throttle_point() {
        tracing::warn!(
            script,
            "ran {:?} at real-time priority without a pause: paused for {:?} ({n} time(s) so far)",
            chibio_cq::rt::Budget::THROTTLE.soft,
            chibio_cq::rt::THROTTLE_PAUSE
        );
    }
}

/// How many progress callbacks between two calls of the progress hook.
const PROGRESS_EVERY: u32 = 256;

thread_local! {
    static PROGRESS_TICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static PROGRESS: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// Sets this thread's progress hook (a script thread's, for `in_handler`).
pub(crate) fn set_progress_hook(f: Option<Box<dyn Fn()>>) {
    let _ = PROGRESS.try_with(|p| *p.borrow_mut() = f);
}

/// Calls this thread's progress hook, if any (also from host calls where a
/// run waits).
pub(crate) fn progress_now() {
    let _ = PROGRESS.try_with(|p| {
        if let Ok(p) = p.try_borrow() {
            if let Some(f) = p.as_ref() {
                f();
            }
        }
    });
}

/// Tests only: `test_block(secs)`, a native call that takes `secs` (stands in
/// for one that hangs). A stop interrupts it.
#[cfg(test)]
fn register_test_block(engine: &mut rhai::Engine, ctx: &Arc<chibio_script::engine::ScriptCtx>) {
    use chibio_script::engine::ScriptCtx;
    fn test_block(c: &ScriptCtx, secs: f64) -> Result<(), Box<rhai::EvalAltResult>> {
        c.runtime_call("test_block")?;
        let end = c.env.clock.now() + Duration::from_secs_f64(secs);
        c.env.clock.wait_until(Some(end), Some(&c.stop_sig));
        c.runtime_call("test_block")
    }
    let c = ctx.clone();
    engine.register_fn("test_block", move |s: f64| test_block(&c, s));
}
