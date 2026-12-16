//! Real-time priorities (docs/proposal-rpc-redesign.md, section 10).
//!
//! The supervisor, the HAL and the reactors run their control-path threads
//! `SCHED_FIFO`, one priority per process ([`prio`]); the datalogger, the
//! manager and every other thread run `SCHED_OTHER`. Each process sets its
//! own threads: a thread calls [`enter`] (or [`attach`], or
//! [`enter_thread`]) with its [`Sched`] when it starts.
//!
//! * **The switch.** Nothing changes unless the process called [`init`]
//!   with [`Mode::On`] (the real-time binaries do, through
//!   [`init_realtime`], from `CHIBIO_RT`, see [`mode_from_env`]); a library
//!   used in a test process leaves every thread as it is.
//! * **Without permission** (an unprivileged process: `RLIMIT_RTPRIO` 0, no
//!   `CAP_SYS_NICE`) the first refusal is logged once and every thread runs
//!   on at normal priority; nothing fails.
//! * **No implicit inheritance.** Real-time threads are set with
//!   `SCHED_RESET_ON_FORK`: threads and processes they create start at
//!   `SCHED_OTHER`, nice 0, and set their own priority if they need one.
//! * **The budget** (every real-time process, [`install_budget`], through
//!   [`init_realtime`]): `RLIMIT_RTTIME`
//!   with a soft limit (the budget, 20 ms) and a hard limit (the backstop,
//!   1 s). At the soft limit the kernel sends `SIGXCPU` to the thread that
//!   ran too long; the handler demotes it to `SCHED_OTHER`, sets the soft
//!   limit back (the kernel raised it by 1 s), counts the demotion in the
//!   thread's [`ThreadBudget`] and wakes the `rt-budget` thread, which logs
//!   it. At the hard limit the kernel kills the process.
//! * **Re-promotion**: a demoted thread gets its priority back in
//!   [`before_block`], which a thread calls just before it blocks for its
//!   next piece of work (a script thread at the end of a handler run, a
//!   dispatcher before `epoll_wait`, a HAL or supervisor loop before its
//!   sleep), and
//!   only once [`BudgetConfig::repromote_after`] (about a minute) has
//!   passed since the demotion. The kernel resets a thread's real-time
//!   counter only when it wakes as a real-time thread, so a promotion while
//!   the thread runs would be undone at the next tick.

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

/// A thread's scheduling.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Sched {
    /// `SCHED_OTHER` at this nice value.
    Other {
        /// The nice value (-20..19).
        nice: i32,
    },
    /// `SCHED_FIFO` at this priority (1..99; the stack stays below the
    /// kernel's interrupt threads at 50).
    Fifo(u8),
}

/// `SCHED_OTHER`, nice 0.
pub const NORMAL: Sched = Sched::Other { nice: 0 };

/// The stack's priorities (proposal 10), one per process: every
/// real-time thread of a process runs at its process's priority. All below
/// the kernel's interrupt threads (50, the I2C controller's among them);
/// the HAL above the supervisor above the reactors, so a reactor can't
/// starve the HAL or the supervisor's monitoring. Within a process the
/// threads share one priority: `SCHED_FIFO` lets a thread that runs keep
/// the CPU until it blocks, and the budget ([`install_budget`]) bounds that
/// to its soft limit; no thread of a process needs to preempt another of
/// the same process within that bound. Not listed: normal priority
/// (`SCHED_OTHER`, nice 0) — every `cq-dispatch-ext`, the log writer, the
/// parent-pipe watcher, `rt-budget`, the supervisor's `sup-publish` and
/// `sup-time`, and the whole datalogger and manager.
pub mod prio {
    use super::Sched;
    /// The HAL: `hal-safety`, `hal-watchdog`, `hal-exec-<slot>`,
    /// `hal-maint`, `cq-dispatch` and the main thread (its shutdown:
    /// all-off).
    pub const HAL: Sched = Sched::Fifo(40);
    /// The supervisor: `cq-dispatch` and the monitoring threads (`sup-hal`,
    /// `sup-datalogger`, `sup-manager`, `sup-scan`, `sup-presence`,
    /// `sup-r-<device>`).
    pub const SUPERVISOR: Sched = Sched::Fifo(35);
    /// A reactor: `cq-dispatch`, `adapters`, `coordinator`, the lanes,
    /// `script-completions`, `script-monitor`, `measure:<script>`,
    /// `shutdown`, `release` and the scripts' `script:<name>` threads.
    pub const REACTOR: Sched = Sched::Fifo(30);
}

/// Whether the process changes priorities.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Threads keep the scheduling they started with (the default of a
    /// process that never calls [`init`]; tests).
    Off,
    /// Threads set their [`Sched`].
    On,
}

/// The environment variable [`mode_from_env`] reads: `off` (or `0`) keeps
/// every thread at normal priority; anything else, or unset, is
/// [`Mode::On`].
pub const ENV_RT: &str = "CHIBIO_RT";

/// The environment variable [`BudgetConfig::from_env`] reads: `0` turns the
/// demotion off (`SIGXCPU` ignored), so that a spinning real-time thread
/// runs into the hard limit and the kernel kills the process. For the
/// hard-limit test only.
pub const ENV_DEMOTION: &str = "CHIBIO_RT_DEMOTION";

static MODE: AtomicU8 = AtomicU8::new(0);
static DENIED_LOGGED: AtomicBool = AtomicBool::new(false);

/// Sets the process's mode. Call it once, early in `main`.
pub fn init(mode: Mode) {
    MODE.store(u8::from(mode == Mode::On), Ordering::SeqCst);
    if mode == Mode::Off {
        tracing::info!("real-time priorities are off ({ENV_RT}=off)");
    }
}

/// The mode `CHIBIO_RT` asks for ([`ENV_RT`]).
pub fn mode_from_env() -> Mode {
    match std::env::var(ENV_RT) {
        Ok(v) if v.eq_ignore_ascii_case("off") || v == "0" => Mode::Off,
        _ => Mode::On,
    }
}

/// The process's mode.
pub fn mode() -> Mode {
    if MODE.load(Ordering::SeqCst) == 1 { Mode::On } else { Mode::Off }
}

/// The start of a real-time process (the HAL, the supervisor, a reactor),
/// early in `main`, before any thread goes real time: the mode from
/// `CHIBIO_RT` ([`mode_from_env`]) and, if it is on, the budget
/// ([`install_budget`], [`BudgetConfig::from_env`]). If the budget can't be
/// installed the process runs without real-time priorities (logged): a
/// thread spinning at real-time priority would hold the only core. Returns
/// the mode in force.
pub fn init_realtime() -> Mode {
    let mode = mode_from_env();
    init(mode);
    if mode == Mode::On {
        if let Err(e) = install_budget(BudgetConfig::from_env()) {
            tracing::error!("cannot install the real-time budget ({e}): running without real-time priorities");
            init(Mode::Off);
            return Mode::Off;
        }
    }
    mode
}

// ---------------------------------------------------------------------
// System calls (raw: musl's `sched_setscheduler` is a stub, and the
// signal handler may use nothing else)

const SCHED_RESET_ON_FORK: libc::c_int = 0x4000_0000;
const RLIMIT_RTTIME: libc::c_int = 15;

#[repr(C)]
struct Rlimit64 {
    cur: u64,
    max: u64,
}

/// `sched_setscheduler(0, policy, prio)` for the calling thread.
/// Async-signal-safe.
fn sys_setscheduler(policy: libc::c_int, prio: libc::c_int) -> Result<(), i32> {
    let param = prio;
    // SAFETY: the kernel reads a `struct sched_param`, one int.
    let r = unsafe { libc::syscall(libc::SYS_sched_setscheduler, 0, policy, &param as *const libc::c_int) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

/// `setpriority(PRIO_PROCESS, tid, nice)`: on Linux the nice value is per
/// thread.
fn sys_setnice(nice: i32) -> Result<(), i32> {
    // SAFETY: a plain syscall.
    let r = unsafe { libc::syscall(libc::SYS_setpriority, libc::PRIO_PROCESS, gettid(), nice) };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

/// Sets `RLIMIT_RTTIME` of this process. Async-signal-safe.
fn sys_set_rttime(soft_us: u64, hard_us: u64) -> Result<(), i32> {
    let l = Rlimit64 { cur: soft_us, max: hard_us };
    // SAFETY: prlimit64 on our own process with a live struct; no old value.
    let r = unsafe {
        libc::syscall(libc::SYS_prlimit64, 0, RLIMIT_RTTIME, &l as *const Rlimit64, std::ptr::null_mut::<Rlimit64>())
    };
    if r == 0 { Ok(()) } else { Err(errno()) }
}

fn sys_get_rttime() -> Result<Rlimit64, i32> {
    let mut l = Rlimit64 { cur: 0, max: 0 };
    // SAFETY: prlimit64 on our own process; the kernel writes the old value.
    let r = unsafe {
        libc::syscall(libc::SYS_prlimit64, 0, RLIMIT_RTTIME, std::ptr::null::<Rlimit64>(), &mut l as *mut Rlimit64)
    };
    if r == 0 { Ok(l) } else { Err(errno()) }
}

fn errno() -> i32 {
    io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// The calling thread's id.
pub fn gettid() -> i32 {
    // SAFETY: gettid has no arguments and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

/// `CLOCK_MONOTONIC` in ns. Async-signal-safe.
fn mono_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into a live timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    (ts.tv_sec as u64).saturating_mul(1_000_000_000).saturating_add(ts.tv_nsec as u64)
}

/// The scheduling of thread `tid` (0: the calling one) as the kernel sees
/// it: `(policy without flags, rt priority)`. For tests and diagnostics.
pub fn current_policy(tid: i32) -> io::Result<(libc::c_int, libc::c_int)> {
    // SAFETY: plain syscalls; the kernel writes one int.
    let policy = unsafe { libc::syscall(libc::SYS_sched_getscheduler, tid) };
    if policy < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut prio: libc::c_int = 0;
    // SAFETY: as above.
    let r = unsafe { libc::syscall(libc::SYS_sched_getparam, tid, &mut prio as *mut libc::c_int) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((policy as libc::c_int & !SCHED_RESET_ON_FORK, prio))
}

/// Applies `s` to the calling thread, whatever the mode. `false` if the
/// kernel refused (logged once per process).
fn apply(s: Sched, who: &str) -> bool {
    let r = match s {
        Sched::Fifo(p) => sys_setscheduler(libc::SCHED_FIFO | SCHED_RESET_ON_FORK, libc::c_int::from(p)),
        Sched::Other { nice } => sys_setscheduler(libc::SCHED_OTHER, 0).and_then(|()| sys_setnice(nice)),
    };
    match r {
        Ok(()) => true,
        Err(e) => {
            if !DENIED_LOGGED.swap(true, Ordering::SeqCst) {
                tracing::warn!(
                    thread = who,
                    "cannot set {s:?}: {}; this process runs at normal priority (logged once)",
                    io::Error::from_raw_os_error(e)
                );
            }
            false
        }
    }
}

/// Sets the calling thread's scheduling to `s` if the process's mode is
/// [`Mode::On`]; `who` names it in the log. `false` if nothing was set (mode
/// off, or refused: logged once, the thread runs on as it is).
pub fn set_current(who: &str, s: Sched) -> bool {
    mode() == Mode::On && apply(s, who)
}

// ---------------------------------------------------------------------
// The budget

/// The real-time budget of a real-time process (section 10).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct BudgetConfig {
    /// The soft `RLIMIT_RTTIME`: CPU time a real-time thread may use
    /// without blocking before it is demoted.
    pub soft: Duration,
    /// The hard `RLIMIT_RTTIME`: the kernel kills the process.
    pub hard: Duration,
    /// How long a demoted thread stays demoted at least.
    pub repromote_after: Duration,
    /// `false`: `SIGXCPU` is ignored (the hard-limit test).
    pub demote: bool,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        BudgetConfig {
            soft: Duration::from_millis(20),
            hard: Duration::from_secs(1),
            repromote_after: Duration::from_secs(60),
            demote: true,
        }
    }
}

impl BudgetConfig {
    /// The defaults, with the demotion off if `CHIBIO_RT_DEMOTION=0`
    /// ([`ENV_DEMOTION`]).
    pub fn from_env() -> Self {
        let demote = !matches!(std::env::var(ENV_DEMOTION).as_deref(), Ok("0" | "off"));
        BudgetConfig { demote, ..BudgetConfig::default() }
    }
}

/// One thread's (or one script's, across its threads) budget accounting.
/// Counted by the `SIGXCPU` handler, read by anyone.
#[derive(Debug)]
pub struct ThreadBudget {
    name: String,
    /// The real-time priority to return to (0: none).
    prio: AtomicI32,
    tid: AtomicI32,
    demotions: AtomicU64,
    promotions: AtomicU64,
    demoted: AtomicBool,
    demoted_at_ns: AtomicU64,
    /// Demotions the `rt-budget` thread has logged.
    logged: AtomicU64,
}

impl ThreadBudget {
    /// A budget named `name` (for the log).
    pub fn new(name: impl Into<String>) -> Arc<ThreadBudget> {
        Arc::new(ThreadBudget {
            name: name.into(),
            prio: AtomicI32::new(0),
            tid: AtomicI32::new(0),
            demotions: AtomicU64::new(0),
            promotions: AtomicU64::new(0),
            demoted: AtomicBool::new(false),
            demoted_at_ns: AtomicU64::new(0),
            logged: AtomicU64::new(0),
        })
    }

    /// The name given at [`ThreadBudget::new`].
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How often a thread was demoted for exceeding the budget.
    pub fn demotions(&self) -> u64 {
        self.demotions.load(Ordering::SeqCst)
    }

    /// How often a demoted thread got its priority back.
    pub fn promotions(&self) -> u64 {
        self.promotions.load(Ordering::SeqCst)
    }

    /// Demoted now (not yet promoted again).
    pub fn is_demoted(&self) -> bool {
        self.demoted.load(Ordering::SeqCst)
    }

    /// The thread id of the thread attached last (0: none yet).
    pub fn tid(&self) -> i32 {
        self.tid.load(Ordering::SeqCst)
    }
}

struct BudgetState {
    cfg: BudgetConfig,
}

static BUDGET: OnceLock<BudgetState> = OnceLock::new();
static SOFT_US: AtomicU64 = AtomicU64::new(0);
static HARD_US: AtomicU64 = AtomicU64::new(0);
static EFD: AtomicI32 = AtomicI32::new(-1);
/// Demotions of threads without a [`ThreadBudget`].
static UNATTRIBUTED: AtomicU64 = AtomicU64::new(0);
static REGISTRY: Mutex<Vec<Weak<ThreadBudget>>> = Mutex::new(Vec::new());

thread_local! {
    /// The calling thread's budget while an [`Attached`] lives. Read by the
    /// signal handler: a `const` initialiser and no destructor, so reading
    /// it never allocates or registers anything.
    static CURRENT: Cell<*const ThreadBudget> = const { Cell::new(std::ptr::null()) };
}

extern "C" fn on_sigxcpu(_: libc::c_int) {
    // Async-signal-safe only: raw syscalls, atomics, a const TLS cell.
    let saved = io::Error::last_os_error().raw_os_error();
    let _ = sys_setscheduler(libc::SCHED_OTHER, 0);
    let _ = sys_set_rttime(SOFT_US.load(Ordering::Relaxed), HARD_US.load(Ordering::Relaxed));
    let p = CURRENT.with(Cell::get);
    if p.is_null() {
        UNATTRIBUTED.fetch_add(1, Ordering::SeqCst);
    } else {
        // SAFETY: the pointer is set only while the `Attached` that holds
        // the `Arc` lives on this thread, and cleared before it is dropped.
        let b = unsafe { &*p };
        b.demoted_at_ns.store(mono_ns(), Ordering::SeqCst);
        b.demoted.store(true, Ordering::SeqCst);
        b.demotions.fetch_add(1, Ordering::SeqCst);
    }
    let efd = EFD.load(Ordering::Relaxed);
    if efd >= 0 {
        let one: u64 = 1;
        // SAFETY: write 8 bytes from a live u64 to the eventfd.
        unsafe { libc::write(efd, (&one as *const u64).cast(), 8) };
    }
    if let Some(e) = saved {
        set_errno(e);
    }
}

fn set_errno(e: i32) {
    // SAFETY: the calling thread's errno location.
    unsafe { *libc::__errno_location() = e };
}

/// Installs the budget for this process: the `SIGXCPU` handler (or
/// ignores the signal: no demotion), then `RLIMIT_RTTIME`, and starts the
/// `rt-budget` thread that logs the demotions. Before any thread goes
/// real time (the default action of `SIGXCPU` kills the process). Once per
/// process; later calls return `Ok` and change nothing.
pub fn install_budget(cfg: BudgetConfig) -> io::Result<()> {
    if BUDGET.set(BudgetState { cfg }).is_err() {
        return Ok(());
    }
    // SAFETY: plain eventfd(2); the fd lives as long as the process.
    let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC) };
    if efd < 0 {
        return Err(io::Error::last_os_error());
    }
    // An unprivileged process can't raise its hard limit: stay within it
    // (a desktop session may set one, e.g. 200 ms).
    let cur_hard = sys_get_rttime().map_or(u64::MAX, |l| l.max);
    let hard = (cfg.hard.as_micros() as u64).min(cur_hard);
    let soft = (cfg.soft.as_micros() as u64).min(hard);
    if hard < cfg.hard.as_micros() as u64 {
        tracing::info!("RLIMIT_RTTIME: the hard limit is {hard} µs already; kept");
    }
    SOFT_US.store(soft, Ordering::SeqCst);
    HARD_US.store(hard, Ordering::SeqCst);
    EFD.store(efd, Ordering::SeqCst);
    // SAFETY: a zeroed sigaction with a handler that is async-signal-safe
    // (or SIG_IGN); SA_RESTART so that a demoted thread's interrupted
    // system calls go on.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction =
            if cfg.demote { on_sigxcpu as extern "C" fn(libc::c_int) as libc::sighandler_t } else { libc::SIG_IGN };
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGXCPU, &sa, std::ptr::null_mut()) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    sys_set_rttime(SOFT_US.load(Ordering::SeqCst), HARD_US.load(Ordering::SeqCst))
        .map_err(io::Error::from_raw_os_error)?;
    std::thread::Builder::new().name("rt-budget".into()).spawn(move || log_loop(efd))?;
    tracing::info!(
        soft = ?cfg.soft, hard = ?cfg.hard, repromote_after = ?cfg.repromote_after, demote = cfg.demote,
        "real-time budget (RLIMIT_RTTIME) installed"
    );
    Ok(())
}

/// The budget installed, if any.
pub fn budget() -> Option<BudgetConfig> {
    BUDGET.get().map(|b| b.cfg)
}

/// The `rt-budget` thread: logs each demotion (never from the handler).
fn log_loop(efd: i32) {
    let mut unattributed = 0;
    loop {
        let mut v: u64 = 0;
        // SAFETY: read 8 bytes into a live u64 (blocks until a demotion).
        let n = unsafe { libc::read(efd, (&mut v as *mut u64).cast(), 8) };
        if n < 0 && errno() != libc::EINTR {
            tracing::error!("rt-budget: reading the eventfd: {}", io::Error::last_os_error());
            return;
        }
        let after = budget().map(|c| c.repromote_after).unwrap_or_default();
        for b in threads() {
            let d = b.demotions();
            let before = b.logged.swap(d, Ordering::SeqCst);
            if d > before {
                tracing::warn!(
                    thread = b.name(),
                    tid = b.tid(),
                    "exceeded its real-time budget: demoted to normal priority ({d} time(s) so far; \
                     back at real-time priority at its first wait {after:?} or more after the demotion)"
                );
            }
        }
        let u = UNATTRIBUTED.load(Ordering::SeqCst);
        if u > unattributed {
            tracing::warn!(
                "a real-time thread without a budget record exceeded its budget: demoted to normal priority for good ({u} so far)"
            );
            unattributed = u;
        }
    }
}

/// The live budgets, registered by [`attach`] while a budget is installed.
pub fn threads() -> Vec<Arc<ThreadBudget>> {
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.retain(|w| w.strong_count() > 0);
    reg.iter().filter_map(Weak::upgrade).collect()
}

/// Keeps a thread's budget attached; drop it when the thread ends (it
/// detaches the budget from the thread).
#[derive(Debug)]
pub struct Attached {
    budget: Option<Arc<ThreadBudget>>,
}

impl Attached {
    /// The thread's budget, if a budget is installed.
    pub fn budget(&self) -> Option<&Arc<ThreadBudget>> {
        self.budget.as_ref()
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if self.budget.is_some() {
            CURRENT.with(|c| c.set(std::ptr::null()));
        }
    }
}

/// Sets the calling thread's scheduling ([`set_current`]) and, if a budget
/// is installed, attaches a new [`ThreadBudget`] named `name` to it.
pub fn enter(name: &str, s: Sched) -> Attached {
    attach(&ThreadBudget::new(name), s)
}

thread_local! {
    /// The [`Attached`] of [`enter_thread`], dropped when the thread ends.
    static HELD: std::cell::RefCell<Option<Attached>> = const { std::cell::RefCell::new(None) };
}

/// [`enter`] for the rest of the calling thread's life, for a thread whose
/// start is a hook without a scope to hold the [`Attached`] in (the HAL
/// core's threads). A second call replaces the first.
pub fn enter_thread(name: &str, s: Sched) {
    let a = enter(name, s);
    HELD.with(|h| {
        // The old one (if any) detaches its record before the new one is
        // in place: attach the new one again afterwards.
        let old = h.borrow_mut().replace(a);
        drop(old);
        if let Some(b) = h.borrow().as_ref().and_then(Attached::budget) {
            CURRENT.with(|c| c.set(Arc::as_ptr(b)));
        }
    });
}

/// Like [`enter`] with a given budget record (one that outlives the
/// thread, e.g. a script's across its activations). The record counts as
/// not demoted again: the new thread starts at its priority.
pub fn attach(budget: &Arc<ThreadBudget>, s: Sched) -> Attached {
    set_current(budget.name(), s);
    if BUDGET.get().is_none() {
        return Attached { budget: None };
    }
    budget.prio.store(if let Sched::Fifo(p) = s { i32::from(p) } else { 0 }, Ordering::SeqCst);
    budget.tid.store(gettid(), Ordering::SeqCst);
    budget.demoted.store(false, Ordering::SeqCst);
    {
        let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
        reg.retain(|w| w.strong_count() > 0);
        if !reg.iter().any(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(budget))) {
            reg.push(Arc::downgrade(budget));
        }
    }
    CURRENT.with(|c| c.set(Arc::as_ptr(budget)));
    Attached { budget: Some(budget.clone()) }
}

/// Call just before the thread blocks for its next piece of work. If the
/// thread was demoted at least [`BudgetConfig::repromote_after`] ago, its
/// real-time priority is set again (the wait that follows starts its
/// counter afresh). Cheap otherwise: one thread-local read.
pub fn before_block() {
    let p = CURRENT.with(Cell::get);
    if p.is_null() {
        return;
    }
    // SAFETY: see `on_sigxcpu`.
    let b = unsafe { &*p };
    if !b.demoted.load(Ordering::SeqCst) {
        return;
    }
    let Some(cfg) = budget() else { return };
    let since = Duration::from_nanos(mono_ns().saturating_sub(b.demoted_at_ns.load(Ordering::SeqCst)));
    if since < cfg.repromote_after {
        return;
    }
    let prio = b.prio.load(Ordering::SeqCst);
    // Without permission (or with the mode off) the thread never ran real
    // time: only the record changes.
    let back = prio > 0 && mode() == Mode::On && apply(Sched::Fifo(prio as u8), b.name());
    b.demoted.store(false, Ordering::SeqCst);
    b.promotions.fetch_add(1, Ordering::SeqCst);
    if back {
        tracing::info!(thread = b.name(), "back at real-time priority {prio} ({since:?} after its demotion)");
    } else {
        tracing::info!(thread = b.name(), "demotion over ({since:?} after it); no real-time priority to return to");
    }
}

/// Sends `SIGXCPU` to thread `tid` of this process, as the kernel does at
/// the soft limit. For tests (the host runs them without real-time
/// priority, so the kernel never sends it).
pub fn signal_soft_limit(tid: i32) -> io::Result<()> {
    // SAFETY: tgkill to a thread of our own process.
    let r = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, libc::SIGXCPU) };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    /// One budget per process: every test of this binary uses this one.
    fn install() {
        install_budget(BudgetConfig { repromote_after: Duration::from_millis(300), ..BudgetConfig::default() }).unwrap();
    }

    /// The soft-limit path without privileges: the handler demotes and
    /// counts; `before_block` promotes only after the delay.
    #[test]
    fn soft_limit_demotes_and_before_block_promotes_after_the_delay() {
        install();
        let b = ThreadBudget::new("t-soft");
        let b2 = b.clone();
        let (tx, rx) = std::sync::mpsc::channel::<i32>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            let _a = attach(&b2, Sched::Fifo(10));
            tx.send(gettid()).unwrap();
            // Spin until signalled, as a looping script would.
            while !b2.is_demoted() {
                std::hint::spin_loop();
            }
            go_rx.recv().unwrap();
            before_block();
            let early = b2.is_demoted();
            std::thread::sleep(Duration::from_millis(350));
            before_block();
            (early, b2.is_demoted(), current_policy(0).unwrap().0)
        });
        let tid = rx.recv().unwrap();
        assert!(threads().iter().any(|t| t.name() == "t-soft" && t.tid() == tid));
        signal_soft_limit(tid).unwrap();
        let t0 = Instant::now();
        while b.demotions() == 0 {
            assert!(t0.elapsed() < Duration::from_secs(5), "no demotion");
            std::thread::sleep(Duration::from_millis(5));
        }
        go_tx.send(()).unwrap();
        let (early, late, policy) = h.join().unwrap();
        assert!(early, "promoted before the delay");
        assert!(!late, "not promoted after the delay");
        assert_eq!((b.demotions(), b.promotions()), (1, 1));
        assert_eq!(policy, libc::SCHED_OTHER);
        assert_eq!(budget().unwrap().soft, Duration::from_millis(20));
    }

    /// The real thing (needs real-time priority: root on the device): a
    /// `SCHED_FIFO` thread that spins is demoted by the kernel's `SIGXCPU`
    /// after its budget, and promoted again after the delay at its next
    /// wait. Run with
    /// `chibio-cq-<hash> --ignored --test-threads=1 rt::tests::kernel`.
    #[test]
    #[ignore = "needs real-time priority (root): run on the device"]
    fn kernel_demotes_a_spinning_fifo_thread() {
        init(Mode::On);
        install();
        let b = ThreadBudget::new("t-kernel");
        let b2 = b.clone();
        let h = std::thread::spawn(move || {
            let _a = attach(&b2, Sched::Fifo(10));
            let rt = current_policy(0).unwrap();
            let t0 = Instant::now();
            // 200 ms of CPU: far beyond the 20 ms budget, far below the
            // 1 s hard limit.
            while t0.elapsed() < Duration::from_millis(200) {
                std::hint::spin_loop();
            }
            let after = current_policy(0).unwrap();
            std::thread::sleep(Duration::from_millis(350));
            before_block();
            let back = current_policy(0).unwrap();
            (rt, after, back)
        });
        let (rt, after, back) = h.join().unwrap();
        assert_eq!(rt, (libc::SCHED_FIFO, 10));
        assert_eq!(after.0, libc::SCHED_OTHER);
        assert_eq!(b.demotions(), 1);
        assert_eq!(back, (libc::SCHED_FIFO, 10));
        init(Mode::Off);
    }
}
