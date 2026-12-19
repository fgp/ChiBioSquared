//! The reactor coordinator: one reactor's lifecycle in an experiment
//! (design.md 6.3) — join, resume chunks, run, stop — and the in-process
//! [`ReactorControl`] implementation.
//!
//! # Pieces
//! * [`Coordinator`] owns the device's [`Store`], [`RawAdapters`] (thread),
//!   [`ScriptHost`] and [`DataSink`], plus a **maintenance thread** that
//!   polls the HAL (`info`, every `poll_interval`), pauses and resumes a
//!   running reactor as its device goes and comes back, expires manual
//!   sessions and sends the keyed view's changes with a checkpoint every
//!   [`sink::CHECKPOINT_DELAY`].
//! * [`sink::DataSink`] — time and run context, the data stream, alerts.
//!   Script threads send through [`sink::RunRecorder`] without ever
//!   waiting for the datalogger.
//! * `control.rs` — `impl ReactorControl for Coordinator`.
//!
//! # Locks and threads
//! * `life` (one mutex) serialises the lifecycle: `join`, `resume`, `run`,
//!   `stop`, `activate`, `deactivate`, pause/resume, the final commits.
//!   Lifecycle API calls may wait for it (e.g. behind a compile); read-only
//!   API calls never take it.
//! * `status` (an `RwLock`) holds what `status()` and `lifecycle_state()`
//!   report and is updated at every transition; API reads take it briefly.
//!   It is a **leaf**: no other lock is taken while it is held.
//! * Lifecycle calls take `life` through `life_by`: they refuse once the
//!   shutdown began and, for those that start something, once their RPC
//!   deadline has passed while they waited (the client has already been
//!   told `Timeout`; see `Served`).
//! * The maintenance thread only ever `try_lock`s `life` (it retries 50 ms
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
//! doesn't match is refused (`InvalidState`).
//!
//! # Experiment time
//! Experiment time is the experiment's (not the device's): `CLOCK_BOOTTIME`
//! plus the offset of the experiment's current boot, which the manager
//! sends with every `join` (with the boot's segment). A restart of the
//! process in the same boot gets the same offset, so time continues
//! exactly; after a reboot the manager's new row continues it. There is no
//! wall clock and no clock trust.
//!
//! # Data
//! The reactor numbers, stamps and stores nothing: it streams its keyed view
//! (variables, script fields, the run part, the status, [`keyed`]) and its
//! events to the datalogger, each thread on its own connection, with
//! checkpoints; the datalogger derives history and commits ([`sink`]).
//! Commit checkpoints at `run` (with `sync` at a first start), `stop` (with
//! `sync`), the clean shutdown and the restart for a wedged script. The
//! reactor never waits for the datalogger and never opens the database.
//! Pending one-shots and queued events are memory only: a restart loses
//! them.
//!
//! # Crash semantics
//! Dropping a `Coordinator` without [`Coordinator::shutdown`] behaves like a
//! crash: threads stop, leases are released, nothing more is sent (the
//! datalogger commits each connection's last checkpointed state at its end).
//! Tests use that to simulate crashes.

mod control;
pub use chibio_cq::keyed;
mod library;
mod manual;
mod served;
pub use served::{Served, serve};
pub mod sink;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chibio_api::RAW_RESOURCES;
use chibio_api::control::{
    ControlError, ControlResult, ExperimentRef, JoinRequest, LifecyclePhase, LifecycleState,
    ResumeChunk, RunRequest, RunState, ScriptRow,
};
use chibio_api::data::{TimerState, events};
use chibio_api::hal::{Controller, LedVersion, Reactor, ReactorInfo, ReactorState};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{Entry, PlainValue, keys};
use chibio_api::vars::{MetaOverride, Owner, Value, VarName};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};
use serde_json::json;

use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::adapters::{
    AdapterConfig, AdapterThread, HealthRegistry, ManualTable, RawAdapters, SessionLiveness,
};
use crate::runtime::{Hardware, Limits, RestoreData, RuntimeEnv, ScriptHost, StartOptions};
use crate::store::{Store, StoreEvent};
use keyed::{KeyValue, Scope};
use sink::{DataSink, RunCtx, RunRecorder, TimeBase};

/// How long a clean shutdown waits for the lifecycle lock.
const SHUTDOWN_LIFE_WAIT: Duration = Duration::from_secs(10);
/// How long the final write before a restart for a wedged script may take.
const WEDGE_COMMIT_WAIT: Duration = Duration::from_secs(10);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Settings of a coordinator.
#[derive(Clone, Debug)]
pub struct CoordinatorConfig {
    pub device_id: DeviceId,
    pub limits: Limits,
    /// HAL `info` poll interval (default 2 s).
    pub poll_interval: Duration,
    /// A manual-control session that is not renewed for this long is released
    /// and its outputs go safe (default 10 s).
    pub manual_session_ttl: Duration,
}

impl CoordinatorConfig {
    pub fn new(device_id: DeviceId) -> Self {
        CoordinatorConfig {
            device_id,
            limits: Limits::default(),
            poll_interval: Duration::from_secs(2),
            manual_session_ttl: Duration::from_secs(10),
        }
    }
}

/// The experiment this reactor has joined (`loaded` or `running`).
struct Joined {
    experiment: ExperimentRef,
    generation: u64,
    scripts: Vec<ScriptRow>,
    /// The scripts a first start activates.
    activate: Vec<String>,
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
/// is paused, unless the HAL refuses the connection.
const HAL_POLL_FAILURES: u32 = 3;

/// The alert about a locked heater starts with this; it goes when the lock does.
const HEATER_LOCKED_ALERT: &str = "heater locked";

struct StatusCell {
    run_state: RunState,
    /// What `lifecycle_state` answers (phase, experiment, generation).
    lifecycle: LifecycleState,
    /// Why the last `join` was refused (published as `status/join_error`
    /// until the next join).
    join_error: Option<String>,
    info: Option<ReactorInfo>,
    hal_ok: bool,
    /// Consecutive failed `info()` polls (see [`HAL_POLL_FAILURES`]).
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

pub(crate) struct Inner {
    cfg: CoordinatorConfig,
    device: DeviceId,
    clock: Arc<dyn Clock>,
    hal: Arc<dyn Controller>,
    reactor: Arc<dyn Reactor>,
    store: Arc<Store>,
    adapters: Arc<RawAdapters>,
    hw: Arc<Hardware>,
    host: ScriptHost,
    sink: Arc<DataSink>,
    life: Mutex<Life>,
    status: RwLock<StatusCell>,
    wake: Signal,
    /// Live manual sessions: id -> the time by which it must be renewed
    /// (`manual.rs`). Not persisted.
    /// Shared with the adapters (`SessionLiveness`): a session whose
    /// deadline passed is dead for them whatever the maintenance thread does.
    manual: ManualTable,
    stop: AtomicBool,
    /// Set first thing in [`Coordinator::shutdown`]: from then on no
    /// lifecycle operation acts, so none can run after the final checkpoint.
    shutting_down: AtomicBool,
    started: MonoTime,
    /// The run's join is complete (`run/joined` in the keyed view): set
    /// for the commit of a first start once its scripts are switched on,
    /// at once for a resume; cleared at `stop`.
    joined: AtomicBool,
}

/// One reactor's coordinator. See the module docs.
pub struct Coordinator {
    inner: Arc<Inner>,
    threads: Mutex<Threads>,
}

/// The coordinator's own threads.
#[derive(Default)]
struct Threads {
    maintenance: Option<JoinHandle<()>>,
    adapters: Option<AdapterThread>,
}

impl Coordinator {
    /// Builds the store (safety from the HAL's `hal_info`, the defaults if the HAL
    /// is unreachable), adapters, runtime and sink, and starts the adapter
    /// and maintenance threads. Starts `idle`. `datalogger`: the
    /// datalogger's data-stream socket.
    pub fn new(
        cfg: CoordinatorConfig,
        clock: Arc<dyn Clock>,
        hal: Arc<dyn Controller>,
        datalogger: PathBuf,
    ) -> ControlResult<Arc<Coordinator>> {
        let device = cfg.device_id.clone();
        let reactor = hal.reactor(&device);
        let hal_info0 = hal.hal_info().ok();
        let hal_started = hal_info0.as_ref().map(|h| h.started_at);
        let safety = hal_info0.map(|h| h.safety).unwrap_or_default();
        let info = reactor.info().ok();
        let store = Store::new();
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
        let hw = Hardware::new(
            reactor.clone(),
            clock.clone(),
            adapters.clone(),
        );
        let sink = DataSink::new(&device, clock.clone(), &store, datalogger);
        sink.set_slot(info.as_ref().and_then(|i| i.slot));
        // Filled in once `Inner` exists (the runtime is built before it).
        let wedge_cell: Arc<std::sync::OnceLock<std::sync::Weak<Inner>>> = Arc::default();
        let wc = wedge_cell.clone();
        let wedge_hook: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |what| {
            if let Some(i) = wc.get().and_then(|w| w.upgrade()) {
                i.restart_for_wedged(what);
            }
        });
        let env = RuntimeEnv::new(store.clone(), clock.clone(), health)
            .with_hardware(hw.clone())
            .with_recorder(Arc::new(RunRecorder { sink: sink.clone() }))
            .with_limits(cfg.limits.clone())
            .with_wedged(wedge_hook.clone());
        let host = ScriptHost::new(env);
        subscribe_ownership(&store, &sink);
        // Not ok until `hal_info()` succeeded too: the first poll retries it
        // and applies the real safety config.
        let hal_ok = info.is_some() && hal_started.is_some();
        let inner = Arc::new(Inner {
            device,
            clock: clock.clone(),
            hal,
            reactor,
            store,
            adapters: adapters.clone(),
            hw,
            host,
            sink,
            life: Mutex::new(Life::default()),
            status: RwLock::new(StatusCell {
                run_state: RunState::Idle,
                lifecycle: LifecycleState { phase: LifecyclePhase::Idle, experiment: None, generation: None },
                join_error: None,
                info,
                hal_ok,
                hal_poll_failures: 0,
                hal_started,
                reapply_pending: false,
            }),
            wake: Signal::new(),
            manual,
            stop: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            started: clock.now(),
            joined: AtomicBool::new(false),
            cfg,
        });
        let _ = wedge_cell.set(Arc::downgrade(&inner));
        let weak = Arc::downgrade(&inner);
        inner.sink.set_collector(Box::new(move |scope: &Scope| {
            weak.upgrade().map(|i| i.collect(scope)).unwrap_or_default()
        }));
        let adt = adapters.spawn();
        let i2 = inner.clone();
        let (reg_tx, reg_rx) = std::sync::mpsc::channel::<()>();
        let mh = std::thread::Builder::new()
            .name("coordinator".into())
            .spawn(chibio_cq::logging::inherit(move || maintenance(i2, reg_tx)))
            .map_err(|e| ControlError::Internal {
                message: format!("spawning the coordinator thread: {e}"),
            })?;
        let _ = reg_rx.recv();
        Ok(Arc::new(Coordinator {
            inner,
            threads: Mutex::new(Threads { maintenance: Some(mh), adapters: Some(adt) }),
        }))
    }

    /// The variable store (tests, diagnostics).
    pub fn store(&self) -> &Arc<Store> {
        &self.inner.store
    }

    /// The script runtime (tests, diagnostics).
    pub fn host(&self) -> &ScriptHost {
        &self.inner.host
    }

    /// Clean shutdown (SIGTERM): stops the scripts (each sends its last
    /// values), sends a commit checkpoint (the manager resumes the run from
    /// it), then stops the threads (leases released: outputs go safe).
    ///
    /// Lifecycle calls that are still queued are refused from the first
    /// moment on. If the lifecycle lock cannot be taken within
    /// [`SHUTDOWN_LIFE_WAIT`] (a long `join` or `stop` is running), the final
    /// checkpoint is skipped: the run resumes from the last one.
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
        self.inner.join(request, Some(by))
    }

    /// [`add_script`](ReactorControl::add_script) with the caller's
    /// deadline (`None`: none).
    pub fn add_script_by(&self, experiment: &str, generation: u64, script: ScriptRow, by: Option<Instant>) -> ControlResult<()> {
        self.inner.add_script(experiment, generation, script, by)
    }

    /// [`resume`](ReactorControl::resume) with the caller's deadline.
    pub fn resume_by(&self, chunk: ResumeChunk, by: Instant) -> ControlResult<()> {
        self.inner.resume(chunk, Some(by))
    }

    /// The keyed view's changes and a checkpoint, on the calling thread's
    /// connection (tests: then `flush` the datalogger).
    pub fn send_view(&self) -> chibio_cq::services::datalogger::Sent {
        self.inner.sink.send(Scope::all(), Some(Default::default()), true)
    }

    /// Lets the reactor's `cq-dispatch` watch the coordinator's data-stream
    /// connection: when the datalogger closes it, the coordinator is woken
    /// and reconnects with its full state.
    pub fn set_poster(&self, poster: chibio_cq::Poster) {
        let wake = self.inner.wake.clone();
        self.inner.sink.set_hangup_watch(poster, Arc::new(move || wake.raise()));
    }

    fn stop_threads(&self) {
        let Threads { maintenance: mh, adapters: adt } = std::mem::take(&mut *lock(&self.threads));
        self.inner.stop.store(true, Ordering::SeqCst);
        self.inner.wake.raise();
        if let Some(h) = mh {
            let _ = h.join();
        }
        self.inner.host.stop();
        if let Some(a) = adt {
            a.stop();
        }
    }
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        // Crash semantics: nothing more is sent, no checkpoint.
        self.stop_threads();
    }
}

/// Sends `ownership_changed` events from the store's change hook.
fn subscribe_ownership(store: &Arc<Store>, sink: &Arc<DataSink>) {
    let prev: Mutex<BTreeMap<String, Owner>> = Mutex::new(
        RAW_RESOURCES
            .iter()
            .filter_map(|(ns, _)| store.owner_of(ns).map(|o| (ns.to_string(), o)))
            .collect(),
    );
    let sink = Arc::downgrade(sink);
    store.subscribe(Arc::new(move |ev: &StoreEvent| {
        if let StoreEvent::Owner { namespace, owner } = ev {
            let from = lock(&prev).insert(namespace.clone(), owner.clone()).unwrap_or(Owner::None);
            if let Some(s) = sink.upgrade() {
                s.event(
                    "runtime",
                    events::OWNERSHIP_CHANGED,
                    json!({"resource": namespace, "from": from.to_string(), "to": owner.to_string()}),
                );
            }
        }
    }));
}

// ---------------------------------------------------------------------------
// Maintenance thread
// ---------------------------------------------------------------------------

fn maintenance(inner: Arc<Inner>, registered: std::sync::mpsc::Sender<()>) {
    chibio_cq::rt::set_current("coordinator", chibio_cq::rt::prio::REACTOR);
    let _p = inner.clock.participant("coordinator");
    let _ = registered.send(());
    let mut next_poll = inner.clock.now();
    let mut next_send = inner.clock.now();
    loop {
        inner.wake.clear();
        if inner.stop.load(Ordering::SeqCst) {
            break;
        }
        let now = inner.clock.now();
        if now >= next_poll {
            inner.poll_device();
            next_poll = now + inner.cfg.poll_interval;
        }
        let mut deadline = next_poll;
        if let Some(d) = inner.expire_manual(now) {
            deadline = deadline.min(d);
        }
        match inner.housekeeping() {
            None => deadline = deadline.min(now + Duration::from_millis(50)),
            Some(Some(d)) => deadline = deadline.min(d),
            Some(None) => {}
        }
        // The view's changes, a checkpoint; a connection that is down
        // (the datalogger went: `cq-dispatch` woke us) reconnects.
        let now = inner.clock.now();
        let hung_up = inner.sink.take_hangup();
        if hung_up || now >= next_send || !inner.sink.connected() {
            inner.sink.send(Scope::all(), None, true);
            next_send = now + sink::CHECKPOINT_DELAY;
        }
        deadline = deadline.min(next_send);
        if inner.stop.load(Ordering::SeqCst) {
            break;
        }
        inner
            .clock
            .wait_until(Some(deadline.max(inner.clock.now())), Some(&inner.wake));
    }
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

    /// Polls the HAL: status, slot changes, heater lock, boot epoch, safety
    /// config after a reconnect.
    fn poll_device(&self) {
        let res = self.reactor.info();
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
                if let Ok(h) = self.hal.hal_info() {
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
                if info.slot.is_some() {
                    self.sink.set_slot(info.slot);
                }
                if let Some(p) = &prev {
                    if p.slot.is_some() && info.slot.is_some() && p.slot != info.slot {
                        tracing::info!(from = ?p.slot, to = ?info.slot, "device moved to another slot");
                        self.sink.event(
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
                            self.sink.event(
                                "runtime",
                                events::OUTPUTS_REAPPLIED,
                                json!({"boot_epoch": info.boot_epoch, "hal_restarted": hal_restarted}),
                            );
                        }
                    }
                    match (&p.heater_lock, &info.heater_lock) {
                        (None, Some(l)) => {
                            self.sink.alert(format!("{HEATER_LOCKED_ALERT}: {l:?}"));
                            self.sink.event(
                                "hal",
                                events::HEATER_LOCKED,
                                serde_json::to_value(l).unwrap_or_default(),
                            );
                        }
                        (Some(_), None) => {
                            self.sink.clear_alerts(HEATER_LOCKED_ALERT);
                            self.sink.event("hal", events::HEATER_UNLOCKED, json!({}));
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
                    // mean the HAL is gone, and a pause costs an alert, two
                    // event records and a checkpoint. A refused connection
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
    /// one whose device is back. `None` if the lifecycle lock was busy
    /// (retry soon).
    fn housekeeping(&self) -> Option<Option<MonoTime>> {
        if self.shutting_down.load(Ordering::SeqCst) {
            // Nothing may start, resume or checkpoint after the final one.
            return Some(None);
        }
        let life = match self.life.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return None,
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
                self.sink.event(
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
        Some(None)
    }

    /// Pauses the run (the device is not Ready). Under the lifecycle lock.
    fn pause(&self) {
        let (state, reason) = self.unavailable_reason().unwrap_or_default();
        tracing::warn!("pausing the run: {reason}");
        self.host.pause();
        self.sink.alert(format!("run paused: {reason}"));
        self.sink.event(
            "runtime",
            events::DEVICE_UNAVAILABLE,
            json!({"state": state, "reason": reason}),
        );
        self.set_run_state(RunState::Paused { reason });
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
    /// compiles the scripts; `loaded`. A refusal leaves it `idle` and is
    /// published as `status/join_error`.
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
        match res {
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(experiment = %req.experiment.folder, "join refused: {e}");
                let mut msg = e.to_string();
                chibio_api::limits::cut_text(&mut msg, chibio_api::limits::MAX_EVENT_TEXT);
                self.status.write().unwrap_or_else(|e| e.into_inner()).join_error = Some(msg);
                self.sink.send(Scope::all(), None, false);
                return Err(e);
            }
        };
        self.status.write().unwrap_or_else(|e| e.into_inner()).join_error = None;
        tracing::info!(experiment = %req.experiment.folder, generation = req.generation, "joined: loaded");
        life.joined = Some(Joined {
            experiment: req.experiment,
            generation: req.generation,
            scripts: req.scripts,
            activate: req.activate,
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

    /// `run`, only in `loaded`: a first start (`chunks = 0`) or a resume
    /// from the chunks. Refused, staying `loaded`, unless every chunk from
    /// 0 to `chunks - 1` arrived exactly once.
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
        let (restore, overrides) = if first {
            (None, BTreeMap::new())
        } else {
            // Copied, not taken: a start that fails leaves the chunks for a
            // repeated `run`.
            let (r, o) = restored(j.chunks.values().flatten().cloned());
            (Some(r), o)
        };
        let segment = time.segment;
        self.sink.set_run(Some(RunCtx {
            experiment: j.experiment.folder.clone(),
            generation: j.generation as i64,
            config: j.scripts.iter().map(|r| (r.name.clone(), (r.path.clone(), r.sha256.clone()))).collect(),
        }));
        self.sink.set_time(Some(time));
        // Before anything is sent, so the first state of a resume already
        // carries the overridden metadata (design.md 7.14).
        self.sink.set_meta_overrides(overrides);
        let t_exp = self.sink.t_exp().unwrap_or(0.0);
        if !first {
            // A stored state with `run/joined` (the manager resumes only
            // such a one).
            self.joined.store(true, Ordering::SeqCst);
            // The run keys before the restored scripts start: they take
            // their resources at once (`ownership_changed`), and the
            // datalogger keeps a device's records only while its state
            // names the open experiment.
            self.sink.send_run_keys();
        }
        // Paused until the join (or the resume) is committed: no handler
        // runs before, but the switch-ons' `lifecycle("enabled")`.
        if let Err(e) = self.host.start(StartOptions { t_exp, restore, paused: true }) {
            self.joined.store(false, Ordering::SeqCst);
            self.sink.set_run(None);
            return Err(e);
        }
        j.running = true;
        j.chunks.clear();
        let experiment = j.experiment.folder.clone();
        let activate = std::mem::take(&mut j.activate);
        let scripts: BTreeMap<String, String> =
            j.scripts.iter().map(|r| (r.name.clone(), r.sha256.clone())).collect();
        if first {
            // The run keys first (the datalogger keeps a device's rows
            // only while its state names the open experiment), then the
            // switch-ons: `lifecycle("check")` and `lifecycle("enabled")` of
            // each script. A refusal or an error fails the join: nothing is
            // committed as joined, the next join starts afresh.
            self.sink.send(Scope::all(), None, true);
            for name in &activate {
                if let Err(e) = self.host.activate(name) {
                    tracing::warn!(script = %name, "join refused: switching {name} on failed: {e}");
                    let e = match e {
                        ControlError::Script { .. } | ControlError::Internal { .. } => e,
                        e => ControlError::Script { script: name.clone(), message: e.to_string() },
                    };
                    self.refuse_first_start(&mut life, &e);
                    return Err(e);
                }
            }
            // The join is complete: the event, then the run configuration
            // and the first state committed with `run/joined` and synced
            // (one-way: the manager confirms it with a flush).
            self.joined.store(true, Ordering::SeqCst);
            // (Only names and hashes: the scripts' declarations are in the
            // experiment's `scripts` table, and the event must fit a message.)
            self.sink.event("runtime", events::JOINED, json!({"scripts": scripts}));
            self.sink.commit(true);
        } else {
            self.sink.send(Scope::all(), None, true);
            self.sink.event("runtime", events::RESUME, json!({"segment": segment}));
            self.sink.commit(false);
        }
        tracing::info!(%experiment, first, segment, "running");
        self.publish_phase(&life, RunState::Running);
        if self.device_ready() {
            self.host.resume();
        } else {
            self.pause();
        }
        Ok(())
    }

    /// A first start whose switch-on failed: everything stops as at `stop`,
    /// but nothing is committed; `idle`, the error published as
    /// `status/join_error`.
    fn refuse_first_start(&self, life: &mut Life, e: &ControlError) {
        self.host.deactivate_all("join_refused");
        self.host.stop();
        self.end_manual_sessions();
        self.sink.set_run(None);
        self.host.unload();
        self.joined.store(false, Ordering::SeqCst);
        life.joined = None;
        let mut msg = e.to_string();
        chibio_api::limits::cut_text(&mut msg, chibio_api::limits::MAX_EVENT_TEXT);
        self.status.write().unwrap_or_else(|e| e.into_inner()).join_error = Some(msg);
        self.publish_phase(life, RunState::Idle);
        self.sink.send(Scope::all(), None, false);
    }

    /// `stop`, from any phase: script threads shut down, manual sessions
    /// ended, leases released; the last values and events, a commit
    /// checkpoint with `sync`; then the run state goes; `idle`.
    pub(crate) fn stop(&self, experiment: &str, generation: u64) -> ControlResult<()> {
        let mut life = self.life_by(None)?;
        if life.joined.is_none() {
            return Ok(());
        }
        let running = Self::matching(&mut life, experiment, generation)?.running;
        if running {
            // Every script off (`script_deactivated {by: experiment_end}`,
            // the final state with the empty active set), then the threads
            // shut down: each sends its last values as it ends, and the
            // scripts' resources are released (outputs off). The joins
            // quiesce them before the commit below; a change another thread
            // took from the view but hasn't sent yet is in the commit too
            // (it carries the whole view).
            self.host.deactivate_all("experiment_end");
            self.host.stop();
        }
        self.end_manual_sessions();
        if running {
            self.sink.commit(true);
        }
        // The run keys go after the last commit (relayed, never written).
        self.sink.set_run(None);
        self.joined.store(false, Ordering::SeqCst);
        self.host.unload();
        life.joined = None;
        self.publish_phase(&life, RunState::Idle);
        self.sink.send(Scope::all(), None, false);
        tracing::info!(%experiment, "stopped: idle");
        Ok(())
    }

    /// `ReactorControl::add_script`: while running (also paused) in the
    /// named run. The checks of `join` on the running set plus the new
    /// script ([`check_add`](Inner::check_add)), then the host adds it
    /// inactive; the run configuration gets its `run/config/<name>` key, and
    /// the change is committed (with `sync`, as the join's).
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
        self.sink.set_run(Some(RunCtx {
            experiment: j.experiment.folder.clone(),
            generation: j.generation as i64,
            config: j.scripts.iter().map(|r| (r.name.clone(), (r.path.clone(), r.sha256.clone()))).collect(),
        }));
        tracing::info!(script = %row.name, path = %row.path, %experiment, "script added (inactive)");
        self.sink.event(
            "runtime",
            events::SCRIPT_ADDED,
            json!({"script": row.name, "path": row.path, "sha256": row.sha256}),
        );
        self.sink.send(Scope::all(), None, false);
        self.sink.commit(true);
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
        self.host.activate(name)?;
        self.sink.send(Scope::all(), None, false);
        Ok(())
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
            self.sink.send(Scope::all(), None, false);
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

    /// A script thread is wedged and cannot be cancelled: write what there
    /// is (records, events, a forced checkpoint with the scripts' last
    /// committed `state` and persist; the wedged run's own effects are
    /// discarded as ever), let go of the outputs, and leave for the
    /// supervisor to respawn the process (the run resumes from the
    /// checkpoint). The write does not wait for the wedged thread (no
    /// `host.stop()`), and everything that might touch a lock it holds runs
    /// on a helper thread with a bound: past it the process leaves anyway.
    fn restart_for_wedged(self: &Arc<Self>, what: &str) {
        tracing::error!("{what}: saving, then restarting the process");
        let me = self.clone();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        // Both helpers at the reactor's real-time priority, as every reactor
        // thread but the lifecycle lane (docs/design.md, priorities): under
        // the other reactors' real-time load a normal-priority save could
        // miss its bound.
        let spawned = std::thread::Builder::new().name("wedge-save".into()).spawn(move || {
            chibio_cq::rt::set_current("wedge-save", chibio_cq::rt::prio::REACTOR);
            me.shutting_down.store(true, Ordering::SeqCst);
            let t0 = Instant::now();
            loop {
                if let Some(life) = lock_try(&me.life) {
                    if life.joined.as_ref().is_some_and(|j| j.running) {
                        me.sink.commit(false);
                    }
                    break;
                }
                if t0.elapsed() >= WEDGE_COMMIT_WAIT {
                    tracing::error!("wedged script: the lifecycle lock is busy; no checkpoint");
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = tx.send(());
        });
        if spawned.is_ok() && rx.recv_timeout(WEDGE_COMMIT_WAIT * 2).is_err() {
            tracing::error!("wedged script: saving did not finish in time; leaving anyway");
        }
        // Outputs go safe now (bounded: waits for the adapters' current call).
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
                tracing::error!(
                    "shutdown: the lifecycle lock is still busy after {wait:?}; \
                     no final checkpoint (the run resumes from the last one)"
                );
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if life.joined.as_ref().is_some_and(|j| j.running) {
            // The script threads send their last values as they end; the
            // commit checkpoint after them covers the whole view.
            self.host.stop();
            self.sink.commit(false);
        }
    }

    // -----------------------------------------------------------------------
    // The keyed view
    // -----------------------------------------------------------------------

    /// The current values of `scope`'s keys (design.md 6.10).
    fn collect(&self, scope: &Scope) -> keyed::Collected {
        use chibio_api::stream::{KeyKind, Meta};
        use keyed::Source;
        let mut c = keyed::Collected::default();
        let out = &mut c.keys;
        // The run's metadata overrides (design.md 7.14): what the script
        // declared, with the user's `record` on top.
        let over = self.sink.meta_overrides();
        let mut store_version = 0;
        let mut var = |name: &VarName, value: Value, meta: &chibio_api::vars::VarMeta, version: u64| {
            let mut m = keyed::var_meta(meta);
            if let Some(r) = over.get(name).and_then(|o| o.record) {
                m.record = r;
            }
            out.insert(keys::var(name), KeyValue { value: PlainValue::from(value), meta: Some(m), version });
        };
        if scope.all {
            let snap = self.store.snapshot();
            store_version = snap.version;
            for e in snap.vars {
                var(&e.meta.name, e.value, &e.meta, snap.version);
            }
            c.read_at.insert((Source::Store, None), snap.version);
        } else {
            for n in &scope.vars {
                if let Some((m, v, version)) = self.store.get_versioned(n.as_str()) {
                    var(n, v, &m, version);
                }
            }
        }
        let (scripts, loaded) = match (&scope.script, scope.all) {
            (_, true) => self.host.script_keys(None),
            (Some(s), false) => self.host.script_keys(Some(s)),
            (None, false) => (Vec::new(), 0),
        };
        if scope.all {
            c.read_at.insert((Source::Fields, None), loaded);
            c.read_at.insert((Source::Timers, None), loaded);
        } else if let Some(s) = &scope.script {
            c.read_at.insert((Source::Fields, Some(s.clone())), loaded);
            c.read_at.insert((Source::Timers, Some(s.clone())), loaded);
        }
        for s in scripts {
            c.read_at.insert((Source::Fields, Some(s.name.clone())), s.fields_version);
            c.read_at.insert((Source::Timers, Some(s.name.clone())), s.timers_version);
            let out = &mut c.keys;
            let run = |v: PlainValue| KeyValue { value: v, meta: Some(Meta::new(KeyKind::Run)), version: s.timers_version };
            for (f, v, persist) in s.fields {
                if let Some(v) = keyed::plain(&v) {
                    let kind = if persist { KeyKind::Persist } else { KeyKind::State };
                    out.insert(keys::script(&s.name, &f), KeyValue { value: v, meta: Some(Meta::new(kind)), version: s.fields_version });
                }
            }
            if s.active {
                out.insert(keys::run_active(&s.name), run(PlainValue::Bool(true)));
            }
            for t in s.timers {
                let mut m = BTreeMap::new();
                m.insert("next_due_exp_s".to_string(), PlainValue::Float(t.next_due_exp_s));
                if let Some(p) = t.period_s {
                    m.insert("period_s".to_string(), PlainValue::Float(p));
                }
                if let Some(l) = t.last_run_exp_s {
                    m.insert("last_run_exp_s".to_string(), PlainValue::Float(l));
                }
                out.insert(keys::run_timer(&s.name, &t.handler), run(PlainValue::Map(m)));
            }
            for (h, t) in s.last_runs {
                out.insert(keys::run_last_run(&s.name, &h), run(PlainValue::Float(t)));
            }
        }
        if scope.all {
            // The overrides as their own keys, which carry no metadata of
            // their own and are never history rows (design.md 7.14). Their
            // version is the store's, which `set_value` bumps, so a change
            // and a removal both reach the datalogger.
            for (name, o) in over.iter() {
                if let Some(r) = o.record {
                    let key = keys::meta(&keys::var(name), chibio_api::vars::META_RECORD);
                    c.keys.insert(key, KeyValue { value: PlainValue::Bool(r), meta: None, version: store_version });
                }
            }
            let (run, v) = self.sink.run_keys();
            c.keys.extend(run);
            if self.joined.load(Ordering::SeqCst) {
                let meta = Meta::new(KeyKind::Run);
                c.keys.insert(keys::RUN_JOINED.into(), KeyValue { value: PlainValue::Bool(true), meta: Some(meta), version: v });
            }
            c.read_at.insert((Source::Run, None), v);
            let (status, v) = self.status_keys();
            c.keys.extend(status);
            c.read_at.insert((Source::Status, None), v);
        }
        c
    }

    /// The status as `status/…` keys, one per part (per script for the
    /// scripts), without the parts that move all the time (experiment
    /// time, timers, last runs: those are `run/` keys) and without phase,
    /// experiment or join flag (`lifecycle_state`); a pause is
    /// `status/paused` (its reason), a refused join `status/join_error`.
    fn status_keys(&self) -> (BTreeMap<String, KeyValue>, u64) {
        use chibio_api::stream::{KeyKind, Meta};
        // Read-time version: a read overtaken by a slower one is corrected
        // by the next (the status has no write of its own).
        let version = keyed::next_version();
        let mut st = self.status_now();
        st.t_exp = None;
        st.segment = None;
        let scripts = std::mem::take(&mut st.scripts);
        let mut out = BTreeMap::new();
        let meta = Meta::new(KeyKind::Status);
        if let serde_json::Value::Object(m) = serde_json::to_value(&st).unwrap_or_default() {
            for (k, v) in m {
                if k == "run_state" {
                    continue;
                }
                if let Some(v) = keyed::plain(&v) {
                    out.insert(keys::status(&k), KeyValue { value: v, meta: Some(meta.clone()), version });
                }
            }
        }
        let (paused, join_error) = {
            let c = self.status.read().unwrap_or_else(|e| e.into_inner());
            let paused = match &c.run_state {
                RunState::Paused { reason } => Some(reason.clone()),
                _ => None,
            };
            (paused, c.join_error.clone())
        };
        for (k, v) in [("paused", paused), ("join_error", join_error)] {
            if let Some(v) = v {
                out.insert(keys::status(k), KeyValue { value: PlainValue::String(v), meta: Some(meta.clone()), version });
            }
        }
        for mut sc in scripts {
            sc.timers.clear();
            sc.last_run = None;
            if let Some(v) = serde_json::to_value(&sc).ok().as_ref().and_then(keyed::plain) {
                out.insert(keys::status(&format!("script/{}", sc.name)), KeyValue { value: v, meta: Some(meta.clone()), version });
            }
        }
        (out, version)
    }
}

/// What a resume restores from the keyed map of its chunks (design.md 6.3):
/// the active scripts, their fields, `every` timers and last runs, the
/// variables. `status/` and unknown keys are ignored.
fn restored(entries: impl Iterator<Item = Entry>) -> (RestoreData, BTreeMap<VarName, MetaOverride>) {
    let mut r = RestoreData::default();
    let mut over: BTreeMap<VarName, MetaOverride> = BTreeMap::new();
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
                    over.insert(n, MetaOverride { record: Some(b) });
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
    (r, over)
}

fn lock_try<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}
