//! Real-time priorities (docs/design.md 11.6).
//!
//! The supervisor, the HAL and the reactors run their control-path threads
//! `SCHED_FIFO`, one priority per process ([`prio`]); the datalogger, the
//! manager and every other thread run `SCHED_OTHER`. Each process sets its
//! own threads: a thread calls [`set_current`] (a script thread [`attach`])
//! with its [`Sched`] when it starts.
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
//! * **The limit** (every real-time process, [`install_budget`], through
//!   [`init_realtime`]): `RLIMIT_RTTIME`, the CPU time a thread may use at
//!   real-time priority without blocking. The kernel resets a thread's
//!   counter when it wakes as a real-time thread.
//!   - The HAL and the supervisor ([`Budget::KILL`]): soft = hard = 1 s
//!     and no `SIGXCPU` handler, so a real-time thread that runs 1 s
//!     without blocking kills the process. A spin in our own code is a
//!     bug; the crash is the tested recovery (the supervisor restarts the
//!     process).
//!   - A reactor ([`Budget::THROTTLE`]): hard 1 s (the same kill), soft
//!     50 ms with a `SIGXCPU` handler for the scripts. The handler sets
//!     the soft limit back (the kernel raised it by 1 s) and, on a script
//!     thread ([`attach`]), sets the thread's "over budget" flag. The
//!     script's progress callback, between two Rhai operations and so
//!     outside every lock, calls [`throttle_point`]: it clears the flag and
//!     sleeps [`THROTTLE_PAUSE`]. The thread stays `SCHED_FIFO` and wakes
//!     with a fresh counter, so a script stuck in a loop gets about 5 % of
//!     the CPU. A non-script thread runs on into the hard limit.
//! * **User code** runs either in a script thread (real time, throttled)
//!   or in a reactor's `lifecycle` lane, which runs at normal priority
//!   (compiling and loading scripts, activation checks): the one exception
//!   to one priority per process. Every other real-time thread runs our
//!   own code.

use std::cell::Cell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};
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

/// The stack's priorities (design.md 11.6), one per process: every
/// real-time thread of a process runs at its process's priority. All below
/// the kernel's interrupt threads (50, the I2C controller's among them);
/// the HAL above the supervisor above the reactors, so a reactor can't
/// starve the HAL or the supervisor's monitoring. Within a process the
/// threads share one priority: `SCHED_FIFO` lets a thread that runs keep
/// the CPU until it blocks, which our threads do after short pieces of
/// work, and a script thread after at most its soft limit (50 ms,
/// [`Budget::THROTTLE`]); no thread of a process needs to preempt another
/// of the same process within that. Not listed: normal priority
/// (`SCHED_OTHER`, nice 0) — the log writer, the parent-pipe watcher, the
/// supervisor's `api` lane, `sup-publish` and `sup-time`, a reactor's
/// `lifecycle` lane, and the whole datalogger and manager.
pub mod prio {
    use super::Sched;
    /// The HAL: `hal-safety`, `hal-watchdog`, `hal-exec-<slot>`,
    /// `hal-maint`, `cq-dispatch`, `cq-dispatch-ext` and the main thread
    /// (its shutdown: all-off).
    pub const HAL: Sched = Sched::Fifo(40);
    /// The supervisor: `cq-dispatch`, `cq-dispatch-ext` and the monitoring
    /// threads (`sup-hal`, `sup-datalogger`, `sup-manager`, `sup-scan`,
    /// `sup-presence`, `sup-r<n>-<device>`).
    pub const SUPERVISOR: Sched = Sched::Fifo(35);
    /// A reactor: `cq-dispatch`, `cq-dispatch-ext`, `adapters`,
    /// `coordinator`, the lanes but `lifecycle`, `script-completions`,
    /// `script-monitor`, `measure:<script>`, `shutdown`, `release` and the scripts' `script:<name>` threads.
    pub const REACTOR: Sched = Sched::Fifo(30);
    /// The supervisor's starvation canary (`sup-canary`): just below the
    /// lowest priority above, so it runs only when no real-time thread of
    /// the stack, or above it, wants the CPU (design.md 11.7). A new
    /// priority below [`REACTOR`] moves it below that one.
    pub const CANARY: Sched = Sched::Fifo(29);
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
/// `CHIBIO_RT` ([`mode_from_env`]) and, if it is on, the limit
/// ([`install_budget`]: [`Budget::KILL`] for the HAL and the supervisor,
/// [`Budget::THROTTLE`] for a reactor). If it can't be installed the
/// process runs without real-time priorities (logged): a thread spinning
/// at real-time priority would hold the only core. Returns the mode in
/// force.
pub fn init_realtime(budget: Budget) -> Mode {
    let mode = mode_from_env();
    init(mode);
    if mode == Mode::On {
        if let Err(e) = install_budget(budget) {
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
// The limit

/// The `RLIMIT_RTTIME` setting of a real-time process (design.md 11.6).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Budget {
    /// The soft limit: `SIGXCPU`.
    pub soft: Duration,
    /// The hard limit: the kernel kills the process (`SIGKILL`).
    pub hard: Duration,
    /// `true`: the throttle handler for `SIGXCPU` (a reactor); `false`:
    /// the default action, which kills the process.
    pub throttle: bool,
}

impl Budget {
    /// The HAL and the supervisor: a real-time thread that runs 1 s
    /// without blocking kills the process.
    pub const KILL: Budget = Budget { soft: Duration::from_secs(1), hard: Duration::from_secs(1), throttle: false };
    /// A reactor: a script thread that runs 50 ms without blocking is
    /// paused ([`throttle_point`]); any real-time thread that runs 1 s
    /// without blocking kills the process.
    pub const THROTTLE: Budget =
        Budget { soft: Duration::from_millis(50), hard: Duration::from_secs(1), throttle: true };
}

/// How long a script thread over its budget sleeps ([`throttle_point`]).
pub const THROTTLE_PAUSE: Duration = Duration::from_secs(1);

static BUDGET: OnceLock<Budget> = OnceLock::new();
static SOFT_US: AtomicU64 = AtomicU64::new(0);
static HARD_US: AtomicU64 = AtomicU64::new(0);

/// A script's throttle record, across its threads (one at a time): the
/// flag the `SIGXCPU` handler sets and the count of pauses.
#[derive(Debug)]
pub struct Throttle {
    name: String,
    tid: AtomicI32,
    over: AtomicBool,
    throttles: AtomicU64,
}

impl Throttle {
    /// A record named `name` (for the log).
    pub fn new(name: impl Into<String>) -> Arc<Throttle> {
        Arc::new(Throttle {
            name: name.into(),
            tid: AtomicI32::new(0),
            over: AtomicBool::new(false),
            throttles: AtomicU64::new(0),
        })
    }

    /// The name given at [`Throttle::new`].
    pub fn name(&self) -> &str {
        &self.name
    }

    /// How often a thread was paused for exceeding the soft limit.
    pub fn throttles(&self) -> u64 {
        self.throttles.load(Ordering::SeqCst)
    }

    /// The thread id of the thread attached last (0: none yet).
    pub fn tid(&self) -> i32 {
        self.tid.load(Ordering::SeqCst)
    }
}

thread_local! {
    /// The calling thread's throttle record while an [`Attached`] lives.
    /// Read by the signal handler: a `const` initialiser and no destructor,
    /// so reading it never allocates or registers anything.
    static CURRENT: Cell<*const Throttle> = const { Cell::new(std::ptr::null()) };
}

extern "C" fn on_sigxcpu(_: libc::c_int) {
    // Async-signal-safe only: raw syscalls, atomics, a const TLS cell.
    let saved = io::Error::last_os_error().raw_os_error();
    let _ = sys_set_rttime(SOFT_US.load(Ordering::Relaxed), HARD_US.load(Ordering::Relaxed));
    let p = CURRENT.with(Cell::get);
    if !p.is_null() {
        // SAFETY: the pointer is set only while the `Attached` that holds
        // the `Arc` lives on this thread, and cleared before it is dropped.
        unsafe { &*p }.over.store(true, Ordering::SeqCst);
    }
    if let Some(e) = saved {
        set_errno(e);
    }
}

fn set_errno(e: i32) {
    // SAFETY: the calling thread's errno location.
    unsafe { *libc::__errno_location() = e };
}

/// Installs the limit for this process: the `SIGXCPU` disposition (the
/// throttle handler, or the default action, which kills), then
/// `RLIMIT_RTTIME`. Before any thread goes real time. Once per process;
/// later calls return `Ok` and change nothing.
pub fn install_budget(b: Budget) -> io::Result<()> {
    if BUDGET.set(b).is_err() {
        return Ok(());
    }
    // An unprivileged process can't raise its hard limit: stay within it
    // (a desktop session may set one, e.g. 200 ms).
    let cur_hard = sys_get_rttime().map_or(u64::MAX, |l| l.max);
    let hard = (b.hard.as_micros() as u64).min(cur_hard);
    let soft = (b.soft.as_micros() as u64).min(hard);
    if hard < b.hard.as_micros() as u64 {
        tracing::info!("RLIMIT_RTTIME: the hard limit is {hard} µs already; kept");
    }
    SOFT_US.store(soft, Ordering::SeqCst);
    HARD_US.store(hard, Ordering::SeqCst);
    // SAFETY: a zeroed sigaction with a handler that is async-signal-safe
    // (or SIG_DFL); SA_RESTART so that interrupted system calls go on.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction =
            if b.throttle { on_sigxcpu as extern "C" fn(libc::c_int) as libc::sighandler_t } else { libc::SIG_DFL };
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        if libc::sigaction(libc::SIGXCPU, &sa, std::ptr::null_mut()) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    sys_set_rttime(soft, hard).map_err(io::Error::from_raw_os_error)?;
    tracing::info!(soft = ?b.soft, hard = ?b.hard, throttle = b.throttle, "real-time limit (RLIMIT_RTTIME) installed");
    Ok(())
}

/// The limit installed, if any.
pub fn budget() -> Option<Budget> {
    BUDGET.get().copied()
}

/// Keeps a script thread's throttle record attached; drop it when the
/// thread ends (it detaches the record from the thread).
#[derive(Debug)]
pub struct Attached {
    _throttle: Arc<Throttle>,
}

impl Drop for Attached {
    fn drop(&mut self) {
        CURRENT.with(|c| c.set(std::ptr::null()));
    }
}

/// A script thread: sets the calling thread's scheduling ([`set_current`])
/// and attaches `throttle` to it, so that the `SIGXCPU` handler flags it
/// and [`throttle_point`] pauses it.
pub fn attach(throttle: &Arc<Throttle>, s: Sched) -> Attached {
    set_current(throttle.name(), s);
    throttle.tid.store(gettid(), Ordering::SeqCst);
    throttle.over.store(false, Ordering::SeqCst);
    CURRENT.with(|c| c.set(Arc::as_ptr(throttle)));
    Attached { _throttle: throttle.clone() }
}

/// Call where the calling thread holds no lock (a script's progress
/// callback, between two Rhai operations). If its thread was flagged over
/// budget, clears the flag, sleeps [`THROTTLE_PAUSE`] and counts it;
/// returns the count so far. Cheap otherwise: a thread-local read and an
/// atomic load.
pub fn throttle_point() -> Option<u64> {
    let p = CURRENT.with(Cell::get);
    if p.is_null() {
        return None;
    }
    // SAFETY: see `on_sigxcpu`.
    let t = unsafe { &*p };
    if !t.over.load(Ordering::Relaxed) || !t.over.swap(false, Ordering::SeqCst) {
        return None;
    }
    std::thread::sleep(THROTTLE_PAUSE);
    Some(t.throttles.fetch_add(1, Ordering::SeqCst) + 1)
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
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    use std::time::Instant;

    use super::*;

    /// One limit per process: every host test of this binary uses this one.
    fn install() {
        install_budget(Budget::THROTTLE).unwrap();
    }

    /// The soft-limit path without privileges: the handler flags the
    /// attached thread and sets the soft limit back; `throttle_point`
    /// pauses it once and counts. A thread without a record is left alone.
    #[test]
    fn soft_limit_flags_a_script_thread_and_throttle_point_pauses_it() {
        install();
        let t = Throttle::new("t-soft");
        let t2 = t.clone();
        let (tx, rx) = std::sync::mpsc::channel::<i32>();
        let h = std::thread::spawn(move || {
            let _a = attach(&t2, Sched::Fifo(10));
            tx.send(gettid()).unwrap();
            // Spin until flagged, as a looping script would.
            while !t2.over.load(Ordering::SeqCst) {
                std::hint::spin_loop();
            }
            let t0 = Instant::now();
            let n = throttle_point();
            let slept = t0.elapsed();
            (n, slept, throttle_point())
        });
        let tid = rx.recv().unwrap();
        assert_eq!(t.tid(), tid);
        signal_soft_limit(tid).unwrap();
        let (n, slept, again) = h.join().unwrap();
        assert_eq!(n, Some(1));
        assert!(slept >= THROTTLE_PAUSE, "slept {slept:?}");
        assert_eq!(again, None, "the flag is cleared");
        assert_eq!(t.throttles(), 1);
        assert_eq!(sys_get_rttime().unwrap().cur, SOFT_US.load(Ordering::SeqCst));

        // Not attached: the handler only sets the limit back.
        let (tx, rx) = std::sync::mpsc::channel::<i32>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let h = std::thread::spawn(move || {
            tx.send(gettid()).unwrap();
            go_rx.recv().unwrap();
            throttle_point()
        });
        signal_soft_limit(rx.recv().unwrap()).unwrap();
        go_tx.send(()).unwrap();
        assert_eq!(h.join().unwrap(), None);
        assert_eq!(budget(), Some(Budget::THROTTLE));
    }

    // -----------------------------------------------------------------
    // On the device (root). Run with
    // `chibio-cq-<hash> --ignored --test-threads=1 --nocapture rt::tests::kernel`.

    const CHILD: &str = "CHIBIO_RT_TEST_CHILD";

    fn mono() -> Duration {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime into a live timespec.
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
        Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
    }

    /// The child's part: the limit `b`, then a thread at `SCHED_FIFO` 30
    /// (no throttle record: not a script thread) that spins for ever.
    /// Prints when it starts spinning.
    fn spin_child(b: Budget) -> ! {
        init(Mode::On);
        install_budget(b).unwrap();
        let h = std::thread::spawn(|| {
            set_current("spin", prio::REACTOR);
            let (pol, p) = current_policy(0).unwrap();
            println!("spinning {} {pol} {p}", mono().as_nanos());
            if pol != libc::SCHED_FIFO {
                std::process::exit(1); // no permission: nothing to kill
            }
            loop {
                std::hint::spin_loop();
            }
        });
        let _ = h.join();
        std::process::exit(0)
    }

    /// The parent's part: re-runs test `name` of this binary as a child
    /// with `CHIBIO_RT_TEST_CHILD=1`; returns how long the child's thread
    /// spun until the child died, and its exit status.
    fn run_spin_child(name: &str) -> (Duration, std::process::ExitStatus) {
        let mut c = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--ignored", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(c.stdout.take().unwrap());
        let mut start = None;
        for line in out.lines() {
            let line = line.unwrap();
            // (After the harness's "test … ... " on the same line.)
            if let Some(rest) = line.split_once("spinning ").map(|(_, r)| r) {
                let f: Vec<u64> = rest.split(' ').map(|x| x.parse().unwrap()).collect();
                assert_eq!((f[1] as i32, f[2] as i32), (libc::SCHED_FIFO, 30), "needs real-time priority (root)");
                start = Some(Duration::from_nanos(f[0]));
            }
        }
        let st = c.wait().unwrap();
        let spun = mono() - start.expect("the child never spun");
        (spun, st)
    }

    /// The HAL's and the supervisor's limit: a spinning `SCHED_FIFO`
    /// thread kills its process after about 1 s.
    #[test]
    #[ignore = "needs real-time priority (root): run on the device"]
    fn kernel_kills_a_spinning_fifo_thread_under_the_kill_budget() {
        if std::env::var_os(CHILD).is_some() {
            spin_child(Budget::KILL);
        }
        let (spun, st) = run_spin_child("rt::tests::kernel_kills_a_spinning_fifo_thread_under_the_kill_budget");
        eprintln!("KILL budget: the child died after {spun:?} of spinning, {st:?}");
        assert!(matches!(st.signal(), Some(libc::SIGKILL | libc::SIGXCPU)), "{st:?}");
        assert!(spun >= Duration::from_millis(900) && spun < Duration::from_secs(3), "{spun:?}");
    }

    /// A reactor's limit: a spinning `SCHED_FIFO` thread that is not a
    /// script thread isn't throttled; the hard limit kills its process
    /// after about 1 s.
    #[test]
    #[ignore = "needs real-time priority (root): run on the device"]
    fn kernel_kills_a_spinning_non_script_fifo_thread_under_the_throttle_budget() {
        if std::env::var_os(CHILD).is_some() {
            spin_child(Budget::THROTTLE);
        }
        let (spun, st) =
            run_spin_child("rt::tests::kernel_kills_a_spinning_non_script_fifo_thread_under_the_throttle_budget");
        eprintln!("THROTTLE budget, non-script thread: the child died after {spun:?} of spinning, {st:?}");
        assert_eq!(st.signal(), Some(libc::SIGKILL), "{st:?}");
        assert!(spun >= Duration::from_millis(900) && spun < Duration::from_secs(3), "{spun:?}");
    }
}
