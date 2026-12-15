//! The reactor coordinator: one reactor's run inside the current
//! experiment — lifecycle, script snapshots, recording, checkpoints, resume,
//! clock corrections — and the in-process [`ReactorControl`] implementation
//! (docs/design.md, "Reactor process" and "Experiments and data").
//!
//! # Pieces
//! * [`Coordinator`] owns the device's [`Store`], [`RawAdapters`] (thread),
//!   [`ScriptHost`] and [`DataSink`], plus a **maintenance thread** that
//!   polls the HAL (`info`, every `poll_interval`), drives the device-state
//!   transitions (waiting → idle, running ⇄ paused, pending resume), asks the
//!   [`ClockTrustSource`] and applies clock confirmations, and sends the
//!   keyed view's changes with a checkpoint every [`sink::CHECKPOINT_DELAY`].
//! * [`sink::DataSink`] — time and run context, the data stream, alerts.
//!   Script threads send through [`sink::RunRecorder`] without ever
//!   waiting for the datalogger.
//! * `control.rs` — `impl ReactorControl for Coordinator`.
//!
//! # Locks and threads
//! * `life` (one mutex) serialises lifecycle work: `join`, `activate`,
//!   `deactivate`, `join/leave_experiment`, resume, pause/resume,
//!   checkpoints. Lifecycle
//!   API calls may wait for it (e.g. behind a checkpoint's I/O); read-only API
//!   calls never take it.
//! * `status` (an `RwLock`) holds what `status()` reports and is updated at
//!   every transition; API reads take it briefly. It is a **leaf**: no other
//!   lock is taken while it is held (`status()` collects the adapter, script
//!   and sink values first).
//! * Lifecycle API calls (`join`, `activate`, `deactivate`, `leave`) take
//!   `life` through `life_by`: they refuse once the shutdown began and once
//!   their RPC deadline has passed while they waited (the client has already
//!   been told `Timeout`; see `Served`).
//! * The maintenance thread only ever `try_lock`s `life` (it retries 50 ms
//!   later), so it never blocks behind a lifecycle call — on a
//!   `VirtualClock` it stays a well-behaved participant.
//! * No API call waits for a script thread: a deactivation sets the stop
//!   flag and releases the script's resources at once; an activation of a
//!   script whose thread is still unwinding waits for it at most 2 s.
//!   Deactivation is never dropped for a passed deadline.
//!
//! # Lifecycle
//! ```text
//! WaitingForReactor ─(device Ready)─► Idle ─join─► Joined
//!        ▲                            │               │  ▲
//!        └──── device not Ready ◄─────┘   not Ready ─►│  │◄─ Ready again
//!                                                   Paused
//! ```
//! `Joined` is the state of a reactor in the experiment, whatever scripts are
//! active (docs/design.md, "Lifecycle of experiments and scripts"): activation and deactivation of single
//! scripts do not change it, and are accepted in `Paused` (deactivation) or
//! not at all (activation). A process that joins an experiment in which this
//! reactor has joined waits in `WaitingForReactor {resume_pending}` and
//! resumes as soon as the device is Ready (never waiting for the clock),
//! with the scripts of the checkpoint's active set.
//!
//! # Experiment time and segments
//! * The join opens segment 0 at `t_exp = 0`. It requires a trusted clock (`ClockUnconfirmed` otherwise): the zero-gap
//!   rule cannot express "t_wall wrong but t_exp right", and a user is
//!   present to confirm the time (same reasoning as `create_experiment`).
//! * A resume after a restart of the process alone continues the segment: the
//!   time since boot, kept in the checkpoint, gives the exact gap (trusted
//!   clock or not).
//! * A resume after a reboot opens a new segment (and nothing else does):
//!   * If the clock is trusted, the previous segment was not tentative and
//!     `wall ≥ last_commit_wall`, the real gap is added; otherwise the gap is
//!     assumed 0 and the segment is tentative, anchored at the checkpoint's
//!     `last_commit_wall` (`info.dt_reliable = false` for the first run of
//!     each handler). A previous tentative segment becomes `clock_unresolved`.
//! * While tentative, `t_wall = last_commit_wall + (mono − mono_resume)`.
//!   When the clock becomes trusted, `G = (wall − (mono − mono_resume)) −
//!   last_commit_wall`; experiment time (and the runtime) shift by `G` and a
//!   `clock_confirmed` record is written for every segment opened since that
//!   resume.
//! * A device fault or a HAL outage pauses the run without a new segment
//!   (time is continuous in the process).
//!
//! # Data
//! The reactor numbers, stamps and stores nothing: it streams its keyed view
//! (variables, script fields, the run part, the status, [`keyed`]) and its
//! events to the datalogger, each thread on its own connection, with
//! checkpoints; the datalogger derives history and commits ([`sink`]).
//! Events: `joined`, `script_activated`, `script_deactivated`, script
//! errors/failures (from the runtime), `ownership_changed` (store hook),
//! `device_unavailable`, `device_ready`, `slot_changed`,
//! `outputs_reapplied`, `heater_locked/unlocked`, `variable_set`.
//! Commit checkpoints at the join (with `sync`), the leave (with `sync`),
//! the clean shutdown and the restart for a wedged script. The reactor
//! never waits for the datalogger and never opens the database.
//!
//! Resuming a run after a restart of the process is not done here: the
//! manager will send the stored state (WP13b3). Until then a restarted
//! reactor that finds the current experiment starts not joined.
//!
//! # Supervisor integration
//! * `chibio-reactor` joins the current experiment at start-up by reading
//!   `state/current_experiment.json` ([`Coordinator::join_current`]); the
//!   supervisor's `join_experiment` for the same folder is then a no-op, and
//!   `create_experiment` / `end_experiment` use `join_experiment` /
//!   `leave_experiment`.
//! * `status().joined` turns true at the join (its commit checkpoint
//!   registers the device in the database's `devices` table, which the
//!   supervisor and the CSV exporter read).
//! * The supervisor opens the experiment in the datalogger before the
//!   reactors join it, and closes it at its end.
//! * Clock trust is asked from the supervisor (`time_status`) with
//!   systemd-timesyncd's flag file as the fallback ([`trust`]).
//!
//! # Crash semantics
//! Dropping a `Coordinator` without [`Coordinator::shutdown`] behaves like a
//! crash: threads stop, leases are released, nothing more is sent (the
//! datalogger commits each connection's last checkpointed state at its end).
//! Tests use that to simulate crashes.

mod boot;
pub use boot::BootClock;
mod control;
pub mod keyed;
mod library;
mod manual;
mod served;
pub use served::{Served, serve};
pub mod sink;
pub mod trust;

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
    ControlError, ControlResult, ExperimentRef, RunConfig, RunState,
};
use chibio_api::data::{BootTime, events};
use chibio_api::hal::{Controller, LedVersion, Reactor, ReactorInfo, ReactorState};
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_api::vars::{Owner, Value, VarName};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};
use serde_json::json;

use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::adapters::{
    AdapterConfig, AdapterThread, HealthRegistry, ManualTable, RawAdapters, SessionLiveness,
};
use crate::runtime::{Hardware, Limits, RuntimeEnv, ScriptHost, StartOptions};
use crate::storage::db::ScriptRow;
use crate::storage::{ExperimentStore, Io, Layout, StorageConfig, StorageError};
use crate::store::{Store, StoreEvent};
use keyed::{KeyValue, Scope};
use sink::{Anchor, DataSink, RunCtx, RunRecorder, Stream};
use trust::ClockTrustSource;

/// How long a clean shutdown waits for the lifecycle lock.
const SHUTDOWN_LIFE_WAIT: Duration = Duration::from_secs(10);
/// How long the final write before a restart for a wedged script may take.
const WEDGE_COMMIT_WAIT: Duration = Duration::from_secs(10);

/// How often the readable name is re-read from the experiment database.
const NAME_REFRESH: Duration = Duration::from_secs(30);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn io_error(e: impl std::fmt::Display) -> ControlError {
    ControlError::Io {
        message: e.to_string(),
    }
}

/// Settings of a coordinator.
#[derive(Clone, Debug)]
pub struct CoordinatorConfig {
    pub device_id: DeviceId,
    /// Data root: `state/`, `experiments/`.
    pub data_dir: PathBuf,
    pub storage: StorageConfig,
    /// Time since boot (default: none; the reactor process uses the kernel's).
    pub boot: BootClock,
    pub limits: Limits,
    /// HAL `info` poll and clock-trust poll interval (default 2 s).
    pub poll_interval: Duration,
    /// A manual-control session that is not renewed for this long is released
    /// and its outputs go safe (default 10 s).
    pub manual_session_ttl: Duration,
}

impl CoordinatorConfig {
    pub fn new(device_id: DeviceId, data_dir: impl Into<PathBuf>) -> Self {
        let data_dir = data_dir.into();
        CoordinatorConfig {
            device_id,
            data_dir,
            storage: StorageConfig::default(),
            boot: BootClock::none(),
            limits: Limits::default(),
            poll_interval: Duration::from_secs(2),
            manual_session_ttl: Duration::from_secs(10),
        }
    }
}

/// Where the checkpoint-based time base of a run comes from.
#[derive(Clone, Debug, PartialEq)]
struct Base {
    elapsed_s: f64,
    last_commit_wall: EpochMs,
    boot: Option<BootTime>,
    segment: u32,
    tentative: bool,
}

/// This device's run in the current experiment.
struct Run {
    /// The join's commit checkpoint was sent.
    joined: bool,
    /// Time base for the next start when no stream is live (a resume; not
    /// set until the manager resumes runs, WP13b3).
    base: Option<Base>,
    /// Highest segment of the run so far.
    max_segment: Option<u32>,
    unresolved: Vec<u32>,
}

impl Run {
    fn joined(&self) -> bool {
        self.joined
    }
}

#[derive(Default)]
struct Life {
    experiment: Option<ExperimentRef>,
    config: Option<RunConfig>,
    run: Option<Run>,
    /// The reactor has joined and the script host is started in this process
    /// (`Joined` or `Paused`).
    host_started: bool,
    /// Why the run cannot start / resume (e.g. no valid checkpoint).
    error: Option<String>,
}

/// Consecutive failed HAL polls (every `poll_interval`, 2 s) before the run
/// is paused, unless the HAL refuses the connection.
const HAL_POLL_FAILURES: u32 = 3;

/// The alert about a locked heater starts with this; it goes when the lock does.
const HEATER_LOCKED_ALERT: &str = "heater locked";

struct StatusCell {
    run_state: RunState,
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
    experiment: Option<ExperimentRef>,
    joined: bool,
    run_config: Option<RunConfig>,
    name: Option<String>,
}

pub(crate) struct Inner {
    cfg: CoordinatorConfig,
    device: DeviceId,
    clock: Arc<dyn Clock>,
    hal: Arc<dyn Controller>,
    reactor: Arc<dyn Reactor>,
    trust_src: Arc<dyn ClockTrustSource>,
    /// Cached trust state (updated by the maintenance thread).
    trust: Mutex<ClockTrust>,
    trusted: Arc<AtomicBool>,
    store: Arc<Store>,
    adapters: Arc<RawAdapters>,
    hw: Arc<Hardware>,
    host: ScriptHost,
    sink: Arc<DataSink>,
    exps: ExperimentStore,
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
    /// lifecycle operation (start, stop, join, leave, configure, resume) acts,
    /// so none can run after the final checkpoint.
    shutting_down: AtomicBool,
    started: MonoTime,
    names_at: Mutex<Option<MonoTime>>,
    /// How the process leaves after the final write for a wedged script
    /// ([`Inner::restart_for_wedged`]); replaceable by tests.
    wedge_exit: Mutex<Arc<dyn Fn() + Send + Sync>>,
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
    /// and maintenance threads. Does not join an experiment. `datalogger`:
    /// the datalogger's data-stream socket.
    pub fn new(
        cfg: CoordinatorConfig,
        clock: Arc<dyn Clock>,
        hal: Arc<dyn Controller>,
        trust_src: Arc<dyn ClockTrustSource>,
        datalogger: PathBuf,
    ) -> ControlResult<Arc<Coordinator>> {
        let device = cfg.device_id.clone();
        let reactor = hal.reactor(&device);
        let hal_info0 = hal.hal_info().ok();
        let hal_started = hal_info0.as_ref().map(|h| h.started_at);
        let safety = hal_info0.map(|h| h.safety).unwrap_or_default();
        let info = reactor.info().ok();
        let store = Store::new(clock.clone());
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
        let trusted = Arc::new(AtomicBool::new(trust_src.trust().is_trusted()));
        let t2 = trusted.clone();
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
            .with_clock_confirmed(Arc::new(move || t2.load(Ordering::SeqCst)))
            .with_limits(cfg.limits.clone())
            .with_wedged(wedge_hook.clone());
        let host = ScriptHost::new(env);
        subscribe_ownership(&store, &sink);
        let exps = ExperimentStore::new(Layout::new(&cfg.data_dir), Io::new(), clock.clone());
        // Not ok until `hal_info()` succeeded too: the first poll retries it
        // and applies the real safety config.
        let hal_ok = info.is_some() && hal_started.is_some();
        let trust0 = trust_src.trust();
        let inner = Arc::new(Inner {
            device,
            clock: clock.clone(),
            hal,
            reactor,
            trust_src,
            trust: Mutex::new(trust0),
            trusted,
            store,
            adapters: adapters.clone(),
            hw,
            host,
            sink,
            exps,
            life: Mutex::new(Life::default()),
            status: RwLock::new(StatusCell {
                run_state: RunState::WaitingForReactor {
                    resume_pending: false,
                },
                info,
                hal_ok,
                hal_poll_failures: 0,
                hal_started,
                reapply_pending: false,
                experiment: None,
                joined: false,
                run_config: None,
                name: None,
            }),
            wake: Signal::new(),
            manual,
            stop: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            started: clock.now(),
            names_at: Mutex::new(None),
            wedge_exit: Mutex::new(Arc::new(|| std::process::exit(crate::runtime::EXIT_WEDGED))),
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
            .spawn(move || maintenance(i2, reg_tx))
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

    /// Joins the current experiment as recorded on disk
    /// (`ExperimentStore::current_experiment`), if any. Used at process start.
    pub fn join_current(&self) -> ControlResult<Option<ExperimentRef>> {
        let cur = self.inner.exps.peek_current_experiment().map_err(io_error)?;
        match cur {
            None => Ok(None),
            Some(c) => {
                let r = ExperimentRef {
                    path: abs(self.inner.exps.layout().experiment_dir(&c.folder)),
                    folder: c.folder,
                    name: c.experiment.name,
                };
                self.inner.join(r.clone())?;
                Ok(Some(r))
            }
        }
    }

    /// Clean shutdown (SIGTERM, D20): stops the scripts (the run stays
    /// `running` on disk and resumes after the restart), flushes the records,
    /// writes a forced checkpoint with the desired outputs from before the
    /// stop, then stops the threads (leases released: outputs go safe).
    ///
    /// Lifecycle calls that are still queued are refused from the first
    /// moment on. If the lifecycle lock cannot be taken within
    /// [`SHUTDOWN_LIFE_WAIT`] (a long `join` or `stop` is running), the final
    /// checkpoint is skipped: the run resumes from the last one.
    pub fn shutdown(&self) {
        self.inner.shutdown_run(SHUTDOWN_LIFE_WAIT);
        self.stop_threads();
    }

    /// Replaces the process exit after the final write for a wedged script
    /// (tests).
    pub fn set_wedge_exit(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *lock(&self.inner.wedge_exit) = f;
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
    pub fn join_run_by(&self, config: RunConfig, by: Instant) -> ControlResult<()> {
        self.inner.join_run_by(config, Some(by))
    }

    /// Like [`join_run_by`](Self::join_run_by) for `join_experiment`.
    pub fn join_by(&self, r: ExperimentRef, by: Instant) -> ControlResult<()> {
        self.inner.join_by(r, Some(by))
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

fn abs(p: PathBuf) -> String {
    std::path::absolute(&p)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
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
            inner.poll_trust();
            inner.refresh_name();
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

    fn trust_now(&self) -> ClockTrust {
        *lock(&self.trust)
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
                        if lock_try(&self.life).is_none_or(|l| l.host_started) {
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

    /// Re-reads the readable name from the database (at most every 30 s;
    /// the supervisor writes it, `set_reactor_name`).
    fn refresh_name(&self) {
        let now = self.clock.now();
        {
            let mut at = lock(&self.names_at);
            if at.is_some_and(|t| now.saturating_duration_since(t) < NAME_REFRESH) {
                return;
            }
            *at = Some(now);
        }
        let folder = self
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .experiment
            .as_ref()
            .map(|e| e.folder.clone());
        if let Some(f) = folder
            && let Ok(e) = self.exps.read_experiment(&f)
        {
            self.status.write().unwrap_or_else(|e| e.into_inner()).name =
                e.reactor_names.get(&self.device).cloned();
        }
    }

    /// Asks the trust source; caches the result for `clock_confirmed()`.
    fn poll_trust(&self) {
        let t = self.trust_src.trust();
        *lock(&self.trust) = t;
        self.trusted.store(t.is_trusted(), Ordering::SeqCst);
    }

    /// Device transitions, clock confirmation. `None` if the lifecycle lock
    /// was busy (retry soon).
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
            RunState::WaitingForReactor { .. } if ready => {
                self.set_run_state(RunState::Idle {
                    error: life.error.clone(),
                });
            }
            RunState::Idle { .. } if !ready => {
                self.set_run_state(RunState::WaitingForReactor {
                    resume_pending: false,
                });
            }
            RunState::Joined if !ready => {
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
                self.set_run_state(RunState::Joined);
            }
            _ => {}
        }

        // Clock confirmation.
        let t = self.trust_now();
        if t.is_trusted() && self.sink.stream().is_some_and(|s| s.tentative()) {
            if let Some(c) = self.sink.confirm(trust::confirmation_source(t)) {
                tracing::info!(gap_s = c.gap_s, segments = ?c.segments, "clock confirmed: experiment time corrected");
                self.host.shift_exp_time(c.gap_s);
            }
        }
        drop(life);
        Some(None)
    }
    // -----------------------------------------------------------------------
    // Joining and leaving
    // -----------------------------------------------------------------------

    pub(crate) fn join(&self, r: ExperimentRef) -> ControlResult<()> {
        self.join_by(r, None)
    }

    pub(crate) fn join_by(&self, r: ExperimentRef, by: Option<Instant>) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        if life
            .experiment
            .as_ref()
            .is_some_and(|e| e.folder == r.folder)
        {
            return Ok(());
        }
        if life.host_started {
            return Err(ControlError::InvalidState {
                message: "the reactor has joined another experiment; leave it first".into(),
            });
        }
        let file = self.exps.read_experiment(&r.folder).map_err(|e| match e {
            StorageError::NotFound(_) => ControlError::NotFound {
                what: format!("experiment {}", r.folder),
            },
            e => io_error(e),
        })?;
        if file.ended.is_some() {
            return Err(ControlError::InvalidArgument {
                message: format!("experiment {} has ended", r.folder),
            });
        }
        if life.experiment.is_some() {
            self.leave_locked(&mut life);
        }
        tracing::info!(experiment = %r.folder, "joining experiment");
        life.experiment = Some(r.clone());
        life.error = None;
        // A run of an earlier process is resumed by the manager (WP13b3).
        let resume = false;
        {
            let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
            st.experiment = Some(r);
            st.joined = life.run.as_ref().is_some_and(Run::joined);
            st.run_config = life.config.clone();
            st.name = file.reactor_names.get(&self.device).cloned();
            st.run_state = RunState::WaitingForReactor {
                resume_pending: resume,
            };
        }
        drop(life);
        self.wake.raise();
        Ok(())
    }

    /// A new run (first start).
    fn open_fresh(&self) -> Run {
        Run {
            joined: false,
            base: None,
            max_segment: None,
            unresolved: Vec::new(),
        }
    }

    pub(crate) fn leave(&self) -> ControlResult<()> {
        self.leave_by(None)
    }

    pub(crate) fn leave_by(&self, by: Option<Instant>) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        self.leave_locked(&mut life);
        Ok(())
    }

    fn leave_locked(&self, life: &mut Life) {
        if life.experiment.is_none() {
            return;
        }
        if life.host_started {
            // Every controller off, then the final commit checkpoint (with
            // the empty active set) and the release of the reactor.
            self.host.deactivate_all("experiment_end");
        }
        if life.run.is_some() {
            self.sink.commit(true);
        }
        // The run keys go after the last commit (relayed, never written).
        self.sink.set_run(None);
        self.host.unload();
        self.sink.send(Scope::all(), None, false);
        tracing::info!("left the experiment");
        *life = Life::default();
        let ready = self.device_ready();
        let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
        st.experiment = None;
        st.joined = false;
        st.run_config = None;
        st.name = None;
        st.run_state = if ready {
            RunState::Idle { error: None }
        } else {
            RunState::WaitingForReactor {
                resume_pending: false,
            }
        };
    }

    // -----------------------------------------------------------------------
    // Join and resume
    // -----------------------------------------------------------------------

    /// Opens the stream for the join or a resume (see the module docs on time).
    /// Returns `(gap_s, unconfirmed)`; unconfirmed: the interval since a
    /// handler's last run may contain a reboot of unknown length.
    fn go_live(&self, run: &mut Run) -> (Option<f64>, bool) {
        let now = self.clock.now();
        let boot = self.cfg.boot.now();
        if self.sink.stream().is_some() {
            return (None, false);
        }
        let mut unresolved_now = None;
        let (stream, gap, unconfirmed) = match run.base.clone() {
            None => {
                let seg = run.max_segment.map(|m| m + 1).unwrap_or(0);
                (
                    Stream {
                        mono_base: now,
                        base_exp: 0.0,
                        segment: seg,
                        anchor: None,
                    },
                    None,
                    false,
                )
            }
            Some(b) => {
                // Not rebooted since the checkpoint: the time since boot gives
                // the exact gap, as if the process had kept running (if the
                // segment is tentative, with the same unknown offset).
                let same_boot_gap = match (&b.boot, &boot) {
                    (Some(then), Some(now)) if then.id == now.id => {
                        now.uptime_ms.checked_sub(then.uptime_ms).map(|ms| ms as f64 / 1000.0)
                    }
                    _ => None,
                };
                let trusted = self.trust_now().is_trusted();
                let wall = self.clock.wall();
                let next_seg = b.segment.max(run.max_segment.unwrap_or(0)) + 1;
                if let Some(gap) = same_boot_gap {
                    // One boot is one segment.
                    let anchor = b.tentative.then(|| Anchor {
                        mono: now,
                        wall_before: b.last_commit_wall.plus(Duration::from_secs_f64(gap)),
                        segments: vec![b.segment],
                    });
                    (
                        Stream {
                            mono_base: now,
                            base_exp: b.elapsed_s + gap,
                            segment: b.segment,
                            anchor,
                        },
                        Some(gap),
                        // While tentative, a handler may not have run since
                        // the unknown gap.
                        b.tentative,
                    )
                } else if trusted && !b.tentative && wall >= b.last_commit_wall {
                    let gap = wall.seconds_since(b.last_commit_wall);
                    (
                        Stream {
                            mono_base: now,
                            base_exp: b.elapsed_s + gap,
                            segment: next_seg,
                            anchor: None,
                        },
                        Some(gap),
                        false,
                    )
                } else {
                    if b.tentative && !run.unresolved.contains(&b.segment) {
                        unresolved_now = Some(b.segment);
                        run.unresolved.push(b.segment);
                    }
                    let anchor = Anchor {
                        mono: now,
                        wall_before: b.last_commit_wall,
                        segments: vec![next_seg],
                    };
                    (
                        Stream {
                            mono_base: now,
                            base_exp: b.elapsed_s,
                            segment: next_seg,
                            anchor: Some(anchor),
                        },
                        None,
                        true,
                    )
                }
            }
        };
        self.sink.set_stream(Some(stream));
        if let Some(s) = unresolved_now {
            self.sink.unresolved(s);
        }
        (gap, unconfirmed)
    }

    // -----------------------------------------------------------------------
    // Joining the experiment, switching scripts
    // -----------------------------------------------------------------------

    pub(crate) fn join_run(&self, config: RunConfig) -> ControlResult<()> {
        self.join_run_by(config, None)
    }

    /// `ReactorControl::join` (docs/design.md, "Lifecycle of experiments and scripts"): validates and
    /// snapshots the scripts, writes the `devices` row, the configuration,
    /// the `joined` event and the first checkpoint in one transaction. All
    /// scripts are inactive afterwards.
    pub(crate) fn join_run_by(&self, config: RunConfig, by: Option<Instant>) -> ControlResult<()> {
        let mut life = self.life_by(by)?;
        let exp = life.experiment.clone().ok_or(ControlError::NoExperiment)?;
        if life.run.as_ref().is_some_and(Run::joined) {
            return Err(ControlError::InvalidState {
                message: "this reactor has already joined the experiment".into(),
            });
        }
        if !self.device_ready() {
            let why = self
                .unavailable_reason()
                .map(|(_, r)| r)
                .unwrap_or_default();
            return Err(ControlError::InvalidState {
                message: format!("device not ready: {why}"),
            });
        }
        if let Some(e) = life.error.as_ref() {
            return Err(ControlError::InvalidState { message: e.clone() });
        }
        if !self.trust_now().is_trusted() {
            return Err(ControlError::ClockUnconfirmed);
        }
        // The same checks as `validate_config`; errors refuse the join.
        let checked = self.check_config(&exp.folder, &config)?;
        if let Some(e) = checked.refusal() {
            return Err(e);
        }
        let (rows, pairs): (Vec<ScriptRow>, Vec<(String, String)>) = checked
            .sources
            .into_iter()
            .map(|(row, source)| {
                let pair = (row.name.clone(), source);
                (row, pair)
            })
            .unzip();
        let infos = self.host.load(&pairs)?;
        if life.run.is_none() {
            life.run = Some(self.open_fresh());
        }
        let run = life.run.as_mut().expect("opened above");
        self.sink.set_run(Some(RunCtx {
            experiment: exp.folder.clone(),
            generation: random_generation(),
            config: rows.iter().map(|r| (r.name.clone(), (r.path.clone(), r.sha256.clone()))).collect(),
        }));
        let (_, _) = self.go_live(run);
        // The run keys first: the `joined` event belongs to the experiment
        // they name.
        self.sink.send(Scope::all(), None, false);
        let scripts: BTreeMap<String, String> = infos
            .iter()
            .map(|i| (i.name.clone(), i.sha256.clone()))
            .collect();
        self.sink
            .event("runtime", events::JOINED, json!({"scripts": scripts, "info": crate::storage::state::describe(&infos)}));
        let t_exp = self.sink.t_exp().unwrap_or(0.0);
        if let Err(e) = self.host.start(StartOptions {
            t_exp,
            restore: None,
            clock_unconfirmed: false,
        }) {
            self.sink.set_run(None);
            life.run = None;
            return Err(e);
        }
        // The run configuration, the run keys and the first state, committed
        // and synced (one-way: the reactor doesn't wait for it).
        run.joined = true;
        life.host_started = true;
        self.sink.commit(true);
        tracing::info!(experiment = %exp.folder, "joined the experiment");
        life.config = Some(config.clone());
        {
            let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
            st.joined = true;
            st.run_config = Some(config);
            st.run_state = RunState::Joined;
        }
        Ok(())
    }

    /// `ReactorControl::activate_script`: only while joined and not paused.
    pub(crate) fn activate(&self, name: &str) -> ControlResult<()> {
        let life = self.life_by(None)?;
        match self.run_state() {
            RunState::Joined if life.host_started => {}
            RunState::Paused { reason } => {
                return Err(ControlError::InvalidState {
                    message: format!("the reactor is paused ({reason}); scripts cannot be activated"),
                });
            }
            _ => {
                return Err(ControlError::InvalidState {
                    message: "the reactor has not joined the experiment (or is waiting for the device)"
                        .into(),
                });
            }
        }
        self.host.activate(name)?;
        self.sink.send(Scope::all(), None, false);
        Ok(())
    }

    /// `deactivate_script` / `deactivate_all` (`only`: one script): accepted
    /// in every state of a joined reactor. Never dropped for a passed
    /// deadline (it switches something off).
    pub(crate) fn deactivate(&self, only: Option<&str>) -> ControlResult<()> {
        let life = self.life_by(None)?;
        if life.host_started {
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
        Err(ControlError::InvalidState {
            message: "the reactor has not joined the experiment".into(),
        })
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
        let spawned = std::thread::Builder::new().name("wedge-save".into()).spawn(move || {
            me.shutting_down.store(true, Ordering::SeqCst);
            let t0 = Instant::now();
            loop {
                if let Some(life) = lock_try(&me.life) {
                    if life.run.is_some() {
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
            me.adapters.shutdown();
            let _ = tx.send(());
        });
        let _ = rx.recv_timeout(Duration::from_secs(5));
        let exit = lock(&self.wedge_exit).clone();
        exit();
    }

    fn shutdown_run(&self, wait: Duration) {
        self.shutting_down.store(true, Ordering::SeqCst);
        // Bounded: a `join` (reading the records), a `start` (compiling) or a
        // `stop` joining a script in a HAL call may hold the lock.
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
        if life.host_started {
            // The script threads send their last values as they end; the
            // commit checkpoint after them covers the whole view.
            self.host.stop();
        }
        if life.run.is_some() {
            self.sink.commit(false);
        }
    }

    // -----------------------------------------------------------------------
    // The keyed view
    // -----------------------------------------------------------------------

    /// The current values of `scope`'s keys (proposal 5.1).
    fn collect(&self, scope: &Scope) -> keyed::Collected {
        use chibio_api::stream::{KeyKind, Meta, PlainValue, keys};
        use keyed::Source;
        let mut c = keyed::Collected::default();
        let out = &mut c.keys;
        let mut var = |name: &VarName, value: Value, meta: &chibio_api::vars::VarMeta, version: u64| {
            out.insert(keys::var(name), KeyValue { value: PlainValue::from(value), meta: keyed::var_meta(meta), version });
        };
        if scope.all {
            let snap = self.store.snapshot();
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
            let run = |v: PlainValue| KeyValue { value: v, meta: Meta::new(KeyKind::Run), version: s.timers_version };
            for (f, v, persist) in s.fields {
                if let Some(v) = keyed::plain(&v) {
                    let kind = if persist { KeyKind::Persist } else { KeyKind::State };
                    out.insert(keys::script(&s.name, &f), KeyValue { value: v, meta: Meta::new(kind), version: s.fields_version });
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
            let (run, v) = self.sink.run_keys();
            c.keys.extend(run);
            c.read_at.insert((Source::Run, None), v);
            let (status, v) = self.status_keys();
            c.keys.extend(status);
            c.read_at.insert((Source::Status, None), v);
        }
        c
    }

    /// The status as `status/…` keys, one per part (per script for the
    /// scripts), without the parts that move all the time (experiment
    /// time, timers, last runs: those are `run/` keys).
    fn status_keys(&self) -> (BTreeMap<String, KeyValue>, u64) {
        use chibio_api::stream::{KeyKind, Meta, keys};
        // Read-time version: a read overtaken by a slower one is corrected
        // by the next (the status has no write of its own).
        let version = keyed::next_version();
        let mut st = self.status_now();
        st.t_exp = None;
        let scripts = std::mem::take(&mut st.scripts);
        let mut out = BTreeMap::new();
        let meta = Meta::new(KeyKind::Status);
        if let serde_json::Value::Object(m) = serde_json::to_value(&st).unwrap_or_default() {
            for (k, v) in m {
                if let Some(v) = keyed::plain(&v) {
                    out.insert(keys::status(&k), KeyValue { value: v, meta: meta.clone(), version });
                }
            }
        }
        for mut sc in scripts {
            sc.timers.clear();
            sc.last_run = None;
            if let Some(v) = serde_json::to_value(&sc).ok().as_ref().and_then(keyed::plain) {
                out.insert(keys::status(&format!("script/{}", sc.name)), KeyValue { value: v, meta: meta.clone(), version });
            }
        }
        (out, version)
    }
}

/// A random join generation (proposal 8: never repeats across restarts).
fn random_generation() -> i64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish() as i64
}

fn lock_try<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}


