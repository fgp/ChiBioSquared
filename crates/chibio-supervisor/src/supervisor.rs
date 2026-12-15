//! The supervisor proper (proposal 7; docs/design.md, "Supervisor"): it
//! starts, stops and watches the processes and keeps the clock trust. Its
//! process management holds no experiment state: it starts a reactor
//! process for every present device. Phase A's experiment lifecycle is
//! kept apart, in [`crate::experiment`], as the interim caller of the
//! reactors until WP13b3.
//!
//! # Threads
//! * **sup-hal** — spawns `chibio-hal`, waits until it answers, watches
//!   its exit and liveness (`hal_info`), respawns it with back-off.
//!   Reactor processes survive a HAL restart (they pause and recover).
//! * **sup-datalogger** — once the HAL was started, spawns
//!   `chibio-datalogger`, watches it (non-real-time: by its exit or a long
//!   liveness timeout of its `health`), respawns it with back-off.
//! * **sup-scan** — when the HAL becomes ready, every `rescan_interval`
//!   and on request: `scan`, then one reactor process per present device;
//!   every `ping_interval` it refreshes the HAL's device list.
//! * **sup-manager** — once the datalogger was started and the first
//!   scan started the reactors, spawns `chibio-manager` (proposal 7: HAL,
//!   datalogger, reactors, manager), watches it like the datalogger (its
//!   exit, or no answer to `ping` on `manager.sock` for
//!   `nonrt_liveness_timeout`), respawns it with back-off.
//! * **sup-r-`<id>`** (one per device) — once the datalogger was started,
//!   spawns the reactor process, force-releases the device's leases before
//!   every (re)spawn, `ping`s it every `ping_interval`, stops an
//!   unresponsive one (SIGTERM, then SIGKILL), respawns it with back-off;
//!   presence notices at each start and end.
//! * **sup-presence** — sends the presence notices to the manager
//!   ([`crate::presence`]).
//! * **sup-time** — the clock trust state every 2 s (NTP flag, wall-clock
//!   steps).
//! * **sup-publish** — the system state (`hal/…`, `system/…` keys) on
//!   the data stream when it changes, polled every
//!   [`SYSTEM_PUBLISH_INTERVAL`] ([`crate::publish`]).
//! * **sup-experiment** — the interim experiment code
//!   ([`crate::experiment`]).
//!
//! Every child gets the read end of the supervisor's pipe on fd 3
//! (`chibio_cq::parent_pipe`): when the supervisor dies, they all shut
//! down. A new supervisor ends whatever an earlier one left behind
//! ([`Supervisor::end_leftovers`]) and starts every process afresh; there
//! is no adoption.
//!
//! # Locks
//! Per child, `op` serialises process operations (spawn, kill, restart);
//! `inner` is only held briefly for reporting. No lock is held across a
//! call except `op` during a restart.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chibio_api::control::{
    ControlError, ControlResult, ControlService, CreateExperiment, ExperimentInfo, ExperimentState, ExportRequest,
    ExportResult, LibraryEntry, Presence as PresenceState, ProcessState, ReactorControl, ReactorEntry, ScriptInfo,
};
use chibio_api::hal::{Controller, DeviceState, DeviceSummary, HalAdmin, HalError, HalHealth};
use chibio_api::ids::DeviceId;
use chibio_api::time::{ClockTrust, TimeStatus};
use chibio_clock::{Clock, EpochMs, MAX_PLAUSIBLE_WALL, MIN_PLAUSIBLE_WALL};
use chibio_cq::parent_pipe::ParentPipe;
use chibio_cq::services::datalogger::{DataloggerClient, socket_path as datalogger_socket};
use chibio_cq::services::hal::HalClient;
use chibio_cq::service::deadlines::LIVENESS;
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};

use crate::children::{Backoff, Proc, end_leftover, proc_cmdline};
use crate::experiment::Experiments;
use crate::presence::Presence;
use crate::trust::{ConfirmationFile, NtpProbe, TrustEvent, TrustTracker, boot_id};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const TICK: Duration = Duration::from_millis(250);
/// The system state is looked at this often; what changed goes to the
/// datalogger.
pub const SYSTEM_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
/// Deadline of the datalogger's `open_experiment` / `close_experiment`
/// (`close_experiment` commits what is held first).
const DATALOGGER_OP_DEADLINE: Duration = Duration::from_secs(20);
/// How long a reactor process gets to stop at the supervisor's stop (its
/// own bound is 25 s).
const REACTOR_STOP: Duration = Duration::from_secs(45);
/// How long the datalogger gets to stop: its own wait for the reactors'
/// last messages is 30 s.
const DATALOGGER_STOP: Duration = Duration::from_secs(40);
/// Time the manager gets to exit after SIGTERM (it holds nothing to save).
const MANAGER_STOP: Duration = Duration::from_secs(10);
/// How long the HAL gets to stop (all-off, watchdog stop).
const HAL_STOP: Duration = Duration::from_secs(30);

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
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
        Coalescer { started: AtomicU64::new(0), last: Mutex::new(None) }
    }

    fn run<E>(&self, f: impl FnOnce() -> Result<T, E>) -> Result<T, E> {
        let ticket = self.started.load(Ordering::SeqCst);
        let mut last = lock(&self.last);
        if let Some((seq, v)) = &*last
            && *seq > ticket
        {
            return Ok(v.clone());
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
    /// Directory holding `chibio-hal`, `chibio-reactor`,
    /// `chibio-datalogger` and `chibio-manager`.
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
    /// Consecutive failed polls after which a running real-time child (the
    /// HAL, a reactor) is stopped.
    pub max_poll_failures: u32,
    /// A non-real-time child (the datalogger; the manager from WP7) is
    /// stopped when its liveness call has not answered for this long
    /// (proposal 14: 60 s to start).
    pub nonrt_liveness_timeout: Duration,
    /// Time a new HAL / reactor process gets to answer.
    pub hal_ready_timeout: Duration,
    pub reactor_ready_timeout: Duration,
    pub max_backoff: Duration,
    /// Time a reactor process gets to exit after SIGTERM (restart) before
    /// SIGKILL.
    pub stop_grace: Duration,
    /// At start, how long a process left by an earlier supervisor (it saw
    /// the end of its parent pipe) gets to stop by itself before SIGTERM.
    pub leftover_wait: Duration,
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
fn signal_unresponsive(what: &str, proc: Option<&Proc>, term_sent: &mut Option<Instant>, grace: Duration) {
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

/// A child process's book-keeping (the HAL, the datalogger).
struct Child {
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
    /// The last answer of its liveness call (non-real-time children).
    last_ok: Option<Instant>,
}

impl Child {
    fn new(max_backoff: Duration, now: Instant) -> Child {
        Child {
            proc: None,
            state: ProcessState::Stopped,
            backoff: Backoff::new(max_backoff),
            next_spawn: now,
            spawned_at: now,
            ready: false,
            failures: 0,
            term_sent: None,
            last_poll: None,
            last_ok: None,
        }
    }

    /// Notes an exit; `true` if the process had exited.
    fn reap(&mut self, what: &str, now: Instant) -> bool {
        let Some(desc) = self.proc.as_mut().and_then(Proc::try_exited) else { return false };
        let d = self.backoff.next_delay(self.spawned_at.elapsed());
        tracing::error!("{what} exited ({desc}); respawning in {d:?}");
        self.proc = None;
        self.ready = false;
        self.next_spawn = now + d;
        self.state = ProcessState::Restarting { attempt: self.backoff.attempt, next_in_s: d.as_secs_f64(), last_exit: desc };
        true
    }

    /// Records the result of a spawn.
    fn spawned(&mut self, what: &str, res: std::io::Result<Proc>, now: Instant) {
        match res {
            Ok(p) => {
                self.state = ProcessState::Starting;
                self.proc = Some(p);
                self.spawned_at = now;
                self.failures = 0;
                self.term_sent = None;
                self.last_poll = None;
                self.last_ok = None;
            }
            Err(e) => {
                let d = self.backoff.next_delay(Duration::ZERO);
                tracing::error!("cannot spawn {what}: {e}; retrying in {d:?}");
                self.next_spawn = now + d;
                self.state = ProcessState::Restarting {
                    attempt: self.backoff.attempt,
                    next_in_s: d.as_secs_f64(),
                    last_exit: format!("spawn failed: {e}"),
                };
            }
        }
    }

    /// Whether a liveness poll is due now (and notes it).
    fn poll_due(&mut self, interval: Duration, now: Instant) -> bool {
        let interval = if self.ready { interval } else { Duration::from_millis(500) };
        let due = self.proc.is_some() && self.last_poll.is_none_or(|t| t.elapsed() >= interval);
        if due {
            self.last_poll = Some(now);
        }
        due
    }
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
    version_checked: bool,
}

/// One device's reactor process.
pub struct ReactorChild {
    pub(crate) device: DeviceId,
    socket: PathBuf,
    pub(crate) client: ReactorClient,
    op: Mutex<()>,
    inner: Mutex<ReactorInner>,
}

impl ReactorChild {
    fn new(device: &DeviceId, socket_dir: &Path, max_backoff: Duration) -> ReactorChild {
        let socket = reactor_wire::socket_path(socket_dir, device);
        let now = Instant::now();
        ReactorChild {
            device: device.clone(),
            client: ReactorClient::new(&socket, "supervisor"),
            socket,
            op: Mutex::new(()),
            inner: Mutex::new(ReactorInner {
                proc: None,
                state: ProcessState::Stopped,
                backoff: Backoff::new(max_backoff),
                next_spawn: now,
                spawned_at: now,
                failures: 0,
                term_sent: None,
                last_poll: None,
                version_checked: false,
            }),
        }
    }
}

pub struct Supervisor {
    pub(crate) cfg: Config,
    pub(crate) clock: Arc<dyn Clock>,
    mono0: Instant,
    hal: HalClient,
    ntp: NtpProbe,
    trust: Mutex<TrustTracker>,
    hal_child: Mutex<Child>,
    hal_op: Mutex<()>,
    scan_op: Coalescer<Vec<DeviceSummary>>,
    rescan_requested: AtomicBool,
    hal_devices: Mutex<BTreeMap<DeviceId, DeviceSummary>>,
    reactors: Mutex<BTreeMap<DeviceId, Arc<ReactorChild>>>,
    stopping: AtomicBool,
    ds_child: Mutex<Child>,
    ds_op: Mutex<()>,
    pub(crate) datalogger: DataloggerClient,
    /// The system state on the data stream.
    pub(crate) stream: crate::publish::SystemStream,
    mgr_child: Mutex<Child>,
    mgr_op: Mutex<()>,
    manager: chibio_cq::services::manager::Client,
    /// A scan has started the reactors (the manager starts after them).
    reactors_started: AtomicBool,
    /// Start order (proposal 7): the datalogger after the HAL, the
    /// reactors after the datalogger.
    hal_started: AtomicBool,
    ds_started: AtomicBool,
    /// The children's parent pipe (fd 3 in each).
    pipe: ParentPipe,
    presence: Presence,
    /// Phase A's experiment lifecycle (interim, see [`crate::experiment`]).
    pub(crate) exp: Experiments,
}

fn hal_err(e: HalError) -> ControlError {
    ControlError::Hal { error: e }
}

impl Supervisor {
    /// Start-up steps that need no child: the interim experiment state (the
    /// pointer repaired before any reactor reads it), the clock trust, the
    /// parent pipe.
    pub fn new(mut cfg: Config, clock: Arc<dyn Clock>) -> anyhow::Result<Arc<Supervisor>> {
        cfg.data_dir = std::path::absolute(&cfg.data_dir)?;
        cfg.socket_dir = std::path::absolute(&cfg.socket_dir)?;
        let (exp, newest) = Experiments::new(&cfg, clock.clone())?;
        // Clock trust: newest commit over all experiments, a confirmation
        // from this boot.
        let confirmed = load_confirmation(&exp.confirmation_path());
        let mut tracker = TrustTracker::new(newest, confirmed);
        let ntp = NtpProbe::new(&cfg.ntp_flag, cfg.timedatectl);
        let mono0 = Instant::now();
        let events = tracker.update(ntp.synchronized(), clock.wall(), 0);
        let hal = HalClient::new(chibio_cq::services::hal::socket_path(&cfg.socket_dir), "supervisor");
        let stream = crate::publish::SystemStream::new(datalogger_socket(&cfg.socket_dir));
        let datalogger = DataloggerClient::new(datalogger_socket(&cfg.socket_dir), "supervisor").with_options(
            chibio_cq::service::CallOptions {
                method_deadlines: ["open_experiment", "close_experiment"]
                    .into_iter()
                    .map(|m| (m.to_string(), DATALOGGER_OP_DEADLINE))
                    .collect(),
                ..Default::default()
            },
        );
        let pipe = ParentPipe::new().map_err(|e| anyhow::anyhow!("creating the parent pipe: {e}"))?;
        let presence = Presence::new(chibio_cq::services::manager::socket_path(&cfg.socket_dir));
        let now = Instant::now();
        let manager = chibio_cq::services::manager::Client::new(
            chibio_cq::services::manager::socket_path(&cfg.socket_dir),
            "supervisor",
        );
        let sup = Arc::new(Supervisor {
            ds_child: Mutex::new(Child::new(cfg.max_backoff, now)),
            ds_op: Mutex::new(()),
            datalogger,
            stream,
            mgr_child: Mutex::new(Child::new(cfg.max_backoff, now)),
            mgr_op: Mutex::new(()),
            manager,
            reactors_started: AtomicBool::new(false),
            hal_child: Mutex::new(Child::new(cfg.max_backoff, now)),
            cfg,
            clock,
            mono0,
            hal,
            ntp,
            trust: Mutex::new(tracker),
            hal_op: Mutex::new(()),
            scan_op: Coalescer::new(),
            rescan_requested: AtomicBool::new(false),
            hal_devices: Mutex::new(BTreeMap::new()),
            reactors: Mutex::new(BTreeMap::new()),
            stopping: AtomicBool::new(false),
            hal_started: AtomicBool::new(false),
            ds_started: AtomicBool::new(false),
            pipe,
            presence,
            exp,
        });
        sup.log_trust_events(&events);
        let t = lock(&sup.trust).status(sup.clock.wall());
        tracing::info!(trust = ?t.trust, ntp = t.ntp_synchronized, newest_commit = ?t.newest_commit_wall, "clock trust");
        Ok(sup)
    }

    fn mono_ms(&self) -> i64 {
        self.mono0.elapsed().as_millis() as i64
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(crate) fn sleep_tick(&self) {
        std::thread::sleep(TICK);
    }

    /// Ends the processes an earlier supervisor left (outside systemd;
    /// under systemd `KillMode=mixed` has already ended them), then starts
    /// the worker threads.
    pub fn start(self: &Arc<Self>) {
        self.end_leftovers();
        let s = self.clone();
        spawn_thread("sup-hal", move || s.hal_loop());
        let s = self.clone();
        spawn_thread("sup-datalogger", move || s.ds_loop());
        let s = self.clone();
        spawn_thread("sup-manager", move || s.mgr_loop());
        let s = self.clone();
        spawn_thread("sup-scan", move || s.scan_loop());
        let s = self.clone();
        spawn_thread("sup-presence", move || s.presence.run());
        let s = self.clone();
        spawn_thread("sup-publish", move || s.publish_loop());
        let s = self.clone();
        spawn_thread("sup-time", move || s.time_loop());
        let s = self.clone();
        spawn_thread("sup-experiment", move || s.exp.run(&s));
    }

    /// The holders of the stack's sockets and lock files in our socket
    /// directory: the HAL (by its socket), the datalogger, the manager and
    /// the reactors (by their lock files), each only if its command line says what it
    /// is. Ended in parallel ([`end_leftover`]).
    pub fn end_leftovers(&self) {
        let dir = &self.cfg.socket_dir;
        let is = |pid: &u32, bin: &str| proc_cmdline(*pid).is_some_and(|c| c.contains(bin));
        let mut found: Vec<(String, u32)> = Vec::new();
        if let Some(pid) = hal_peer_pid(&chibio_cq::services::hal::socket_path(dir)).filter(|p| is(p, "chibio-hal")) {
            found.push(("chibio-hal".into(), pid));
        }
        if let Some(pid) = chibio_cq::pidlock::holder(&dir.join("datalogger.lock")).filter(|p| is(p, "chibio-datalogger")) {
            found.push(("chibio-datalogger".into(), pid));
        }
        if let Some(pid) = chibio_cq::pidlock::holder(&dir.join("manager.lock")).filter(|p| is(p, "chibio-manager")) {
            found.push(("chibio-manager".into(), pid));
        }
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with("reactor-") && name.ends_with(".lock")
                && let Some(pid) = chibio_cq::pidlock::holder(&e.path()).filter(|p| is(p, "chibio-reactor"))
            {
                found.push((format!("chibio-reactor ({name})"), pid));
            }
        }
        if found.is_empty() {
            return;
        }
        let (wait, grace) = (self.cfg.leftover_wait, self.cfg.stop_grace);
        std::thread::scope(|sc| {
            for (what, pid) in &found {
                sc.spawn(move || end_leftover(what, *pid, wait, grace));
            }
        });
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

    fn spawn_child(&self, name: &str, args: &[String]) -> std::io::Result<Proc> {
        let bin = self.cfg.bin_dir.join(name);
        tracing::info!("spawning {} {}", bin.display(), args.join(" "));
        Proc::spawn(&bin, args, Some(self.pipe.read_fd()))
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
        let poll_due = {
            let mut h = lock(&self.hal_child);
            h.reap("chibio-hal", now);
            if h.proc.is_none() && now >= h.next_spawn {
                let res = self.spawn_child("chibio-hal", &self.hal_args());
                h.spawned("chibio-hal", res, now);
                if h.proc.is_some() {
                    self.hal_started.store(true, Ordering::SeqCst);
                }
            }
            h.poll_due(self.cfg.ping_interval, now)
        };
        if !poll_due {
            return;
        }
        let info = self.hal.with_deadline(LIVENESS).hal_info();
        let mut h = lock(&self.hal_child);
        let Some(pid) = h.proc.as_ref().map(Proc::pid) else { return };
        match info {
            Ok(info) => {
                h.failures = 0;
                h.term_sent = None;
                if !h.ready {
                    h.ready = true;
                    h.state = ProcessState::Running { pid };
                    tracing::info!(pid, backend = ?info.backend, "chibio-hal ready");
                    if info.version != VERSION {
                        tracing::warn!("chibio-hal version {} differs from ours ({VERSION})", info.version);
                    }
                    self.rescan_requested.store(true, Ordering::SeqCst);
                }
            }
            Err(e) => {
                let h = &mut *h;
                if h.ready {
                    h.failures += 1;
                    tracing::warn!("chibio-hal liveness failed ({}/{}): {e}", h.failures, self.cfg.max_poll_failures);
                    if h.failures >= self.cfg.max_poll_failures {
                        signal_unresponsive("chibio-hal", h.proc.as_ref(), &mut h.term_sent, self.cfg.stop_grace);
                    }
                } else if h.spawned_at.elapsed() > self.cfg.hal_ready_timeout {
                    tracing::error!("chibio-hal not ready after {:?}", self.cfg.hal_ready_timeout);
                    signal_unresponsive("chibio-hal", h.proc.as_ref(), &mut h.term_sent, self.cfg.stop_grace);
                }
            }
        }
    }

    // -----------------------------------------------------------------
    // Datalogger (non-real-time)
    // -----------------------------------------------------------------

    fn ds_args(&self) -> Vec<String> {
        vec![
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
            "--data-root".into(),
            self.cfg.data_dir.display().to_string(),
        ]
    }

    pub(crate) fn ds_ready(&self) -> bool {
        lock(&self.ds_child).ready
    }

    fn ds_loop(self: Arc<Self>) {
        // Start order: the HAL first.
        while !self.stopping() && !self.hal_started.load(Ordering::SeqCst) {
            std::thread::sleep(TICK);
        }
        while !self.stopping() {
            self.ds_tick();
            std::thread::sleep(TICK);
        }
    }

    /// Exit, (re)spawn, liveness: a non-real-time child is stopped only by
    /// its exit or when its `health` has not answered for
    /// `nonrt_liveness_timeout`.
    fn ds_tick(&self) {
        let _op = lock(&self.ds_op);
        if self.stopping() {
            return;
        }
        let now = Instant::now();
        let poll_due = {
            let mut d = lock(&self.ds_child);
            if d.reap("chibio-datalogger", now) {
                *lock(&self.exp.opened) = None;
            }
            if d.proc.is_none() && now >= d.next_spawn {
                let res = self.spawn_child("chibio-datalogger", &self.ds_args());
                d.spawned("chibio-datalogger", res, now);
                if d.proc.is_some() {
                    self.ds_started.store(true, Ordering::SeqCst);
                }
            }
            d.poll_due(self.cfg.ping_interval, now)
        };
        if !poll_due {
            return;
        }
        let health = self
            .datalogger
            .with_options(chibio_cq::service::CallOptions {
                deadline: Some(LIVENESS),
                ..Default::default()
            })
            .health();
        let mut d = lock(&self.ds_child);
        let Some(pid) = d.proc.as_ref().map(Proc::pid) else { return };
        let d = &mut *d;
        match health {
            Ok(_) => {
                d.last_ok = Some(Instant::now());
                d.term_sent = None;
                if !d.ready {
                    d.ready = true;
                    d.state = ProcessState::Running { pid };
                    tracing::info!(pid, "chibio-datalogger ready");
                }
            }
            Err(e) => {
                let since = d.last_ok.unwrap_or(d.spawned_at);
                let limit = if d.ready { self.cfg.nonrt_liveness_timeout } else { self.cfg.hal_ready_timeout };
                tracing::debug!("chibio-datalogger health failed: {e}");
                if since.elapsed() > limit {
                    tracing::error!("chibio-datalogger has not answered for {limit:?}");
                    signal_unresponsive("chibio-datalogger", d.proc.as_ref(), &mut d.term_sent, self.cfg.stop_grace);
                }
            }
        }
    }

    // -----------------------------------------------------------------
    // Manager (non-real-time)
    // -----------------------------------------------------------------

    fn mgr_args(&self) -> Vec<String> {
        let mut a = vec![
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
            "--data-root".into(),
            self.cfg.data_dir.display().to_string(),
            "--script-dir".into(),
            self.cfg.script_dir.clone().unwrap_or_else(|| self.cfg.data_dir.join("scripts")).display().to_string(),
        ];
        if let Some(d) = &self.cfg.system_script_dir {
            a.push("--system-script-dir".into());
            a.push(d.display().to_string());
        }
        a
    }

    fn mgr_loop(self: Arc<Self>) {
        // Start order: the datalogger, then the reactors (the first scan),
        // then the manager; without a scan (no HAL) it starts anyway after
        // `hal_ready_timeout`, so the clients see what is wrong.
        while !self.stopping() && !self.ds_started.load(Ordering::SeqCst) {
            std::thread::sleep(TICK);
        }
        let t0 = Instant::now();
        while !self.stopping()
            && !self.reactors_started.load(Ordering::SeqCst)
            && t0.elapsed() < self.cfg.hal_ready_timeout
        {
            std::thread::sleep(TICK);
        }
        while !self.stopping() {
            self.mgr_tick();
            std::thread::sleep(TICK);
        }
    }

    /// As [`ds_tick`](Self::ds_tick), with the manager's `ping`.
    fn mgr_tick(&self) {
        let _op = lock(&self.mgr_op);
        if self.stopping() {
            return;
        }
        let now = Instant::now();
        let poll_due = {
            let mut m = lock(&self.mgr_child);
            m.reap("chibio-manager", now);
            if m.proc.is_none() && now >= m.next_spawn {
                let res = self.spawn_child("chibio-manager", &self.mgr_args());
                m.spawned("chibio-manager", res, now);
            }
            m.poll_due(self.cfg.ping_interval, now)
        };
        if !poll_due {
            return;
        }
        let ping = self.manager.ping(Some(LIVENESS));
        let mut m = lock(&self.mgr_child);
        let Some(pid) = m.proc.as_ref().map(Proc::pid) else { return };
        let m = &mut *m;
        match ping {
            Ok(_) => {
                m.last_ok = Some(Instant::now());
                m.term_sent = None;
                if !m.ready {
                    m.ready = true;
                    m.state = ProcessState::Running { pid };
                    tracing::info!(pid, "chibio-manager ready");
                }
            }
            Err(e) => {
                let since = m.last_ok.unwrap_or(m.spawned_at);
                let limit = if m.ready { self.cfg.nonrt_liveness_timeout } else { self.cfg.hal_ready_timeout };
                tracing::debug!("chibio-manager ping failed: {e}");
                if since.elapsed() > limit {
                    tracing::error!("chibio-manager has not answered for {limit:?}");
                    signal_unresponsive("chibio-manager", m.proc.as_ref(), &mut m.term_sent, self.cfg.stop_grace);
                }
            }
        }
    }

    /// The system state on the data stream (`sup-publish`, the thread
    /// [`crate::publish::WATCH`]): what changed every
    /// [`SYSTEM_PUBLISH_INTERVAL`], everything after a (re)connect.
    fn publish_loop(self: Arc<Self>) {
        while !self.stopping() {
            let t0 = Instant::now();
            while t0.elapsed() < SYSTEM_PUBLISH_INTERVAL && !self.stopping() {
                std::thread::sleep(TICK);
            }
            if self.stopping() {
                return;
            }
            let keys = self.system_keys();
            self.stream.publish(keys);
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
            let child = Arc::new(ReactorChild::new(&d.device_id, &self.cfg.socket_dir, self.cfg.max_backoff));
            reactors.insert(d.device_id.clone(), child.clone());
            let s = self.clone();
            spawn_thread(&format!("sup-r-{}", short(&d.device_id)), move || s.reactor_loop(child));
        }
        if self.ds_started.load(Ordering::SeqCst) {
            self.reactors_started.store(true, Ordering::SeqCst);
        }
    }

    // -----------------------------------------------------------------
    // Reactor processes
    // -----------------------------------------------------------------

    fn reactor_args(&self, device: &DeviceId) -> Vec<String> {
        // No script directory: reactors read their scripts from the
        // experiment's copy of the library.
        vec![
            "--device".to_string(),
            device.to_string(),
            "--socket-dir".into(),
            self.cfg.socket_dir.display().to_string(),
            "--data-dir".into(),
            self.cfg.data_dir.display().to_string(),
        ]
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

    /// Spawns the device's reactor process. Never two processes for one
    /// device: while something holds the device's lock (a process that
    /// hasn't finished exiting) it fails, and is retried with back-off.
    fn spawn_reactor(&self, r: &ReactorChild) -> std::io::Result<Proc> {
        let lock_path = reactor_wire::lock_path(&self.cfg.socket_dir, &r.device);
        if let Some(pid) = chibio_cq::pidlock::holder(&lock_path) {
            return Err(std::io::Error::other(format!("the reactor lock is still held (pid {pid})")));
        }
        self.force_release(&r.device);
        let args = self.reactor_args(&r.device);
        self.spawn_child("chibio-reactor", &args)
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
                i.state = ProcessState::Restarting { attempt: i.backoff.attempt, next_in_s: d.as_secs_f64(), last_exit: desc };
                self.presence.notify(&r.device, PresenceState::Gone);
            }
            // Start order: the datalogger first.
            if i.proc.is_none() && now >= i.next_spawn && self.ds_started.load(Ordering::SeqCst) {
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
        // memory, without the HAL.
        let ping = r.client.with_deadline(LIVENESS).ping();
        let mut i = lock(&r.inner);
        let Some(pid) = i.proc.as_ref().map(Proc::pid) else { return };
        match &ping {
            Ok(p) => {
                i.failures = 0;
                i.term_sent = None;
                if !matches!(i.state, ProcessState::Running { .. }) {
                    tracing::info!(device = %r.device, pid, "reactor process up");
                    i.state = ProcessState::Running { pid };
                    self.presence.notify(&r.device, PresenceState::Present);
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

    /// The reactor processes that answered their `ping`.
    pub(crate) fn running_reactors(&self) -> Vec<Arc<ReactorChild>> {
        lock(&self.reactors)
            .values()
            .filter(|r| matches!(lock(&r.inner).state, ProcessState::Running { .. }))
            .cloned()
            .collect()
    }

    /// The reactor processes that exist (answering or not yet).
    pub(crate) fn live_reactors(&self) -> Vec<Arc<ReactorChild>> {
        lock(&self.reactors).values().filter(|r| lock(&r.inner).proc.is_some()).cloned().collect()
    }

    /// `presence_ping`: every running reactor's presence once more.
    fn presence_ping(&self) {
        let running = self.running_reactors();
        tracing::info!(reactors = running.len(), "presence_ping: sending every running reactor's presence");
        for r in running {
            self.presence.notify(&r.device, PresenceState::Present);
        }
    }

    // -----------------------------------------------------------------
    // Clock trust
    // -----------------------------------------------------------------

    fn time_loop(self: Arc<Self>) {
        while !self.stopping() {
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

    /// The newest commit time of the current experiment (from the interim
    /// experiment code).
    pub(crate) fn note_commit_wall(&self, newest: Option<EpochMs>) {
        lock(&self.trust).note_commit_wall(newest);
    }

    pub(crate) fn trust_now(&self) -> ClockTrust {
        lock(&self.trust).trust()
    }

    fn log_trust_events(&self, ev: &[TrustEvent]) {
        for e in ev {
            match e {
                TrustEvent::Changed { from, to } => tracing::info!("clock trust: {from:?} -> {to:?}"),
                TrustEvent::Stepped { delta_ms, discrepancy: true } => tracing::warn!(
                    delta_s = *delta_ms as f64 / 1000.0,
                    "clock_discrepancy: NTP corrected the user-confirmed time by {:.3} s (no data is rewritten)",
                    *delta_ms as f64 / 1000.0
                ),
                TrustEvent::Stepped { delta_ms, discrepancy: false } => {
                    tracing::warn!("the wall clock stepped by {:.3} s", *delta_ms as f64 / 1000.0)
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

    pub(crate) fn apply_confirmation(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        let mut t = lock(&self.trust);
        if t.trust().is_trusted() {
            tracing::info!(trust = ?t.trust(), "confirm_time ignored: the clock is already trusted");
            return Ok(t.status(self.clock.wall()));
        }
        if now < MIN_PLAUSIBLE_WALL || now > MAX_PLAUSIBLE_WALL {
            return Err(ControlError::InvalidArgument { message: format!("implausible time {} ms", now.0) });
        }
        let before = self.clock.wall();
        if self.cfg.set_system_clock {
            self.clock.set_system_time(now).map_err(|e| ControlError::Internal { message: e.to_string() })?;
        } else {
            tracing::warn!("--no-set-system-clock: the system clock is NOT set");
        }
        t.confirm_user(now, self.mono_ms());
        tracing::info!(confirmed = now.0, previous = before.0, delta_s = now.seconds_since(before), "time confirmed by the user");
        if let Some(b) = boot_id() {
            let path = self.exp.confirmation_path();
            let f = ConfirmationFile { boot_id: b, confirmed_at: now };
            if let Err(e) = self.exp.write_state_file(&path, &serde_json::to_vec_pretty(&f).unwrap_or_default()) {
                tracing::warn!("writing {}: {e}", path.display());
            }
        }
        Ok(t.status(self.clock.wall()))
    }

    // -----------------------------------------------------------------
    // Shutdown
    // -----------------------------------------------------------------

    /// SIGTERM path, in the reverse start order (proposal 7): the manager
    /// (no new outside calls), the reactors (each sends its final records
    /// and a commit), the datalogger (it writes what still arrives, then
    /// exits), the HAL (all-off, watchdog low).
    pub fn shutdown(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        {
            let _op = lock(&self.mgr_op);
            let mut m = lock(&self.mgr_child);
            if let Some(mut p) = m.proc.take() {
                tracing::info!(pid = p.pid(), "stopping chibio-manager");
                let desc = p.terminate(MANAGER_STOP);
                tracing::info!("chibio-manager stopped ({desc})");
            }
            m.state = ProcessState::Stopped;
            m.ready = false;
        }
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
                    let d = p.wait_timeout(REACTOR_STOP).unwrap_or_else(|| {
                        tracing::warn!(device = %dev, "reactor process did not stop in {REACTOR_STOP:?}: SIGKILL");
                        p.kill()
                    });
                    tracing::info!(device = %dev, "reactor process stopped ({d})");
                });
            }
        });
        for (dev, _) in &procs {
            self.presence.notify(dev, PresenceState::Gone);
        }
        self.presence.stop();
        {
            let _op = lock(&self.ds_op);
            let mut d = lock(&self.ds_child);
            if let Some(mut p) = d.proc.take() {
                tracing::info!(pid = p.pid(), "stopping chibio-datalogger");
                let desc = p.terminate(DATALOGGER_STOP);
                tracing::info!("chibio-datalogger stopped ({desc})");
            }
            d.state = ProcessState::Stopped;
            d.ready = false;
        }
        let _op = lock(&self.hal_op);
        let mut h = lock(&self.hal_child);
        if let Some(mut p) = h.proc.take() {
            tracing::info!(pid = p.pid(), "stopping chibio-hal");
            let d = p.terminate(HAL_STOP);
            tracing::info!("chibio-hal stopped ({d})");
        }
        h.state = ProcessState::Stopped;
        h.ready = false;
        drop(h);
        self.exp.close();
    }

    // -----------------------------------------------------------------
    // The system state on the data stream
    // -----------------------------------------------------------------

    /// Lets `cq-dispatch` watch the system state's connection.
    pub fn set_poster(&self, p: chibio_cq::Poster) {
        self.stream.set_poster(p);
    }

    fn list_reactors_now(&self) -> Vec<ReactorEntry> {
        let names = self.exp.names();
        let reactors: Vec<Arc<ReactorChild>> = lock(&self.reactors).values().cloned().collect();
        reactors.iter().map(|r| self.reactor_entry(r, &names)).collect()
    }

    /// The system state as keys (proposal 5.1): `system/process/<name>`,
    /// `system/reactor/<device>`, `system/time`, and the HAL's `hal/…`.
    fn system_keys(&self) -> BTreeMap<String, chibio_control::coordinator::keyed::KeyValue> {
        use crate::publish::{kv, plain};
        use chibio_api::stream::PlainValue;
        let mut out = BTreeMap::new();
        // Well inside the interval, so a hung HAL shows up as not healthy.
        let hal = self.hal_ready().then(|| hal_health(&self.hal.with_deadline(Duration::from_secs(5)))).flatten();
        self.stream.hal_keys(hal.as_ref(), &mut out);
        for (name, st) in [
            ("hal", lock(&self.hal_child).state.clone()),
            ("datalogger", lock(&self.ds_child).state.clone()),
            ("manager", lock(&self.mgr_child).state.clone()),
        ] {
            out.insert(format!("system/process/{name}"), kv(plain(&st)));
        }
        for r in self.list_reactors_now() {
            let mut v = plain(&r);
            if let PlainValue::Map(m) = &mut v {
                m.remove("socket");
            }
            out.insert(format!("system/reactor/{}", r.device_id), kv(v));
        }
        let t = self.time_status_now();
        let mut v = plain(&t);
        if let PlainValue::Map(m) = &mut v {
            m.insert("trusted".into(), PlainValue::Bool(t.trust.is_trusted()));
            // Moves all the time.
            m.remove("now");
        }
        out.insert("system/time".into(), kv(v));
        out
    }

    fn reactor_entry(&self, r: &ReactorChild, names: &BTreeMap<DeviceId, String>) -> ReactorEntry {
        let info = lock(&self.hal_devices).get(&r.device).cloned();
        let process = lock(&r.inner).state.clone();
        ReactorEntry {
            device_id: r.device.clone(),
            slot: info.as_ref().map(|d| d.slot),
            name: names.get(&r.device).cloned(),
            hal_state: info.map_or(DeviceState::Absent, |d| d.state),
            process,
            socket: r.socket.display().to_string(),
            run_state: self.exp.run_state(&r.device),
        }
    }
}

fn load_confirmation(path: &Path) -> Option<EpochMs> {
    let bytes = std::fs::read(path).ok()?;
    let f: ConfirmationFile = serde_json::from_slice(&bytes).ok()?;
    (Some(&f.boot_id) == boot_id().as_ref()).then_some(f.confirmed_at)
}

/// The HAL's health, all its pages in one; `None`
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
fn hal_peer_pid(path: &Path) -> Option<u32> {
    use std::os::fd::AsFd;
    let fd = chibio_cq::sock::connect(path, Duration::from_millis(100), 4096).ok()?;
    chibio_cq::sock::peer_pid(fd.as_fd()).filter(|&p| p > 0)
}

fn short(d: &DeviceId) -> String {
    let s = d.as_str();
    s[s.len().saturating_sub(6)..].to_string()
}

fn spawn_thread(name: &str, f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new().name(name.to_string()).spawn(f).expect("spawning a supervisor thread");
}

// ---------------------------------------------------------------------------
// ControlService
// ---------------------------------------------------------------------------

/// The served form (an `Arc` so worker threads can be started from handlers).
pub struct Served(pub Arc<Supervisor>);

impl ControlService for Served {
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        if !self.0.hal_ready() {
            return Err(ControlError::Unavailable { message: "the HAL is not running".into() });
        }
        self.0.do_rescan().map_err(hal_err)
    }

    fn presence_ping(&self) -> ControlResult<()> {
        self.0.presence_ping();
        Ok(())
    }

    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        let s = &self.0;
        let r = lock(&s.reactors)
            .get(device)
            .cloned()
            .ok_or_else(|| ControlError::NotFound { what: format!("reactor process for {device}") })?;
        if s.stopping() {
            return Err(ControlError::InvalidState { message: "the supervisor is shutting down".into() });
        }
        let _op = lock(&r.op);
        let old = lock(&r.inner).proc.take();
        if let Some(mut p) = old {
            tracing::info!(device = %device, pid = p.pid(), "restart requested: stopping the reactor process");
            let d = p.terminate(s.cfg.stop_grace);
            if p.try_exited().is_some() {
                tracing::info!(device = %device, "reactor process stopped ({d})");
                s.presence.notify(device, PresenceState::Gone);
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
        let res = s.spawn_reactor(&r);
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
                i.state = ProcessState::Restarting { attempt: 1, next_in_s: 1.0, last_exit: format!("spawn failed: {e}") };
                Err(ControlError::Internal { message: format!("restarting chibio-reactor: {e}") })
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
        self.0.exp.set_reactor_name(device, name)
    }

    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        self.0.exp.create_experiment(&self.0, request)
    }

    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        self.0.exp.current_experiment()
    }

    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        self.0.exp.list_experiments()
    }

    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        self.0.exp.end_experiment(&self.0)
    }

    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        self.0.exp.set_experiment_notes(experiment, notes)
    }

    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        self.0.exp.delete_experiment(experiment)
    }

    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        self.0.exp.experiment_state(experiment)
    }

    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        self.0.exp.export_csv(request)
    }

    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        self.0.exp.library()
    }

    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        self.0.exp.script_info(path)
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
    use chibio_api::control::{ExperimentRef, ReactorStatus};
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
            nonrt_liveness_timeout: Duration::from_secs(60),
            hal_ready_timeout: Duration::from_secs(5),
            reactor_ready_timeout: Duration::from_secs(5),
            max_backoff: Duration::from_secs(1),
            stop_grace: Duration::from_secs(2),
            leftover_wait: Duration::from_secs(1),
        }
    }

    fn test_supervisor(dir: &Path) -> Arc<Supervisor> {
        test_supervisor_with(dir, |_| {})
    }

    fn test_supervisor_with(
        dir: &Path,
        tweak: impl FnOnce(&mut Config),
    ) -> Arc<Supervisor> {
        for d in ["sock", "data", "bin"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let mut cfg = test_config(dir);
        tweak(&mut cfg);
        Supervisor::new(cfg, chibio_clock::SystemClock::shared()).unwrap()
    }

    fn add_reactor(s: &Arc<Supervisor>, device: &DeviceId) -> Arc<ReactorChild> {
        let r = Arc::new(ReactorChild::new(device, &s.cfg.socket_dir, s.cfg.max_backoff));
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
        use crate::experiment::{WalAlert, WalWatch};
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
        let s = test_supervisor(d.path());
        assert!(s.exp.exp_read().is_some());
        {
            let _w = s.exp.exp_op.write().unwrap();
            assert!(s.exp.exp_read().is_none(), "a running operation is busy");
        }
        let s2 = s.clone();
        let _ = std::thread::spawn(move || {
            let _w = s2.exp.exp_op.write().unwrap();
            panic!("poison exp_op");
        })
        .join();
        assert!(s.exp.exp_op.is_poisoned());
        assert!(s.exp.exp_read().is_some(), "reconciliation must keep running");
    }

    /// A fake `chibio-reactor` takes the pid lock, records each start, and
    /// leaves a lock-holding orphan behind when it is terminated.
    #[test]
    #[cfg(target_os = "linux")] // needs flock(1)
    fn restart_fails_while_the_reactor_lock_is_still_held() {
        let d = tempfile::tempdir().unwrap();
        let s = test_supervisor(d.path());
        let dev = DeviceId::new("M0-test0001").unwrap();
        let lock_path = reactor_wire::lock_path(&s.cfg.socket_dir, &dev);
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

    /// The system state reaches the datalogger as keys without a device:
    /// nothing blocks while it is down, everything arrives once it is up,
    /// and then only what changed.
    #[test]
    fn the_system_state_is_published_as_keys() {
        use chibio_api::stream::{ListenRequest, StreamItem};
        let d = tempfile::tempdir().unwrap();
        let s = test_supervisor(d.path());
        let t0 = Instant::now();
        s.stream.publish(s.system_keys());
        assert!(t0.elapsed() < Duration::from_secs(2), "no datalogger: no wait");
        let (ds, server) = serve_datalogger(&s);
        let keys = |ds: &chibio_datalogger::Datalogger| -> BTreeMap<String, chibio_api::stream::PlainValue> {
            let mut m = BTreeMap::new();
            for it in ds.snapshot(&ListenRequest::default()) {
                if let StreamItem::Values { device: None, entries } = it {
                    m.extend(entries.into_iter().filter_map(|e| Some((e.key, e.value?))));
                }
            }
            m
        };
        let t0 = Instant::now();
        let mut k = keys(&ds);
        while !k.contains_key("system/time") {
            assert!(t0.elapsed() < Duration::from_secs(10), "{k:?}");
            // As `sup-publish` does (reconnects are spaced out).
            s.stream.publish(s.system_keys());
            std::thread::sleep(Duration::from_millis(100));
            k = keys(&ds);
        }
        for key in ["system/process/hal", "system/process/datalogger", "system/process/manager", "hal/healthy"] {
            assert!(k.contains_key(key), "{key}: {k:?}");
        }
        assert_eq!(k["hal/healthy"], chibio_api::stream::PlainValue::Bool(false), "no HAL");
        server.shutdown();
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
    fn the_datalogger_is_started_restarted_and_a_leftover_ended() {
        let d = tempfile::tempdir().unwrap();
        let s = test_supervisor(d.path());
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
                && args.contains(&format!("--data-root {}", s.cfg.data_dir.display()))
                && args.trim_end().ends_with("--parent-pipe 3"),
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

        // A new supervisor ends the one left running (no adoption): it had a
        // parent pipe, so it gets `leftover_wait` (1 s) first, then SIGTERM.
        let s2 = test_supervisor(d.path());
        let t0 = Instant::now();
        s2.end_leftovers();
        assert!(t0.elapsed() >= Duration::from_secs(1), "waited for it to stop by itself first");
        assert_eq!(holder(), None, "the leftover was ended");
        assert_eq!(n_starts(), 2);
        server.shutdown();
    }

    #[test]
    fn experiments_are_opened_and_closed_in_the_datalogger() {
        let d = tempfile::tempdir().unwrap();
        let s = test_supervisor(d.path());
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
        assert_eq!(ds.open_folder().as_deref(), Some(e.file.folder.as_str()), "open before the reactors join");
        let ended = served.end_experiment().unwrap();
        assert_eq!(ds.open_folder(), None, "closed at the end");
        let wal = PathBuf::from(format!("{}-wal", ended.db_path));
        assert!(std::fs::metadata(&wal).map_or(true, |m| m.len() == 0), "the WAL is truncated");

        // A datalogger that (re)starts without it gets the current one.
        let e = create("two");
        server.shutdown();
        drop(ds);
        let (ds, server) = serve_datalogger(&s);
        assert_eq!(ds.open_folder(), None);
        lock(&s.ds_child).ready = true;
        s.datalogger.health().unwrap(); // learns the new instance
        s.exp.open_current(&s);
        assert_eq!(ds.open_folder().as_deref(), Some(e.file.folder.as_str()));
        server.shutdown();
    }

    #[test]
    fn the_library_is_listed_and_described_from_the_script_dir() {
        let d = tempfile::tempdir().unwrap();
        let scripts = d.path().join("scripts");
        std::fs::create_dir_all(scripts.join("lab")).unwrap();
        std::fs::write(scripts.join("lab/a.rhai"), "describe(#{ title: \"A\" });\n").unwrap();
        let s = Served(test_supervisor_with(d.path(), |c| c.script_dir = Some(scripts.clone())));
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

    /// Liveness is `ping` alone: a reactor whose other calls fail (as one
    /// whose `status()` is stuck behind a slow HAL) is not killed.
    #[test]
    fn a_reactor_that_answers_ping_is_not_killed() {
        let d = tempfile::tempdir().unwrap();
        let s = test_supervisor(d.path());
        let dev = DeviceId::new("M0-test0001").unwrap();
        let r = add_reactor(&s, &dev);
        let server = reactor_wire::serve(
            reactor_wire::server_builder().listener(&r.socket),
            Arc::new(reactor_wire::SyncReactor::new(Arc::new(PingOnly))),
        )
        .unwrap();
        let proc = Proc::spawn(Path::new("/bin/sleep"), &["300".to_string()], None).unwrap();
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
        // A zero ready timeout makes the first failed ping count as "not
        // answering".
        let s = test_supervisor_with(d.path(), |c| {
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
