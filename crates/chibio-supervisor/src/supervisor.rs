//! The supervisor proper (docs/design.md, "Supervisor"): child processes, rescans,
//! clock trust, experiments, and the [`ControlService`] implementation.
//!
//! # Threads
//! * **hal** — spawns (or adopts) `chibio-hal`, waits until `health`
//!   answers, watches its exit status and health, respawns it with back-off.
//!   Reactor processes survive a HAL restart (they pause and recover).
//! * **scan** — when the HAL becomes ready, every `rescan_interval` and on
//!   request: `scan`, then one reactor process per present device; every
//!   `ping_interval` it refreshes the HAL's device list.
//! * **reactor-`<id>`** (one per device) — spawns (or adopts) the reactor
//!   process, force-releases the device's leases before every (re)spawn,
//!   polls `status` every `ping_interval` (liveness, run state, `joined`),
//!   kills an unresponsive process, respawns with back-off, and reconciles
//!   the process's experiment with the current one (`join_experiment` /
//!   `leave_experiment`).
//! * **time** — the clock trust state every 2 s (NTP flag, wall-clock
//!   steps), newest commit time of the current experiment every 60 s.
//! * **datalogger** — spawns (or adopts, by the holder of its
//!   `datalogger.lock`) `chibio-datalogger`, polls its `health`, respawns it
//!   with back-off, and opens the current experiment in it whenever it
//!   (re)starts. `create_experiment` opens the new experiment in it before
//!   the reactors join; `end_experiment` closes it after they left, then
//!   truncates the WAL.
//! * **publish** — the supervisor's health and reactor list to the
//!   datalogger (`publish_system`, decision Q3) when they change, at most
//!   every [`SYSTEM_PUBLISH_INTERVAL`].
//!
//! # Locks
//! `exp_op` (RwLock) serialises `create_experiment` / `end_experiment`
//! (write) against the reactor threads' reconciliation (`try_read`, skipped
//! while an operation runs). `current` guards the cached current experiment
//! and every write of the experiment metadata. Per child, `op` serialises process
//! operations (spawn, kill, restart); `inner` is only held briefly for
//! reporting. No lock is held across an RPC except `exp_op` (by design) and
//! `op` during a restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, TryLockError};
use std::time::{Duration, Instant};

use chibio_api::control::{
    ControlError, ControlResult, ControlService, CreateExperiment, ExperimentInfo, ExperimentRef,
    ExportRequest, ExportResult, LibraryEntry, ProcessState, ReactorControl, ReactorEntry, ReactorStatus,
    ScriptInfo, SystemHealth,
};
use chibio_api::data::ExperimentFile;
use chibio_api::hal::{Controller, DeviceState, DeviceSummary, HalAdmin, HalError, HalHealth};
use chibio_api::ids::DeviceId;
use chibio_api::time::TimeStatus;
use chibio_clock::{Clock, EpochMs, MAX_PLAUSIBLE_WALL, MIN_PLAUSIBLE_WALL};
use chibio_control::storage::db::WAL_ALERT_BYTES;
use chibio_control::library::ScriptLibrary;
use chibio_control::storage::{ExperimentStore, Io, Layout, StorageError};
use chibio_cq::services::datalogger::{SupervisorDatalogger, socket_path as datalogger_socket};
use chibio_store_read::SystemPublish;
use chibio_cq::services::hal::HalClient;
use chibio_rpc::client::ReactorClient;
use tokio::runtime::Handle;

use crate::children::{Backoff, Proc, proc_cmdline};
use crate::trust::{
    ConfirmationFile, NtpProbe, TrustEvent, TrustTracker, boot_id,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TICK: Duration = Duration::from_millis(250);
/// The supervisor's health and reactor list go to the datalogger at most
/// this often (decision Q3: "a few seconds").
pub const SYSTEM_PUBLISH_INTERVAL: Duration = Duration::from_secs(3);
/// Deadline of the datalogger's `open_experiment` / `close_experiment`
/// (`close_experiment` commits what is held first).
const DATALOGGER_OP_DEADLINE: Duration = Duration::from_secs(20);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Serialises runs of an expensive operation and lets callers that queued
/// behind a run share the result of the next run that *started* after they
/// arrived (N rescan clicks cost at most two bus scans, not N).
struct Coalescer<T> {
    started: AtomicU64,
    last: Mutex<Option<(u64, T)>>,
}

impl<T: Clone> Coalescer<T> {
    fn new() -> Self {
        Coalescer {
            started: AtomicU64::new(0),
            last: Mutex::new(None),
        }
    }

    fn run<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let ticket = self.started.load(Ordering::SeqCst);
        let mut last = lock(&self.last);
        if let Some((seq, v)) = &*last {
            if *seq > ticket {
                return Ok(v.clone());
            }
        }
        let seq = self.started.fetch_add(1, Ordering::SeqCst) + 1;
        let v = f()?;
        *last = Some((seq, v.clone()));
        Ok(v)
    }
}

/// Settings (from the command line).
#[derive(Clone, Debug)]
pub struct Config {
    /// `real` or `sim`, passed to the HAL.
    pub backend: String,
    pub hal_config: Option<PathBuf>,
    /// Extra HAL arguments (the simulator options).
    pub hal_args: Vec<String>,
    pub socket_dir: PathBuf,
    pub data_dir: PathBuf,
    /// Directory holding `chibio-hal`, `chibio-reactor` and
    /// `chibio-datalogger`.
    pub bin_dir: PathBuf,
    /// The script library (`None`: `<data-dir>/scripts`): listed by
    /// `library`, and copied into each new experiment
    /// (`<experiment>/scripts/`), which is where the reactors read their
    /// scripts.
    pub script_dir: Option<PathBuf>,
    /// The system script library (the shipped scripts; `None`: none),
    /// searched before `script_dir`: listed and copied with it, a user file
    /// with the path of a system file is not used.
    pub system_script_dir: Option<PathBuf>,
    pub ntp_flag: PathBuf,
    pub timedatectl: bool,
    /// `confirm_time` sets the system clock. Off only for tests
    /// without `CAP_SYS_TIME`.
    pub set_system_clock: bool,
    pub rescan_interval: Duration,
    /// Interval of the durability tick (`wal_checkpoint(PASSIVE)`).
    pub wal_checkpoint_interval: Duration,
    pub ping_interval: Duration,
    /// Consecutive failed polls after which a running child is killed.
    pub max_poll_failures: u32,
    /// Time a new HAL / reactor process gets to answer.
    pub hal_ready_timeout: Duration,
    pub reactor_ready_timeout: Duration,
    pub max_backoff: Duration,
    /// Time a reactor process gets to exit after SIGTERM (restart) before
    /// SIGKILL.
    pub stop_grace: Duration,
}

/// What to do with an unresponsive child: SIGTERM first (a process that is
/// merely slow gets to run its shutdown, which for the HAL switches the
/// outputs off), SIGKILL only if it is still there after the grace period.
#[derive(Debug, PartialEq, Eq)]
enum Escalation {
    Term,
    Kill,
    /// SIGTERM was sent and the grace period has not run out.
    Wait,
}

fn escalate(term_sent: &mut Option<Instant>, now: Instant, grace: Duration) -> Escalation {
    match *term_sent {
        None => {
            *term_sent = Some(now);
            Escalation::Term
        }
        Some(t) if now.saturating_duration_since(t) >= grace => Escalation::Kill,
        Some(_) => Escalation::Wait,
    }
}

/// Applies [`escalate`] to `proc`.
fn signal_unresponsive(
    what: &str,
    proc: Option<&Proc>,
    term_sent: &mut Option<Instant>,
    grace: Duration,
) {
    let Some(p) = proc else { return };
    match escalate(term_sent, Instant::now(), grace) {
        Escalation::Term => {
            tracing::error!("{what} is unresponsive: SIGTERM (SIGKILL in {grace:?} if it stays)");
            p.signal(libc::SIGTERM);
        }
        Escalation::Kill => {
            tracing::error!("{what} still unresponsive {grace:?} after SIGTERM: SIGKILL");
            p.signal(libc::SIGKILL);
        }
        Escalation::Wait => {}
    }
}

struct HalChild {
    proc: Option<Proc>,
    state: ProcessState,
    backoff: Backoff,
    next_spawn: Instant,
    spawned_at: Instant,
    ready: bool,
    failures: u32,
    /// When SIGTERM was sent to an unresponsive process (see [`Escalation`]).
    term_sent: Option<Instant>,
    last_poll: Option<Instant>,
}

/// The datalogger process.
struct DsChild {
    proc: Option<Proc>,
    state: ProcessState,
    backoff: Backoff,
    next_spawn: Instant,
    spawned_at: Instant,
    ready: bool,
    failures: u32,
    /// When SIGTERM was sent to an unresponsive process (see [`Escalation`]).
    term_sent: Option<Instant>,
    last_poll: Option<Instant>,
    /// The datalogger instance the current experiment was opened in (a new
    /// instance, or another experiment: open it again).
    opened: Option<(u64, Option<String>)>,
}

struct ReactorInner {
    proc: Option<Proc>,
    state: ProcessState,
    backoff: Backoff,
    next_spawn: Instant,
    spawned_at: Instant,
    failures: u32,
    /// When SIGTERM was sent to an unresponsive process (see [`Escalation`]).
    term_sent: Option<Instant>,
    last_poll: Option<Instant>,
    last_status: Option<ReactorStatus>,
    version_checked: bool,
}

/// One device's reactor process.
pub struct ReactorChild {
    device: DeviceId,
    socket: PathBuf,
    client: ReactorClient,
    op: Mutex<()>,
    inner: Mutex<ReactorInner>,
}

pub struct Supervisor {
    cfg: Config,
    clock: Arc<dyn Clock>,
    mono0: Instant,
    started: Instant,
    rt: Handle,
    store: ExperimentStore,
    hal: HalClient,
    ntp: NtpProbe,
    trust: Mutex<TrustTracker>,
    hal_child: Mutex<HalChild>,
    hal_op: Mutex<()>,
    scan_op: Coalescer<Vec<DeviceSummary>>,
    rescan_requested: AtomicBool,
    hal_devices: Mutex<BTreeMap<DeviceId, DeviceSummary>>,
    reactors: Mutex<BTreeMap<DeviceId, Arc<ReactorChild>>>,
    current: Mutex<Option<ExperimentFile>>,
    exp_op: RwLock<()>,
    stopping: AtomicBool,
    ds_child: Mutex<DsChild>,
    ds_op: Mutex<()>,
    datalogger: SupervisorDatalogger,
    library: Arc<ScriptLibrary>,
}

fn io_err(e: StorageError) -> ControlError {
    match e {
        StorageError::NotFound(p) => ControlError::NotFound {
            what: p.display().to_string(),
        },
        StorageError::Invalid(m) if m == "no current experiment" => ControlError::NoExperiment,
        StorageError::Invalid(m) => ControlError::InvalidArgument { message: m },
        e => ControlError::Io {
            message: e.to_string(),
        },
    }
}

fn hal_err(e: HalError) -> ControlError {
    ControlError::Hal { error: e }
}

impl Supervisor {
    /// Start-up steps that need no child: cleanup of `state/` leftovers, the
    /// current experiment (repairing a missing or corrupt pointer *before*
    /// any reactor reads it), its device list, and the clock trust state.
    pub fn new(
        mut cfg: Config,
        clock: Arc<dyn Clock>,
        rt: Handle,
    ) -> anyhow::Result<Arc<Supervisor>> {
        cfg.data_dir = std::path::absolute(&cfg.data_dir)?;
        cfg.socket_dir = std::path::absolute(&cfg.socket_dir)?;
        let store = ExperimentStore::new(Layout::new(&cfg.data_dir), Io::new(), clock.clone());
        if let Err(e) = store.cleanup_stale_tmp() {
            tracing::warn!("cleaning up leftovers: {e}");
        }
        let current = match store.current_experiment() {
            Ok(Some(c)) => {
                if c.recovered {
                    tracing::warn!(folder = %c.folder, "current experiment pointer rebuilt by scanning");
                }
                tracing::info!(folder = %c.folder, name = %c.experiment.name, "current experiment");
                Some(c.experiment)
            }
            Ok(None) => {
                tracing::info!("no current experiment");
                None
            }
            Err(e) => {
                tracing::error!("reading the current experiment: {e}");
                None
            }
        };

        // Clock trust: newest commit over all experiments, a confirmation
        // from this boot.
        let newest = store
            .list_experiments()
            .iter()
            .filter_map(|e| store.newest_commit_wall(&e.folder))
            .max();
        // Opens (checks) the current experiment's database and
        // makes whatever the last run left in the WAL durable.
        if let Some(c) = &current
            && let Err(e) = store.tick(&c.folder)
        {
            tracing::error!(folder = %c.folder, "opening the experiment database: {e}");
        }
        let confirmed = Self::load_confirmation(store.layout());
        let mut tracker = TrustTracker::new(newest, confirmed);
        let ntp = NtpProbe::new(&cfg.ntp_flag, cfg.timedatectl);
        let mono0 = Instant::now();
        let events = tracker.update(ntp.synchronized(), clock.wall(), 0);
        let hal = HalClient::new(chibio_cq::services::hal::socket_path(&cfg.socket_dir), "supervisor");
        let datalogger = SupervisorDatalogger::new(datalogger_socket(&cfg.socket_dir), "supervisor").with_options(
            chibio_cq::service::CallOptions {
                method_deadlines: ["open_experiment", "close_experiment"]
                    .into_iter()
                    .map(|m| (m.to_string(), DATALOGGER_OP_DEADLINE))
                    .collect(),
                ..Default::default()
            },
        );
        let library = ScriptLibrary::with_system(
            cfg.system_script_dir.clone(),
            cfg.script_dir.clone().unwrap_or_else(|| cfg.data_dir.join("scripts")),
        )
            .map_err(|e| anyhow::anyhow!("the script library: {e}"))?;
        let now = Instant::now();
        let sup = Arc::new(Supervisor {
            ds_child: Mutex::new(DsChild {
                proc: None,
                state: ProcessState::Stopped,
                backoff: Backoff::new(cfg.max_backoff),
                next_spawn: now,
                spawned_at: now,
                ready: false,
                failures: 0,
                term_sent: None,
                last_poll: None,
                opened: None,
            }),
            ds_op: Mutex::new(()),
            datalogger,
            library,
            hal_child: Mutex::new(HalChild {
                proc: None,
                state: ProcessState::Stopped,
                backoff: Backoff::new(cfg.max_backoff),
                next_spawn: now,
                spawned_at: now,
                ready: false,
                failures: 0,
                term_sent: None,
                last_poll: None,
            }),
            cfg,
            clock,
            mono0,
            started: now,
            rt,
            store,
            hal,
            ntp,
            trust: Mutex::new(tracker),
            hal_op: Mutex::new(()),
            scan_op: Coalescer::new(),
            rescan_requested: AtomicBool::new(false),
            hal_devices: Mutex::new(BTreeMap::new()),
            reactors: Mutex::new(BTreeMap::new()),
            current: Mutex::new(current.clone()),
            exp_op: RwLock::new(()),
            stopping: AtomicBool::new(false),
        });
        sup.log_trust_events(&events);
        let t = lock(&sup.trust).status(sup.clock.wall());
        tracing::info!(trust = ?t.trust, ntp = t.ntp_synchronized, newest_commit = ?t.newest_commit_wall, "clock trust");
        if let Some(c) = current {
            sup.sync_devices(&c.folder);
        }
        Ok(sup)
    }

    fn confirmation_path(layout: &Layout) -> PathBuf {
        layout.root_state_dir().join("time_confirmation.json")
    }

    fn load_confirmation(layout: &Layout) -> Option<EpochMs> {
        let bytes = std::fs::read(Self::confirmation_path(layout)).ok()?;
        let f: ConfirmationFile = serde_json::from_slice(&bytes).ok()?;
        (Some(&f.boot_id) == boot_id().as_ref()).then_some(f.confirmed_at)
    }

    fn mono_ms(&self) -> i64 {
        self.mono0.elapsed().as_millis() as i64
    }

    fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Starts the worker threads (datalogger, HAL, scan, time, publish).
    pub fn start(self: &Arc<Self>) {
        let s = self.clone();
        spawn_thread("sup-datalogger", move || s.ds_loop());
        let s = self.clone();
        spawn_thread("sup-publish", move || s.publish_loop());
        let s = self.clone();
        spawn_thread("sup-hal", move || s.hal_loop());
        let s = self.clone();
        spawn_thread("sup-scan", move || s.scan_loop());
        let s = self.clone();
        spawn_thread("sup-time", move || s.time_loop());
    }

    // -----------------------------------------------------------------
    // HAL
    // -----------------------------------------------------------------

    fn hal_args(&self) -> Vec<String> {
        let mut a = vec![
            "--backend".to_string(),
            self.cfg.backend.clone(),
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
        ];
        if let Some(c) = &self.cfg.hal_config {
            a.push("--config".into());
            a.push(c.display().to_string());
        }
        a.extend(self.cfg.hal_args.iter().cloned());
        a
    }

    fn hal_ready(&self) -> bool {
        lock(&self.hal_child).ready
    }

    fn hal_loop(self: Arc<Self>) {
        while !self.stopping() {
            self.hal_tick();
            std::thread::sleep(TICK);
        }
    }

    fn hal_tick(&self) {
        let _op = lock(&self.hal_op);
        if self.stopping() {
            return;
        }
        let now = Instant::now();
        let poll_due;
        {
            let mut guard = lock(&self.hal_child);
            let h = &mut *guard;
            if let Some(desc) = h.proc.as_mut().and_then(Proc::try_exited) {
                let d = h.backoff.next_delay(h.spawned_at.elapsed());
                tracing::error!("chibio-hal exited ({desc}); respawning in {d:?}");
                h.proc = None;
                h.ready = false;
                h.next_spawn = now + d;
                h.state = ProcessState::Restarting {
                    attempt: h.backoff.attempt,
                    next_in_s: d.as_secs_f64(),
                    last_exit: desc,
                };
            }
            if h.proc.is_none() && now >= h.next_spawn {
                let sock = chibio_cq::services::hal::socket_path(&self.cfg.socket_dir);
                let adopt = hal_peer_pid(&sock)
                    .filter(|pid| proc_cmdline(*pid).is_some_and(|c| c.contains("chibio-hal")));
                let spawned = match adopt {
                    Some(pid) => {
                        tracing::info!(pid, "adopting the running chibio-hal");
                        Ok(Proc::adopt(pid))
                    }
                    None => {
                        let bin = self.cfg.bin_dir.join("chibio-hal");
                        let args = self.hal_args();
                        tracing::info!("spawning {} {}", bin.display(), args.join(" "));
                        Proc::spawn(&bin, &args)
                    }
                };
                match spawned {
                    Ok(p) => {
                        h.state = ProcessState::Starting;
                        h.proc = Some(p);
                        h.spawned_at = now;
                        h.failures = 0;
                        h.term_sent = None;
                        h.last_poll = None;
                    }
                    Err(e) => {
                        let d = h.backoff.next_delay(Duration::ZERO);
                        tracing::error!("cannot spawn chibio-hal: {e}; retrying in {d:?}");
                        h.next_spawn = now + d;
                        h.state = ProcessState::Restarting {
                            attempt: h.backoff.attempt,
                            next_in_s: d.as_secs_f64(),
                            last_exit: format!("spawn failed: {e}"),
                        };
                    }
                }
            }
            let interval = if h.ready {
                self.cfg.ping_interval
            } else {
                Duration::from_millis(500)
            };
            poll_due = h.proc.is_some() && h.last_poll.is_none_or(|t| t.elapsed() >= interval);
            if poll_due {
                h.last_poll = Some(now);
            }
        }
        if !poll_due {
            return;
        }
        let health = self.hal.with_deadline(chibio_rpc::deadlines::LIVENESS).hal_info();
        let mut h = lock(&self.hal_child);
        let Some(pid) = h.proc.as_ref().map(Proc::pid) else {
            return;
        };
        match health {
            Ok(health) => {
                h.failures = 0;
                h.term_sent = None;
                if !h.ready {
                    h.ready = true;
                    h.state = ProcessState::Running { pid };
                    tracing::info!(
                        pid,
                        backend = ?health.backend,
                        "chibio-hal ready"
                    );
                    if health.version != VERSION {
                        tracing::warn!(
                            "chibio-hal version {} differs from ours ({VERSION})",
                            health.version
                        );
                    }
                    self.rescan_requested.store(true, Ordering::SeqCst);
                }
            }
            Err(e) => {
                if h.ready {
                    h.failures += 1;
                    tracing::warn!(
                        "chibio-hal health failed ({}/{}): {e}",
                        h.failures,
                        self.cfg.max_poll_failures
                    );
                    if h.failures >= self.cfg.max_poll_failures {
                        let h = &mut *h;
                        signal_unresponsive(
                            "chibio-hal",
                            h.proc.as_ref(),
                            &mut h.term_sent,
                            self.cfg.stop_grace,
                        );
                    }
                } else if h.spawned_at.elapsed() > self.cfg.hal_ready_timeout {
                    tracing::error!("chibio-hal not ready after {:?}", self.cfg.hal_ready_timeout);
                    let h = &mut *h;
                    signal_unresponsive(
                        "chibio-hal",
                        h.proc.as_ref(),
                        &mut h.term_sent,
                        self.cfg.stop_grace,
                    );
                }
            }
        }
    }

    // -----------------------------------------------------------------
    // Datalogger
    // -----------------------------------------------------------------

    fn ds_args(&self) -> Vec<String> {
        vec![
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
            "--data-root".into(),
            self.cfg.data_dir.display().to_string(),
        ]
    }

    fn ds_ready(&self) -> bool {
        lock(&self.ds_child).ready
    }

    fn ds_loop(self: Arc<Self>) {
        while !self.stopping() {
            self.ds_tick();
            std::thread::sleep(TICK);
        }
    }

    /// As [`hal_tick`](Self::hal_tick) for the datalogger: exit, (re)spawn or
    /// adoption, `health`; then the current experiment is opened in a
    /// datalogger that does not have it yet.
    fn ds_tick(&self) {
        let _op = lock(&self.ds_op);
        if self.stopping() {
            return;
        }
        let now = Instant::now();
        let poll_due;
        {
            let mut guard = lock(&self.ds_child);
            let d = &mut *guard;
            if let Some(desc) = d.proc.as_mut().and_then(Proc::try_exited) {
                let delay = d.backoff.next_delay(d.spawned_at.elapsed());
                tracing::error!("chibio-datalogger exited ({desc}); respawning in {delay:?}");
                d.proc = None;
                d.ready = false;
                d.opened = None;
                d.next_spawn = now + delay;
                d.state = ProcessState::Restarting {
                    attempt: d.backoff.attempt,
                    next_in_s: delay.as_secs_f64(),
                    last_exit: desc,
                };
            }
            if d.proc.is_none() && now >= d.next_spawn {
                // One datalogger per socket directory: it holds its lock for
                // its whole life, so the holder is the one to adopt.
                let lock_path = self.cfg.socket_dir.join("datalogger.lock");
                let adopt = chibio_cq::pidlock::holder(&lock_path)
                    .filter(|pid| proc_cmdline(*pid).is_some_and(|c| c.contains("chibio-datalogger")));
                let spawned = match adopt {
                    Some(pid) => {
                        tracing::info!(pid, "adopting the running chibio-datalogger");
                        Ok(Proc::adopt(pid))
                    }
                    None => {
                        let bin = self.cfg.bin_dir.join("chibio-datalogger");
                        let args = self.ds_args();
                        tracing::info!("spawning {} {}", bin.display(), args.join(" "));
                        Proc::spawn(&bin, &args)
                    }
                };
                match spawned {
                    Ok(p) => {
                        d.state = ProcessState::Starting;
                        d.proc = Some(p);
                        d.spawned_at = now;
                        d.failures = 0;
                        d.term_sent = None;
                        d.last_poll = None;
                    }
                    Err(e) => {
                        let delay = d.backoff.next_delay(Duration::ZERO);
                        tracing::error!("cannot spawn chibio-datalogger: {e}; retrying in {delay:?}");
                        d.next_spawn = now + delay;
                        d.state = ProcessState::Restarting {
                            attempt: d.backoff.attempt,
                            next_in_s: delay.as_secs_f64(),
                            last_exit: format!("spawn failed: {e}"),
                        };
                    }
                }
            }
            let interval = if d.ready { self.cfg.ping_interval } else { Duration::from_millis(500) };
            poll_due = d.proc.is_some() && d.last_poll.is_none_or(|t| t.elapsed() >= interval);
            if poll_due {
                d.last_poll = Some(now);
            }
        }
        if poll_due {
            let health = self
                .datalogger
                .with_options(chibio_cq::service::CallOptions {
                    deadline: Some(chibio_rpc::deadlines::LIVENESS),
                    ..Default::default()
                })
                .health();
            let mut d = lock(&self.ds_child);
            let Some(pid) = d.proc.as_ref().map(Proc::pid) else {
                return;
            };
            match health {
                Ok(_) => {
                    d.failures = 0;
                    d.term_sent = None;
                    if !d.ready {
                        d.ready = true;
                        d.state = ProcessState::Running { pid };
                        tracing::info!(pid, "chibio-datalogger ready");
                    }
                }
                Err(e) => {
                    let d = &mut *d;
                    if d.ready {
                        d.failures += 1;
                        tracing::warn!(
                            "chibio-datalogger health failed ({}/{}): {e}",
                            d.failures,
                            self.cfg.max_poll_failures
                        );
                        if d.failures >= self.cfg.max_poll_failures {
                            signal_unresponsive("chibio-datalogger", d.proc.as_ref(), &mut d.term_sent, self.cfg.stop_grace);
                        }
                    } else if d.spawned_at.elapsed() > self.cfg.hal_ready_timeout {
                        tracing::error!("chibio-datalogger not ready after {:?}", self.cfg.hal_ready_timeout);
                        signal_unresponsive("chibio-datalogger", d.proc.as_ref(), &mut d.term_sent, self.cfg.stop_grace);
                    }
                }
            }
        }
        self.ds_open_current();
    }

    /// Opens the current experiment in a ready datalogger that has not got
    /// it (a new or restarted one; the datalogger also reopens the pointer's
    /// experiment itself at start). Not while an experiment operation runs:
    /// that one opens or closes it.
    fn ds_open_current(&self) {
        let Some(instance) = self.datalogger.instance_id() else { return };
        let Some(_r) = self.exp_read() else { return };
        let folder = lock(&self.current).as_ref().map(|c| c.folder.clone());
        let want = Some((instance, folder.clone()));
        {
            let d = lock(&self.ds_child);
            if !d.ready || d.opened == want {
                return;
            }
        }
        if let Some(f) = &folder {
            match self.datalogger.open_experiment(f) {
                Ok(()) => tracing::info!(folder = %f, "experiment open in the datalogger"),
                Err(e) => {
                    tracing::warn!(folder = %f, "opening the experiment in the datalogger: {e} (retrying)");
                    return;
                }
            }
        }
        lock(&self.ds_child).opened = want;
    }

    /// `publish_system` whenever the health or the reactor list changed (the
    /// supervisor's uptime aside), at most every
    /// [`SYSTEM_PUBLISH_INTERVAL`]; again in full to a restarted datalogger.
    fn publish_loop(self: Arc<Self>) {
        let mut sent: Option<(SystemHealth, Option<u64>)> = None;
        while !self.stopping() {
            let t0 = Instant::now();
            while t0.elapsed() < SYSTEM_PUBLISH_INTERVAL && !self.stopping() {
                std::thread::sleep(TICK);
            }
            if self.stopping() {
                return;
            }
            if !self.ds_ready() {
                sent = None;
                continue;
            }
            let health = self.health_now();
            let mut key = health.clone();
            key.supervisor_uptime_s = 0.0;
            let instance = self.datalogger.instance_id();
            if sent.as_ref().is_some_and(|(k, i)| *k == key && *i == instance && instance.is_some()) {
                continue;
            }
            let p = SystemPublish { reactors: health.reactors.clone(), health };
            sent = match self.datalogger.publish_system(&p) {
                // The send learned the instance from the hello's answer:
                // one that only shows now gets the next send as well.
                Ok(()) => (self.datalogger.instance_id() == instance).then_some((key, instance)),
                Err(e) => {
                    tracing::debug!("publishing the system state: {e}");
                    None
                }
            };
        }
    }

    // -----------------------------------------------------------------
    // Scans
    // -----------------------------------------------------------------

    fn scan_loop(self: Arc<Self>) {
        let mut last_scan: Option<Instant> = None;
        let mut last_devices: Option<Instant> = None;
        while !self.stopping() {
            if self.hal_ready() {
                let due = self.rescan_requested.swap(false, Ordering::SeqCst)
                    || last_scan.is_none_or(|t| t.elapsed() >= self.cfg.rescan_interval);
                if due {
                    last_scan = Some(Instant::now());
                    last_devices = last_scan;
                    if let Err(e) = self.do_rescan() {
                        tracing::warn!("scan failed: {e}");
                    }
                } else if last_devices.is_none_or(|t| t.elapsed() >= self.cfg.ping_interval) {
                    last_devices = Some(Instant::now());
                    match self.hal.devices() {
                        Ok(d) => self.ensure_reactors(&d),
                        Err(e) => tracing::debug!("devices failed: {e}"),
                    }
                }
            }
            std::thread::sleep(TICK);
        }
    }

    fn do_rescan(self: &Arc<Self>) -> Result<Vec<DeviceSummary>, HalError> {
        self.scan_op.run(|| {
            let r = self.hal.scan()?;
            self.ensure_reactors(&r);
            Ok(r)
        })
    }

    /// Records the HAL's device list (the devices in a slot; one not in it
    /// is absent) and starts a reactor process for every present device
    /// that has none.
    fn ensure_reactors(self: &Arc<Self>, devices: &[DeviceSummary]) {
        *lock(&self.hal_devices) = devices.iter().map(|d| (d.device_id.clone(), d.clone())).collect();
        if self.stopping() {
            return;
        }
        let mut reactors = lock(&self.reactors);
        for d in devices {
            if d.state == DeviceState::Absent || reactors.contains_key(&d.device_id) {
                continue;
            }
            tracing::info!(device = %d.device_id, slot = ?d.slot, "new device: starting its reactor process");
            let socket = chibio_rpc::reactor_socket(&self.cfg.socket_dir, &d.device_id);
            let now = Instant::now();
            let child = Arc::new(ReactorChild {
                device: d.device_id.clone(),
                client: ReactorClient::with_runtime(&socket, self.rt.clone()),
                socket,
                op: Mutex::new(()),
                inner: Mutex::new(ReactorInner {
                    proc: None,
                    state: ProcessState::Stopped,
                    backoff: Backoff::new(self.cfg.max_backoff),
                    next_spawn: now,
                    spawned_at: now,
                    failures: 0,
                    term_sent: None,
                    last_poll: None,
                    last_status: None,
                    version_checked: false,
                }),
            });
            reactors.insert(d.device_id.clone(), child.clone());
            let s = self.clone();
            spawn_thread(&format!("sup-r-{}", short(&d.device_id)), move || {
                s.reactor_loop(child)
            });
        }
    }

    // -----------------------------------------------------------------
    // Reactor processes
    // -----------------------------------------------------------------

    fn reactor_args(&self, device: &DeviceId) -> Vec<String> {
        let a = vec![
            "--device".to_string(),
            device.to_string(),
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
            "--data-dir".into(),
            self.cfg.data_dir.display().to_string(),
        ];
        // No script directory: reactors read their scripts from the
        // experiment's copy of the library.
        a
    }

    /// Releases every lease of `device` before a new process takes over
    /// (best effort: leases also expire by themselves).
    fn force_release(&self, device: &DeviceId) {
        if !self.hal_ready() {
            return;
        }
        match self.hal.force_release(device, None) {
            Ok(0) => {}
            Ok(n) => tracing::info!(device = %device, "force-released {n} lease(s)"),
            Err(e) => tracing::warn!(device = %device, "force_release failed: {e}"),
        }
    }

    /// Adopts the process holding the device's reactor lock (alive even if
    /// it does not answer yet, e.g. while joining a long experiment), else
    /// spawns a new one. Never two processes for one device.
    fn spawn_reactor(&self, r: &ReactorChild) -> std::io::Result<Proc> {
        let lock = chibio_rpc::reactor_lock(&self.cfg.socket_dir, &r.device);
        if let Some(pid) = chibio_rpc::pidlock::holder(&lock)
            .filter(|pid| proc_cmdline(*pid).is_some_and(|c| c.contains("chibio-reactor")))
        {
            tracing::info!(device = %r.device, pid, "adopting the running reactor process");
            return Ok(Proc::adopt(pid));
        }
        self.force_release(&r.device);
        let bin = self.cfg.bin_dir.join("chibio-reactor");
        let args = self.reactor_args(&r.device);
        tracing::info!(device = %r.device, "spawning {} {}", bin.display(), args.join(" "));
        Proc::spawn(&bin, &args)
    }

    fn reactor_loop(self: Arc<Self>, r: Arc<ReactorChild>) {
        while !self.stopping() {
            self.reactor_tick(&r);
            std::thread::sleep(TICK);
        }
    }

    fn reactor_tick(&self, r: &ReactorChild) {
        let now = Instant::now();
        let poll_due;
        {
            let _op = lock(&r.op);
            if self.stopping() {
                return;
            }
            let mut i = lock(&r.inner);
            if let Some(desc) = i.proc.as_mut().and_then(Proc::try_exited) {
                let ran = i.spawned_at.elapsed();
                let d = i.backoff.next_delay(ran);
                tracing::error!(device = %r.device, "reactor process exited ({desc}); respawning in {d:?}");
                i.proc = None;
                i.next_spawn = now + d;
                i.state = ProcessState::Restarting {
                    attempt: i.backoff.attempt,
                    next_in_s: d.as_secs_f64(),
                    last_exit: desc,
                };
            }
            if i.proc.is_none() && now >= i.next_spawn {
                drop(i);
                let res = self.spawn_reactor(r);
                i = lock(&r.inner);
                match res {
                    Ok(p) => {
                        i.proc = Some(p);
                        i.state = ProcessState::Starting;
                        i.spawned_at = Instant::now();
                        i.failures = 0;
                        i.term_sent = None;
                        i.last_poll = None;
                        i.version_checked = false;
                    }
                    Err(e) => {
                        let d = i.backoff.next_delay(Duration::ZERO);
                        tracing::error!(device = %r.device, "cannot spawn chibio-reactor: {e}; retrying in {d:?}");
                        i.next_spawn = Instant::now() + d;
                        i.state = ProcessState::Restarting {
                            attempt: i.backoff.attempt,
                            next_in_s: d.as_secs_f64(),
                            last_exit: format!("spawn failed: {e}"),
                        };
                    }
                }
            }
            let interval = if matches!(i.state, ProcessState::Running { .. }) {
                self.cfg.ping_interval
            } else {
                Duration::from_millis(500)
            };
            poll_due = i.proc.is_some() && i.last_poll.is_none_or(|t| t.elapsed() >= interval);
            if poll_due {
                i.last_poll = Some(now);
            }
        }
        if !poll_due {
            return;
        }
        // Liveness is decided by `ping`, which the reactor answers from
        // memory, without the HAL and without the status lock. `status()`
        // can block behind the adapter's HAL calls, so
        // its failure must not count towards killing a healthy process.
        let ping = r.client.with_deadline(chibio_rpc::deadlines::LIVENESS).ping();
        let mut alive = false;
        {
            let mut i = lock(&r.inner);
            let Some(pid) = i.proc.as_ref().map(Proc::pid) else {
                return;
            };
            match &ping {
                Ok(p) => {
                    alive = true;
                    i.failures = 0;
                    i.term_sent = None;
                    if !matches!(i.state, ProcessState::Running { .. }) {
                        tracing::info!(device = %r.device, pid, "reactor process up");
                        i.state = ProcessState::Running { pid };
                    }
                    if !std::mem::replace(&mut i.version_checked, true) && p.version != VERSION {
                        tracing::warn!(device = %r.device, "chibio-reactor version {} differs from ours ({VERSION})", p.version);
                    }
                }
                Err(e) => {
                    let i = &mut *i;
                    let unresponsive = if matches!(i.state, ProcessState::Running { .. }) {
                        i.failures += 1;
                        tracing::warn!(device = %r.device, "ping failed ({}/{}): {e}", i.failures, self.cfg.max_poll_failures);
                        i.failures >= self.cfg.max_poll_failures
                    } else {
                        i.spawned_at.elapsed() > self.cfg.reactor_ready_timeout
                    };
                    if unresponsive {
                        signal_unresponsive(
                            &format!("reactor process of {}", r.device),
                            i.proc.as_ref(),
                            &mut i.term_sent,
                            self.cfg.stop_grace,
                        );
                    }
                }
            }
        }
        if alive {
            // For reconciliation only: a failure here says nothing about
            // the process's health.
            match r.client.with_deadline(chibio_rpc::deadlines::LIVENESS).status() {
                Ok(st) => {
                    lock(&r.inner).last_status = Some(st.clone());
                    self.reconcile(r, &st);
                }
                Err(e) => {
                    tracing::debug!(device = %r.device, "status failed (not counted): {e}");
                }
            }
        }
    }

    /// Brings the process's experiment in line with the current one, and
    /// refreshes the cached device list when a device joined.
    fn reconcile(&self, r: &ReactorChild, st: &ReactorStatus) {
        if st.joined {
            if let Some(e) = &st.experiment {
                self.note_joined(&e.folder, &r.device);
            }
        }
        let Some(_g) = self.exp_read() else {
            return;
        };
        let current = lock(&self.current).clone();
        match (&current, &st.experiment) {
            (Some(c), e) if e.as_ref().map(|e| &e.folder) != Some(&c.folder) => {
                tracing::info!(device = %r.device, experiment = %c.folder, "telling the reactor to join the current experiment");
                if let Err(e) = r.client.join_experiment(self.exp_ref(c)) {
                    tracing::warn!(device = %r.device, "join_experiment failed: {e}");
                }
            }
            (None, Some(e)) => {
                tracing::info!(device = %r.device, experiment = %e.folder, "the reactor still has an ended experiment: leave");
                if let Err(e) = r.client.leave_experiment() {
                    tracing::warn!(device = %r.device, "leave_experiment failed: {e}");
                }
            }
            _ => {}
        }
    }

    /// The read side of `exp_op`, or `None` while `create_experiment` /
    /// `end_experiment` runs. A poisoned lock (a panicked writer) still
    /// guards nothing, so it is not "busy".
    fn exp_read(&self) -> Option<RwLockReadGuard<'_, ()>> {
        match self.exp_op.try_read() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(p)) => Some(p.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// A reactor reports `joined`: its first commit registered it in the
    /// database; refresh the cached device list.
    fn note_joined(&self, folder: &str, device: &DeviceId) {
        let known = lock(&self.current)
            .as_ref()
            .is_none_or(|c| c.folder != folder || c.devices.contains(device));
        if !known {
            self.sync_devices(folder);
        }
    }

    /// Re-reads the joined devices (and names) of the current experiment
    /// from its database.
    fn sync_devices(&self, folder: &str) {
        let mut cur = lock(&self.current);
        let Some(c) = cur.as_mut() else { return };
        if c.folder != folder {
            return;
        }
        match self.store.read_experiment(folder) {
            Ok(e) => {
                for d in e.devices.iter().filter(|d| !c.devices.contains(d)) {
                    tracing::info!(device = %d, experiment = %folder, "device joined the experiment");
                }
                *c = e;
            }
            Err(e) => tracing::error!("reading {folder}: {e}"),
        }
    }

    fn exp_ref(&self, e: &ExperimentFile) -> ExperimentRef {
        ExperimentRef {
            folder: e.folder.clone(),
            path: self
                .store
                .layout()
                .experiment_dir(&e.folder)
                .display()
                .to_string(),
            name: e.name.clone(),
        }
    }

    fn info(&self, e: ExperimentFile, current: bool) -> ExperimentInfo {
        ExperimentInfo {
            path: self
                .store
                .layout()
                .experiment_dir(&e.folder)
                .display()
                .to_string(),
            db_path: self.store.db_path(&e.folder).display().to_string(),
            file: e,
            current,
        }
    }

    fn running_reactors(&self) -> Vec<Arc<ReactorChild>> {
        lock(&self.reactors)
            .values()
            .filter(|r| lock(&r.inner).proc.is_some())
            .cloned()
            .collect()
    }

    // -----------------------------------------------------------------
    // Clock trust
    // -----------------------------------------------------------------

    fn time_loop(self: Arc<Self>) {
        let mut last_commit_scan = Instant::now();
        let mut last_tick = Instant::now();
        let mut wal_watch = WalWatch::new(WAL_ALERT_BYTES);
        while !self.stopping() {
            if last_commit_scan.elapsed() >= Duration::from_secs(60) {
                last_commit_scan = Instant::now();
                let tick_due = last_tick.elapsed() >= self.cfg.wal_checkpoint_interval;
                if tick_due {
                    last_tick = Instant::now();
                }
                if let Some(c) = lock(&self.current).clone() {
                    // The durability tick (every `wal_checkpoint_interval`,
                    // 15 min): every process's commits become durable.
                    if tick_due {
                        match self.store.tick(&c.folder) {
                            Ok(r) if r.busy => tracing::debug!("durability tick: busy ({} WAL frames)", r.wal_frames),
                            Ok(r) => {
                                // A reader that never ends its transaction keeps the WAL from
                                // being reset: it grows until the disk is full.
                                match wal_watch.observe(r.wal_live_bytes()) {
                                    WalAlert::Raised(b) => tracing::error!(
                                        "the WAL of {} is {} MB (limit {} MB) after the checkpoint: a reader holds \
                                         it up (a hung history query or an external tool?)",
                                        c.folder,
                                        b >> 20,
                                        wal_watch.limit >> 20
                                    ),
                                    WalAlert::Cleared => tracing::info!("the WAL of {} is back to normal", c.folder),
                                    WalAlert::None => {}
                                }
                            }
                            Err(e) => tracing::error!("durability tick: {e}"),
                        }
                    }
                    let n = self.store.newest_commit_wall(&c.folder);
                    lock(&self.trust).note_commit_wall(n);
                }
            }
            let ntp = self.ntp.synchronized();
            let ev = lock(&self.trust).update(ntp, self.clock.wall(), self.mono_ms());
            self.log_trust_events(&ev);
            for _ in 0..8 {
                if self.stopping() {
                    break;
                }
                std::thread::sleep(TICK);
            }
        }
    }

    fn log_trust_events(&self, ev: &[TrustEvent]) {
        for e in ev {
            match e {
                TrustEvent::Changed { from, to } => {
                    tracing::info!("clock trust: {from:?} -> {to:?}")
                }
                TrustEvent::Stepped {
                    delta_ms,
                    discrepancy: true,
                } => tracing::warn!(
                    delta_s = *delta_ms as f64 / 1000.0,
                    "clock_discrepancy: NTP corrected the user-confirmed time by {:.3} s (no data is rewritten)",
                    *delta_ms as f64 / 1000.0
                ),
                TrustEvent::Stepped {
                    delta_ms,
                    discrepancy: false,
                } => {
                    tracing::warn!(
                        "the wall clock stepped by {:.3} s",
                        *delta_ms as f64 / 1000.0
                    )
                }
                TrustEvent::NtpBeforeCommit { wall, newest } => tracing::warn!(
                    "NTP reports synchronisation, but the wall clock ({}) is before the newest checkpoint ({}): \
                     staying Unconfirmed until the user confirms the time",
                    wall.0,
                    newest.0
                ),
            }
        }
    }

    fn time_status_now(&self) -> TimeStatus {
        lock(&self.trust).status(self.clock.wall())
    }

    fn apply_confirmation(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        let mut t = lock(&self.trust);
        if t.trust().is_trusted() {
            tracing::info!(trust = ?t.trust(), "confirm_time ignored: the clock is already trusted");
            return Ok(t.status(self.clock.wall()));
        }
        if now < MIN_PLAUSIBLE_WALL || now > MAX_PLAUSIBLE_WALL {
            return Err(ControlError::InvalidArgument {
                message: format!("implausible time {} ms", now.0),
            });
        }
        let before = self.clock.wall();
        if self.cfg.set_system_clock {
            self.clock
                .set_system_time(now)
                .map_err(|e| ControlError::Internal {
                    message: e.to_string(),
                })?;
        } else {
            tracing::warn!("--no-set-system-clock: the system clock is NOT set");
        }
        t.confirm_user(now, self.mono_ms());
        tracing::info!(
            confirmed = now.0,
            previous = before.0,
            delta_s = now.seconds_since(before),
            "time confirmed by the user"
        );
        if let Some(b) = boot_id() {
            let path = Self::confirmation_path(self.store.layout());
            let f = ConfirmationFile {
                boot_id: b,
                confirmed_at: now,
            };
            let res = self
                .store
                .io()
                .create_dir_all(&self.store.layout().root_state_dir())
                .and_then(|()| {
                    self.store
                        .io()
                        .write_atomic(&path, &serde_json::to_vec_pretty(&f).unwrap_or_default())
                });
            if let Err(e) = res {
                tracing::warn!("writing {}: {e}", path.display());
            }
        }
        Ok(t.status(self.clock.wall()))
    }

    // -----------------------------------------------------------------
    // Shutdown
    // -----------------------------------------------------------------

    /// SIGTERM path: reactors stop (they checkpoint), then the HAL
    /// (all-off, watchdog stop).
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let reactors: Vec<Arc<ReactorChild>> = lock(&self.reactors).values().cloned().collect();
        let mut procs = Vec::new();
        for r in &reactors {
            let _op = lock(&r.op);
            let mut i = lock(&r.inner);
            if let Some(p) = i.proc.take() {
                tracing::info!(device = %r.device, pid = p.pid(), "stopping the reactor process");
                p.signal(libc::SIGTERM);
                procs.push((r.device.clone(), p));
            }
            i.state = ProcessState::Stopped;
        }
        std::thread::scope(|s| {
            for (dev, p) in procs.iter_mut() {
                s.spawn(move || {
                    let d = p.wait_timeout(Duration::from_secs(45)).unwrap_or_else(|| {
                        tracing::warn!(device = %dev, "reactor process did not stop in 45 s: SIGKILL");
                        p.kill()
                    });
                    tracing::info!(device = %dev, "reactor process stopped ({d})");
                });
            }
        });
        // The datalogger after the reactors (it commits their final
        // checkpoints), before the HAL.
        {
            let _op = lock(&self.ds_op);
            let mut d = lock(&self.ds_child);
            if let Some(mut p) = d.proc.take() {
                tracing::info!(pid = p.pid(), "stopping chibio-datalogger");
                let desc = p.terminate(Duration::from_secs(30));
                tracing::info!("chibio-datalogger stopped ({desc})");
            }
            d.state = ProcessState::Stopped;
            d.ready = false;
        }
        let _op = lock(&self.hal_op);
        let mut h = lock(&self.hal_child);
        if let Some(mut p) = h.proc.take() {
            tracing::info!(pid = p.pid(), "stopping chibio-hal");
            let d = p.terminate(Duration::from_secs(30));
            tracing::info!("chibio-hal stopped ({d})");
        }
        h.state = ProcessState::Stopped;
        h.ready = false;
        drop(h);
        // The reactors have committed their final checkpoints: make them
        // durable and truncate the WAL.
        self.store.close();
    }

    fn list_reactors_now(&self) -> Vec<ReactorEntry> {
        let names = lock(&self.current).as_ref().map(|c| c.reactor_names.clone()).unwrap_or_default();
        let reactors: Vec<Arc<ReactorChild>> = lock(&self.reactors).values().cloned().collect();
        reactors.iter().map(|r| self.reactor_entry(r, &names)).collect()
    }

    /// `ControlService::health` (also what goes to the datalogger).
    fn health_now(&self) -> SystemHealth {
        // Well inside the caller's deadline, so a hung HAL shows up as "HAL
        // not reachable" instead of a timeout of this call.
        let (hal, hal_info) = if self.hal_ready() {
            let c = self.hal.with_deadline(Duration::from_secs(5));
            (hal_health(&c), c.hal_info().ok())
        } else {
            (None, None)
        };
        let experiment = lock(&self.current).clone().map(|e| self.info(e, true));
        SystemHealth {
            hal_process: lock(&self.hal_child).state.clone(),
            hal,
            hal_info,
            reactors: self.list_reactors_now(),
            time: self.time_status_now(),
            experiment,
            supervisor_uptime_s: self.started.elapsed().as_secs_f64(),
            version: VERSION.to_string(),
        }
    }

    fn reactor_entry(&self, r: &ReactorChild, names: &BTreeMap<DeviceId, String>) -> ReactorEntry {
        let info = lock(&self.hal_devices).get(&r.device).cloned();
        let i = lock(&r.inner);
        ReactorEntry {
            device_id: r.device.clone(),
            slot: info.as_ref().map(|d| d.slot),
            name: names.get(&r.device).cloned(),
            hal_state: info.map_or(DeviceState::Absent, |d| d.state),
            process: i.state.clone(),
            socket: r.socket.display().to_string(),
            run_state: i.last_status.as_ref().map(|s| s.run_state.clone()),
        }
    }
}

/// The HAL's health, all its pages in one (`SystemHealth::hal`); `None`
/// if a page fails.
fn hal_health(hal: &HalClient) -> Option<HalHealth> {
    let mut h = hal.health(None).ok()?;
    // At most one page per slot.
    for _ in 0..chibio_api::Slot::ALL.len() {
        let Some(from) = h.next.take() else { break };
        let page = hal.health(Some(from)).ok()?;
        h.slots.extend(page.slots);
        h.next = page.next;
    }
    Some(h)
}

/// The pid of the process serving the HAL socket `path` (a command-queue
/// socket), if one does.
fn hal_peer_pid(path: &std::path::Path) -> Option<u32> {
    use std::os::fd::AsFd;
    let fd = chibio_cq::sock::connect(path, Duration::from_millis(100), 4096).ok()?;
    chibio_cq::sock::peer_pid(fd.as_fd()).filter(|&p| p > 0)
}

fn short(d: &DeviceId) -> String {
    let s = d.as_str();
    s[s.len().saturating_sub(6)..].to_string()
}

fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(f)
        .expect("spawning a supervisor thread");
}

/// Raises the alert when the live WAL size crosses the limit (once, and
/// again after it has been back below it), and reports the recovery.
struct WalWatch {
    limit: u64,
    over: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum WalAlert {
    None,
    Raised(u64),
    Cleared,
}

impl WalWatch {
    fn new(limit: u64) -> Self {
        WalWatch { limit, over: false }
    }

    fn observe(&mut self, live_bytes: u64) -> WalAlert {
        match (self.over, live_bytes > self.limit) {
            (false, true) => {
                self.over = true;
                WalAlert::Raised(live_bytes)
            }
            (true, false) => {
                self.over = false;
                WalAlert::Cleared
            }
            _ => WalAlert::None,
        }
    }
}

fn validate_name(name: &str, max: usize, what: &str) -> ControlResult<()> {
    let n = name.chars().count();
    if n == 0 || n > max || name.trim().is_empty() || name.chars().any(char::is_control) {
        return Err(ControlError::InvalidArgument {
            message: format!("{what} must be 1-{max} printable characters"),
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ControlService
// ---------------------------------------------------------------------------

/// The served form (an `Arc` so worker threads can be started from handlers).
pub struct Served(pub Arc<Supervisor>);

impl ControlService for Served {
    fn list_reactors(&self) -> ControlResult<Vec<ReactorEntry>> {
        Ok(self.0.list_reactors_now())
    }

    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        if !self.0.hal_ready() {
            return Err(ControlError::Unavailable {
                message: "the HAL is not running".into(),
            });
        }
        self.0.do_rescan().map_err(hal_err)
    }

    fn health(&self) -> ControlResult<SystemHealth> {
        Ok(self.0.health_now())
    }

    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        let s = &self.0;
        let r = lock(&s.reactors)
            .get(device)
            .cloned()
            .ok_or_else(|| ControlError::NotFound {
                what: format!("reactor process for {device}"),
            })?;
        if s.stopping() {
            return Err(ControlError::InvalidState {
                message: "the supervisor is shutting down".into(),
            });
        }
        let _op = lock(&r.op);
        let old = lock(&r.inner).proc.take();
        if let Some(mut p) = old {
            tracing::info!(device = %device, pid = p.pid(), "restart requested: stopping the reactor process");
            let d = p.terminate(s.cfg.stop_grace);
            if p.try_exited().is_some() {
                tracing::info!(device = %device, "reactor process stopped ({d})");
            } else {
                // Never a second process for the device: keep watching this
                // one (the poll loop handles its eventual exit).
                let pid = p.pid();
                lock(&r.inner).proc = Some(p);
                return Err(ControlError::Internal {
                    message: format!("reactor process {pid} did not exit ({d}); not restarted"),
                });
            }
        }
        // The lock is still held by a process we do not own, or by
        // something the old process left behind: do not adopt or duplicate.
        let lock_path = chibio_rpc::reactor_lock(&s.cfg.socket_dir, device);
        let res = match chibio_rpc::pidlock::holder(&lock_path) {
            Some(pid) => Err(std::io::Error::other(format!(
                "the reactor lock is still held (pid {pid})"
            ))),
            None => s.spawn_reactor(&r),
        };
        let mut i = lock(&r.inner);
        i.backoff.reset();
        match res {
            Ok(p) => {
                i.proc = Some(p);
                i.state = ProcessState::Starting;
                i.spawned_at = Instant::now();
                i.failures = 0;
                i.last_poll = None;
                i.version_checked = false;
                Ok(())
            }
            Err(e) => {
                i.next_spawn = Instant::now() + Duration::from_secs(1);
                i.state = ProcessState::Restarting {
                    attempt: 1,
                    next_in_s: 1.0,
                    last_exit: format!("spawn failed: {e}"),
                };
                Err(ControlError::Internal {
                    message: format!("restarting chibio-reactor: {e}"),
                })
            }
        }
    }

    fn time_status(&self) -> ControlResult<TimeStatus> {
        Ok(self.0.time_status_now())
    }

    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        self.0.apply_confirmation(now)
    }

    fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        if let Some(n) = &name {
            validate_name(n, 40, "a reactor name")?;
        }
        let s = &self.0;
        let mut cur = lock(&s.current);
        let c = cur.as_mut().ok_or(ControlError::NoExperiment)?;
        *c = s
            .store
            .set_reactor_name(&c.folder, device, name.as_deref())
            .map_err(io_err)?;
        Ok(())
    }

    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        let s = &self.0;
        validate_name(&request.name, 200, "an experiment name")?;
        let _w = s.exp_op.write().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = s.store.current_experiment().map_err(io_err)? {
            return Err(ControlError::ExperimentActive { folder: c.folder });
        }
        if let Some(t) = request.confirm_time {
            s.apply_confirmation(t)?;
        }
        let trust = lock(&s.trust).trust();
        if !trust.is_trusted() {
            return Err(ControlError::ClockUnconfirmed);
        }
        let created = s.clock.wall();
        let mut exp = s
            .store
            .create_experiment(&request.name, created, trust, BTreeMap::new(), s.library.roots(), &|root, path| {
                s.library.describe(root, path)
            })
            .map_err(io_err)?;
        if let Some(c) = &request.default_config {
            exp = s.store.set_default_config(&exp.folder, c).map_err(io_err)?;
        }
        s.store.set_current(&exp.folder, created).map_err(io_err)?;
        *lock(&s.current) = Some(exp.clone());
        tracing::info!(folder = %exp.folder, name = %exp.name, "experiment created");
        // Before the reactors join: their `open` needs it. A datalogger that
        // is down gets it when it is back (`ds_open_current`); the reactors
        // retry their `open` until then.
        match s.datalogger.open_experiment(&exp.folder) {
            Ok(()) => {
                let instance = s.datalogger.instance_id();
                lock(&s.ds_child).opened = instance.map(|i| (i, Some(exp.folder.clone())));
            }
            Err(e) => tracing::warn!(folder = %exp.folder, "opening the experiment in the datalogger: {e} (retrying)"),
        }
        let r = s.exp_ref(&exp);
        let reactors = s.running_reactors();
        std::thread::scope(|sc| {
            for rc in &reactors {
                let r = r.clone();
                sc.spawn(move || {
                    // Inside the caller's DEFAULT deadline (30 s); a
                    // slower join is finished by the reconciliation poll.
                    if let Err(e) = rc.client.with_deadline(Duration::from_secs(10)).join_experiment(r) {
                        tracing::warn!(device = %rc.device, "join_experiment failed: {e} (will retry)");
                    }
                });
            }
        });
        Ok(s.info(exp, true))
    }

    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        let s = &self.0;
        Ok(lock(&s.current).clone().map(|e| s.info(e, true)))
    }

    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        let s = &self.0;
        let cur = lock(&s.current).as_ref().map(|c| c.folder.clone());
        let mut v: Vec<ExperimentInfo> = s
            .store
            .list_experiments()
            .into_iter()
            .map(|e| {
                let is = cur.as_deref() == Some(e.folder.as_str());
                s.info(e, is)
            })
            .collect();
        v.reverse();
        Ok(v)
    }

    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        let s = &self.0;
        let _w = s.exp_op.write().unwrap_or_else(|e| e.into_inner());
        let cur = s
            .store
            .current_experiment()
            .map_err(io_err)?
            .ok_or(ControlError::NoExperiment)?;
        tracing::info!(folder = %cur.folder, "ending the experiment");
        let reactors = s.running_reactors();
        let errors: Vec<String> = std::thread::scope(|sc| {
            let hs: Vec<_> = reactors
                .iter()
                .map(|rc| sc.spawn(move || (rc.device.clone(), rc.client.leave_experiment())))
                .collect();
            hs.into_iter()
                .filter_map(|h| match h.join() {
                    Ok((_, Ok(()))) => None,
                    Ok((d, Err(ControlError::Unavailable { message }))) => {
                        tracing::warn!(device = %d, "leave_experiment: process unreachable ({message}); continuing");
                        None
                    }
                    Ok((d, Err(e))) => Some(format!("{d}: {e}")),
                    Err(_) => Some("a leave_experiment thread panicked".into()),
                })
                .collect()
        });
        if !errors.is_empty() {
            return Err(ControlError::Internal {
                message: format!(
                    "leave_experiment failed ({}); the experiment is still current",
                    errors.join("; ")
                ),
            });
        }
        // The reactors have recorded their final state: the datalogger
        // commits what it holds and stops taking records; then complete the
        // device list, mark the experiment ended, clear the pointer.
        s.datalogger.close_experiment(&cur.folder).map_err(|e| {
            ControlError::Unavailable {
                message: format!("closing the experiment in the datalogger: {e}; the experiment is still current"),
            }
        })?;
        lock(&s.ds_child).opened = None;
        *lock(&s.current) = Some(cur.experiment.clone());
        s.sync_devices(&cur.folder);
        // `current` guards every metadata write: a concurrent
        // name change cannot interleave with the end.
        let ended = {
            let mut g = lock(&s.current);
            let ended = s
                .store
                .end_experiment(&cur.folder, s.clock.wall())
                .map_err(io_err)?;
            s.store.clear_current().map_err(io_err)?;
            *g = None;
            ended
        };
        // A reactor process that (re)started meanwhile may have read the
        // pointer before it was cleared: leave once more (best effort; the
        // reconciliation poll catches the rest).
        std::thread::scope(|sc| {
            for rc in s.running_reactors() {
                sc.spawn(move || {
                    if let Err(e) = rc.client.with_deadline(Duration::from_secs(5)).leave_experiment() {
                        tracing::debug!(device = %rc.device, "leave_experiment after the end: {e}");
                    }
                });
            }
        });
        // Everything is committed: a truncating checkpoint leaves the
        // ended experiment's database without a WAL.
        s.store.close();
        tracing::info!(folder = %ended.folder, devices = ended.devices.len(), "experiment ended");
        Ok(s.info(ended, false))
    }

    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        let s = &self.0;
        // `current` guards the metadata writes (as for the reactor names),
        // including the end of the experiment.
        let mut cur = lock(&s.current);
        let current_folder = cur.as_ref().map(|c| c.folder.clone());
        let folder = match experiment {
            Some(f) => f,
            None => current_folder.clone().ok_or(ControlError::NoExperiment)?,
        };
        let file = s.store.set_notes(&folder, &notes).map_err(io_err)?;
        let is_current = current_folder.as_deref() == Some(folder.as_str());
        if is_current {
            *cur = Some(file.clone());
        }
        Ok(s.info(file, is_current))
    }

    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        let s = &self.0;
        let _w = s.exp_op.write().unwrap_or_else(|e| e.into_inner());
        // Also guards the metadata writes.
        let cur = lock(&s.current);
        if cur.as_ref().is_some_and(|c| c.folder == experiment) {
            return Err(ControlError::InvalidState { message: "the current experiment cannot be deleted: end it first".into() });
        }
        s.store.delete_experiment(&experiment).map_err(io_err)?;
        tracing::info!(folder = %experiment, "experiment deleted");
        Ok(())
    }

    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<chibio_api::control::ExperimentState> {
        let s = &self.0;
        let current = lock(&s.current).as_ref().map(|c| c.folder.clone());
        let folder = experiment.or(current).ok_or(ControlError::NoExperiment)?;
        let db = s.store.checked_db_path(&folder).map_err(io_err)?;
        let experiment = self
            .list_experiments()?
            .into_iter()
            .find(|e| e.file.folder == folder)
            .ok_or_else(|| ControlError::NotFound { what: format!("experiment {folder}") })?;
        let reactors = experiment
            .file
            .devices
            .iter()
            .map(|d| chibio_control::storage::state::from_db(&db, d))
            .collect::<ControlResult<_>>()?;
        Ok(chibio_api::control::ExperimentState { experiment, reactors })
    }

    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        let s = &self.0;
        let current = lock(&s.current).as_ref().map(|c| c.folder.clone());
        let folder = request
            .experiment
            .clone()
            .or(current.clone())
            .ok_or(ControlError::NoExperiment)?;
        if Some(&folder) == current.as_ref() {
            s.sync_devices(&folder);
        }
        let mut req = request;
        req.experiment = Some(folder);
        chibio_control::storage::export_csv(&s.store, &req).map_err(io_err)
    }

    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        Ok(self.0.library.list())
    }

    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        self.0.library.info(path)
    }

    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        self.0.hal.reset_fault(device).map(|_| ()).map_err(hal_err)
    }

    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        self.0.hal.reset_heater_lock(device).map_err(hal_err)
    }
}

/// Absolute path helper for callers.
pub fn absolute(p: &Path) -> PathBuf {
    std::path::absolute(p).unwrap_or_else(|_| p.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn test_config(dir: &Path) -> Config {
        Config {
            backend: "sim".into(),
            hal_config: None,
            hal_args: Vec::new(),
            socket_dir: dir.join("sock"),
            data_dir: dir.join("data"),
            bin_dir: dir.join("bin"),
            script_dir: None,
            system_script_dir: None,
            ntp_flag: dir.join("ntp"),
            timedatectl: false,
            set_system_clock: false,
            rescan_interval: Duration::from_secs(3600),
            wal_checkpoint_interval: Duration::from_secs(900),
            ping_interval: Duration::from_secs(3600),
            max_poll_failures: 3,
            hal_ready_timeout: Duration::from_secs(5),
            reactor_ready_timeout: Duration::from_secs(5),
            max_backoff: Duration::from_secs(1),
            stop_grace: Duration::from_secs(2),
        }
    }

    fn test_supervisor(dir: &Path, rt: &tokio::runtime::Runtime) -> Arc<Supervisor> {
        test_supervisor_with(dir, rt, |_| {})
    }

    fn test_supervisor_with(
        dir: &Path,
        rt: &tokio::runtime::Runtime,
        tweak: impl FnOnce(&mut Config),
    ) -> Arc<Supervisor> {
        for d in ["sock", "data", "bin"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let mut cfg = test_config(dir);
        tweak(&mut cfg);
        Supervisor::new(
            cfg,
            chibio_clock::SystemClock::shared(),
            rt.handle().clone(),
        )
        .unwrap()
    }

    fn add_reactor(s: &Arc<Supervisor>, device: &DeviceId) -> Arc<ReactorChild> {
        let socket = chibio_rpc::reactor_socket(&s.cfg.socket_dir, device);
        let now = Instant::now();
        let r = Arc::new(ReactorChild {
            device: device.clone(),
            client: ReactorClient::with_runtime(&socket, s.rt.clone()),
            socket,
            op: Mutex::new(()),
            inner: Mutex::new(ReactorInner {
                proc: None,
                state: ProcessState::Stopped,
                backoff: Backoff::new(s.cfg.max_backoff),
                next_spawn: now,
                spawned_at: now,
                failures: 0,
                term_sent: None,
                last_poll: None,
                last_status: None,
                version_checked: false,
            }),
        });
        lock(&s.reactors).insert(device.clone(), r.clone());
        r
    }

    #[test]
    fn coalescer_shares_one_run_between_queued_callers() {
        let c = Coalescer::<u32>::new();
        let runs = AtomicUsize::new(0);
        std::thread::scope(|sc| {
            for _ in 0..8 {
                sc.spawn(|| {
                    let v = c.run::<()>(|| {
                        std::thread::sleep(Duration::from_millis(400));
                        Ok(runs.fetch_add(1, Ordering::SeqCst) as u32)
                    });
                    assert!(v.is_ok());
                });
            }
        });
        // The first run serves everybody who arrived before it started; a
        // thread that arrived just after it started gets one more.
        let n = runs.load(Ordering::SeqCst);
        assert!((1..=3).contains(&n), "{n} runs for 8 callers");
        // A later caller gets a fresh run.
        assert!(c.run::<()>(|| Ok(99)).is_ok_and(|v| v == 99));
        // Errors are not cached.
        assert!(c.run::<&str>(|| Err("x")).is_err());
        assert!(c.run::<&str>(|| Ok(7)).is_ok_and(|v| v == 7));
    }

    #[test]
    fn the_wal_alert_is_raised_once_and_cleared() {
        let mut w = WalWatch::new(100);
        assert_eq!(w.observe(100), WalAlert::None);
        assert_eq!(w.observe(101), WalAlert::Raised(101));
        assert_eq!(w.observe(5000), WalAlert::None, "no repeat while it stays over");
        assert_eq!(w.observe(10), WalAlert::Cleared);
        assert_eq!(w.observe(10), WalAlert::None);
        assert_eq!(w.observe(200), WalAlert::Raised(200), "and again after a recovery");
    }

    #[test]
    fn a_poisoned_exp_op_is_not_busy() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let s = test_supervisor(d.path(), &rt);
        assert!(s.exp_read().is_some());
        {
            let _w = s.exp_op.write().unwrap();
            assert!(s.exp_read().is_none(), "a running operation is busy");
        }
        let s2 = s.clone();
        let _ = std::thread::spawn(move || {
            let _w = s2.exp_op.write().unwrap();
            panic!("poison exp_op");
        })
        .join();
        assert!(s.exp_op.is_poisoned());
        assert!(s.exp_read().is_some(), "reconciliation must keep running");
    }

    /// A fake `chibio-reactor` takes the pid lock, records each start, and
    /// leaves a lock-holding orphan behind when it is terminated.
    #[test]
    #[cfg(target_os = "linux")] // needs flock(1)
    fn restart_fails_while_the_reactor_lock_is_still_held() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let s = test_supervisor(d.path(), &rt);
        let dev = DeviceId::new("M0-test0001").unwrap();
        let lock_path = chibio_rpc::reactor_lock(&s.cfg.socket_dir, &dev);
        let starts = d.path().join("starts");
        let orphan = d.path().join("orphan.pid");
        let script = format!(
            "#!/bin/bash\n\
             echo started >> {starts}\n\
             exec 9>>{lock}\n\
             flock -n 9 || exit 1\n\
             echo $$ > {lock}\n\
             (trap '' TERM; exec sleep 300) &\n\
             echo $! > {orphan}\n\
             wait\n",
            starts = starts.display(),
            lock = lock_path.display(),
            orphan = orphan.display(),
        );
        let bin = s.cfg.bin_dir.join("chibio-reactor");
        std::fs::write(&bin, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let r = add_reactor(&s, &dev);
        let p = s.spawn_reactor(&r).unwrap();
        lock(&r.inner).proc = Some(p);
        let t0 = Instant::now();
        while std::fs::read_to_string(&orphan).unwrap_or_default().trim().is_empty() {
            assert!(t0.elapsed() < Duration::from_secs(10), "fake reactor did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        let orphan_pid: u32 = std::fs::read_to_string(&orphan).unwrap().trim().parse().unwrap();

        let res = Served(s.clone()).restart_reactor(&dev);

        // SAFETY: kill(2) on the orphan this test started (cleanup first,
        // so a failing assertion leaves nothing behind).
        unsafe { libc::kill(orphan_pid as libc::pid_t, libc::SIGKILL) };
        assert!(res.is_err(), "restart must fail while the lock is held");
        let n = std::fs::read_to_string(&starts).unwrap().lines().count();
        assert_eq!(n, 1, "no second process may be started");
        assert!(lock(&r.inner).proc.is_none());
    }

    // -----------------------------------------------------------------
    // Datalogger: child, experiments, library
    // -----------------------------------------------------------------

    /// An in-process datalogger answering on the supervisor's socket
    /// directory (the fake `chibio-datalogger` processes below cannot).
    fn serve_datalogger(s: &Supervisor) -> (Arc<chibio_datalogger::Datalogger>, chibio_cq::server::Server) {
        let ds = chibio_datalogger::Datalogger::new(
            chibio_clock::SystemClock::shared(),
            chibio_datalogger::DataloggerConfig::new(&s.cfg.data_dir),
        );
        let server = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(&s.cfg.socket_dir), ds.clone())
            .unwrap();
        (ds, server)
    }

    fn tick_until(s: &Supervisor, what: &str, mut f: impl FnMut(&Supervisor) -> bool) {
        let t0 = Instant::now();
        while !f(s) {
            assert!(t0.elapsed() < Duration::from_secs(15), "{what}: state {:?}", lock(&s.ds_child).state);
            s.ds_tick();
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn ds_pid(s: &Supervisor) -> Option<u32> {
        let d = lock(&s.ds_child);
        match d.state {
            ProcessState::Running { pid } if d.ready => Some(pid),
            _ => None,
        }
    }

    /// A fake `chibio-datalogger` takes `datalogger.lock` as the real one
    /// does, counts its starts, and idles.
    #[test]
    #[cfg(target_os = "linux")] // needs flock(1)
    fn the_datalogger_is_started_restarted_and_adopted() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let s = test_supervisor(d.path(), &rt);
        let lock_path = s.cfg.socket_dir.join("datalogger.lock");
        let starts = d.path().join("starts");
        let script = format!(
            "#!/bin/bash\n\
             echo \"$@\" >> {starts}\n\
             exec 9>>{lock}\n\
             flock -n 9 || exit 1\n\
             echo $$ > {lock}\n\
             while :; do sleep 0.2 9>&-; done\n",
            starts = starts.display(),
            lock = lock_path.display(),
        );
        let bin = s.cfg.bin_dir.join("chibio-datalogger");
        std::fs::write(&bin, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let (_ds, server) = serve_datalogger(&s);
        let n_starts = || std::fs::read_to_string(&starts).unwrap_or_default().lines().count();
        let holder = || chibio_cq::pidlock::holder(&lock_path);

        tick_until(&s, "started", |s| ds_pid(s).is_some() && holder().is_some());
        assert_eq!(n_starts(), 1);
        let args = std::fs::read_to_string(&starts).unwrap();
        assert!(
            args.contains(&format!("--socket-dir {}", s.cfg.socket_dir.display()))
                && args.contains(&format!("--data-root {}", s.cfg.data_dir.display())),
            "{args}"
        );
        let pid = ds_pid(&s).unwrap();
        assert_eq!(holder(), Some(pid));

        // It dies: respawned (after the back-off).
        // SAFETY: kill(2) on the fake datalogger this test started.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        tick_until(&s, "restarted", |s| ds_pid(s).is_some_and(|p| p != pid) && n_starts() == 2);
        let pid = ds_pid(&s).unwrap();
        while holder() != Some(pid) {
            std::thread::sleep(Duration::from_millis(20));
        }

        // A new supervisor adopts the running one.
        let s2 = test_supervisor(d.path(), &rt);
        tick_until(&s2, "adopted", |s| ds_pid(s) == Some(pid));
        assert_eq!(n_starts(), 2, "adopted, not spawned");

        // SAFETY: as above (cleanup).
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        server.shutdown();
    }

    #[test]
    fn experiments_are_opened_and_closed_in_the_datalogger() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let s = test_supervisor(d.path(), &rt);
        let (ds, server) = serve_datalogger(&s);
        let served = Served(s.clone());
        let create = |name: &str| {
            served
                .create_experiment(CreateExperiment {
                    name: name.into(),
                    confirm_time: Some(s.clock.wall()),
                    default_config: None,
                })
                .unwrap()
        };

        let e = create("one");
        assert_eq!(ds.health().experiment.as_deref(), Some(e.file.folder.as_str()), "open before the reactors join");
        let ended = served.end_experiment().unwrap();
        assert_eq!(ds.health().experiment, None, "closed at the end");
        let wal = PathBuf::from(format!("{}-wal", ended.db_path));
        assert!(std::fs::metadata(&wal).map_or(true, |m| m.len() == 0), "the WAL is truncated");

        // A datalogger that (re)starts without it gets the current one.
        let e = create("two");
        server.shutdown();
        drop(ds);
        let (ds, server) = serve_datalogger(&s);
        assert_eq!(ds.health().experiment, None);
        lock(&s.ds_child).ready = true;
        s.datalogger.health().unwrap(); // learns the new instance
        s.ds_open_current();
        assert_eq!(ds.health().experiment.as_deref(), Some(e.file.folder.as_str()));
        server.shutdown();
    }

    #[test]
    fn the_library_is_listed_and_described_from_the_script_dir() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let scripts = d.path().join("scripts");
        std::fs::create_dir_all(scripts.join("lab")).unwrap();
        std::fs::write(scripts.join("lab/a.rhai"), "describe(#{ title: \"A\" });\n").unwrap();
        let s = Served(test_supervisor_with(d.path(), &rt, |c| c.script_dir = Some(scripts.clone())));
        let l = s.library().unwrap();
        assert!(l.iter().any(|e| e.path == "lab/a.rhai"), "{l:?}");
        assert_eq!(s.script_info("lab/a.rhai").unwrap().title, "A");
        assert!(s.script_info("lab/missing.rhai").is_err());
    }

    // -----------------------------------------------------------------
    // Liveness: ping decides, SIGTERM before SIGKILL
    // -----------------------------------------------------------------

    #[test]
    fn escalation_is_term_then_wait_then_kill() {
        let grace = Duration::from_secs(30);
        let t0 = Instant::now();
        let mut sent = None;
        assert_eq!(escalate(&mut sent, t0, grace), Escalation::Term);
        assert_eq!(escalate(&mut sent, t0 + Duration::from_secs(5), grace), Escalation::Wait);
        assert_eq!(escalate(&mut sent, t0 + Duration::from_secs(29), grace), Escalation::Wait);
        assert_eq!(escalate(&mut sent, t0 + grace, grace), Escalation::Kill);
    }

    /// A reactor control that answers `ping` and fails everything else, as a
    /// reactor whose `status()` is stuck behind a slow HAL would.
    struct PingOnly;

    impl chibio_api::control::ReactorControl for PingOnly {
        fn ping(&self) -> ControlResult<chibio_api::control::PingInfo> {
            Ok(chibio_api::control::PingInfo {
                device_id: None,
                pid: 1,
                version: VERSION.to_string(),
                uptime_s: 1.0,
            })
        }
        fn status(&self) -> ControlResult<ReactorStatus> {
            Err(stub_err())
        }
        fn variables(&self) -> ControlResult<chibio_api::vars::VarSnapshot> {
            Err(stub_err())
        }
        fn set_variable(
            &self,
            _: &chibio_api::vars::VarName,
            _: chibio_api::vars::Value,
        ) -> ControlResult<chibio_api::vars::Value> {
            Err(stub_err())
        }
        fn manual_set(
            &self,
            _: &chibio_api::ids::ManualSession,
            _: &chibio_api::vars::VarName,
            _: chibio_api::vars::Value,
        ) -> ControlResult<chibio_api::vars::Value> {
            Err(stub_err())
        }
        fn release_manual(&self, _: &chibio_api::ids::ManualSession, _: &str) -> ControlResult<()> {
            Err(stub_err())
        }
        fn manual_keepalive(&self, _: &chibio_api::ids::ManualSession) -> ControlResult<Vec<String>> {
            Err(stub_err())
        }
        fn script_state(
            &self,
            _: &str,
        ) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
            Err(stub_err())
        }
        fn validate_config(
            &self,
            _: chibio_api::control::RunConfig,
        ) -> ControlResult<chibio_api::control::ConfigCheck> {
            Err(stub_err())
        }
        fn join(&self, _: chibio_api::control::RunConfig) -> ControlResult<()> {
            Err(stub_err())
        }
        fn activate_script(&self, _: &str) -> ControlResult<()> {
            Err(stub_err())
        }
        fn deactivate_script(&self, _: &str) -> ControlResult<()> {
            Err(stub_err())
        }
        fn deactivate_all(&self) -> ControlResult<()> {
            Err(stub_err())
        }
        fn measure(
            &self,
            _: chibio_api::control::MeasureRequest,
        ) -> ControlResult<chibio_api::control::MeasureResult> {
            Err(stub_err())
        }
        fn join_experiment(&self, _: ExperimentRef) -> ControlResult<()> {
            Err(stub_err())
        }
        fn leave_experiment(&self) -> ControlResult<()> {
            Err(stub_err())
        }
    }

    fn stub_err() -> ControlError {
        ControlError::NotFound { what: "stub".into() }
    }

    /// Fails on the old code: `status()` failures counted towards the kill, so
    /// the third tick sent SIGKILL to a reactor that answered `ping`.
    #[test]
    fn a_failing_status_does_not_count_towards_the_kill() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let s = test_supervisor(d.path(), &rt);
        let dev = DeviceId::new("M0-test0001").unwrap();
        let r = add_reactor(&s, &dev);
        let listener = std::os::unix::net::UnixListener::bind(&r.socket).unwrap();
        let server = chibio_rpc::server::serve_reactor(rt.handle(), listener, Arc::new(PingOnly)).unwrap();
        let proc = Proc::spawn(Path::new("/bin/sleep"), &["300".to_string()]).unwrap();
        let pid = proc.pid();
        {
            let mut i = lock(&r.inner);
            i.proc = Some(proc);
            i.state = ProcessState::Running { pid };
        }
        for _ in 0..(s.cfg.max_poll_failures + 2) {
            lock(&r.inner).last_poll = None;
            s.reactor_tick(&r);
        }
        let (alive, failures, state) = {
            let mut i = lock(&r.inner);
            let alive = i.proc.as_mut().is_some_and(|p| p.try_exited().is_none());
            (alive, i.failures, matches!(i.state, ProcessState::Running { .. }))
        };
        if let Some(p) = lock(&r.inner).proc.as_mut() {
            p.kill();
        }
        server.shutdown();
        assert!(alive, "a reactor that answers ping must not be killed");
        assert_eq!(failures, 0);
        assert!(state);
    }

    /// Fails on the old code: an unresponsive reactor got SIGKILL at once.
    #[test]
    fn an_unresponsive_reactor_gets_sigterm_before_sigkill() {
        let d = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        // A zero ready timeout makes the first failed ping count as "not
        // answering".
        let s = test_supervisor_with(d.path(), &rt, |c| {
            c.reactor_ready_timeout = Duration::ZERO;
            c.stop_grace = Duration::from_secs(30);
        });
        let dev = DeviceId::new("M0-test0002").unwrap();
        let termed = d.path().join("termed");
        let ready = d.path().join("ready");
        let script = format!(
            "#!/bin/bash\n\
             trap 'echo term >> {termed}' TERM\n\
             echo ready > {ready}\n\
             while true; do sleep 0.05; done\n",
            termed = termed.display(),
            ready = ready.display(),
        );
        let bin = s.cfg.bin_dir.join("chibio-reactor");
        std::fs::write(&bin, script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let r = add_reactor(&s, &dev);
        let p = s.spawn_reactor(&r).unwrap();
        {
            let mut i = lock(&r.inner);
            i.proc = Some(p);
            i.state = ProcessState::Starting;
        }
        // Wait until the trap is installed (SIGTERM before that would kill it).
        let t0 = Instant::now();
        while !ready.exists() {
            assert!(t0.elapsed() < Duration::from_secs(10), "fake reactor did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        // There is no socket, so the ping fails and, with a zero ready
        // timeout, SIGTERM goes out.
        s.reactor_tick(&r);
        let t0 = Instant::now();
        while !termed.exists() {
            assert!(t0.elapsed() < Duration::from_secs(10), "SIGTERM never arrived");
            std::thread::sleep(Duration::from_millis(20));
        }
        // It ignores SIGTERM here (the trap only logs), and the grace period
        // is 30 s: it must still be alive, and a second poll must not kill it.
        lock(&r.inner).last_poll = None;
        s.reactor_tick(&r);
        std::thread::sleep(Duration::from_millis(200));
        let alive_in_grace = lock(&r.inner).proc.as_mut().is_some_and(|p| p.try_exited().is_none());
        // Grace over: the next poll sends SIGKILL.
        {
            let mut i = lock(&r.inner);
            i.term_sent = Some(Instant::now() - Duration::from_secs(31));
            i.last_poll = None;
        }
        s.reactor_tick(&r);
        let dead = lock(&r.inner)
            .proc
            .as_mut()
            .is_some_and(|p| p.wait_timeout(Duration::from_secs(5)).is_some());
        if let Some(p) = lock(&r.inner).proc.as_mut() {
            p.kill();
        }
        assert!(alive_in_grace, "no SIGKILL within the grace period");
        assert!(dead, "SIGKILL after the grace period");
    }
}
