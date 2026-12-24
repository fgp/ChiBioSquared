//! The reactor: one reactor's lifecycle in an experiment (design.md 6.3)
//! — join, resume chunks, run, stop — and the in-process
//! [`ReactorControl`] implementation.
//!
//! # Pieces
//! * [`Reactor`] owns the device's [`Store`], [`RawAdapters`] and
//!   [`ScriptHost`].
//! * **The adapters thread** (`device.rs`) owns the device's keys
//!   (docs/datasink.md 2): `hw.*`, `run/slot`, the HAL status keys and
//!   `status/alerts`. Besides the adapters' step it polls the HAL
//!   (`hal_info` and `info` every `poll_interval`, as split calls it never
//!   waits for, [`HalPoll`]), pauses and resumes a running reactor as its
//!   device goes and comes back, and expires manual sessions.
//! * Every script has its thread (`runtime`), which owns the script's keys;
//!   the script monitor owns `status/stalled/<s>`.
//! * The lanes (lifecycle, API, measure) own no keys: the events their calls
//!   make go out on their own sinks at the end of each call (`data.rs`).
//! * `control.rs` — `impl ReactorControl for Reactor`.
//!
//! # Locks and threads
//! * `life` (one mutex) serialises the lifecycle: `join`, `resume`, `run`,
//!   `stop`, `activate`, `deactivate`, pause/resume.
//!   Lifecycle API calls may wait for it (e.g. behind a compile); read-only
//!   API calls never take it.
//! * `status` (an `RwLock`) holds what `status()` and `lifecycle_state()`
//!   report and is updated at every transition; API reads take it briefly.
//!   It is a **leaf**: no other lock is taken while it is held.
//! * Lifecycle calls take `life` through `life_by`: they refuse once the
//!   shutdown began and, for those that start something, once their RPC
//!   deadline has passed while they waited (the client has already been
//!   told `Timeout`; see `Served`).
//! * The adapters thread only ever `try_lock`s `life` (it retries 50 ms
//!   later), so it never blocks behind a lifecycle call — on a
//!   `VirtualClock` it stays a well-behaved participant.
//! * No API call waits for a script thread, except `stop` (which shuts
//!   them down, as its order requires) and the shutdown.
//!
//! # Lifecycle (design.md 6.3)
//! ```text
//! idle ──join──► loaded ──resume × 0..n──► loaded ──run──► running ⇄ paused
//!  ▲                │                                         │
//!  └──── stop ──────┴──────────────── stop ───────────────────┘
//! ```
//! `paused` is `running` with the device not Ready (faulted, absent, HAL
//! down): no handler runs, state and timers are kept. Every message but
//! `join` carries the experiment and the join's random generation; one that
//! doesn't match is refused (`InvalidState`). `run` starts every script
//! inactive (a first start) or as the resume chunks say (`run/active`).
//!
//! # Experiment time
//! Experiment time is the experiment's (not the device's): `CLOCK_BOOTTIME`
//! plus the offset of the experiment's current boot, which the manager
//! sends with every `join` (with the boot's segment). A restart of the
//! process in the same boot gets the same offset, so time continues
//! exactly; after a reboot the manager's new row continues it. There is no
//! wall clock and no clock trust.
//!
//! # Data (docs/datasink.md)
//! The reactor stores nothing: every owner thread sends its keys and events
//! to the datalogger on its own connection, with checkpoints, never
//! waiting for it. It makes no commit checkpoints; the manager confirms
//! with the datalogger. At the process start the adapters thread clears
//! the device's script keys in the live view, at `stop` the lifecycle lane
//! does. Pending one-shots and queued events are memory only: a restart
//! loses them.
//!
//! # Crash semantics
//! Dropping a `Reactor` without [`Reactor::shutdown`] behaves like a
//! crash: threads stop, leases are released (the datalogger keeps each
//! connection's last checkpointed state). Tests use that to simulate
//! crashes.

mod control;
mod data;
mod device;
mod library;
mod manual;
mod poll;
mod served;
pub use crate::adapters::ops::{CqHalOps, HalOpsFactory};
pub use poll::{CqHalPoll, HAL_POLL_DEADLINE, HalPoll, HalPollFactory, PollResult, SyncHalPoll};
pub use served::{Served, serve};

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::time::{Duration, Instant};

use chibio_api::RAW_RESOURCES;
use chibio_api::control::{
    ControlError, ControlResult, ExperimentRef, JoinRequest, LifecyclePhase, LifecycleState,
    ResumeChunk, RunRequest, RunState, ScriptRow, StopReport,
};
use chibio_api::data::{TimerState, events};
use chibio_api::hal::{Controller, LedVersion, ReactorInfo, ReactorState};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{ClearPattern, Entry, EventRecord, PlainValue, keys};
use chibio_api::vars::{Owner, Value, VarName};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};
use chibio_cq::services::datalogger::Reconnects;
use serde_json::json;

use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::adapters::{AdapterConfig, AdapterThread, HealthRegistry, ManualTable, RawAdapters, SessionLiveness};
use crate::runtime::{EventKind, Hardware, Limits, Recorder, RestoreData, RuntimeEnv, ScriptHost, StartOptions, ThreadRecorder, stamp_of};
use crate::store::{Store, StoreEvent};
use data::DataTarget;

/// How long a clean shutdown waits for the lifecycle lock.
const SHUTDOWN_LIFE_WAIT: Duration = Duration::from_secs(10);
/// The adapters thread checkpoints at most this often (docs/datasink.md 4).
pub const CHECKPOINT_DELAY: Duration = Duration::from_secs(1);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The time of a run: the experiment's current boot (its `time_base` row,
/// written by the manager) as the manager sent it at the join. Experiment
/// time is `CLOCK_BOOTTIME` (s) plus `offset`; a restart of the process in
/// the same boot gets the same offset, so time continues exactly
/// (docs/design.md, "Experiment time and the time base").
#[derive(Clone, Debug, PartialEq)]
pub struct TimeBase {
    /// `exp - boot` of the boot's row (s).
    pub offset: f64,
    /// The row's segment (one per boot of the experiment).
    pub segment: u32,
}

impl TimeBase {
    /// Experiment time now.
    pub fn t_exp(&self, clock: &dyn Clock) -> f64 {
        clock.boot_ns() as f64 / 1e9 + self.offset
    }
}

/// What [`ReactorConfig::on_wedged`] calls, with what is wedged.
pub type WedgeHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Settings of a reactor.
#[derive(Clone)]
pub struct ReactorConfig {
    pub device_id: DeviceId,
    pub limits: Limits,
    /// HAL `info` poll interval (default 2 s).
    pub poll_interval: Duration,
    /// A manual-control session that is not renewed for this long is released
    /// and its outputs go safe (default 10 s).
    pub manual_session_ttl: Duration,
    /// The adapters thread's HAL poll (default: [`SyncHalPoll`], blocking
    /// calls of the controller, for an in-process HAL; the reactor process
    /// passes [`CqHalPoll`]).
    pub hal_poll: Option<HalPollFactory>,
    /// The adapters' HAL calls (default: blocking calls of the reactor
    /// handle, for an in-process HAL; the reactor process passes
    /// [`CqHalOps`](crate::adapters::ops::CqHalOps), split calls).
    pub hal_ops: Option<HalOpsFactory>,
    /// The data sinks' reconnect counter (default: the process's; tests
    /// with several simulated processes give each its own).
    pub reconnects: Arc<Reconnects>,
    /// What happens when a script is wedged (default `None`: the process
    /// restarts; tests that wedge a script give a hook).
    pub on_wedged: Option<WedgeHook>,
}

impl std::fmt::Debug for ReactorConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReactorConfig")
            .field("device_id", &self.device_id)
            .field("limits", &self.limits)
            .field("poll_interval", &self.poll_interval)
            .field("manual_session_ttl", &self.manual_session_ttl)
            .finish_non_exhaustive()
    }
}

impl ReactorConfig {
    pub fn new(device_id: DeviceId) -> Self {
        ReactorConfig {
            device_id,
            limits: Limits::default(),
            poll_interval: Duration::from_secs(2),
            manual_session_ttl: Duration::from_secs(10),
            hal_poll: None,
            hal_ops: None,
            reconnects: Reconnects::process(),
            on_wedged: None,
        }
    }
}

/// The experiment this reactor has joined (`loaded` or `running`).
struct Joined {
    experiment: ExperimentRef,
    generation: u64,
    scripts: Vec<ScriptRow>,
    /// The experiment's current boot (`join`).
    time: TimeBase,
    /// The resume chunks received, by index.
    chunks: BTreeMap<u32, Vec<Entry>>,
    /// A chunk index arrived twice: `run` is refused.
    repeated: Option<u32>,
    /// `run` succeeded: the host is started.
    running: bool,
}

#[derive(Default)]
struct Life {
    joined: Option<Joined>,
}

/// Consecutive failed HAL polls (every `poll_interval`, 2 s) before the run
/// is paused, unless the HAL refuses the connection. The HAL is then hung:
/// the adapters drop their HAL connection (and again after every further
/// `HAL_POLL_FAILURES` failed polls), which ends every call still out on
/// it (docs/design.md 6.5).
const HAL_POLL_FAILURES: u32 = 3;

/// The alert about a locked heater starts with this; it goes when the lock does.
const HEATER_LOCKED_ALERT: &str = "heater locked";

struct StatusCell {
    run_state: RunState,
    /// What `lifecycle_state` answers (phase, experiment, generation).
    lifecycle: LifecycleState,
    info: Option<ReactorInfo>,
    hal_ok: bool,
    /// Consecutive failed polls (see [`HAL_POLL_FAILURES`]).
    hal_poll_failures: u32,
    /// `HalInfo::started_at` of the HAL process last talked to: a different
    /// value after an outage means the HAL restarted (its `boot_epoch` starts
    /// at 1 again, so the epoch comparison alone can miss it).
    hal_started: Option<EpochMs>,
    /// A HAL restart was detected and the outputs have not been re-applied
    /// yet (kept until the device is Ready again: the restart is detected
    /// once, possibly while the device is still initialising).
    reapply_pending: bool,
}

/// Distinguishes the reactors of a process (their lane sinks).
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) struct Inner {
    id: u64,
    cfg: ReactorConfig,
    device: DeviceId,
    clock: Arc<dyn Clock>,
    store: Arc<Store>,
    adapters: Arc<RawAdapters>,
    hw: Arc<Hardware>,
    host: ScriptHost,
    recorder: Arc<dyn Recorder>,
    data: DataTarget,
    life: Mutex<Life>,
    status: RwLock<StatusCell>,
    /// The adapters thread's wake.
    wake: Signal,
    /// Events the adapters thread sends that other threads make
    /// (`ownership_changed` of a raw namespace, `manual_released`;
    /// docs/datasink.md, review G5).
    device_events: Arc<Mutex<Vec<EventRecord>>>,
    /// Live manual sessions: id -> the time by which it must be renewed
    /// (`manual.rs`). Not persisted.
    /// Shared with the adapters (`SessionLiveness`): a session whose
    /// deadline passed is dead for them whatever the adapters thread does.
    manual: ManualTable,
    /// Set first thing in [`Reactor::shutdown`]: from then on no
    /// lifecycle operation acts.
    shutting_down: AtomicBool,
    started: MonoTime,
    /// The run's time base (from `run` to `stop`).
    time: Mutex<Option<TimeBase>>,
}

/// One reactor. See the module docs.
pub struct Reactor {
    inner: Arc<Inner>,
    adapters: Mutex<Option<AdapterThread>>,
}

/// A lane call: the events it made go out when it ends.
struct LaneCall<'a>(&'a Inner);

impl Drop for LaneCall<'_> {
    fn drop(&mut self) {
        data::flush_lane(self.0.id, &self.0.data, stamp_of(&*self.0.clock));
    }
}

impl Reactor {
    /// Builds the store (safety from the HAL's `hal_info`, the defaults if the HAL
    /// is unreachable), adapters and runtime, and starts the adapters
    /// thread. Starts `idle`. `datalogger`: the datalogger's stack socket.
    pub fn new(
        cfg: ReactorConfig,
        clock: Arc<dyn Clock>,
        hal: Arc<dyn Controller>,
        datalogger: PathBuf,
    ) -> ControlResult<Arc<Reactor>> {
        let device = cfg.device_id.clone();
        let reactor = hal.reactor(&device);
        let hal_info0 = hal.hal_info().ok();
        let hal_started = hal_info0.as_ref().map(|h| h.started_at);
        let safety = hal_info0.map(|h| h.safety).unwrap_or_default();
        let info = reactor.info().ok();
        let store = Store::new();
        {
            let c = clock.clone();
            store.set_stamp_source(Arc::new(move || stamp_of(&*c)));
        }
        declare_standard(
            &store,
            &safety,
            &DeviceFacts {
                id: device.to_string(),
                slot: info
                    .as_ref()
                    .and_then(|i| i.slot)
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                led_version: match info.as_ref().and_then(|i| i.led_version) {
                    Some(LedVersion::V2) => 2,
                    _ => 1,
                },
                boot_epoch: info.as_ref().map(|i| i.boot_epoch as i64).unwrap_or(0),
            },
        )?;
        let health = HealthRegistry::new();
        let manual: ManualTable = Arc::new(Mutex::new(BTreeMap::new()));
        let adapters = RawAdapters::new(
            store.clone(),
            reactor.clone(),
            clock.clone(),
            Arc::new(SessionLiveness::new(
                health.clone(),
                manual.clone(),
                clock.clone(),
            )),
            AdapterConfig::from_safety(&safety),
        );
        if let Some(f) = &cfg.hal_ops {
            adapters.set_ops(f());
        }
        let hw = Hardware::new(
            reactor.clone(),
            clock.clone(),
            adapters.clone(),
        );
        let data = DataTarget::new(datalogger, &device, cfg.reconnects.clone());
        // Filled in once `Inner` exists (the runtime is built before it).
        let wedge_cell: Arc<std::sync::OnceLock<std::sync::Weak<Inner>>> = Arc::default();
        let wc = wedge_cell.clone();
        let wedge_hook: Arc<dyn Fn(&str) + Send + Sync> = match cfg.on_wedged.clone() {
            Some(f) => f,
            None => Arc::new(move |what| {
                if let Some(i) = wc.get().and_then(|w| w.upgrade()) {
                    i.restart_for_wedged(what);
                }
            }),
        };
        let recorder: Arc<dyn Recorder> = {
            let c = clock.clone();
            let st = Arc::downgrade(&store);
            Arc::new(ThreadRecorder::new(
                Arc::new(move || stamp_of(&*c)),
                Arc::new(move || st.upgrade().and_then(|s| s.experiment())),
            ))
        };
        let env = RuntimeEnv::new(store.clone(), clock.clone(), health)
            .with_hardware(hw.clone())
            .with_recorder(recorder.clone())
            .with_data(data.opener())
            .with_limits(cfg.limits.clone())
            .with_wedged(wedge_hook.clone());
        let host = ScriptHost::new(env);
        let wake = adapters.wake_signal().clone();
        let device_events: Arc<Mutex<Vec<EventRecord>>> = Arc::default();
        subscribe_device(&store, &clock, &wake, &device_events);
        // Not ok until `hal_info()` succeeded too: the first poll retries it
        // and applies the real safety config.
        let hal_ok = info.is_some() && hal_started.is_some();
        let poll = cfg.hal_poll.clone().unwrap_or_else(|| SyncHalPoll::factory(hal.clone(), device.clone()));
        let inner = Arc::new(Inner {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            device,
            clock: clock.clone(),
            store,
            adapters: adapters.clone(),
            hw,
            host,
            recorder,
            data,
            life: Mutex::new(Life::default()),
            status: RwLock::new(StatusCell {
                run_state: RunState::Idle,
                lifecycle: LifecycleState { phase: LifecyclePhase::Idle, experiment: None, generation: None },
                info,
                hal_ok,
                hal_poll_failures: 0,
                hal_started,
                reapply_pending: false,
            }),
            wake,
            device_events,
            manual,
            shutting_down: AtomicBool::new(false),
            started: clock.now(),
            time: Mutex::new(None),
            cfg,
        });
        let _ = wedge_cell.set(Arc::downgrade(&inner));
        let weak = Arc::downgrade(&inner);
        let adt = adapters
            .spawn_with(move |ad| device::adapters_thread(weak, ad, poll))
            .map_err(|e| ControlError::Internal { message: format!("spawning the adapters thread: {e}") })?;
        Ok(Arc::new(Reactor { inner, adapters: Mutex::new(Some(adt)) }))
    }

    /// The variable store (tests, diagnostics).
    pub fn store(&self) -> &Arc<Store> {
        &self.inner.store
    }

    /// The script runtime (tests, diagnostics).
    pub fn host(&self) -> &ScriptHost {
        &self.inner.host
    }

    /// A lane call starts (see [`LaneCall`]).
    fn lane(&self) -> LaneCall<'_> {
        LaneCall(&self.inner)
    }

    /// Clean shutdown (SIGTERM): stops the scripts (each sends its last
    /// values as its thread ends), then the adapters thread (leases
    /// released: outputs go safe). No checkpoint of its own
    /// (docs/datasink.md 5.3): the run resumes from what each owner last
    /// checkpointed.
    ///
    /// Lifecycle calls that are still queued are refused from the first
    /// moment on. If the lifecycle lock cannot be taken within
    /// [`SHUTDOWN_LIFE_WAIT`] (a long `join` or `stop` is running), the
    /// threads are stopped without it.
    pub fn shutdown(&self) {
        self.inner.shutdown_run(SHUTDOWN_LIFE_WAIT);
        self.stop_threads();
    }

    /// Releases every lease now, without waiting for anything but the
    /// adapters' current HAL call (outputs go safe). For a shutdown that took
    /// too long or was interrupted by a second signal; idempotent.
    pub fn release_all(&self) {
        self.inner.shutting_down.store(true, Ordering::SeqCst);
        self.inner.adapters.shutdown();
    }

    /// [`join`](ReactorControl::join) unless `by` has passed by the time the
    /// lifecycle lock is obtained (the caller has given up).
    pub fn join_by(&self, request: JoinRequest, by: Instant) -> ControlResult<()> {
        let _l = self.lane();
        self.inner.join(request, Some(by))
    }

    /// [`add_script`](ReactorControl::add_script) with the caller's
    /// deadline (`None`: none).
    pub fn add_script_by(&self, experiment: &str, generation: u64, script: ScriptRow, by: Option<Instant>) -> ControlResult<()> {
        let _l = self.lane();
        self.inner.add_script(experiment, generation, script, by)
    }

    /// [`resume`](ReactorControl::resume) with the caller's deadline.
    pub fn resume_by(&self, chunk: ResumeChunk, by: Instant) -> ControlResult<()> {
        let _l = self.lane();
        self.inner.resume(chunk, Some(by))
    }

    fn stop_threads(&self) {
        let adt = lock(&self.adapters).take();
        self.inner.host.stop();
        if let Some(a) = adt {
            a.stop();
        }
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        // Crash semantics: nothing more is sent, no checkpoint. The adapters
        // thread goes first: the script threads' stop releases the outputs
        // in the store, and the adapters thread would send `hw.*` at 0
        // while the HAL still holds the leases (a resume restores them).
        let adt = lock(&self.adapters).take();
        if let Some(a) = adt {
            a.stop();
        }
        self.inner.host.stop();
        data::drop_lane(self.inner.id);
    }
}

/// The store hook of the adapters thread's keys and events: a change of
/// `hw.*` (a new value, a `record` override) wakes it; `ownership_changed` of
/// a raw namespace is queued for it (docs/datasink.md, review G5).
fn subscribe_device(store: &Arc<Store>, clock: &Arc<dyn Clock>, wake: &Signal, queue: &Arc<Mutex<Vec<EventRecord>>>) {
    let prev: Mutex<BTreeMap<String, Owner>> = Mutex::new(
        RAW_RESOURCES
            .iter()
            .filter_map(|(ns, _)| store.owner_of(ns).map(|o| (ns.to_string(), o)))
            .collect(),
    );
    let (clock, wake, queue) = (clock.clone(), wake.clone(), queue.clone());
    let st = Arc::downgrade(store);
    store.subscribe(Arc::new(move |ev: &StoreEvent| match ev {
        StoreEvent::Owner { namespace, owner } if !namespace.contains('.') => {
            let from = lock(&prev).insert(namespace.clone(), owner.clone()).unwrap_or(Owner::None);
            let data = json!({"resource": namespace, "from": from.to_string(), "to": owner.to_string()});
            let exp = st.upgrade().and_then(|s| s.experiment());
            let e = EventRecord::immediate("runtime", events::OWNERSHIP_CHANGED, data).stamped(stamp_of(&*clock));
            lock(&queue).push(e.in_experiment(exp));
            wake.raise();
        }
        // (Only a change: the step itself writes some keys again and again,
        // `hw.boot_epoch` after every HAL call.)
        StoreEvent::Value { name, old, new } if old != new && name.namespace() == chibio_api::vars::DEVICE_NAMESPACE => {
            wake.raise();
        }
        StoreEvent::Meta { name } if name.namespace() == chibio_api::vars::DEVICE_NAMESPACE => {
            wake.raise();
        }
        _ => {}
    }));
}

impl Inner {
    /// The lifecycle lock for an API call. Refuses once the shutdown began
    /// and once the caller's deadline `by` has passed: a call that waited for
    /// the lock longer than its RPC deadline (the client has been told
    /// `Timeout`) must not act afterwards.
    fn life_by(&self, by: Option<Instant>) -> ControlResult<MutexGuard<'_, Life>> {
        let life = lock(&self.life);
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(ControlError::Unavailable {
                message: "the reactor is shutting down".into(),
            });
        }
        if by.is_some_and(|t| Instant::now() >= t) {
            return Err(ControlError::Timeout {
                message: "the request's deadline passed while it waited for the lifecycle lock"
                    .into(),
            });
        }
        Ok(life)
    }

    fn set_run_state(&self, s: RunState) {
        self.status
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .run_state = s;
    }

    fn run_state(&self) -> RunState {
        self.status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .run_state
            .clone()
    }

    /// Publishes the lifecycle snapshot (`lifecycle_state`, `status`) of
    /// `life`.
    fn publish_phase(&self, life: &Life, run_state: RunState) {
        let lifecycle = match &life.joined {
            None => LifecycleState { phase: LifecyclePhase::Idle, experiment: None, generation: None },
            Some(j) => LifecycleState {
                phase: if j.running { LifecyclePhase::Running } else { LifecyclePhase::Loaded },
                experiment: Some(j.experiment.folder.clone()),
                generation: Some(j.generation),
            },
        };
        let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
        st.lifecycle = lifecycle;
        st.run_state = run_state;
    }

    /// `lifecycle_state()`: the snapshot, never the lifecycle lock.
    pub(crate) fn lifecycle_state(&self) -> LifecycleState {
        self.status.read().unwrap_or_else(|e| e.into_inner()).lifecycle.clone()
    }

    fn device_ready(&self) -> bool {
        let st = self.status.read().unwrap_or_else(|e| e.into_inner());
        st.hal_ok
            && st
                .info
                .as_ref()
                .is_some_and(|i| i.state == ReactorState::Ready)
    }

    /// Why the device is not usable (`None` = Ready).
    fn unavailable_reason(&self) -> Option<(String, String)> {
        let st = self.status.read().unwrap_or_else(|e| e.into_inner());
        if !st.hal_ok {
            return Some(("hal_unavailable".into(), "HAL unavailable".into()));
        }
        match st.info.as_ref().map(|i| &i.state) {
            None => Some(("unknown".into(), "device not known to the HAL".into())),
            Some(ReactorState::Ready) => None,
            Some(ReactorState::Absent) => Some(("absent".into(), "device absent".into())),
            Some(ReactorState::Faulted { reason }) => {
                Some(("faulted".into(), format!("device faulted: {reason}")))
            }
        }
    }

    /// An event of the calling thread (sent by its owner: a lane at the
    /// end of its call, the adapters thread at the end of its step).
    fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        self.recorder.event(EventKind::Immediate, source, event, data);
    }

    /// An event the adapters thread sends, made on another thread
    /// (`manual_released`, docs/datasink.md, review G5).
    fn device_event(&self, source: &str, event: &str, data: serde_json::Value) {
        let e = EventRecord::immediate(source, event, data).stamped(stamp_of(&*self.clock));
        lock(&self.device_events).push(e.in_experiment(self.store.experiment()));
        self.wake.raise();
    }

    /// The alerts (`status/alerts`): the heater lock, a pause.
    fn alerts(&self) -> Vec<String> {
        let st = self.status.read().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        if let Some(l) = st.info.as_ref().and_then(|i| i.heater_lock.as_ref()) {
            out.push(format!("{HEATER_LOCKED_ALERT}: {l:?}"));
        }
        if let RunState::Paused { reason } = &st.run_state {
            out.push(format!("run paused: {reason}"));
        }
        out
    }

    /// Applies a HAL poll's results (on the adapters thread): status, slot
    /// changes, heater lock, boot epoch, the outputs after a HAL restart.
    fn apply_poll(&self, (hal_info, res): PollResult) {
        let (prev, prev_ok) = {
            let st = self.status.read().unwrap_or_else(|e| e.into_inner());
            (st.info.clone(), st.hal_ok)
        };
        match res {
            Ok(info) => {
                let mut hal_restarted = false;
                // `hal_ok` only once `hal_info()` succeeded, so a failed call is
                // retried at the next poll.
                // Every poll: a HAL restarted between two polls is only
                // visible through `started_at` (its `boot_epoch` starts at 1
                // again, and the outage may fall between polls).
                let mut health_ok = prev_ok;
                if let Ok(h) = hal_info {
                    health_ok = true;
                    let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
                    let changed = st.hal_started != Some(h.started_at);
                    if changed && st.hal_started.is_some() {
                        st.reapply_pending = true;
                    }
                    st.hal_started = Some(h.started_at);
                    drop(st);
                }
                if info.state == ReactorState::Ready {
                    let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
                    hal_restarted = std::mem::take(&mut st.reapply_pending);
                }
                self.adapters.apply_info(&info);
                if let Some(p) = &prev {
                    if p.slot.is_some() && info.slot.is_some() && p.slot != info.slot {
                        tracing::info!(from = ?p.slot, to = ?info.slot, "device moved to another slot");
                        self.event(
                            "runtime",
                            events::SLOT_CHANGED,
                            json!({"from": p.slot.map(|s| s.to_string()), "to": info.slot.map(|s| s.to_string())}),
                        );
                    }
                    if (p.boot_epoch != info.boot_epoch || hal_restarted)
                        && info.state == ReactorState::Ready
                    {
                        self.adapters.observe_boot_epoch(info.boot_epoch);
                        if hal_restarted {
                            tracing::warn!("the HAL restarted: re-applying all desired outputs");
                            self.adapters.force_reapply();
                        }
                        if lock_try(&self.life).is_none_or(|l| l.joined.as_ref().is_some_and(|j| j.running)) {
                            self.event(
                                "runtime",
                                events::OUTPUTS_REAPPLIED,
                                json!({"boot_epoch": info.boot_epoch, "hal_restarted": hal_restarted}),
                            );
                        }
                    }
                    match (&p.heater_lock, &info.heater_lock) {
                        (None, Some(l)) => {
                            self.event("hal", events::HEATER_LOCKED, serde_json::to_value(l).unwrap_or_default());
                        }
                        (Some(_), None) => {
                            self.event("hal", events::HEATER_UNLOCKED, json!({}));
                        }
                        _ => {}
                    }
                }
                let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
                st.info = Some(info);
                st.hal_ok = health_ok;
                st.hal_poll_failures = 0;
            }
            Err(e) => {
                let absent = matches!(e, chibio_api::hal::HalError::Absent { .. });
                let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
                if absent {
                    // The HAL answered: the device is unknown/absent.
                    st.hal_ok = true;
                    st.hal_poll_failures = 0;
                    if let Some(i) = st.info.as_mut() {
                        i.state = ReactorState::Absent;
                        i.slot = None;
                    }
                } else {
                    // Debounce: a timeout does not
                    // mean the HAL is gone, and a pause costs an alert and two
                    // event records. A refused connection
                    // (`Unavailable`) means the process is gone: no delay.
                    st.hal_poll_failures = st.hal_poll_failures.saturating_add(1);
                    let gone = matches!(e, chibio_api::hal::HalError::Unavailable { .. });
                    if gone || st.hal_poll_failures >= HAL_POLL_FAILURES {
                        if st.hal_ok {
                            tracing::warn!(
                                "HAL unavailable: {e} ({} failed polls)",
                                st.hal_poll_failures
                            );
                        }
                        st.hal_ok = false;
                        // Hung (not gone: a refused connection is gone
                        // already): drop the connection, so nothing waits
                        // on it (a script's timed-action start gets
                        // `Unavailable`); the next calls connect anew. If
                        // the HAL still does not answer, the polls fail
                        // again and the next drop follows after as many.
                        if !gone && st.hal_poll_failures % HAL_POLL_FAILURES == 0 {
                            self.adapters.drop_hal_connection();
                        }
                    } else {
                        tracing::warn!(
                            "HAL poll failed ({}/{HAL_POLL_FAILURES}): {e}",
                            st.hal_poll_failures
                        );
                    }
                }
            }
        }
    }

    /// Pauses a running reactor whose device is not Ready, resumes a paused
    /// one whose device is back (on the adapters thread). `false` if the
    /// lifecycle lock was busy (retry soon).
    fn housekeeping(&self) -> bool {
        if self.shutting_down.load(Ordering::SeqCst) {
            // Nothing may start or resume after the shutdown began.
            return true;
        }
        let life = match self.life.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return false,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
        };
        let ready = self.device_ready();
        match self.run_state() {
            RunState::Running if !ready => self.pause(),
            RunState::Paused { .. } if ready => {
                let info = self
                    .status
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .info
                    .clone();
                tracing::info!("device ready again: resuming the run");
                self.event(
                    "runtime",
                    events::DEVICE_READY,
                    json!({
                        "slot": info.as_ref().and_then(|i| i.slot).map(|s| s.to_string()),
                        "boot_epoch": info.as_ref().map(|i| i.boot_epoch),
                    }),
                );
                self.host.resume();
                self.set_run_state(RunState::Running);
            }
            _ => {}
        }
        drop(life);
        true
    }

    /// Pauses the run (the device is not Ready). Under the lifecycle lock.
    fn pause(&self) {
        let (state, reason) = self.unavailable_reason().unwrap_or_default();
        tracing::warn!("pausing the run: {reason}");
        self.host.pause();
        self.event(
            "runtime",
            events::DEVICE_UNAVAILABLE,
            json!({"state": state, "reason": reason}),
        );
        self.set_run_state(RunState::Paused { reason });
        self.wake.raise();
    }

    /// The adapters thread's keys (docs/datasink.md 2): `hw.*`, `run/slot`,
    /// the HAL status keys and `status/alerts`. `stamp`: of the keys that
    /// are not variables; they are tagged with the experiment the reactor
    /// runs now, the variables with that of their last change (design.md
    /// 6.10).
    fn device_entries(&self, stamp: u64) -> Vec<Entry> {
        use chibio_api::stream::{KeyKind, Meta};
        let mut out = Vec::new();
        for v in self.store.vars_of(chibio_api::vars::DEVICE_NAMESPACE) {
            crate::runtime::var_entries(&v, &mut out);
        }
        let experiment = self.store.experiment();
        let alerts = self.alerts();
        let adapter_epoch = self.adapters.status().boot_epoch;
        let st = self.status.read().unwrap_or_else(|e| e.into_inner());
        let info = st.info.as_ref();
        let slot = info.and_then(|x| x.slot);
        out.push(Entry {
            key: keys::RUN_SLOT.into(),
            value: slot.map(|s| PlainValue::String(s.to_string())),
            meta: Some(Meta::new(KeyKind::Run)),
            stamp,
            experiment,
        });
        let paused = match &st.run_state {
            RunState::Paused { reason } => Some(reason.clone()),
            _ => None,
        };
        let parts: [(&str, serde_json::Value); 8] = [
            ("device_id", json!(self.device)),
            ("slot", json!(slot)),
            ("hal_state", json!(info.map(|x| x.state.clone()))),
            ("led_version", json!(info.and_then(|x| x.led_version))),
            ("boot_epoch", json!(adapter_epoch.or(info.map(|x| x.boot_epoch)).unwrap_or(0))),
            ("heater_lock", json!(info.and_then(|x| x.heater_lock.clone()))),
            ("paused", json!(paused)),
            ("alerts", json!(alerts)),
        ];
        let meta = Meta::new(KeyKind::Status);
        for (k, v) in parts {
            let value = PlainValue::from_json(&v);
            out.push(Entry { key: keys::status(k), value, meta: Some(meta.clone()), stamp, experiment });
        }
        out
    }

    // -----------------------------------------------------------------------
    // The lifecycle (design.md 6.3)
    // -----------------------------------------------------------------------

    /// The joined experiment if `experiment` and `generation` name it
    /// (`InvalidState` otherwise: a delayed or stale message).
    fn matching<'a>(life: &'a mut Life, experiment: &str, generation: u64) -> ControlResult<&'a mut Joined> {
        match life.joined.as_mut() {
            Some(j) if j.experiment.folder == experiment && j.generation == generation => Ok(j),
            Some(j) => Err(ControlError::InvalidState {
                message: format!(
                    "the reactor has joined {} (generation {}), not {experiment} (generation {generation})",
                    j.experiment.folder, j.generation
                ),
            }),
            None => Err(ControlError::InvalidState {
                message: format!("the reactor has not joined {experiment}"),
            }),
        }
    }

    /// `join`, only in `idle`: ends every manual session, reads, checks and
    /// compiles the scripts; `loaded`. A refusal leaves it `idle` (the
    /// manager records the error, docs/datasink.md 3).
    pub(crate) fn join(&self, req: JoinRequest, by: Option<Instant>) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        if let Some(j) = &life.joined {
            return Err(ControlError::InvalidState {
                message: format!("the reactor has joined {} already; stop it first", j.experiment.folder),
            });
        }
        self.end_manual_sessions();
        let res = self.check_join(&req).and_then(|sources| {
            let pairs: Vec<(String, String)> =
                sources.into_iter().map(|(row, src)| (row.name, src)).collect();
            self.host.load(&pairs)
        });
        if let Err(e) = res {
            tracing::warn!(experiment = %req.experiment.folder, "join refused: {e}");
            return Err(e);
        }
        tracing::info!(experiment = %req.experiment.folder, generation = req.generation, "joined: loaded");
        life.joined = Some(Joined {
            experiment: req.experiment,
            generation: req.generation,
            scripts: req.scripts,
            time: TimeBase { offset: req.time_offset_s, segment: req.segment },
            chunks: BTreeMap::new(),
            repeated: None,
            running: false,
        });
        self.publish_phase(&life, RunState::Loaded);
        Ok(())
    }

    /// `resume`, only in `loaded`: keeps one chunk; nothing is applied
    /// before `run`.
    pub(crate) fn resume(&self, chunk: ResumeChunk, by: Option<Instant>) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        let j = Self::matching(&mut life, &chunk.experiment, chunk.generation)?;
        if j.running {
            return Err(ControlError::InvalidState { message: "the reactor is running already".into() });
        }
        if j.chunks.insert(chunk.index, chunk.entries).is_some() {
            j.repeated.get_or_insert(chunk.index);
        }
        Ok(())
    }

    /// `run`, only in `loaded`: a first start (`chunks = 0`: every script
    /// inactive) or a resume from the chunks. Refused, staying `loaded`,
    /// unless every chunk from 0 to `chunks - 1` arrived exactly once.
    pub(crate) fn run(&self, req: RunRequest) -> ControlResult<()> {
        let mut life = self.life_by(None)?;
        let j = Self::matching(&mut life, &req.experiment, req.generation)?;
        if j.running {
            return Err(ControlError::InvalidState { message: "the reactor is running already".into() });
        }
        let refuse = |message: String| Err(ControlError::InvalidState { message });
        if let Some(i) = j.repeated {
            return refuse(format!("resume chunk {i} arrived twice"));
        }
        if let Some(i) = (0..req.chunks).find(|i| !j.chunks.contains_key(i)) {
            return refuse(format!("resume chunk {i} of {} is missing", req.chunks));
        }
        if let Some(i) = j.chunks.keys().find(|i| **i >= req.chunks) {
            return refuse(format!("resume chunk {i} is beyond the {} announced", req.chunks));
        }
        let first = req.chunks == 0;
        let time = j.time.clone();
        let segment = time.segment;
        let restore = if first {
            None
        } else {
            // Copied, not taken: a start that fails leaves the chunks for a
            // repeated `run`.
            let mut r = restored(j.chunks.values().flatten().cloned());
            // Timers only of the scripts that were on (docs/datasink.md 6):
            // an inactive script's timer keys may be stale.
            let active = r.active.clone();
            r.timers.retain(|s, _| active.contains(s));
            Some(r)
        };
        *lock(&self.time) = Some(time.clone());
        let t_exp = time.t_exp(&*self.clock);
        // From now on every change and event belongs to the experiment. At
        // a first start so does every variable the reactor brings into it
        // (design.md 6.10); a resume re-tags nothing: what it restores is
        // written with the id, the rest is stored from the first start (or
        // written again: the next measurement), and a resume that fails
        // leaves no idle value tagged to overwrite the stored state.
        if first {
            self.store.join_experiment(req.experiment_id);
        } else {
            self.store.set_experiment(Some(req.experiment_id));
        }
        // Paused until the run is set up: no handler runs before.
        if let Err(e) = self.host.start(StartOptions { t_exp, restore, paused: true }) {
            *lock(&self.time) = None;
            self.store.set_experiment(None);
            return Err(e);
        }
        j.running = true;
        j.chunks.clear();
        let experiment = j.experiment.folder.clone();
        if first {
            // (Only names and hashes: the scripts' declarations are in the
            // experiment's `scripts` table, and the event must fit a message.)
            let scripts: BTreeMap<String, String> =
                j.scripts.iter().map(|r| (r.name.clone(), r.sha256.clone())).collect();
            self.event("runtime", events::JOINED, json!({"scripts": scripts}));
        } else {
            self.event("runtime", events::RESUME, json!({"segment": segment}));
        }
        tracing::info!(%experiment, first, segment, "running");
        self.publish_phase(&life, RunState::Running);
        if self.device_ready() {
            self.host.resume();
        } else {
            self.pause();
        }
        self.wake.raise();
        Ok(())
    }

    /// `stop`, from any phase: script threads shut down (each sends its
    /// last values), manual sessions ended, leases released, `hw.*`
    /// `record` overrides back to the declarations; the live view's script
    /// keys cleared; `idle`. All of it still belongs to the experiment
    /// (tagged with its id when written, design.md 6.10); from then on
    /// nothing does. Answers the `hw.*` values the stop changed, which the
    /// adapters thread reports after it ([`StopReport`]).
    pub(crate) fn stop(&self, experiment: &str, generation: u64) -> ControlResult<StopReport> {
        let mut life = self.life_by(None)?;
        if life.joined.is_none() {
            return Ok(StopReport::default());
        }
        let running = Self::matching(&mut life, experiment, generation)?.running;
        let since = self.store.stamp_now();
        if running {
            // Every script off (`script_deactivated {by: experiment_end}`),
            // then the threads shut down: each sends its last values as it
            // ends, and the scripts' resources are released (outputs off).
            self.host.deactivate_all("experiment_end");
            self.host.stop();
        }
        self.end_manual_sessions();
        self.store.clear_record_overrides(chibio_api::vars::DEVICE_NAMESPACE);
        self.host.unload();
        *lock(&self.time) = None;
        life.joined = None;
        self.publish_phase(&life, RunState::Idle);
        // An idle reactor shows no scripts (docs/datasink.md 3).
        data::lane_clear(self.id, &self.data, ClearPattern::script_keys(), stamp_of(&*self.clock));
        let report = self.stop_report(since);
        self.store.set_experiment(None);
        self.wake.raise();
        tracing::info!(%experiment, pending = report.pending.len(), "stopped: idle");
        Ok(report)
    }

    /// The `hw.*` variables written since `since` in the experiment the
    /// reactor still runs (the outputs `stop` released): the adapters thread
    /// sends them after `stop` returns. Each with its value and its full
    /// metadata as the release wrote them (the owner is none now), no
    /// `meta.record` keys. A released output is in it even if its value
    /// did not change (the release changed its owner, and stamped it); a
    /// variable the stop did not touch keeps its older stamp and is left
    /// out. One the sink skips (the datalogger has it already, the same
    /// value, metadata and id) is in the live view already.
    fn stop_report(&self, since: u64) -> StopReport {
        let Some(exp) = self.store.experiment() else { return StopReport::default() };
        let mut pending = Vec::new();
        for v in self.store.vars_of(chibio_api::vars::DEVICE_NAMESPACE) {
            if v.stamp < since || v.experiment != Some(exp) {
                continue;
            }
            let mut out = Vec::new();
            crate::runtime::var_entries(&v, &mut out);
            pending.extend(out.into_iter().filter(|e| keys::var_name(&e.key).is_some()));
        }
        StopReport { pending }
    }

    /// `ReactorControl::add_script`: while running (also paused) in the
    /// named run. The checks of `join` on the running set plus the new
    /// script ([`check_add`](Inner::check_add)), then the host adds it
    /// inactive (its thread sends its keys).
    pub(crate) fn add_script(
        &self,
        experiment: &str,
        generation: u64,
        row: ScriptRow,
        by: Option<Instant>,
    ) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        let j = Self::matching(&mut life, experiment, generation)?;
        if !j.running {
            return Err(ControlError::InvalidState {
                message: "the reactor is not running yet (loaded): scripts are added to a running reactor".into(),
            });
        }
        let source = self.check_add(j, &row)?;
        self.host.add(&row.name, &source)?;
        j.scripts.push(row.clone());
        tracing::info!(script = %row.name, path = %row.path, %experiment, "script added (inactive)");
        self.event(
            "runtime",
            events::SCRIPT_ADDED,
            json!({"script": row.name, "path": row.path, "sha256": row.sha256}),
        );
        Ok(())
    }

    /// `ReactorControl::activate_script`: only while running and not paused.
    pub(crate) fn activate(&self, name: &str) -> ControlResult<()> {
        let _life = self.life_by(None)?;
        match self.run_state() {
            RunState::Running => {}
            RunState::Paused { reason } => {
                return Err(ControlError::InvalidState {
                    message: format!("the reactor is paused ({reason}); scripts cannot be activated"),
                });
            }
            _ => {
                return Err(ControlError::InvalidState {
                    message: "the reactor is not running an experiment".into(),
                });
            }
        }
        self.host.activate(name)
    }

    /// `deactivate_script` / `deactivate_all` (`only`: one script): while
    /// running (or paused); `deactivate_all` is a no-op elsewhere. Never
    /// dropped for a passed deadline (it switches something off).
    pub(crate) fn deactivate(&self, only: Option<&str>) -> ControlResult<()> {
        let life = self.life_by(None)?;
        if life.joined.as_ref().is_some_and(|j| j.running) {
            match only {
                Some(n) => {
                    self.host.deactivate(n, "user")?;
                }
                None => {
                    self.host.deactivate_all("user");
                }
            }
            return Ok(());
        }
        match only {
            None => Ok(()),
            Some(_) => Err(ControlError::InvalidState {
                message: "the reactor is not running an experiment".into(),
            }),
        }
    }

    /// Whether the reactor is `loaded` (manual control and `set_value`
    /// refused).
    pub(crate) fn is_loaded(&self) -> bool {
        self.lifecycle_state().phase == LifecyclePhase::Loaded
    }

    /// A script thread is wedged and cannot be cancelled: let go of the
    /// outputs and leave for the supervisor to respawn the process (the run
    /// resumes from what each owner last checkpointed; docs/datasink.md
    /// 5.3: no checkpoint of its own). Everything that might touch a lock
    /// the wedged thread holds runs on a helper thread with a bound: past
    /// it the process leaves anyway.
    fn restart_for_wedged(self: &Arc<Self>, what: &str) {
        tracing::error!("{what}: restarting the process");
        self.shutting_down.store(true, Ordering::SeqCst);
        // Outputs go safe now (bounded: waits for the adapters' current call).
        // At the reactor's real-time priority, as every reactor thread but
        // the lifecycle lane (docs/design.md, priorities).
        let me = self.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let _ = std::thread::Builder::new().name("release".into()).spawn(move || {
            chibio_cq::rt::set_current("release", chibio_cq::rt::prio::REACTOR);
            me.adapters.shutdown();
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(5));
        std::process::exit(crate::runtime::EXIT_WEDGED);
    }

    fn shutdown_run(&self, wait: Duration) {
        self.shutting_down.store(true, Ordering::SeqCst);
        // Bounded: a `join` (compiling), a `run` or a `stop` joining a script
        // in a HAL call may hold the lock.
        let t0 = Instant::now();
        let life = loop {
            if let Some(g) = lock_try(&self.life) {
                break g;
            }
            if t0.elapsed() >= wait {
                tracing::error!("shutdown: the lifecycle lock is still busy after {wait:?}");
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if life.joined.as_ref().is_some_and(|j| j.running) {
            // The script threads send their last values as they end.
            self.host.stop();
        }
    }
}

/// What a resume restores from the keyed map of its chunks (design.md 6.3):
/// the active scripts, their fields, `every` timers and last runs, the
/// variables. `status/` and unknown keys are ignored.
fn restored(entries: impl Iterator<Item = Entry>) -> RestoreData {
    let mut r = RestoreData::default();
    let mut timers: BTreeMap<String, BTreeMap<String, TimerState>> = BTreeMap::new();
    for e in entries {
        let Some(v) = e.value else { continue };
        let k = e.key.as_str();
        // A key's metadata before the key itself (design.md 7.14): the
        // overrides are restored like any other state.
        if let Some((base, field)) = keys::meta_key(k) {
            match (keys::var_name(base).map(VarName::new), field, v.as_scalar()) {
                (Some(Ok(n)), chibio_api::vars::META_RECORD, Some(x)) => {
                    // (SQLite has no booleans: a stored `true` reads back as 1.)
                    let b = matches!(x, Value::Bool(true) | Value::Int(1));
                    r.record.insert(n, b);
                }
                _ => tracing::warn!(key = k, "resume: not a metadata value, skipped"),
            }
            continue;
        }
        if let Some(name) = keys::var_name(k) {
            match (VarName::new(name), v.as_scalar()) {
                (Ok(n), Some(x)) => {
                    r.values.insert(n, x);
                }
                _ => tracing::warn!(key = k, "resume: not a variable value, skipped"),
            }
        } else if let Some(rest) = k.strip_prefix("script/") {
            if let Some((s, f)) = rest.split_once('/') {
                r.states.entry(s.to_string()).or_default().insert(f.to_string(), v.to_json());
            }
        } else if let Some(s) = k.strip_prefix("run/active/") {
            // (SQLite has no booleans: a stored `true` reads back as 1.)
            if matches!(v, PlainValue::Bool(true) | PlainValue::Int(1)) {
                r.active.push(s.to_string());
            }
        } else if let Some(rest) = k.strip_prefix("run/timer/") {
            let (Some((s, h)), PlainValue::Map(m)) = (rest.split_once('/'), &v) else { continue };
            let num = |f: &str| match m.get(f) {
                Some(PlainValue::Float(x)) => Some(*x),
                Some(PlainValue::Int(x)) => Some(*x as f64),
                _ => None,
            };
            if let Some(next) = num("next_due_exp_s") {
                timers.entry(s.to_string()).or_default().insert(
                    h.to_string(),
                    TimerState {
                        handler: h.to_string(),
                        period_s: num("period_s"),
                        last_run_exp_s: num("last_run_exp_s"),
                        next_due_exp_s: next,
                        event: None,
                        args: Vec::new(),
                    },
                );
            }
        } else if let Some(rest) = k.strip_prefix("run/last_run/") {
            let Some((s, h)) = rest.split_once('/') else { continue };
            let t = match v {
                PlainValue::Float(x) => x,
                PlainValue::Int(x) => x as f64,
                _ => continue,
            };
            r.last_runs.entry(s.to_string()).or_default().insert(h.to_string(), t);
        }
    }
    r.timers = timers.into_iter().map(|(s, t)| (s, t.into_values().collect())).collect();
    r
}

fn lock_try<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}
