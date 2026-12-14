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
//!   [`ClockTrustSource`] and applies clock confirmations, flushes records
//!   and writes rate-limited checkpoints.
//! * [`sink::DataSink`] — time context, record stream, alerts.
//!   Script threads write into it through [`sink::RunRecorder`] without ever
//!   waiting for disk I/O.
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
//! # Recording
//! Every successfully completed handler run writes one `sample` (source: the
//! script) with every `record`-flagged variable and marks the checkpoint
//! dirty. Events: `joined`, `script_activated`, `script_deactivated`, `resume`,
//! script errors/failures (from the runtime),
//! `ownership_changed` (store hook), `device_unavailable`, `device_ready`,
//! `slot_changed`, `outputs_reapplied`, `heater_locked/unlocked`,
//! `variable_set`. Every record carries the slot from the
//! latest HAL `info`. Flushes: every `flush_interval` (60 s), at every
//! lifecycle change and before every checkpoint.
//!
//! # Checkpoints and durability
//! Records and checkpoints live in the experiment database
//! (`experiment.sqlite`, [`ReactorDb`]). A checkpoint is committed together
//! with the pending records in one transaction (its `last_flushed_seq` is the
//! last record of that commit); the join's commit also carries the run
//! configuration (scripts). A checkpoint is part of the periodic commit
//! (`flush_interval`, 60 s) while dirty (the active set travels with it: no
//! extra commit at an activation); forced at the join, leave, resume and
//! shutdown. Commits are not fsynced: the supervisor's tick
//! (`wal_checkpoint`) makes them durable. After a forced commit, and every
//! `wal_checkpoint_interval` (15 min, the supervisor's tick interval) in case
//! the supervisor's tick is missing, the reactor
//! checkpoints the WAL itself. On clean shutdown the active set stays in the
//! checkpoint (the scripts resume after the restart) and the desired outputs are
//! taken *before* the scripts stop, so they are re-applied at the resume.
//!
//! # Supervisor integration
//! * `chibio-reactor` joins the current experiment at start-up by reading
//!   `state/current_experiment.json` ([`Coordinator::join_current`]); the
//!   supervisor's `join_experiment` for the same folder is then a no-op, and
//!   `create_experiment` / `end_experiment` use `join_experiment` /
//!   `leave_experiment`.
//! * `status().joined` turns true at the join (its commit registers
//!   the device in the database's `devices` table, which the supervisor and
//!   the CSV exporter read).
//! * Clock trust is asked from the supervisor (`time_status`) with
//!   systemd-timesyncd's flag file as the fallback ([`trust`]).
//!
//! # Crash semantics
//! Dropping a `Coordinator` without [`Coordinator::shutdown`] behaves like a
//! crash: threads stop, leases are released, nothing more is written
//! (records not yet flushed are lost). Tests use that to simulate crashes.

mod boot;
pub use boot::BootClock;
mod control;
mod library;
mod manual;
mod served;
pub use served::Served;
pub mod sink;
pub mod trust;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chibio_api::RAW_RESOURCES;
use chibio_api::control::{
    CheckpointInfo, ControlError, ControlResult, ExperimentRef, RunConfig, RunState,
    ScriptSource as ApiScriptSource, ScriptSpec,
};
use chibio_api::data::{
    BootTime, Record, RunCheckpoint, SCHEMA_VERSION, ScriptStateFile, VarsFile,
    events,
};
use chibio_api::hal::{Controller, LedVersion, Reactor, ReactorInfo, ReactorState};
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_api::vars::{Owner, Value, VarKind, VarName};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};
use serde_json::json;

use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::adapters::{
    AdapterConfig, AdapterThread, HealthRegistry, ManualTable, RawAdapters, SessionLiveness,
};
use crate::runtime::{Hardware, Limits, RestoreData, RuntimeEnv, ScriptHost, StartOptions};
use crate::storage::db::{
    CheckpointData, DbError, LoadedCheckpoint, ReactorDb, RunConfig as DbRunConfig, ScriptRow,
};
use crate::storage::{ClockCorrections, ExperimentStore, Io, Layout, StorageConfig, StorageError};
use crate::store::{Store, StoreEvent, Writer};
use sink::{Anchor, DataSink, RunRecorder, Stream};
use trust::ClockTrustSource;

/// How long a clean shutdown waits for the lifecycle lock.
const SHUTDOWN_LIFE_WAIT: Duration = Duration::from_secs(10);
/// How long the final write before a restart for a wedged script may take.
const WEDGE_COMMIT_WAIT: Duration = Duration::from_secs(10);

/// How often the readable name is re-read from the experiment database.
const NAME_REFRESH: Duration = Duration::from_secs(30);

/// Records read per query when a run is reopened (tail rebuild).
const REPLAY_PAGE: usize = 5000;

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
    /// Data root: `state/`, `experiments/`, `scripts/`.
    pub data_dir: PathBuf,
    /// The user's script library root for `ScriptSource::Library` (default
    /// `<data_dir>/scripts`).
    pub script_dir: PathBuf,
    /// The system script library root (the shipped scripts, `std/`), if
    /// any (default: none). A library path is looked up here first, then in
    /// `script_dir`; a user file cannot shadow a system file.
    pub system_script_dir: Option<PathBuf>,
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
            script_dir: data_dir.join("scripts"),
            system_script_dir: None,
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

/// A reactor run in the experiment database (this device in the current
/// experiment).
struct Run {
    /// The run configuration (scripts): `None` until the
    /// reactor has joined.
    config: Option<DbRunConfig>,
    /// `config` is not committed yet (it goes into the first start's commit).
    config_pending: bool,
    /// The checkpoint resumed from, until the run is started/resumed.
    loaded: Option<LoadedCheckpoint>,
    /// Time base for the next start/resume when no stream is live.
    base: Option<Base>,
    /// Highest segment found in the records.
    max_segment: Option<u32>,
    /// `last_seq` found in the database when the run was opened.
    data_seq: u64,
    unresolved: Vec<u32>,
    last_ckpt_mono: Option<MonoTime>,
    /// Last time this process made its commits durable itself.
    last_self_tick: MonoTime,
}

impl Run {
    /// The first start's configuration is committed.
    fn joined(&self) -> bool {
        self.config.is_some() && !self.config_pending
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
    /// Joined in an earlier process; resumes when the device is Ready.
    resume_pending: bool,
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
    /// `HalHealth::started_at` of the HAL process last talked to: a different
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
    last_checkpoint: Option<CheckpointInfo>,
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
    threads: Mutex<(Option<JoinHandle<()>>, Option<AdapterThread>)>,
}

impl Coordinator {
    /// Builds the store (safety from the HAL's health, the defaults if the HAL
    /// is unreachable), adapters, runtime and sink, and starts the adapter and
    /// maintenance threads. Does not join an experiment.
    pub fn new(
        cfg: CoordinatorConfig,
        clock: Arc<dyn Clock>,
        hal: Arc<dyn Controller>,
        trust_src: Arc<dyn ClockTrustSource>,
    ) -> ControlResult<Arc<Coordinator>> {
        let device = cfg.device_id.clone();
        let reactor = hal.reactor(&device);
        let health0 = hal.health().ok();
        let hal_started = health0.as_ref().map(|h| h.started_at);
        let safety = health0.map(|h| h.safety).unwrap_or_default();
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
        let sink = DataSink::new(clock.clone(), store.clone(), cfg.storage.flush_interval());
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
        // Not ok until `health()` succeeded too: the first poll retries it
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
                last_checkpoint: None,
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
            threads: Mutex::new((Some(mh), Some(adt))),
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


    fn stop_threads(&self) {
        let (mh, adt) = {
            let mut t = lock(&self.threads);
            (t.0.take(), t.1.take())
        };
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
        // Crash semantics: no flush, no checkpoint.
        self.stop_threads();
    }
}

fn abs(p: PathBuf) -> String {
    std::path::absolute(&p)
        .unwrap_or(p)
        .to_string_lossy()
        .into_owned()
}

/// Records `ownership_changed` events (and marks the state dirty) from the
/// store's change hook.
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
                s.mark_dirty();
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
        if let Some(f) = inner.sink.next_flush() {
            deadline = deadline.min(f);
        }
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
                // `hal_ok` only once `health()` succeeded, so a failed call is
                // retried at the next poll.
                // Every poll: a HAL restarted between two polls is only
                // visible through `started_at` (its `boot_epoch` starts at 1
                // again, and the outage may fall between polls).
                let mut health_ok = prev_ok;
                if let Ok(h) = self.hal.health() {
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

    /// Device transitions, clock confirmation, flush, checkpoint. `None` if
    /// the lifecycle lock was busy (retry soon); otherwise the next
    /// checkpoint due time, if one is pending.
    fn housekeeping(&self) -> Option<Option<MonoTime>> {
        if self.shutting_down.load(Ordering::SeqCst) {
            // Nothing may start, resume or checkpoint after the final one.
            return Some(None);
        }
        let mut life = match self.life.try_lock() {
            Ok(g) => g,
            Err(TryLockError::WouldBlock) => return None,
            Err(TryLockError::Poisoned(p)) => p.into_inner(),
        };
        let ready = self.device_ready();
        match self.run_state() {
            RunState::WaitingForReactor { resume_pending } if ready => {
                if resume_pending && life.resume_pending {
                    self.do_resume(&mut life);
                } else {
                    self.set_run_state(RunState::Idle {
                        error: life.error.clone(),
                    });
                }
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
                self.sink.mark_dirty();
            }
        }

        // The periodic commit (every `flush_interval`) carries the controller
        // checkpoint when it is dirty (the checkpoint rides in the commit the
        // records need anyway, so it adds no commit of its own). The first
        // checkpoint after a start or resume is not delayed.
        let now = self.clock.now();
        let mut next = None;
        if self.sink.is_dirty() && life.run.is_some() {
            // While commits fail, a retry waits for the flush interval too.
            let due_at = (life.run.as_ref().is_some_and(|r| r.last_ckpt_mono.is_some()) || self.sink.failing())
                .then(|| self.sink.flush_due_at());
            match due_at {
                Some(t) if t > now => next = Some(t),
                _ => {
                    let _ = self.persist(&mut life, false, None);
                }
            }
        }
        if let Err(e) = self.sink.flush_if_due() {
            tracing::error!("committing records: {e}");
        }

        // Durability without the supervisor's tick.
        if let Some(run) = life.run.as_mut()
            && now.saturating_duration_since(run.last_self_tick) >= self.cfg.storage.wal_checkpoint_interval()
        {
            run.last_self_tick = now;
            if let Some(Err(e)) = self.sink.checkpoint_wal() {
                tracing::warn!("checkpointing the WAL: {e}");
            }
        }
        Some(next)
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
        let mut resume = false;
        match self.open_db(&r.folder) {
            Ok((db, loaded)) if loaded.run_config.is_some() => {
                match self.open_existing(db, loaded, &mut life) {
                    Ok(run) => {
                        // A run in the database means this reactor had
                        // joined: it resumes with the scripts that were
                        // active.
                        resume = true;
                        life.run = Some(run);
                    }
                    Err(msg) => {
                        tracing::error!("the run of this device cannot be resumed: {msg}");
                        self.sink.alert(msg.clone());
                        life.error = Some(msg);
                    }
                }
            }
            // Never started in this experiment: the database is opened again
            // at the first start.
            Ok(_) => {}
            Err(msg) => {
                tracing::error!("{msg}");
                self.sink.alert(msg.clone());
                life.error = Some(msg);
            }
        }
        life.resume_pending = resume;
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

    /// Opens this device's writer on the experiment database and loads what
    /// a resume needs.
    fn open_db(&self, folder: &str) -> Result<(ReactorDb, crate::storage::db::Loaded), String> {
        let db = ReactorDb::open(&self.exps.db_path(folder), &self.device)
            .map_err(|e| format!("opening the experiment database: {e}"))?;
        let loaded = db.load().map_err(|e| match e {
            DbError::BadCheckpoint(e) => {
                format!("the checkpoint cannot be decoded ({e}); not resuming, the database is left for inspection")
            }
            e => format!("loading the run: {e}"),
        })?;
        Ok((db, loaded))
    }

    /// Opens an existing run: loads the snapshotted scripts and restores
    /// calibration from the checkpoint, rebuilds the tail and
    /// corrections from the records, and attaches the writer.
    fn open_existing(
        &self,
        db: ReactorDb,
        loaded: crate::storage::db::Loaded,
        life: &mut Life,
    ) -> Result<Run, String> {
        let rc = loaded.run_config.clone().ok_or("no run configuration")?;
        let mut pairs = Vec::new();
        let mut specs = Vec::new();
        for s in &rc.scripts {
            let source = match s.origin.strip_prefix("library:") {
                Some(p) => ApiScriptSource::Library {
                    path: p.to_string(),
                },
                None => ApiScriptSource::Inline {
                    code: s.source.clone(),
                },
            };
            specs.push(ScriptSpec {
                name: s.name.clone(),
                source,
            });
            pairs.push((s.name.clone(), s.source.clone()));
        }
        self.host
            .load(&pairs)
            .map_err(|e| format!("loading the snapshotted scripts: {e}"))?;
        life.config = Some(RunConfig { scripts: specs });

        let corrections = ClockCorrections::from_segments(&loaded.segments);
        let max_segment = loaded.segments.iter().map(|s| s.segment).max();
        // The tail, rebuilt from the records page by page.
        let mut tail: std::collections::VecDeque<Record> = Default::default();
        let mut after = 0;
        loop {
            let page = db
                .records(after, Some(REPLAY_PAGE))
                .map_err(|e| format!("reading the records: {e}"))?;
            let Some(last) = page.last() else { break };
            after = last.seq;
            let n = page.len();
            for r in page {
                if tail.len() == sink::TAIL_LEN {
                    tail.pop_front();
                }
                tail.push_back(r);
            }
            if n < REPLAY_PAGE {
                break;
            }
        }

        // The join commits the run configuration and the first checkpoint
        // together, so a joined device always has one.
        let cp = loaded
            .checkpoint
            .ok_or("the run has a configuration but no checkpoint; not resuming")?;
        let base = Base {
            elapsed_s: cp.data.run.elapsed_s,
            last_commit_wall: cp.data.run.last_commit_wall,
            boot: cp.data.run.boot.clone(),
            segment: cp.data.run.segment,
            tentative: cp.data.run.segment_tentative,
        };
        let unresolved = cp.data.run.unresolved_segments.clone();
        self.sink.attach(db, tail.into_iter().collect(), corrections);

        // The LED configuration survives while idle.
        for (n, v) in &cp.data.vars.values {
            if let Ok(m) = self.store.meta(n.as_str())
                && m.kind == VarKind::RawConfig
            {
                let _ = self.store.write(n.as_str(), v.clone(), Writer::Runtime);
            }
        }

        Ok(Run {
            config: Some(rc),
            config_pending: false,
            loaded: Some(cp),
            base: Some(base),
            max_segment,
            data_seq: loaded.last_seq,
            unresolved,
            last_ckpt_mono: None,
            last_self_tick: self.clock.now(),
        })
    }

    /// A new run (first start): attaches the writer.
    fn open_fresh(&self, folder: &str) -> ControlResult<Run> {
        let (db, loaded) = self.open_db(folder).map_err(io_error)?;
        if loaded.run_config.is_some() {
            return Err(ControlError::Internal {
                message: "the device already started in this experiment".into(),
            });
        }
        let max_segment = loaded.segments.iter().map(|s| s.segment).max();
        self.sink
            .attach(db, Vec::new(), ClockCorrections::default());
        Ok(Run {
            config: None,
            config_pending: false,
            loaded: None,
            base: None,
            max_segment,
            data_seq: loaded.last_seq,
            unresolved: Vec::new(),
            last_ckpt_mono: None,
            last_self_tick: self.clock.now(),
        })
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
            // Every controller off, then the final checkpoint (with the
            // empty active set) and the release of the reactor.
            self.host.deactivate_all("experiment_end");
            self.sink.set_samples(false);
            let _ = self.persist(life, true, None);
        } else if life.run.is_some() && (self.sink.stream().is_some() || self.sink.is_dirty()) {
            let _ = self.persist(life, true, None);
        }
        if let Err(e) = self.sink.flush() {
            tracing::error!("final flush: {e}");
        }
        if let Some(Err(e)) = self.sink.checkpoint_wal() {
            tracing::warn!("checkpointing the WAL: {e}");
        }
        self.sink.detach();
        self.host.unload();
        tracing::info!("left the experiment");
        *life = Life::default();
        let ready = self.device_ready();
        let mut st = self.status.write().unwrap_or_else(|e| e.into_inner());
        st.experiment = None;
        st.joined = false;
        st.run_config = None;
        st.name = None;
        st.last_checkpoint = None;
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

    fn restore_from(&self, cp: &LoadedCheckpoint) -> RestoreData {
        RestoreData {
            states: cp
                .data
                .script_state
                .iter()
                .map(|(k, v)| (k.clone(), v.state.clone()))
                .collect(),
            timers: cp.data.run.timers.clone(),
            active: cp.data.run.active.clone(),
            last_runs: cp.data.run.last_runs.clone(),
            values: cp.data.vars.values.clone(),
            saved: cp.data.vars.saved.clone(),
        }
    }

    /// Resumes a joined reactor after a process restart (maintenance thread,
    /// device Ready): the scripts that were active are re-activated, without
    /// their activation check.
    fn do_resume(&self, life: &mut Life) {
        life.resume_pending = false;
        let Some(run) = life.run.as_mut() else {
            self.set_run_state(RunState::Idle {
                error: life.error.clone(),
            });
            return;
        };
        let cp = run.loaded.clone();
        let (gap, unconfirmed) = self.go_live(run);
        let data_seq = run.data_seq;
        let cp_seq = cp.as_ref().map(|c| c.last_record_seq);
        tracing::info!(gap_s = ?gap, unconfirmed, checkpoint = ?cp_seq, "resuming");
        self.sink.event(
            "runtime",
            events::RESUME,
            json!({"checkpoint_seq": cp_seq, "data_seq": data_seq, "gap_s": gap}),
        );
        self.sink.set_samples(true);
        let t_exp = self.sink.t_exp().unwrap_or(0.0);
        let res = self.host.start(StartOptions {
            t_exp,
            restore: cp.as_ref().map(|c| self.restore_from(c)),
            clock_unconfirmed: unconfirmed,
        });
        match res {
            Ok(()) => {
                run.loaded = None;
                run.base = None;
                life.host_started = true;
                self.set_run_state(RunState::Joined);
                let _ = self.persist(life, true, None);
            }
            Err(e) => {
                let msg = format!("resume failed: {e}");
                tracing::error!("{msg}");
                self.sink.alert(msg.clone());
                self.sink.set_samples(false);
                life.error = Some(msg.clone());
                self.set_run_state(RunState::Idle { error: Some(msg) });
            }
        }
    }

    /// The file of a library path: in the system library if it is there,
    /// else in the user's.
    pub(crate) fn library_file(&self, rel: &Path) -> PathBuf {
        if let Some(sys) = &self.cfg.system_script_dir {
            let f = sys.join(rel);
            if f.is_file() {
                return f;
            }
        }
        self.cfg.script_dir.join(rel)
    }

    /// Reads one script's source (library file or inline code).
    pub(crate) fn resolve_source(&self, s: &chibio_api::control::ScriptSpec) -> ControlResult<ScriptRow> {
        let (origin, source) = match &s.source {
            ApiScriptSource::Inline { code } => ("inline".to_string(), code.clone()),
            ApiScriptSource::Library { path } => {
                let p = Path::new(path);
                if p.is_absolute() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
                    return Err(ControlError::InvalidArgument {
                        message: format!(
                            "script {}: library path {path:?} must be relative, without '..'",
                            s.name
                        ),
                    });
                }
                let full = self.library_file(p);
                let code = std::fs::read_to_string(&full).map_err(|e| ControlError::Script {
                    script: s.name.clone(),
                    message: format!("reading {}: {e}", full.display()),
                })?;
                (format!("library:{path}"), code)
            }
        };
        Ok(ScriptRow::new(s.name.clone(), origin, source))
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
        if life.run.as_ref().is_some_and(|r| r.config.is_some()) || life.resume_pending {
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
        if let Some(e) = &life.error {
            return Err(ControlError::InvalidState { message: e.clone() });
        }
        if !self.trust_now().is_trusted() {
            return Err(ControlError::ClockUnconfirmed);
        }
        // The same checks as `validate_config`; errors refuse the join.
        let checked = self.check_config(&config);
        if let Some(e) = checked.refusal() {
            return Err(e);
        }
        let sources = checked.sources;
        let pairs: Vec<(String, String)> = sources
            .iter()
            .map(|s| (s.name.clone(), s.source.clone()))
            .collect();
        let infos = self.host.load(&pairs)?;
        if life.run.is_none() {
            life.run = Some(self.open_fresh(&exp.folder)?);
        }
        let run = life.run.as_mut().expect("opened above");
        let (_, _) = self.go_live(run);
        self.sink.set_samples(true);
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
            self.sink.discard_pending();
            return Err(e);
        }
        // The configuration is committed with the first records and the
        // first checkpoint, in one transaction.
        run.config = Some(DbRunConfig {
            first_start: self.clock.wall(),
            scripts: sources,
        });
        run.config_pending = true;
        life.host_started = true;
        if let Err(e) = self.persist(&mut life, true, None) {
            self.host.stop();
            self.sink.discard_pending();
            life.host_started = false;
            if let Some(run) = life.run.as_mut() {
                run.config = None;
                run.config_pending = false;
                run.last_ckpt_mono = None;
            }
            return Err(io_error(format!("writing the join: {e}")));
        }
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
        // The active set goes into the next checkpoint (no extra one).
        self.sink.mark_dirty();
        Ok(())
    }

    /// `deactivate_script` / `deactivate_all` (`only`: one script): accepted
    /// in every state of a joined reactor. Never dropped for a passed
    /// deadline (it switches something off).
    pub(crate) fn deactivate(&self, only: Option<&str>) -> ControlResult<()> {
        let mut life = self.life_by(None)?;
        if life.host_started {
            match only {
                Some(n) => {
                    self.host.deactivate(n, "user")?;
                }
                None => {
                    self.host.deactivate_all("user");
                }
            }
            self.sink.mark_dirty();
            return Ok(());
        }
        // Joined, but the resume is still pending (the device is not Ready
        // yet): nothing runs and nothing is owned; the resume must start
        // only what is still active.
        let Some(cp) = life.run.as_mut().and_then(|r| r.loaded.as_mut()) else {
            return Err(ControlError::InvalidState {
                message: "the reactor has not joined the experiment".into(),
            });
        };
        let run = &mut cp.data.run;
        if let Some(n) = only
            && !run.timers.contains_key(n)
        {
            return Err(ControlError::NotFound {
                what: format!("script '{n}'"),
            });
        }
        let mut active = run.active.clone();
        match only {
            Some(n) => active.retain(|a| a != n),
            None => active.clear(),
        }
        run.active = active;
        self.sink.mark_dirty();
        Ok(())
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
            me.sink.set_samples(false);
            let t0 = Instant::now();
            loop {
                if let Some(mut life) = lock_try(&me.life) {
                    let _ = me.persist(&mut life, true, None);
                    break;
                }
                if t0.elapsed() >= WEDGE_COMMIT_WAIT {
                    tracing::error!("wedged script: the lifecycle lock is busy; no checkpoint");
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if let Err(e) = me.sink.flush() {
                tracing::error!("final flush: {e}");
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
        let mut life = loop {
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
            // Keep the desired outputs for the resume (manual sessions end
            // with the process). The host reports the active set as it was when it was
            // stopped, so the resume re-activates exactly these scripts.
            let values = (self.store.persisted_values(), self.store.other_values());
            self.host.stop();
            self.sink.set_samples(false);
            let _ = self.persist(&mut life, true, Some(values));
        } else if life.run.is_some() && (self.sink.stream().is_some() || self.sink.is_dirty()) {
            let _ = self.persist(&mut life, true, None);
        }
        if let Err(e) = self.sink.flush() {
            tracing::error!("final flush: {e}");
        }
    }

    // -----------------------------------------------------------------------
    // Checkpoints
    // -----------------------------------------------------------------------

    /// Commits the pending records with a checkpoint (and, at the first
    /// start, the run configuration) in one transaction. `force`: also make
    /// it durable now (`wal_checkpoint`), for lifecycle changes. `over`:
    /// values (persisted, other) to store instead of the current ones
    /// (shutdown).
    fn persist(
        &self,
        life: &mut Life,
        force: bool,
        over: Option<SavedValues>,
    ) -> Result<(), DbError> {
        let host_started = life.host_started;
        let Some(run) = life.run.as_mut() else {
            return self.sink.flush().map(|_| ());
        };
        let was_dirty = self.sink.take_dirty();
        let payload = self.payload(run, host_started, over);
        let rc = run.config.as_ref().filter(|_| run.config_pending);
        match self.sink.commit(rc, payload.clone()) {
            Ok(rep) => {
                run.config_pending = false;
                if let Some(seq) = rep.checkpoint_seq {
                    run.last_ckpt_mono = Some(self.clock.now());
                    self.status
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .last_checkpoint = Some(CheckpointInfo {
                        seq,
                        at: self.clock.wall(),
                    });
                    if let (Some(cp), Some(p)) = (run.loaded.as_mut(), payload) {
                        // An idle run written without a live stream: keep the
                        // loaded state in step with what is in the database.
                        cp.data.vars = p.vars;
                    }
                }
                if force {
                    run.last_self_tick = self.clock.now();
                    if let Some(Err(e)) = self.sink.checkpoint_wal() {
                        tracing::warn!("checkpointing the WAL: {e}");
                    }
                }
                Ok(())
            }
            Err(e) => {
                // (The sink raised the alert, once per episode.)
                tracing::error!("writing a checkpoint: {e}");
                if was_dirty || payload.is_some() {
                    self.sink.mark_dirty();
                }
                Err(e)
            }
        }
    }

    fn payload(
        &self,
        run: &Run,
        host_started: bool,
        over: Option<SavedValues>,
    ) -> Option<CheckpointData> {
        run.config.as_ref()?;
        let over_values = over;
        let state_files =
            |states: &BTreeMap<String, serde_json::Map<String, serde_json::Value>>| {
                states
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            ScriptStateFile {
                                schema: SCHEMA_VERSION,
                                script: k.clone(),
                                state: v.clone(),
                            },
                        )
                    })
                    .collect::<BTreeMap<_, _>>()
            };
        let boot = self.cfg.boot.now();
        match self.sink.now() {
            Some((t_wall, t_exp, tentative, segment)) if host_started => {
                let snap = self.host.snapshot();
                let ((values, saved), other) = over_values
                    .unwrap_or_else(|| ((snap.values.clone(), snap.saved.clone()), self.store.other_values()));
                Some(CheckpointData {
                    run: RunCheckpoint {
                        schema: SCHEMA_VERSION,
                        active: snap.active.clone(),
                        elapsed_s: t_exp,
                        last_commit_wall: t_wall,
                        boot,
                        segment,
                        segment_tentative: tentative,
                        unresolved_segments: run.unresolved.clone(),
                        // Set to the commit's last record by the sink.
                        last_flushed_seq: 0,
                        timers: snap.timers.clone(),
                        last_runs: snap.last_runs.clone(),
                    },
                    vars: VarsFile {
                        schema: SCHEMA_VERSION,
                        values,
                        saved,
                        other,
                    },
                    script_state: state_files(&snap.states),
                })
            }
            _ => {
                // Not started in this process: carry the loaded checkpoint
                // over, with the current configuration values.
                let cp = run.loaded.as_ref()?;
                let mut values = cp.data.vars.values.clone();
                let other = cp.data.vars.other.clone();
                for (n, v) in self.store.persisted_values().0 {
                    if let Ok(m) = self.store.meta(n.as_str())
                        && m.kind == VarKind::RawConfig
                    {
                        values.insert(n, v);
                    }
                }
                // The checkpoint stays as loaded (apart from a deactivation
                // while the resume is pending): only the resume makes the run
                // live, and it must survive this checkpoint.
                Some(CheckpointData {
                    run: cp.data.run.clone(),
                    vars: VarsFile {
                        schema: SCHEMA_VERSION,
                        values,
                        saved: cp.data.vars.saved.clone(),
                        other,
                    },
                    script_state: cp.data.script_state.clone(),
                })
            }
        }
    }
}

/// The persisted variables and the others, as a checkpoint saves them.
type SavedValues = ((BTreeMap<VarName, Value>, BTreeMap<VarName, Value>), BTreeMap<VarName, Value>);

fn lock_try<T>(m: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
    match m.try_lock() {
        Ok(g) => Some(g),
        Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}


