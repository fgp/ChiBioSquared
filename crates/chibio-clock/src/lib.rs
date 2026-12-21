//! Time for Chi.Bio OS: the [`Clock`] trait and its two implementations.
//!
//! Every component reads time and blocks through a [`Clock`] (docs/design.md,
//! "Time"), never through `std::time`/`std::thread::sleep` directly:
//!
//! * [`SystemClock`] is the real clock: `CLOCK_BOOTTIME` for intervals and
//!   scheduling, `CLOCK_REALTIME` for wall timestamps, and
//!   [`Clock::set_system_time`] (via `clock_settime`) for a user-confirmed time.
//! * [`VirtualClock`] is a deterministic, simulated clock for tests and the
//!   simulator. Time advances only when told to, or — in auto-advance mode —
//!   when every registered participant thread is blocked in a clock wait
//!   (see docs/design.md, "Time").
//!
//! # Two kinds of time
//! * [`MonoTime`] — monotonic time (`CLOCK_BOOTTIME`, never
//!   `CLOCK_MONOTONIC`) since an arbitrary origin of the clock
//!   instance. Never jumps; unaffected by `set_system_time`. Use it for
//!   deadlines, TTLs, lease expiry, `dt`, and elapsed experiment time.
//! * [`EpochMs`] — wall-clock time, milliseconds since the Unix epoch (UTC).
//!   May jump (NTP, user confirmation). Use it only for timestamps in data
//!   and on-disk metadata.
//!
//! # Interruptible waits
//! Blocking calls that must be stoppable (script `sleep`, waiting for the next
//! event, executor queues on virtual time) wait through
//! [`Clock::wait_until`] with a [`Signal`]. Raising the signal ends the wait at
//! once. On a [`VirtualClock`] this is also what keeps the "all participants
//! blocked" accounting exact: a participant woken by a signal is marked
//! running by the raiser, atomically, so time cannot advance in between.
//!
//! # Thread-safety
//! All types are `Send + Sync`; a clock is shared as `Arc<dyn Clock>`.

use std::fmt;
use std::ops::{Add, Sub};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::ThreadId;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Time values
// ---------------------------------------------------------------------------

/// Wall-clock time: milliseconds since 1970-01-01T00:00:00Z.
///
/// Serialised as a bare integer (e.g. `1765180800123`), which is the format of
/// `t_wall` in data records (docs/design.md, "Records"). Wall time is *untrusted* until the
/// supervisor reports the clock as `Synced` or `UserConfirmed`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EpochMs(pub i64);

impl EpochMs {
    /// Converts a [`SystemTime`]. Times before the epoch become negative.
    pub fn from_system_time(t: SystemTime) -> Self {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => EpochMs(d.as_millis() as i64),
            Err(e) => EpochMs(-(e.duration().as_millis() as i64)),
        }
    }

    /// The signed difference `self - earlier` in seconds.
    pub fn seconds_since(self, earlier: EpochMs) -> f64 {
        (self.0 - earlier.0) as f64 / 1000.0
    }

    /// `self + d` (saturating).
    pub fn plus(self, d: Duration) -> Self {
        EpochMs(self.0.saturating_add(d.as_millis() as i64))
    }
}

impl fmt::Display for EpochMs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}ms", self.0)
    }
}

/// A point in monotonic time: nanoseconds since the origin of the clock that
/// produced it.
///
/// Values from different clock instances must not be compared. (All
/// [`SystemClock`]s in a process share one origin, so they are comparable with
/// each other.) Not serialisable on purpose: monotonic time means nothing in
/// another process or after a restart; persist experiment time (`t_exp`,
/// seconds) or wall time instead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonoTime {
    nanos: u64,
}

impl MonoTime {
    /// The clock origin.
    pub const ZERO: MonoTime = MonoTime { nanos: 0 };

    /// Constructs a time from nanoseconds since the clock origin.
    pub const fn from_nanos(nanos: u64) -> Self {
        MonoTime { nanos }
    }

    /// Nanoseconds since the clock origin.
    pub const fn as_nanos(self) -> u64 {
        self.nanos
    }

    /// Time since the origin as a [`Duration`].
    pub const fn since_origin(self) -> Duration {
        Duration::from_nanos(self.nanos)
    }

    /// `self - earlier`, or zero if `earlier` is later.
    pub fn saturating_duration_since(self, earlier: MonoTime) -> Duration {
        Duration::from_nanos(self.nanos.saturating_sub(earlier.nanos))
    }

    /// `self + d`, saturating at the maximum representable time.
    pub fn saturating_add(self, d: Duration) -> MonoTime {
        MonoTime { nanos: self.nanos.saturating_add(d.as_nanos().min(u64::MAX as u128) as u64) }
    }
}

impl Add<Duration> for MonoTime {
    type Output = MonoTime;
    fn add(self, d: Duration) -> MonoTime {
        self.saturating_add(d)
    }
}

impl Sub<MonoTime> for MonoTime {
    type Output = Duration;
    /// Saturating difference (never panics).
    fn sub(self, earlier: MonoTime) -> Duration {
        self.saturating_duration_since(earlier)
    }
}

// ---------------------------------------------------------------------------
// Signal
// ---------------------------------------------------------------------------

/// A level-triggered wake-up flag that can interrupt a [`Clock::wait_until`].
///
/// * [`raise`](Signal::raise) sets the flag and wakes every thread currently
///   waiting on it (through any clock).
/// * The flag stays set until [`clear`](Signal::clear) or
///   [`take`](Signal::take); a wait that starts while it is set returns
///   immediately.
/// * Cloning gives another handle to the same flag.
///
/// Typical uses: a script's stop flag, "new event queued" for a script thread,
/// "request queued" for an executor running on virtual time.
#[derive(Clone, Default)]
pub struct Signal {
    inner: Arc<SignalInner>,
}

#[derive(Default)]
struct SignalInner {
    state: Mutex<SignalState>,
    cv: Condvar,
}

#[derive(Default)]
struct SignalState {
    raised: bool,
    next_key: u64,
    wakers: Vec<(u64, Arc<dyn Fn() + Send + Sync>)>,
}

/// Registration handle returned by [`Signal::add_waker`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WakerKey(u64);

impl Signal {
    /// A new, lowered signal.
    pub fn new() -> Self {
        Self::default()
    }

    /// Raises the flag and wakes all current waiters. Idempotent.
    ///
    /// Never blocks for long and never holds the signal's lock while calling
    /// clock wakers (lock order: clock → signal only).
    pub fn raise(&self) {
        let wakers: Vec<_> = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.raised = true;
            st.wakers.iter().map(|(_, w)| w.clone()).collect()
        };
        self.inner.cv.notify_all();
        for w in wakers {
            w();
        }
    }

    /// Whether the flag is set.
    pub fn is_raised(&self) -> bool {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).raised
    }

    /// Lowers the flag.
    pub fn clear(&self) {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).raised = false;
    }

    /// Returns whether the flag was set, and lowers it.
    pub fn take(&self) -> bool {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut st.raised, false)
    }

    /// For clock implementations: registers `waker`, to be called (without
    /// the signal lock held) on every future `raise`, and atomically returns
    /// whether the signal is already raised.
    #[doc(hidden)]
    pub fn add_waker(&self, waker: Arc<dyn Fn() + Send + Sync>) -> (WakerKey, bool) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let key = st.next_key;
        st.next_key += 1;
        st.wakers.push((key, waker));
        (WakerKey(key), st.raised)
    }

    /// For clock implementations: removes a waker added by
    /// [`add_waker`](Signal::add_waker).
    #[doc(hidden)]
    pub fn remove_waker(&self, key: WakerKey) {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.wakers.retain(|(k, _)| *k != key.0);
    }

    /// Blocks on the real (OS) clock until the signal is raised or `deadline`
    /// (an [`Instant`]) passes. Used by [`SystemClock`].
    fn wait_real(&self, deadline: Option<Instant>) -> WaitOutcome {
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.raised {
                return WaitOutcome::Signalled;
            }
            match deadline {
                None => st = self.inner.cv.wait(st).unwrap_or_else(|e| e.into_inner()),
                Some(d) => {
                    let now = Instant::now();
                    if now >= d {
                        return WaitOutcome::DeadlineReached;
                    }
                    st = self.inner.cv.wait_timeout(st, d - now).unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        }
    }
}

impl fmt::Debug for Signal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signal").field("raised", &self.is_raised()).finish()
    }
}

// ---------------------------------------------------------------------------
// Clock trait
// ---------------------------------------------------------------------------

/// Why a [`Clock::wait_until`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// The deadline was reached (or had already passed).
    DeadlineReached,
    /// The signal was (or already had been) raised. Takes precedence when both
    /// hold.
    Signalled,
}

/// Errors from [`Clock::set_system_time`].
#[derive(Debug, thiserror::Error)]
pub enum ClockError {
    /// The OS refused (`EPERM`: missing `CAP_SYS_TIME`, `EINVAL`, …).
    #[error("setting the system clock failed: {0}")]
    Os(#[from] std::io::Error),
    /// The requested time is implausible (before 2020-01-01 or after 2100).
    #[error("implausible wall time {0}")]
    Implausible(EpochMs),
}

/// Earliest wall time [`Clock::set_system_time`] accepts: 2020-01-01T00:00:00Z.
pub const MIN_PLAUSIBLE_WALL: EpochMs = EpochMs(1_577_836_800_000);
/// Latest wall time [`Clock::set_system_time`] accepts: 2100-01-01T00:00:00Z.
pub const MAX_PLAUSIBLE_WALL: EpochMs = EpochMs(4_102_444_800_000);

/// The source of time for every component.
///
/// Implementations: [`SystemClock`] (real) and [`VirtualClock`] (tests,
/// simulator). Shared as `Arc<dyn Clock>`; all methods take `&self` and are
/// safe to call from any thread.
pub trait Clock: Send + Sync + fmt::Debug + 'static {
    /// Current monotonic time. Never decreases.
    fn now(&self) -> MonoTime;

    /// Current wall time (may jump; untrusted until confirmed).
    fn wall(&self) -> EpochMs;

    /// Time since the boot in nanoseconds, which every process of one boot
    /// reads alike: the raw `CLOCK_BOOTTIME` on [`SystemClock`] (whose
    /// [`now`](Self::now) counts from the process's start), the simulated
    /// time since the last [`VirtualClock::reboot`] on [`VirtualClock`].
    /// Experiment time is this plus the offset of the experiment's current
    /// boot (docs/design.md, "Experiment time").
    fn boot_ns(&self) -> i64 {
        self.now().as_nanos().min(i64::MAX as u64) as i64
    }

    /// Names the boot that [`boot_ns`](Self::boot_ns) counts from: the
    /// kernel's boot ID on [`SystemClock`], one of its own per boot on
    /// [`VirtualClock`].
    fn boot_id(&self) -> String;

    /// Blocks the calling thread until `deadline` is reached or `signal` is
    /// raised, whichever comes first.
    ///
    /// * `deadline = None` waits for the signal only.
    /// * `signal = None` is a plain sleep.
    /// * With neither, returns `DeadlineReached` immediately (and is a bug in
    ///   the caller; debug builds may panic).
    /// * A deadline in the past, or an already-raised signal, returns at once.
    /// * Spurious early returns do not happen: the outcome is accurate.
    /// * The signal is **not** cleared; call [`Signal::take`] if needed.
    ///
    /// On a [`VirtualClock`], this is the only blocking primitive that counts
    /// as "blocked" for auto-advance.
    fn wait_until(&self, deadline: Option<MonoTime>, signal: Option<&Signal>) -> WaitOutcome;

    /// [`wait_until`](Self::wait_until) that also returns when one of `fds`
    /// is ready for `events` (`poll(2)` flags such as `POLLIN`,
    /// `POLLRDHUP`; docs/datasink.md 3: the adapters thread waits for its
    /// timers, its wake signal, the HAL's answer and the datalogger's
    /// hang-up in one wait). The outcome is `Signalled` for a ready fd too;
    /// the caller checks what happened.
    ///
    /// Only [`SystemClock`] watches the fds. Other clocks ignore them (a
    /// virtual-time test sees a ready fd at the caller's next wake-up).
    fn wait_fds(&self, deadline: Option<MonoTime>, signal: Option<&Signal>, _fds: &[(std::os::fd::RawFd, i16)]) -> WaitOutcome {
        self.wait_until(deadline, signal)
    }

    /// Sleeps for `d` (uninterruptible). Equivalent to
    /// `wait_until(Some(now + d), None)`.
    fn sleep(&self, d: Duration) {
        let deadline = self.now() + d;
        self.wait_until(Some(deadline), None);
    }

    /// Sets the wall clock (`CLOCK_REALTIME`) to `wall`.
    ///
    /// Monotonic time is unaffected. On [`SystemClock`] this calls
    /// `clock_settime` and needs `CAP_SYS_TIME` (the supervisor runs as root);
    /// it does not touch `systemd-timesyncd`. Rejects times outside
    /// [`MIN_PLAUSIBLE_WALL`]..[`MAX_PLAUSIBLE_WALL`]. On [`VirtualClock`] it
    /// just shifts the simulated wall time.
    fn set_system_time(&self, wall: EpochMs) -> Result<(), ClockError>;

    /// Registers the **current thread** as a virtual-time participant for as
    /// long as the returned guard lives (see [`VirtualClock`]). Generic code
    /// (script threads, HAL-core executors) calls this unconditionally at
    /// thread start; on [`SystemClock`] it is a no-op.
    fn participant(&self, name: &str) -> Participant {
        let _ = name;
        Participant::none()
    }

    /// Takes a guard that prevents virtual time from auto-advancing while it
    /// lives (see [`VirtualClock`]). No-op on [`SystemClock`].
    fn hold(&self) -> Hold {
        Hold::none()
    }
}

/// Registration of the current thread as a virtual-time participant
/// ([`Clock::participant`]). Deregisters on drop. Not `Send`: it belongs to
/// the thread that created it.
pub struct Participant {
    _guard: Option<Box<dyn std::any::Any>>,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Participant {
    /// A no-op registration (real clocks).
    pub fn none() -> Self {
        Participant { _guard: None, _not_send: std::marker::PhantomData }
    }

    /// For clock implementations: wraps a guard whose `Drop` deregisters.
    #[doc(hidden)]
    pub fn from_guard(guard: Box<dyn std::any::Any>) -> Self {
        Participant { _guard: Some(guard), _not_send: std::marker::PhantomData }
    }
}

impl fmt::Debug for Participant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Participant").field("virtual", &self._guard.is_some()).finish()
    }
}

/// Prevents virtual-time auto-advance while alive ([`Clock::hold`]). `Send`,
/// so it can travel with a request to another thread and be dropped there
/// when the work is done.
pub struct Hold {
    _guard: Option<Box<dyn std::any::Any + Send>>,
}

impl Hold {
    /// A no-op hold (real clocks).
    pub fn none() -> Self {
        Hold { _guard: None }
    }

    /// For clock implementations: wraps a guard whose `Drop` releases.
    #[doc(hidden)]
    pub fn from_guard(guard: Box<dyn std::any::Any + Send>) -> Self {
        Hold { _guard: Some(guard) }
    }
}

impl fmt::Debug for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hold").field("virtual", &self._guard.is_some()).finish()
    }
}

// ---------------------------------------------------------------------------
// SystemClock
// ---------------------------------------------------------------------------

/// Raw `CLOCK_BOOTTIME` in nanoseconds: never reset within a boot, counts
/// a suspend too, and runs at the NTP-slewed rate like `CLOCK_REALTIME`.
pub fn boottime_ns() -> i64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: clock_gettime into a live timespec.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
    assert_eq!(rc, 0, "clock_gettime(CLOCK_BOOTTIME) failed");
    #[allow(clippy::unnecessary_cast)] // `time_t`/`c_long` are 32 bits on armv7
    let ns = ts.tv_sec as i64 * 1_000_000_000 + ts.tv_nsec as i64;
    ns
}

fn process_origin() -> i64 {
    static ORIGIN: OnceLock<i64> = OnceLock::new();
    *ORIGIN.get_or_init(boottime_ns)
}

/// The real clock: `CLOCK_BOOTTIME` and `CLOCK_REALTIME`.
///
/// All instances share one process-wide origin (`now()` counts from it);
/// [`Clock::boot_ns`] is the raw `CLOCK_BOOTTIME`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    /// A shareable handle.
    pub fn shared() -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }

    /// The `Instant` at which `t` is reached (the waits of the standard
    /// library are relative, so only the time remaining matters).
    fn instant_of(&self, t: MonoTime) -> Instant {
        Instant::now() + t.saturating_duration_since(self.now())
    }
}

/// The kernel's boot ID (`/proc/sys/kernel/random/boot_id`), read once;
/// empty if it can't be read. Boot times ([`Clock::boot_ns`]) are
/// comparable between processes only within one boot.
pub fn boot_id() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map(|s| s.trim().to_string()).unwrap_or_default()
    })
}

impl Clock for SystemClock {
    fn now(&self) -> MonoTime {
        MonoTime::from_nanos(u64::try_from(boottime_ns() - process_origin()).unwrap_or(0))
    }

    fn wall(&self) -> EpochMs {
        EpochMs::from_system_time(SystemTime::now())
    }

    fn boot_ns(&self) -> i64 {
        boottime_ns()
    }

    fn boot_id(&self) -> String {
        boot_id().to_string()
    }

    fn wait_until(&self, deadline: Option<MonoTime>, signal: Option<&Signal>) -> WaitOutcome {
        let deadline_i = deadline.map(|t| self.instant_of(t));
        match signal {
            Some(s) => s.wait_real(deadline_i),
            None => {
                let Some(d) = deadline_i else {
                    debug_assert!(false, "wait_until without deadline and signal");
                    return WaitOutcome::DeadlineReached;
                };
                loop {
                    let now = Instant::now();
                    if now >= d {
                        return WaitOutcome::DeadlineReached;
                    }
                    std::thread::sleep(d - now);
                }
            }
        }
    }

    fn wait_fds(&self, deadline: Option<MonoTime>, signal: Option<&Signal>, fds: &[(std::os::fd::RawFd, i16)]) -> WaitOutcome {
        if fds.is_empty() {
            return self.wait_until(deadline, signal);
        }
        // The signal wakes the poll through an eventfd of this wait.
        // SAFETY: plain eventfd(2); the fd is closed below.
        let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if efd < 0 {
            // (No fd left: the fds are not watched this time.)
            return self.wait_until(deadline.or_else(|| Some(self.now() + Duration::from_millis(100))), signal);
        }
        let reg = signal.map(|s| {
            let w: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let one: u64 = 1;
                // SAFETY: writes 8 bytes to the eventfd, which outlives the
                // registration (removed before the close below).
                unsafe { libc::write(efd, (&one as *const u64).cast(), 8) };
            });
            s.add_waker(w)
        });
        let outcome = if reg.is_some_and(|(_, raised)| raised) {
            WaitOutcome::Signalled
        } else {
            let mut set: Vec<libc::pollfd> = fds.iter().map(|&(fd, events)| libc::pollfd { fd, events, revents: 0 }).collect();
            set.push(libc::pollfd { fd: efd, events: libc::POLLIN, revents: 0 });
            loop {
                let timeout = match deadline {
                    None => -1,
                    Some(d) => {
                        let left = d.saturating_duration_since(self.now());
                        if left.is_zero() {
                            break WaitOutcome::DeadlineReached;
                        }
                        // Rounded up, so a wake-up is never early.
                        (left.as_micros().div_ceil(1000)).min(i32::MAX as u128) as i32
                    }
                };
                // SAFETY: valid pollfds for the call's duration.
                let n = unsafe { libc::poll(set.as_mut_ptr(), set.len() as libc::nfds_t, timeout) };
                if n > 0 {
                    break WaitOutcome::Signalled;
                }
                if n < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break WaitOutcome::Signalled;
                }
            }
        };
        if let (Some(s), Some((key, _))) = (signal, reg) {
            s.remove_waker(key);
        }
        // SAFETY: our own eventfd, no longer used.
        unsafe { libc::close(efd) };
        outcome
    }

    fn set_system_time(&self, wall: EpochMs) -> Result<(), ClockError> {
        if wall < MIN_PLAUSIBLE_WALL || wall > MAX_PLAUSIBLE_WALL {
            return Err(ClockError::Implausible(wall));
        }
        let ts = libc::timespec {
            tv_sec: (wall.0.div_euclid(1000)) as libc::time_t,
            tv_nsec: (wall.0.rem_euclid(1000) * 1_000_000) as libc::c_long,
        };
        // SAFETY: plain syscall with a valid, initialised timespec.
        let rc = unsafe { libc::clock_settime(libc::CLOCK_REALTIME, &ts) };
        if rc == 0 { Ok(()) } else { Err(ClockError::Os(std::io::Error::last_os_error())) }
    }
}

// ---------------------------------------------------------------------------
// VirtualClock
// ---------------------------------------------------------------------------

/// A deterministic simulated clock.
///
/// # Time model
/// * Monotonic time starts at [`MonoTime::ZERO`]; wall time starts at the
///   `start_wall` given to [`VirtualClock::new`] and moves in lock-step
///   (plus any shift from `set_system_time`).
/// * Time only moves through [`advance`](VirtualClock::advance) /
///   [`advance_to`](VirtualClock::advance_to), or through auto-advance.
/// * Waiters whose deadline is reached are woken in deadline order; waiters
///   with equal deadlines are woken in the order they started waiting.
///
/// # Auto-advance ("advance when all participants are blocked")
/// With [`set_auto_advance(true)`](VirtualClock::set_auto_advance), the clock
/// jumps to the earliest pending deadline as soon as **all** of these hold:
/// 1. at least one [`Participant`] is registered;
/// 2. every registered participant thread is inside
///    [`Clock::wait_until`] on this clock (that is "blocked");
/// 3. no [`Hold`] is alive;
/// 4. at least one waiter (participant or not) has a deadline.
///
/// If 1–3 hold but no waiter has a deadline, the simulation is deadlocked:
/// the clock records it ([`VirtualClock::is_stalled`]) and does nothing.
///
/// A participant woken by a deadline or by a [`Signal`] is marked running
/// *by the waker, atomically*, so no advance can slip in between "woken" and
/// "running".
///
/// # Rules for code running on virtual time
/// * Every thread that does simulated work (script threads, simulator
///   executors, the HAL-core safety thread when run on virtual time) registers
///   as a participant for its whole life.
/// * Participants block **only** through [`Clock::wait_until`] (using a
///   [`Signal`] for hand-offs between threads), never on bare channels,
///   condvars or `std::thread::sleep` — otherwise time could advance while
///   they are logically busy. Where that is impossible (e.g. a blocking call
///   into a component that is not virtual-time aware), cover the work with a
///   [`Hold`].
/// * Hand-off pattern: the sender enqueues, then raises the receiver's
///   `Signal`, then waits on its own reply `Signal`. Because raising marks the
///   receiver running before the sender starts waiting, the clock never sees
///   "everyone blocked" during the hand-off.
pub struct VirtualClock {
    inner: Arc<VcInner>,
}

struct VcInner {
    state: Mutex<VcState>,
    /// Notified whenever a waiter's outcome is set.
    cv_wake: Condvar,
    /// Notified whenever "running participants" or "holds" may have dropped
    /// (for `advance`/`run_until` drivers).
    cv_quiet: Condvar,
}

struct VcState {
    now: MonoTime,
    start_wall: EpochMs,
    wall_shift_ms: i64,
    /// `now` at the last (simulated) boot, and that boot's ID.
    boot_at: MonoTime,
    boot_id: String,
    auto: bool,
    next_seq: u64,
    holds: usize,
    /// Participants by thread; `running` = those not blocked in a wait.
    participants: HashMap<ThreadId, PInfo>,
    running: usize,
    waiters: Vec<Waiter>,
    quiesce_timeout: Duration,
}

struct PInfo {
    name: String,
    /// Nested registrations on the same thread.
    count: usize,
    blocked: bool,
}

struct Waiter {
    seq: u64,
    deadline: Option<MonoTime>,
    /// The participant thread this waiter belongs to, if any.
    participant: Option<ThreadId>,
    /// Name of the waiting thread (diagnostics).
    who: String,
    outcome: Arc<OnceLock<WaitOutcome>>,
}

impl fmt::Debug for VirtualClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let st = self.inner.lock();
        f.debug_struct("VirtualClock")
            .field("now", &st.now)
            .field("auto_advance", &st.auto)
            .field("participants", &st.participants.len())
            .field("running", &st.running)
            .field("holds", &st.holds)
            .field("waiters", &st.waiters.len())
            .finish()
    }
}

impl VcInner {
    fn lock(&self) -> MutexGuard<'_, VcState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called after any change that can make "all blocked" true.
    fn after_change(&self, st: &mut VcState) {
        st.auto_step();
        self.cv_wake.notify_all();
        self.cv_quiet.notify_all();
    }

    /// Waits (driver side) until no participant is running (and, if
    /// `respect_holds`, no hold is alive). Panics with diagnostics after the
    /// real-time quiesce timeout: a participant that never blocks is a bug in
    /// the simulated system.
    fn wait_quiet<'a>(&'a self, mut st: MutexGuard<'a, VcState>, respect_holds: bool) -> MutexGuard<'a, VcState> {
        let started = Instant::now();
        while st.running > 0 || (respect_holds && st.holds > 0) {
            let timeout = st.quiesce_timeout;
            let elapsed = started.elapsed();
            if elapsed >= timeout {
                let report = st.describe();
                drop(st);
                panic!(
                    "VirtualClock: participants did not all block within {timeout:?} of real time \
                     (a participant is busy-looping, blocked outside Clock::wait_until, or a Hold was leaked)\n{report}"
                );
            }
            st = self.cv_quiet.wait_timeout(st, timeout - elapsed).unwrap_or_else(|e| e.into_inner()).0;
        }
        st
    }
}

impl VcState {
    /// Index of the waiter with the earliest deadline (ties: lowest `seq`).
    fn earliest(&self) -> Option<usize> {
        self.waiters
            .iter()
            .enumerate()
            .filter_map(|(i, w)| w.deadline.map(|d| (d, w.seq, i)))
            .min()
            .map(|(_, _, i)| i)
    }

    /// Completes waiter `idx` with `outcome`; marks its participant running.
    fn complete(&mut self, idx: usize, outcome: WaitOutcome) {
        let w = self.waiters.remove(idx);
        let _ = w.outcome.set(outcome);
        if let Some(tid) = w.participant {
            if let Some(p) = self.participants.get_mut(&tid) {
                if p.blocked {
                    p.blocked = false;
                    self.running += 1;
                }
            }
        }
    }

    /// Conditions 1 and 2 of the auto-advance rule.
    fn all_blocked(&self) -> bool {
        !self.participants.is_empty() && self.running == 0
    }

    fn is_stalled(&self) -> bool {
        self.all_blocked() && self.holds == 0 && self.waiters.iter().all(|w| w.deadline.is_none())
    }

    /// Auto-advance: while the conditions hold, jump to the earliest deadline
    /// and wake that waiter. Stops once a participant has been woken.
    fn auto_step(&mut self) {
        while self.auto && self.all_blocked() && self.holds == 0 {
            let Some(i) = self.earliest() else { return };
            let d = self.waiters[i].deadline.unwrap_or(self.now);
            if d > self.now {
                self.now = d;
            }
            self.complete(i, WaitOutcome::DeadlineReached);
        }
    }

    fn describe(&self) -> String {
        let mut s = format!(
            "virtual time {:.6} s, auto_advance={}, holds={}, {} participant(s), {} waiter(s)",
            self.now.since_origin().as_secs_f64(),
            self.auto,
            self.holds,
            self.participants.len(),
            self.waiters.len()
        );
        let mut names: Vec<_> = self.participants.values().collect();
        names.sort_by(|a, b| a.name.cmp(&b.name));
        for p in names {
            s.push_str(&format!("\n  participant {:?}: {}", p.name, if p.blocked { "blocked" } else { "RUNNING" }));
        }
        for w in &self.waiters {
            let dl = match w.deadline {
                Some(d) => format!("until {:.6} s", d.since_origin().as_secs_f64()),
                None => "signal only".to_string(),
            };
            s.push_str(&format!(
                "\n  waiter #{} ({}{}): {}",
                w.seq,
                w.who,
                if w.participant.is_some() { ", participant" } else { "" },
                dl
            ));
        }
        s
    }
}

impl VirtualClock {
    /// A new virtual clock at monotonic zero and wall time `start_wall`, with
    /// auto-advance off.
    pub fn new(start_wall: EpochMs) -> Arc<VirtualClock> {
        Arc::new(VirtualClock {
            inner: Arc::new(VcInner {
                state: Mutex::new(VcState {
                    now: MonoTime::ZERO,
                    start_wall,
                    wall_shift_ms: 0,
                    boot_at: MonoTime::ZERO,
                    boot_id: next_virtual_boot_id(),
                    auto: false,
                    next_seq: 0,
                    holds: 0,
                    participants: HashMap::new(),
                    running: 0,
                    waiters: Vec::new(),
                    quiesce_timeout: Duration::from_secs(30),
                }),
                cv_wake: Condvar::new(),
                cv_quiet: Condvar::new(),
            }),
        })
    }

    /// Simulates a reboot for whatever reads [`Clock::boot_ns`] and
    /// [`Clock::boot_id`]: a new boot ID, and boot time from 0 again.
    /// Scheduling ([`Clock::now`]) and the wall clock go on unchanged.
    pub fn reboot(&self) {
        let mut st = self.inner.lock();
        st.boot_at = st.now;
        st.boot_id = next_virtual_boot_id();
    }

    /// Advances time by `d`, waking every waiter whose deadline is reached,
    /// in deadline order. Returns when all woken participants are blocked
    /// again (so a test can assert on their effects deterministically), or
    /// immediately if there are no participants.
    ///
    /// Waiters are released one at a time (deadline, then arrival order) and
    /// the clock waits for the system to settle before releasing the next, so
    /// effects of earlier deadlines are visible to later ones. Must not be
    /// called from a participant thread (it would wait for itself). Holds do
    /// not delay an explicit advance. Panics with a diagnostic if the
    /// participants do not settle within the real-time quiesce timeout
    /// ([`set_quiesce_timeout`](VirtualClock::set_quiesce_timeout)).
    pub fn advance(&self, d: Duration) {
        let target = self.now() + d;
        self.advance_to(target);
    }

    /// Advances to `t` (no-op if `t` is not in the future). Same semantics as
    /// [`advance`](VirtualClock::advance).
    pub fn advance_to(&self, t: MonoTime) {
        self.drive(t, false);
    }

    /// Core of `advance_to` / `run_until`: steps through the waiters with
    /// deadline <= `t`, letting the system settle after each, then sets the
    /// time to `t`. Returns `false` if it stopped because of a stall.
    fn drive(&self, t: MonoTime, respect_holds: bool) -> bool {
        self.assert_not_participant("advance/run_until");
        let inner = &*self.inner;
        let mut st = inner.lock();
        loop {
            st = inner.wait_quiet(st, respect_holds);
            match st.earliest() {
                Some(i) if st.waiters[i].deadline.is_some_and(|d| d <= t) => {
                    let d = st.waiters[i].deadline.unwrap_or(st.now);
                    if d > st.now {
                        st.now = d;
                    }
                    st.complete(i, WaitOutcome::DeadlineReached);
                    inner.cv_wake.notify_all();
                }
                _ => {
                    if respect_holds && !st.participants.is_empty() && st.is_stalled() {
                        return false;
                    }
                    if t > st.now {
                        st.now = t;
                    }
                    inner.cv_wake.notify_all();
                    return true;
                }
            }
        }
    }

    fn assert_not_participant(&self, what: &str) {
        let st = self.inner.lock();
        assert!(
            !st.participants.contains_key(&std::thread::current().id()),
            "VirtualClock::{what} called from a registered participant thread (it would wait for itself)"
        );
    }

    /// Turns auto-advance on or off (see the type docs).
    pub fn set_auto_advance(&self, on: bool) {
        let mut st = self.inner.lock();
        st.auto = on;
        self.inner.after_change(&mut st);
    }

    /// Runs auto-advance until simulated time reaches `t` or the simulation
    /// stalls, then turns auto-advance off. Returns the reached time.
    ///
    /// The caller must not be a participant. Unlike free-running
    /// auto-advance this never goes past `t`, and (unlike
    /// [`advance_to`](VirtualClock::advance_to)) it respects holds and stops
    /// early on a stall (every participant blocked, no deadline pending).
    /// With no participants registered it is `advance_to`.
    pub fn run_until(&self, t: MonoTime) -> MonoTime {
        self.set_auto_advance(false);
        self.drive(t, true);
        self.now()
    }

    /// Whether every participant is blocked with no deadline pending and no
    /// hold alive (a deadlock in the simulated system).
    pub fn is_stalled(&self) -> bool {
        self.inner.lock().is_stalled()
    }

    /// A multi-line description of the clock's state: time, every participant
    /// (blocked/RUNNING), holds and every waiter. For diagnosing stalls.
    pub fn describe(&self) -> String {
        self.inner.lock().describe()
    }

    /// Whether every participant is blocked in a clock wait and no hold is
    /// alive right now (what `run_until` waits for before it moves time).
    pub fn is_quiet(&self) -> bool {
        let st = self.inner.lock();
        st.running == 0 && st.holds == 0
    }

    /// The earliest deadline of any pending waiter (participant or not).
    pub fn next_deadline(&self) -> Option<MonoTime> {
        let st = self.inner.lock();
        st.earliest().and_then(|i| st.waiters[i].deadline)
    }

    /// Real-time limit after which `advance`/`run_until` give up waiting for
    /// participants to block and panic with [`describe`](VirtualClock::describe)
    /// output (default 30 s). This is the only use of real time in the clock.
    pub fn set_quiesce_timeout(&self, d: Duration) {
        self.inner.lock().quiesce_timeout = d;
    }

    /// Number of registered participants (threads).
    pub fn participant_count(&self) -> usize {
        self.inner.lock().participants.len()
    }
}

/// A boot ID of a [`VirtualClock`], unique in the process.
fn next_virtual_boot_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("virtual-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

impl Clock for VirtualClock {
    fn now(&self) -> MonoTime {
        self.inner.lock().now
    }

    fn boot_ns(&self) -> i64 {
        let st = self.inner.lock();
        st.now.saturating_duration_since(st.boot_at).as_nanos().min(i64::MAX as u128) as i64
    }

    fn boot_id(&self) -> String {
        self.inner.lock().boot_id.clone()
    }

    fn wall(&self) -> EpochMs {
        let st = self.inner.lock();
        EpochMs(st.start_wall.0 + st.wall_shift_ms + (st.now.as_nanos() / 1_000_000) as i64)
    }

    fn wait_until(&self, deadline: Option<MonoTime>, signal: Option<&Signal>) -> WaitOutcome {
        if deadline.is_none() && signal.is_none() {
            debug_assert!(false, "wait_until without deadline and signal");
            return WaitOutcome::DeadlineReached;
        }
        let inner = &*self.inner;
        let tid = std::thread::current().id();
        let outcome = Arc::new(OnceLock::new());
        let mut st = inner.lock();
        let seq = st.next_seq;
        st.next_seq += 1;

        // Register the waker first (lock order: clock -> signal) so that a
        // raise between the check and the wait cannot be lost.
        let mut waker_key = None;
        if let Some(sig) = signal {
            let weak = Arc::downgrade(&self.inner);
            let waker: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if let Some(inner) = weak.upgrade() {
                    let mut st = inner.lock();
                    if let Some(i) = st.waiters.iter().position(|w| w.seq == seq) {
                        st.complete(i, WaitOutcome::Signalled);
                        inner.after_change(&mut st);
                    }
                }
            });
            let (key, raised) = sig.add_waker(waker);
            if raised {
                sig.remove_waker(key);
                return WaitOutcome::Signalled;
            }
            waker_key = Some(key);
        }
        if deadline.is_some_and(|d| d <= st.now) {
            if let (Some(sig), Some(k)) = (signal, waker_key) {
                sig.remove_waker(k);
            }
            return WaitOutcome::DeadlineReached;
        }

        let is_participant = st.participants.contains_key(&tid);
        let who = std::thread::current().name().map(str::to_string).unwrap_or_else(|| format!("{tid:?}"));
        st.waiters.push(Waiter {
            seq,
            deadline,
            participant: is_participant.then_some(tid),
            who,
            outcome: outcome.clone(),
        });
        if is_participant {
            if let Some(p) = st.participants.get_mut(&tid) {
                p.blocked = true;
            }
            st.running -= 1;
        }
        inner.after_change(&mut st);

        let result = loop {
            if let Some(o) = outcome.get() {
                break *o;
            }
            st = inner.cv_wake.wait(st).unwrap_or_else(|e| e.into_inner());
        };
        drop(st);
        if let (Some(sig), Some(k)) = (signal, waker_key) {
            sig.remove_waker(k);
        }
        result
    }

    fn wait_fds(&self, deadline: Option<MonoTime>, signal: Option<&Signal>, fds: &[(std::os::fd::RawFd, i16)]) -> WaitOutcome {
        if fds.is_empty() {
            return self.wait_until(deadline, signal);
        }
        // The signal wakes the poll through an eventfd of this wait.
        // SAFETY: plain eventfd(2); the fd is closed below.
        let efd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if efd < 0 {
            // (No fd left: the fds are not watched this time.)
            return self.wait_until(deadline.or_else(|| Some(self.now() + Duration::from_millis(100))), signal);
        }
        let reg = signal.map(|s| {
            let w: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                let one: u64 = 1;
                // SAFETY: writes 8 bytes to the eventfd, which outlives the
                // registration (removed before the close below).
                unsafe { libc::write(efd, (&one as *const u64).cast(), 8) };
            });
            s.add_waker(w)
        });
        let outcome = if reg.is_some_and(|(_, raised)| raised) {
            WaitOutcome::Signalled
        } else {
            let mut set: Vec<libc::pollfd> = fds.iter().map(|&(fd, events)| libc::pollfd { fd, events, revents: 0 }).collect();
            set.push(libc::pollfd { fd: efd, events: libc::POLLIN, revents: 0 });
            loop {
                let timeout = match deadline {
                    None => -1,
                    Some(d) => {
                        let left = d.saturating_duration_since(self.now());
                        if left.is_zero() {
                            break WaitOutcome::DeadlineReached;
                        }
                        // Rounded up, so a wake-up is never early.
                        (left.as_micros().div_ceil(1000)).min(i32::MAX as u128) as i32
                    }
                };
                // SAFETY: valid pollfds for the call's duration.
                let n = unsafe { libc::poll(set.as_mut_ptr(), set.len() as libc::nfds_t, timeout) };
                if n > 0 {
                    break WaitOutcome::Signalled;
                }
                if n < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break WaitOutcome::Signalled;
                }
            }
        };
        if let (Some(s), Some((key, _))) = (signal, reg) {
            s.remove_waker(key);
        }
        // SAFETY: our own eventfd, no longer used.
        unsafe { libc::close(efd) };
        outcome
    }

    fn set_system_time(&self, wall: EpochMs) -> Result<(), ClockError> {
        if wall < MIN_PLAUSIBLE_WALL || wall > MAX_PLAUSIBLE_WALL {
            return Err(ClockError::Implausible(wall));
        }
        let mut st = self.inner.lock();
        let base = st.start_wall.0 + (st.now.as_nanos() / 1_000_000) as i64;
        st.wall_shift_ms = wall.0 - base;
        Ok(())
    }

    fn participant(&self, name: &str) -> Participant {
        let tid = std::thread::current().id();
        let mut st = self.inner.lock();
        match st.participants.get_mut(&tid) {
            Some(p) => p.count += 1,
            None => {
                st.participants.insert(tid, PInfo { name: name.to_string(), count: 1, blocked: false });
                st.running += 1;
            }
        }
        drop(st);
        Participant::from_guard(Box::new(ParticipantGuard { inner: self.inner.clone(), tid }))
    }

    fn hold(&self) -> Hold {
        self.inner.lock().holds += 1;
        Hold::from_guard(Box::new(HoldGuard { inner: self.inner.clone() }))
    }
}

struct ParticipantGuard {
    inner: Arc<VcInner>,
    tid: ThreadId,
}

impl Drop for ParticipantGuard {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        let Some(p) = st.participants.get_mut(&self.tid) else { return };
        p.count -= 1;
        if p.count == 0 {
            let was_blocked = p.blocked;
            st.participants.remove(&self.tid);
            if !was_blocked {
                st.running -= 1;
            }
            self.inner.after_change(&mut st);
        }
    }
}

struct HoldGuard {
    inner: Arc<VcInner>,
}

impl Drop for HoldGuard {
    fn drop(&mut self) {
        let mut st = self.inner.lock();
        st.holds = st.holds.saturating_sub(1);
        self.inner.after_change(&mut st);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn epoch_ms_serialises_as_integer() {
        assert_eq!(serde_json::to_string(&EpochMs(1765180800123)).unwrap(), "1765180800123");
        let t: EpochMs = serde_json::from_str("42").unwrap();
        assert_eq!(t, EpochMs(42));
    }

    #[test]
    fn mono_time_arithmetic_saturates() {
        let a = MonoTime::from_nanos(5);
        let b = MonoTime::from_nanos(10);
        assert_eq!(a - b, Duration::ZERO);
        assert_eq!(b - a, Duration::from_nanos(5));
        assert_eq!(MonoTime::from_nanos(u64::MAX) + Duration::from_secs(1), MonoTime::from_nanos(u64::MAX));
    }

    #[test]
    fn system_clock_sleep_and_signal() {
        let c = SystemClock;
        let t0 = c.now();
        assert_eq!(c.wait_until(Some(t0 + Duration::from_millis(20)), None), WaitOutcome::DeadlineReached);
        assert!(c.now() - t0 >= Duration::from_millis(20));

        let s = Signal::new();
        let s2 = s.clone();
        let h = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            s2.raise();
        });
        let t1 = c.now();
        assert_eq!(c.wait_until(Some(t1 + Duration::from_secs(10)), Some(&s)), WaitOutcome::Signalled);
        assert!(c.now() - t1 < Duration::from_secs(5));
        h.join().unwrap();
        // Level-triggered: still raised until taken.
        assert_eq!(c.wait_until(None, Some(&s)), WaitOutcome::Signalled);
        assert!(s.take());
        assert!(!s.is_raised());
    }

    #[test]
    fn set_system_time_rejects_implausible() {
        assert!(matches!(SystemClock.set_system_time(EpochMs(0)), Err(ClockError::Implausible(_))));
    }

    // ----- VirtualClock -----------------------------------------------------

    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread::JoinHandle;

    const START: EpochMs = EpochMs(1_800_000_000_000);

    /// Spawns a participant thread and returns once it is registered, so that
    /// the test's advance calls cannot overtake it.
    fn spawn_p<T: Send + 'static>(
        clock: &Arc<VirtualClock>,
        name: &str,
        f: impl FnOnce(Arc<VirtualClock>) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let (tx, rx) = std::sync::mpsc::channel();
        let c = clock.clone();
        let h = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let name = std::thread::current().name().unwrap_or("p").to_string();
                let _p = c.participant(&name);
                tx.send(()).unwrap();
                f(c)
            })
            .unwrap();
        rx.recv().unwrap();
        h
    }

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    /// Spins (real time) until `n` waiters are pending on the clock.
    fn wait_for_waiters(c: &VirtualClock, n: usize) {
        while c.describe().matches("waiter #").count() < n {
            std::thread::yield_now();
        }
    }

    #[test]
    fn virtual_time_starts_at_zero_and_wall_follows() {
        let c = VirtualClock::new(START);
        assert_eq!(c.now(), MonoTime::ZERO);
        assert_eq!(c.wall(), START);
        c.advance(secs(90));
        assert_eq!(c.now(), MonoTime::ZERO + secs(90));
        assert_eq!(c.wall(), EpochMs(START.0 + 90_000));
        c.set_system_time(EpochMs(START.0 + 1_000_000)).unwrap();
        assert_eq!(c.wall(), EpochMs(START.0 + 1_000_000));
        c.advance(secs(1));
        assert_eq!(c.wall(), EpochMs(START.0 + 1_001_000));
        assert_eq!(c.now(), MonoTime::ZERO + secs(91));
        assert!(matches!(c.set_system_time(EpochMs(5)), Err(ClockError::Implausible(_))));
        // No-op for the past.
        c.advance_to(MonoTime::ZERO);
        assert_eq!(c.now(), MonoTime::ZERO + secs(91));
    }

    #[test]
    fn past_deadline_and_raised_signal_return_at_once() {
        let c = VirtualClock::new(START);
        assert_eq!(c.wait_until(Some(MonoTime::ZERO), None), WaitOutcome::DeadlineReached);
        let s = Signal::new();
        s.raise();
        assert_eq!(c.wait_until(Some(MonoTime::ZERO), Some(&s)), WaitOutcome::Signalled);
        assert_eq!(c.wait_until(None, Some(&s)), WaitOutcome::Signalled);
    }

    #[test]
    fn manual_advance_wakes_in_deadline_order() {
        let c = VirtualClock::new(START);
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut hs = Vec::new();
        // Started in scrambled order; two share a deadline (arrival order wins).
        for (name, d) in [("c", 30), ("a", 10), ("b1", 20), ("b2", 20)] {
            let log = log.clone();
            hs.push(spawn_p(&c, name, move |c| {
                c.sleep(secs(d));
                log.lock().unwrap().push((name, c.now().since_origin().as_secs()));
            }));
            // Make arrival order deterministic: wait until the sleeper blocked.
            wait_for_waiters(&c, hs.len());
        }
        c.advance(secs(100));
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(*log.lock().unwrap(), vec![("a", 10), ("b1", 20), ("b2", 20), ("c", 30)]);
        assert_eq!(c.now(), MonoTime::ZERO + secs(100));
    }

    #[test]
    fn advance_stops_at_target_and_settles() {
        let c = VirtualClock::new(START);
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let h = spawn_p(&c, "ticker", move |c| {
            for _ in 0..5 {
                c.sleep(secs(10));
                n2.fetch_add(1, Ordering::SeqCst);
            }
        });
        c.advance(secs(25));
        // advance returned only after the ticker settled: exactly 2 ticks.
        assert_eq!(n.load(Ordering::SeqCst), 2);
        assert_eq!(c.now(), MonoTime::ZERO + secs(25));
        c.advance(secs(100));
        assert_eq!(n.load(Ordering::SeqCst), 5);
        h.join().unwrap();
    }

    #[test]
    fn auto_advance_single_thread_sleeps_instantly() {
        let c = VirtualClock::new(START);
        let _p = c.participant("main");
        c.set_auto_advance(true);
        let real = Instant::now();
        for _ in 0..1000 {
            c.sleep(secs(3600));
        }
        assert_eq!(c.now(), MonoTime::ZERO + secs(3_600_000));
        assert!(real.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn auto_advance_is_deterministic_across_threads() {
        fn run() -> Vec<(String, u64)> {
            let c = VirtualClock::new(START);
            let log = Arc::new(Mutex::new(Vec::new()));
            c.set_auto_advance(true);
            // Held until all three threads are spawned: otherwise the first
            // thread could block (and time advance) before the main thread
            // takes the next thread's hold, so a later thread would start at
            // a non-zero time (seen under load).
            let spawning = c.hold();
            let mut hs = Vec::new();
            for (name, period) in [("fast", 7u64), ("mid", 11), ("slow", 13)] {
                let log = log.clone();
                let hold = c.hold();
                let c2 = c.clone();
                hs.push(std::thread::spawn(move || {
                    let _p = c2.participant(name);
                    drop(hold);
                    for _ in 0..20 {
                        c2.sleep(secs(period));
                        // Work between waits: the clock cannot advance until
                        // the thread blocks again.
                        log.lock().unwrap().push((name.to_string(), c2.now().since_origin().as_secs()));
                    }
                }));
            }
            drop(spawning);
            for h in hs {
                h.join().unwrap();
            }
            Arc::try_unwrap(log).unwrap().into_inner().unwrap()
        }
        let a = run();
        assert_eq!(a.len(), 60);
        for (name, t) in &a {
            let p = match name.as_str() {
                "fast" => 7,
                "mid" => 11,
                _ => 13,
            };
            assert_eq!(t % p, 0, "{name} woke at {t}");
        }
        // Work is serialised between advances, so time is monotone in the log.
        assert!(a.windows(2).all(|w| w[0].1 <= w[1].1), "{a:?}");
        assert_eq!(a, run());
    }

    #[test]
    fn auto_advance_waits_for_all_participants() {
        let c = VirtualClock::new(START);
        c.set_auto_advance(true);
        let go = Signal::new();
        let go2 = go.clone();
        // `busy` stays running (never blocks on the clock) until released.
        let busy = spawn_p(&c, "busy", move |c| {
            while !go2.is_raised() {
                std::thread::yield_now();
            }
            c.now()
        });
        let sleeper = spawn_p(&c, "sleeper", |c| {
            c.sleep(secs(60));
            c.now()
        });
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(c.now(), MonoTime::ZERO);
        go.raise();
        assert_eq!(busy.join().unwrap(), MonoTime::ZERO);
        // `busy` deregistered on exit; the sleeper is now the only participant.
        assert_eq!(sleeper.join().unwrap(), MonoTime::ZERO + secs(60));
    }

    #[test]
    fn hold_prevents_auto_advance() {
        let c = VirtualClock::new(START);
        c.set_auto_advance(true);
        let hold = c.hold();
        let h = spawn_p(&c, "s", |c| {
            c.sleep(secs(5));
            c.now()
        });
        wait_for_waiters(&c, 1);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(c.now(), MonoTime::ZERO);
        drop(hold);
        assert_eq!(h.join().unwrap(), MonoTime::ZERO + secs(5));
    }

    #[test]
    fn signal_wakes_participant_without_time_passing() {
        let c = VirtualClock::new(START);
        c.set_auto_advance(true);
        let sig = Signal::new();
        let reply = Signal::new();
        let (sig2, reply2) = (sig.clone(), reply.clone());
        let _me = c.participant("main");
        let worker = spawn_p(&c, "worker", move |c| {
            let mut handled = 0;
            while handled < 3 {
                // Long timeout: if the hand-off were racy, time would jump.
                let o = c.wait_until(Some(c.now() + secs(1000)), Some(&sig2));
                assert_eq!(o, WaitOutcome::Signalled);
                sig2.clear();
                handled += 1;
                reply2.raise();
            }
            c.now()
        });
        for _ in 0..3 {
            sig.raise();
            assert_eq!(c.wait_until(Some(c.now() + secs(1000)), Some(&reply)), WaitOutcome::Signalled);
            reply.clear();
        }
        assert_eq!(worker.join().unwrap(), MonoTime::ZERO);
        assert_eq!(c.now(), MonoTime::ZERO);
    }

    #[test]
    fn signal_only_wait_and_stall_detection() {
        let c = VirtualClock::new(START);
        c.set_auto_advance(true);
        let sig = Signal::new();
        let sig2 = sig.clone();
        let h = spawn_p(&c, "stuck", move |c| c.wait_until(None, Some(&sig2)));
        wait_for_waiters(&c, 1);
        assert!(c.is_stalled());
        let report = c.describe();
        assert!(report.contains("stuck") && report.contains("signal only"), "{report}");
        // run_until reports the stall by returning early.
        let t = c.run_until(MonoTime::ZERO + secs(500));
        assert_eq!(t, MonoTime::ZERO);
        sig.raise();
        assert_eq!(h.join().unwrap(), WaitOutcome::Signalled);
        assert!(!c.is_stalled());
    }

    #[test]
    fn run_until_never_overshoots() {
        let c = VirtualClock::new(START);
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let h = spawn_p(&c, "ticker", move |c| {
            loop {
                c.sleep(secs(10));
                if n2.fetch_add(1, Ordering::SeqCst) + 1 == 1000 {
                    return;
                }
            }
        });
        let t = c.run_until(MonoTime::ZERO + secs(95));
        assert_eq!(t, MonoTime::ZERO + secs(95));
        assert_eq!(n.load(Ordering::SeqCst), 9);
        c.run_until(MonoTime::ZERO + secs(100_000));
        assert_eq!(n.load(Ordering::SeqCst), 1000);
        h.join().unwrap();
        // No participants left: run_until is a plain advance.
        assert_eq!(c.run_until(MonoTime::ZERO + secs(200_000)), MonoTime::ZERO + secs(200_000));
    }

    #[test]
    fn non_participant_waiter_is_woken_by_advance() {
        let c = VirtualClock::new(START);
        let c2 = c.clone();
        let h = std::thread::spawn(move || {
            c2.sleep(secs(5));
            c2.now()
        });
        wait_for_waiters(&c, 1);
        c.advance(secs(10));
        // Non-participants are not waited for, so the observed time is racy.
        assert!(h.join().unwrap() >= MonoTime::ZERO + secs(5));
    }

    #[test]
    fn deregistering_the_last_runner_advances() {
        let c = VirtualClock::new(START);
        c.set_auto_advance(true);
        // Main is a participant and running: nothing advances.
        let me = c.participant("main");
        let sleeper = spawn_p(&c, "sleeper", |c| {
            c.sleep(secs(30));
            c.now()
        });
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(c.now(), MonoTime::ZERO);
        drop(me);
        assert_eq!(sleeper.join().unwrap(), MonoTime::ZERO + secs(30));
    }

    #[test]
    fn participant_that_never_blocks_is_diagnosed() {
        let c = VirtualClock::new(START);
        c.set_quiesce_timeout(Duration::from_millis(200));
        let stop = Signal::new();
        let stop2 = stop.clone();
        // Waits outside the clock (a real condvar) -> looks "running".
        let h = spawn_p(&c, "badly-behaved", move |_c| {
            let (m, cv) = (Mutex::new(false), Condvar::new());
            let mut g = m.lock().unwrap();
            while !stop2.is_raised() {
                g = cv.wait_timeout(g, Duration::from_millis(10)).unwrap().0;
            }
        });
        let c2 = c.clone();
        let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c2.advance(secs(1)))).unwrap_err();
        let msg = err.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("badly-behaved") && msg.contains("RUNNING"), "{msg}");
        stop.raise();
        h.join().unwrap();
    }

    #[test]
    fn quiet_and_next_deadline() {
        let c = VirtualClock::new(START);
        assert!(c.is_quiet());
        assert_eq!(c.next_deadline(), None);
        let me = c.participant("main");
        assert!(!c.is_quiet(), "a running participant");
        drop(me);
        let h = spawn_p(&c, "sleeper", |c| {
            c.sleep(secs(7));
        });
        wait_for_waiters(&c, 1);
        assert!(c.is_quiet());
        assert_eq!(c.next_deadline(), Some(MonoTime::ZERO + secs(7)));
        let hold = c.hold();
        assert!(!c.is_quiet(), "a hold");
        drop(hold);
        c.advance(secs(7));
        h.join().unwrap();
        assert_eq!(c.next_deadline(), None);
    }

    #[test]
    fn advance_from_participant_is_rejected() {
        let c = VirtualClock::new(START);
        let _p = c.participant("me");
        let c2 = c.clone();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| c2.advance(secs(1))));
        assert!(r.is_err());
    }

    #[test]
    fn signal_during_a_deadline_wait() {
        let c = VirtualClock::new(START);
        let sig = Signal::new();
        let sig2 = sig.clone();
        let h = spawn_p(&c, "w", move |c| {
            let a = c.wait_until(Some(c.now() + secs(50)), Some(&sig2));
            let b = c.wait_until(Some(c.now() + secs(50)), None);
            (a, b, c.now())
        });
        c.advance(secs(10));
        sig.raise();
        c.advance(secs(100));
        let (a, b, t) = h.join().unwrap();
        assert_eq!(a, WaitOutcome::Signalled);
        assert_eq!(b, WaitOutcome::DeadlineReached);
        assert_eq!(t, MonoTime::ZERO + secs(60));
    }
}
