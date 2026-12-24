//! # chibio-hal-core
//!
//! The one implementation of the HAL logic, generic over
//! [`chibio_api::backend::Backend`], shared by the real hardware
//! (`chibio-hal`) and the simulator (`chibio-sim`).
//!
//! [`HalCore<B>`] implements [`Controller`] and [`HalAdmin`];
//! [`Controller::reactor`] hands out [`Reactor`] handles. Construct it with
//! [`HalCore::start`] from a backend, an `Arc<dyn Clock>`, a [`HalConfig`] and
//! [`HalCoreOptions`]. Dropping the last `HalCore` (or calling
//! [`HalCore::shutdown`]) switches everything off and stops the threads.
//!
//! # Threads
//! | Thread | Job |
//! |---|---|
//! | `hal-exec-Mx` (one per slot) | owns the slot's `SlotBackend`, runs jobs FIFO (safety jobs at the front) |
//! | `hal-safety` | at every pump / pulse / spin-up deadline (within ms): pump stops, pulse ends, spin-up steps; every `safety_tick` (backstop): lease expiry, TTLs, the same deadlines; queues safety passes / interlock reads; never touches the bus |
//! | `hal-maint` | bus recovery (`recover_bus` ≤ 1/s while unusable), backed-off re-probes of quarantined slots, auto-scan, re-initialisation after the watchdog was stopped |
//! | `hal-watchdog` | toggles the watchdog pin with the legacy timing while [`HalHealth::healthy`] |
//!
//! Every thread registers with [`Clock::participant`] (a `Hold` covers its
//! start-up) and blocks only through
//! [`Clock::wait_until`]; callers block on replies the same way. So the core
//! runs deterministically on a virtual clock. Locks (`State`, executor
//! queues) are held only for short, non-blocking sections; lock order is
//! state → executor queue.
//!
//! On a `VirtualClock`, [`HalCore::start`] waits `boot_wait` and runs the
//! initial scan on the clock, so time must be able to move meanwhile (turn
//! auto-advance on for the start, as `tests/sim_virtual.rs` does). Callers
//! need not be participants: a HAL call from a non-participant thread
//! completes at frozen time (no core operation waits on the clock unless the
//! backend itself does).
//!
//! # Start-up order
//! Validate the config → open the slots → hold the watchdog pin low for
//! `safety.powercycle_off_s` (a power cycle of every reactor, so nothing a
//! previous HAL process left on survives) → start the watchdog → wait
//! `watchdog.boot_wait` (these three only if the watchdog is enabled) →
//! start executors, safety and maintenance threads → initial scan.
//!
//! # Decisions not fixed by the spec (documented here)
//! * **Bus jam: no general all-off, but an emergency off when hot.** A
//!   jammed slot is never selected except by the backed-off re-probe
//!   (docs/hal.md, "Jammed slot"), so the best-effort all-off
//!   on fault entry is skipped for `BusJam`. **Exception** (docs/hal.md,
//!   "Jammed slot"): if HEAT or UV may be on, the executor makes ONE
//!   [`SlotBackend::emergency_off`] burst right away (a bus that stays
//!   blocked is recovered by `hal-maint`, not by the executor). If the burst fails, a
//!   **controlled power cycle** of all reactors follows once the hot
//!   output's remaining TTL has run out (watchdog off for
//!   `safety.powercycle_off_s`, then boot wait and a forced re-init scan,
//!   which also probes the quarantined slots). A slot is never quarantined
//!   for good: the 30/60/300 s back-off repeats. A jam that appears while the
//!   HAL's own watchdog has cut (or may have cut) the power is not a slot
//!   fault (`on_jam`).
//! * **Pause while unpowered.** Whenever the watchdog stops toggling, the
//!   core pauses all bus traffic (device operations fail with `Unavailable`,
//!   output bookkeeping is reset — the chips lose power) until the
//!   re-initialisation scan after the watchdog resumed. Otherwise every
//!   healthy slot would report a jam while the reactors are unpowered.
//! * **Pre-heat check.** `set_outputs(HEAT > 0)` also trips
//!   (`OverTemperature`) if the last `overtemp_reads` good IR readings were
//!   above the cut-off and the latest is fresh, even though the heater was off.
//! * **Admin heater reset** (rarely needed: the lock clears by itself) needs a
//!   fresh good read that satisfies the clearing condition; otherwise it fails
//!   with `HeaterLocked` and changes nothing.
//! * **`renew`** extends the lease before the power-loss check; if that check
//!   fails with a bus error, the lease stays extended and the call returns
//!   `Bus`.
//! * **Unidentified / failed probes.** A slot whose ID cannot be read is
//!   `Unidentified`, and a device previously routed there becomes `Absent`.
//!   A probe that fails without a clear answer (`Bus`/`Timeout`) leaves the
//!   slot's content unchanged and counts as a failure of the device there.
//! * **After the watchdog was stopped** (bus fault, stuck executor), every
//!   reactor has lost power: once healthy again the core waits `boot_wait`
//!   and rescans with forced re-initialisation (`boot_epoch` + 1).

mod envelope;
mod executor;
mod interlock;
mod oneshot;
mod ops;
mod scan;
mod state;
mod threads;

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long before the deadline of a slot without a confirmed off the last
/// all-off is made (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
pub(crate) const LAST_OFF_LEAD: Duration = Duration::from_secs(1);

/// The reactors drop out about 1.5–1.9 s after the last watchdog toggle
/// (measured, docs/hal.md "Watchdog"): a longer gap between toggles, or a
/// jam later than this after the last toggle, may mean they lost power.
pub(crate) const POWER_DROP_AFTER: Duration = Duration::from_millis(1500);

/// How long `hal-safety` may go without a beat beyond its `safety_tick`
/// before the watchdog thread aborts the HAL (docs/hal.md, "Watchdog"):
/// with the default tick (250 ms) the limit is 1.25 s, below the reactors'
/// drop-out.
pub(crate) const SAFETY_STALL: Duration = Duration::from_secs(1);

use chibio_api::backend::{Backend, BackendError, SlotBackend};
use chibio_api::hal::{
    Controller, DeviceSummary, FaultReason, HalAdmin, HalConfig, HalError, HalHealth, HalInfo, HalResult,
    Reactor, ReactorInfo, SlotHealth, SlotStatus, StuckExecutor, WatchdogStatus,
};
use chibio_api::limits::{MAX_EVENT_TEXT, cut_text};
use chibio_api::{DeviceId, LeaseId, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};

use crate::executor::{Beat, Exec};
use crate::interlock::InterlockTuning;
use crate::oneshot::{OneShot, Reply};
use crate::state::{EventHub, State};

pub use crate::ops::{ReactorHandle, levels_off};
pub use crate::state::Stale;

/// The answer of a completion form (`…_then`, hal.md 9.2): called once,
/// by whoever finishes the operation. Dropped without a call (an executor
/// stopped, a panic), the caller sees `Unavailable` (the blocking wrappers)
/// or `refused: dropped` (the command queue).
pub type Done<T> = Box<dyn FnOnce(HalResult<T>) + Send + 'static>;

/// The answer of an output request with a per-lease sequence number
/// (hal.md 2.10): [`Stale`] if it was refused without being applied.
pub type SeqDone<T> = Box<dyn FnOnce(Result<HalResult<T>, Stale>) + Send + 'static>;

/// A request's deadline: a job that would start after it doesn't run
/// (`Timeout`; nothing was done). `None` for `safety` and `always`
/// requests and for in-process callers (but for the start of a timed
/// action, `Reactor::run_pump` / `pulse`, whose deadline the caller
/// gives). On the core's clock ([`HalCore::deadline_in`]): an in-process
/// caller on the same (virtual) clock computed it on that clock; a
/// command-queue request's absolute deadline (`CLOCK_BOOTTIME`) is
/// converted when it arrives, as the time left from then (the HAL
/// process runs on the system clock, whose monotonic time is
/// `CLOCK_BOOTTIME` too).
pub type Deadline = Option<MonoTime>;

/// The most jobs queued on one slot's executor that a request with a
/// deadline (a `read` or `mutate`) may join; past it the request is
/// refused `Unavailable` without running. Switch-offs, `safety` and
/// `always` requests (no deadline) and the HAL's own jobs are always
/// queued. Checked before the job is queued, so a few concurrent
/// submitters can overshoot it a little.
pub const MAX_EXEC_QUEUE: usize = 64;

/// The most jobs (and the most callers joined to one queued scan) waiting
/// for `hal-maint`; past it an admin request is refused `Unavailable`.
pub const MAX_MAINT_QUEUE: usize = 64;

/// The most `wait_events` long polls waiting on one device; past it a new
/// one is refused `Unavailable` (one reactor process polls its device
/// once at a time).
pub const MAX_EVENT_WAITERS: usize = 16;

pub(crate) fn queue_full(what: &str, n: usize) -> HalError {
    HalError::Unavailable { message: format!("{what} full ({n} waiting); not run, retry later") }
}

/// A [`Done`] as a [`SeqDone`], for operations without a sequence number
/// (never [`Stale`]).
pub(crate) fn plain<T: 'static>(done: Done<T>) -> SeqDone<T> {
    Box::new(move |r| done(r.unwrap_or_else(|Stale| Err(stale_error()))))
}

fn stale_error() -> HalError {
    HalError::Timeout { message: "refused as stale: a newer request on the lease was applied".into() }
}

/// The per-lease sequence number of an output request, checked when its
/// job starts ([`state::Device::check_seq`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SeqCheck {
    pub lease: LeaseId,
    pub seq: u64,
    /// The request only switches off: never stale.
    pub off: bool,
}

/// The join counter of an operation that needs several jobs (design.md
/// 3.2): each part answers once (a part dropped unanswered counts as
/// `Unavailable`); the last runs `finish` with the first error, if any.
pub(crate) struct Join {
    state: Mutex<(usize, HalResult<()>, Option<Done<()>>)>,
}

impl Join {
    /// `n` parts that end in `finish` (at once if `n` is 0).
    pub(crate) fn parts(n: usize, finish: Done<()>) -> Vec<Done<()>> {
        if n == 0 {
            finish(Ok(()));
            return Vec::new();
        }
        let j = Arc::new(Join { state: Mutex::new((n, Ok(()), Some(finish))) });
        (0..n)
            .map(|_| {
                let part = JoinPart { join: j.clone(), answered: false };
                Box::new(move |r| part.answer(r)) as Done<()>
            })
            .collect()
    }

    fn part_done(&self, r: HalResult<()>) {
        let finish = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let (Err(e), Ok(())) = (r, &st.1) {
                st.1 = Err(e);
            }
            st.0 -= 1;
            if st.0 > 0 {
                return;
            }
            st.2.take().map(|f| (f, std::mem::replace(&mut st.1, Ok(()))))
        };
        if let Some((f, r)) = finish {
            f(r);
        }
    }
}

struct JoinPart {
    join: Arc<Join>,
    answered: bool,
}

impl JoinPart {
    fn answer(mut self, r: HalResult<()>) {
        self.answered = true;
        self.join.part_done(r);
    }
}

impl Drop for JoinPart {
    fn drop(&mut self) {
        if !self.answered {
            self.join.part_done(Err(HalError::Unavailable { message: "HAL executor stopped".into() }));
        }
    }
}

/// A job for `hal-maint`.
pub(crate) type MaintJob<B> = Box<dyn FnOnce(&Arc<Inner<B>>) + Send + 'static>;

/// Work queued for `hal-maint` (hal.md 9.2: scans, re-probes, fault
/// injection).
pub(crate) enum MaintItem<B: Backend> {
    /// Requested scans not started yet: joined into one.
    Scan(Vec<(Deadline, Done<Vec<DeviceSummary>>)>),
    Job(MaintJob<B>),
}

pub(crate) struct MaintQueue<B: Backend> {
    items: VecDeque<MaintItem<B>>,
    /// `hal-maint` has stopped: new items are dropped (answered
    /// `Unavailable` by their `Done`).
    closed: bool,
}

fn expired(deadline: Deadline, now: MonoTime, name: &str) -> Option<HalError> {
    deadline.is_some_and(|d| now >= d).then(|| HalError::Timeout {
        message: format!("{name}: the request's deadline passed before the operation started"),
    })
}

/// Core tuning that is not part of [`HalConfig`] (spec constants that tests
/// need to shorten). [`Default`] gives the spec values.
#[derive(Clone, Debug)]
pub struct HalCoreOptions {
    /// Back-off between re-probes of a quarantined (jammed) slot: the n-th
    /// re-probe waits `jam_backoff[n]`, the last entry repeats.
    /// Default 30 s, 60 s, 300 s (docs/hal.md, "Jammed slot").
    pub jam_backoff: Vec<Duration>,
    /// After a trip, the HAL keeps reading IR on its own for this long.
    /// Default 10 min (docs/hal.md, "Thermal interlock").
    pub locked_read_window: Duration,
    /// The pre-heat check only considers a good reading younger than this.
    /// Default 30 s (docs/hal.md, "Thermal interlock").
    pub preheat_read_age: Duration,
    /// Minimum interval between `Backend::recover_bus` calls. Default 1 s.
    pub bus_recover_interval: Duration,
    /// Run a scan at the end of [`HalCore::start`]. Default `true`.
    pub initial_scan: bool,
    /// A scan that finds a Ready reactor silent probes it this many more
    /// times, `scan_confirm_delay` apart, before declaring it gone (all must
    /// be silent). 0 = trust the first probe. Default 2. Not used by
    /// `reprobe_slot`.
    pub scan_confirm_probes: u32,
    /// Delay before each confirming probe. Default 300 ms.
    pub scan_confirm_delay: Duration,
    /// Reported as `HalInfo::version`. Default: this crate's version.
    pub version: String,
    /// Run by each core thread (`hal-watchdog`, `hal-exec-<slot>`,
    /// `hal-safety`, `hal-maint`) when it starts, with its name: the HAL
    /// binary sets the thread's real-time priority there (design.md 11.6).
    /// Default: nothing.
    pub thread_start: ThreadHook,
}

/// See [`HalCoreOptions::thread_start`].
#[derive(Clone, Default)]
pub struct ThreadHook(pub Option<ThreadStartFn>);

/// The function of a [`ThreadHook`]: gets the thread's name.
pub type ThreadStartFn = Arc<dyn Fn(&str) + Send + Sync>;

impl std::fmt::Debug for ThreadHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() { "ThreadHook(set)" } else { "ThreadHook(none)" })
    }
}

impl Default for HalCoreOptions {
    fn default() -> Self {
        HalCoreOptions {
            jam_backoff: vec![
                Duration::from_secs(30),
                Duration::from_secs(60),
                Duration::from_secs(300),
            ],
            locked_read_window: Duration::from_secs(600),
            preheat_read_age: Duration::from_secs(30),
            bus_recover_interval: Duration::from_secs(1),
            initial_scan: true,
            scan_confirm_probes: 2,
            scan_confirm_delay: Duration::from_millis(300),
            version: env!("CARGO_PKG_VERSION").to_string(),
            thread_start: ThreadHook::default(),
        }
    }
}

/// Why an operation on the executor failed.
pub(crate) enum OpError {
    /// A HAL error that does not count as a bus failure.
    Hal(HalError),
    /// A backend failure: counted / classified by [`Inner::finish`].
    Backend(BackendError),
    /// Enter `Faulted` now with this reason (best-effort all-off).
    Fault(FaultReason),
}

impl From<HalError> for OpError {
    fn from(e: HalError) -> Self {
        OpError::Hal(e)
    }
}

impl From<BackendError> for OpError {
    fn from(e: BackendError) -> Self {
        OpError::Backend(e)
    }
}

pub(crate) struct Inner<B: Backend> {
    pub backend: Arc<B>,
    pub clock: Arc<dyn Clock>,
    pub cfg: HalConfig,
    pub opts: HalCoreOptions,
    pub tuning: InterlockTuning,
    pub state: Mutex<State>,
    pub execs: BTreeMap<Slot, Arc<Exec<B::Slot>>>,
    /// Stops the safety, maintenance and watchdog threads.
    pub stop: Signal,
    /// Wakes the safety thread early: a pump run or stirrer spin-up with a
    /// (possibly) earlier deadline was recorded, or the HAL is stopping.
    pub wake: Signal,
    pub watchdog: Mutex<WatchdogStatus>,
    /// `hal-safety`'s heartbeat: raised by every round of its loop; 0
    /// until the thread is started. Checked by the watchdog thread.
    pub safety_beat: AtomicU64,
    /// The `wait_events` long polls; holds the instance id.
    pub hub: Arc<EventHub>,
    /// Work for `hal-maint` ([`MaintItem`]).
    pub maint: Mutex<MaintQueue<B>>,
    /// Wakes `hal-maint`: work was queued, or the HAL is stopping.
    pub maint_wake: Signal,
    pub started_at: EpochMs,
}

fn random_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    // Leave head-room so ids never wrap in practice.
    h.finish() >> 2
}

impl<B: Backend> Inner<B> {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn now(&self) -> MonoTime {
        self.clock.now()
    }

    /// Queues `f` on `slot`'s executor; its result goes to `done`.
    pub fn submit_slot_then<T, F>(self: &Arc<Self>, slot: Slot, name: &'static str, front: bool, f: F, done: Done<T>)
    where
        T: Send + 'static,
        F: FnOnce(&Arc<Self>, &mut Beat<B::Slot>) -> HalResult<T> + Send + 'static,
    {
        match self.execs.get(&slot) {
            Some(ex) => {
                let me = self.clone();
                // A stopped executor drops the job, and `done` with it.
                ex.push(name, front, Box::new(move |sb: &mut Beat<B::Slot>| done(f(&me, sb))));
            }
            None => done(Err(HalError::Internal { message: format!("no executor for slot {slot}") })),
        }
    }

    /// Queues `f` on `slot`'s executor; the result arrives in the returned
    /// one-shot.
    pub fn submit_slot<T, F>(
        self: &Arc<Self>,
        slot: Slot,
        name: &'static str,
        front: bool,
        f: F,
    ) -> Arc<OneShot<HalResult<T>>>
    where
        T: Send + 'static,
        F: FnOnce(&Arc<Self>, &mut Beat<B::Slot>) -> HalResult<T> + Send + 'static,
    {
        let (reply, os) = Reply::new();
        self.submit_slot_then(slot, name, front, f, Box::new(move |r| reply.send(r)));
        os
    }

    pub fn wait<T>(&self, os: &OneShot<HalResult<T>>) -> HalResult<T> {
        os.wait_take(&*self.clock)
    }

    /// The blocking form of a completion form: starts it and waits for
    /// `done` through the clock.
    pub(crate) fn wait_done<T: Send + 'static>(&self, start: impl FnOnce(Done<T>)) -> HalResult<T> {
        let (reply, os) = Reply::new();
        start(Box::new(move |r| reply.send(r)));
        self.wait(&os)
    }

    /// [`wait_done`](Self::wait_done) for an operation with a sequence
    /// number (in-process callers pass 0: never stale).
    pub(crate) fn wait_seq<T: Send + 'static>(&self, start: impl FnOnce(SeqDone<T>)) -> HalResult<T> {
        self.wait_done(|done| start(plain(done)))
    }

    pub(crate) fn check_running(&self) -> HalResult<()> {
        if self.lock().shutting_down {
            Err(HalError::Unavailable {
                message: "HAL is shutting down".into(),
            })
        } else {
            Ok(())
        }
    }

    /// Runs `f` on the executor of `id`'s current slot, with the device
    /// checked to be Ready (and still in that slot) when the job starts,
    /// and its result to `done`. Backend failures are counted
    /// ([`finish`](Self::finish)).
    ///
    /// * `deadline`: a job that gets to start after it does not run
    ///   (`Timeout`; nothing was done), so a request whose client has given
    ///   up can't act later.
    /// * `seq`: checked when the job starts, where the order of the jobs is
    ///   fixed ([`Stale`] without running).
    /// * **A device that moved** between routing and the job's start: the
    ///   job re-submits itself to the new slot's executor, up to three
    ///   times in all.
    pub(crate) fn device_op_then<T, F>(
        self: &Arc<Self>,
        deadline: Deadline,
        id: &DeviceId,
        name: &'static str,
        seq: Option<SeqCheck>,
        f: F,
        done: SeqDone<T>,
    ) where
        T: Send + 'static,
        F: Fn(&Arc<Self>, &mut Beat<B::Slot>, Slot) -> Result<T, OpError> + Send + Sync + 'static,
    {
        if let Err(e) = self.check_running() {
            return done(Ok(Err(e)));
        }
        self.route(deadline, id.clone(), name, seq, Arc::new(f), done, 3);
    }

    #[allow(clippy::too_many_arguments)]
    fn route<T, F>(
        self: &Arc<Self>,
        deadline: Deadline,
        id: DeviceId,
        name: &'static str,
        seq: Option<SeqCheck>,
        f: Arc<F>,
        done: SeqDone<T>,
        tries: u32,
    ) where
        T: Send + 'static,
        F: Fn(&Arc<Self>, &mut Beat<B::Slot>, Slot) -> Result<T, OpError> + Send + Sync + 'static,
    {
        if tries == 0 {
            return done(Ok(Err(HalError::Unavailable {
                message: format!("device {id} keeps moving between slots; retry"),
            })));
        }
        let slot = {
            let st = self.lock();
            st.device(&id).and_then(|d| match d.not_ready_error() {
                Some(e) => Err(e),
                None => d.slot.ok_or_else(|| HalError::Absent { device_id: id.clone() }),
            })
        };
        let slot = match slot {
            Ok(s) => s,
            Err(e) => return done(Ok(Err(e))),
        };
        // A request with a deadline that is not a switch-off may be refused
        // when the executor's queue is full; nothing else ever is.
        let refusable = deadline.is_some() && !seq.is_some_and(|c| c.off);
        if refusable && self.execs.get(&slot).is_some_and(|ex| ex.queue_len() >= MAX_EXEC_QUEUE) {
            return done(Ok(Err(queue_full(&format!("the executor queue of slot {slot}"), MAX_EXEC_QUEUE))));
        }
        enum Gate {
            Run,
            Moved,
            Fail(HalError),
            Stale,
        }
        let me = self.clone();
        self.submit_slot_then(
            slot,
            name,
            false,
            move |_, sb| {
                if let Some(e) = expired(deadline, me.now(), name) {
                    done(Ok(Err(e)));
                    return Ok(());
                }
                let gate = {
                    let mut st = me.lock();
                    if st.paused {
                        Gate::Fail(paused_error())
                    } else {
                        match st.device_mut(&id) {
                            Err(e) => Gate::Fail(e),
                            Ok(d) => match d.not_ready_error() {
                                Some(e) => Gate::Fail(e),
                                None if d.slot != Some(slot) => Gate::Moved,
                                None if seq.is_some_and(|c| d.check_seq(c.lease, c.seq, c.off).is_err()) => Gate::Stale,
                                None => Gate::Run,
                            },
                        }
                    }
                };
                match gate {
                    Gate::Fail(e) => done(Ok(Err(e))),
                    Gate::Stale => done(Err(Stale)),
                    Gate::Moved => me.route(deadline, id, name, seq, f, done, tries - 1),
                    Gate::Run => {
                        let r = f(&me, sb, slot);
                        let r = me.finish(&id, slot, sb, r);
                        done(Ok(r));
                    }
                }
                Ok(())
            },
            Box::new(|_: HalResult<()>| ()),
        );
    }

    /// Queues `f` for `hal-maint`; its result goes to `done`. A request
    /// whose deadline passed before it starts doesn't run.
    pub(crate) fn maint_job_then<T: Send + 'static>(
        self: &Arc<Self>,
        name: &'static str,
        deadline: Deadline,
        f: impl FnOnce(&Arc<Self>) -> HalResult<T> + Send + 'static,
        done: Done<T>,
    ) {
        if let Err(e) = self.check_running() {
            return done(Err(e));
        }
        {
            let mut q = self.maint.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return; // dropped: answered `Unavailable`
            }
            if q.items.len() >= MAX_MAINT_QUEUE {
                drop(q);
                return done(Err(queue_full("the maintenance queue", MAX_MAINT_QUEUE)));
            }
            q.items.push_back(MaintItem::Job(Box::new(move |inner| match expired(deadline, inner.now(), name) {
                Some(e) => done(Err(e)),
                None => done(f(inner)),
            })));
        }
        self.maint_wake.raise();
    }

    /// Queues a scan for `hal-maint`, joined with one queued and not yet
    /// started.
    pub(crate) fn scan_then(self: &Arc<Self>, deadline: Deadline, done: Done<Vec<DeviceSummary>>) {
        if let Err(e) = self.check_running() {
            return done(Err(e));
        }
        {
            let mut q = self.maint.lock().unwrap_or_else(|e| e.into_inner());
            if q.closed {
                return;
            }
            let full = q.items.len() >= MAX_MAINT_QUEUE;
            match q.items.iter_mut().find_map(|i| match i {
                MaintItem::Scan(v) => Some(v),
                MaintItem::Job(_) => None,
            }) {
                Some(v) if v.len() >= MAX_MAINT_QUEUE => {
                    drop(q);
                    return done(Err(queue_full("the queued scan's callers", MAX_MAINT_QUEUE)));
                }
                Some(v) => v.push((deadline, done)),
                None if full => {
                    drop(q);
                    return done(Err(queue_full("the maintenance queue", MAX_MAINT_QUEUE)));
                }
                None => q.items.push_back(MaintItem::Scan(vec![(deadline, done)])),
            }
        }
        self.maint_wake.raise();
    }

    /// Runs what is queued for `hal-maint` (on `hal-maint`).
    pub(crate) fn run_maint_queue(self: &Arc<Self>) {
        loop {
            let item = self.maint.lock().unwrap_or_else(|e| e.into_inner()).items.pop_front();
            match item {
                None => return,
                Some(MaintItem::Job(job)) => job(self),
                Some(MaintItem::Scan(waiters)) => {
                    let now = self.now();
                    let (live, late): (Vec<_>, Vec<_>) =
                        waiters.into_iter().partition(|(d, _)| expired(*d, now, "scan").is_none());
                    for (d, done) in late {
                        done(Err(expired(d, now, "scan").unwrap_or_else(|| HalError::Timeout { message: "scan".into() })));
                    }
                    if live.is_empty() {
                        continue;
                    }
                    let r = self.run_scan(scan::ScanReq::all(), true).map(|_| self.lock().summaries());
                    for (_, done) in live {
                        done(r.clone());
                    }
                }
            }
        }
    }

    /// `hal-maint` stops: what is still queued is dropped (answered
    /// `Unavailable`), and so is what comes later.
    pub(crate) fn close_maint_queue(&self) {
        let items = {
            let mut q = self.maint.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            std::mem::take(&mut q.items)
        };
        drop(items);
    }

    pub fn finish<T>(
        self: &Arc<Self>,
        id: &DeviceId,
        slot: Slot,
        sb: &mut Beat<B::Slot>,
        r: Result<T, OpError>,
    ) -> HalResult<T> {
        match r {
            Ok(v) => {
                let wall = self.clock.wall();
                let mut st = self.lock();
                if let Some(d) = st.devices.get_mut(id) {
                    d.consecutive_failures = 0;
                    d.last_ok = Some(wall);
                }
                st.bus_works();
                Ok(v)
            }
            Err(OpError::Hal(e)) => Err(e),
            Err(OpError::Fault(reason)) => {
                let now = self.now();
                let hazard = {
                    let mut st = self.lock();
                    st.devices
                        .get_mut(id)
                        .and_then(|d| d.fault(reason.clone(), now).hazard(now, &self.cfg.safety))
                };
                let _ = self.off_or_escalate(sb, slot, hazard, "device fault");
                Err(HalError::Faulted {
                    device_id: id.clone(),
                    reason,
                })
            }
            Err(OpError::Backend(e)) => Err(self.backend_failure(Some(id), slot, sb, e)),
        }
    }

    /// Classifies a backend failure of an operation on `slot` (for device
    /// `id`, if any) and returns the HAL error for the caller.
    pub fn backend_failure(
        self: &Arc<Self>,
        id: Option<&DeviceId>,
        slot: Slot,
        sb: &mut Beat<B::Slot>,
        e: BackendError,
    ) -> HalError {
        let now = self.now();
        let msg = e.to_string();
        match e {
            BackendError::BusJam { detail } => {
                self.on_jam(slot, &detail, sb);
                HalError::Bus { message: msg }
            }
            BackendError::Mux { .. } => {
                tracing::warn!(%slot, error = %msg, "bus unusable");
                self.lock().bus_unusable_since.get_or_insert(now);
                HalError::Bus { message: msg }
            }
            BackendError::InvalidArgument { .. } | BackendError::Unsupported { .. } => {
                tracing::error!(%slot, error = %msg, "backend rejected a core request (core bug)");
                HalError::Internal { message: msg }
            }
            BackendError::NoDevice { .. }
            | BackendError::Bus { .. }
            | BackendError::Timeout { .. } => {
                let mut off = None;
                if let Some(id) = id {
                    let mut st = self.lock();
                    if let Some(d) = st.devices.get_mut(id) {
                        d.consecutive_failures += 1;
                        // An unconfirmed switch-off counts on its own, so
                        // other operations that succeed don't hide it.
                        let n = d.failure_count();
                        tracing::debug!(device = %id, n, error = %msg, "operation failed");
                        if d.is_ready() && n >= self.cfg.fault_after_failures {
                            let dropped = d.fault(
                                FaultReason::OperationFailures {
                                    consecutive: n,
                                    last_error: msg.clone(),
                                },
                                now,
                            );
                            off = Some(dropped.hazard(now, &self.cfg.safety));
                        }
                    }
                }
                if let Some(hazard) = off {
                    let _ = self.off_or_escalate(sb, slot, hazard, "operation failures");
                }
                HalError::Bus { message: msg }
            }
        }
    }

    /// All-off on `slot`'s executor (`sb`). Success confirms the off
    /// ([`State::confirm_off`](state::State::confirm_off)); a failure with a
    /// `hazard` (dropped HEAT/UV/pump bookkeeping, see [`state::Dropped`])
    /// schedules a controlled power cycle (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
    pub(crate) fn off_or_escalate(
        &self,
        sb: &mut Beat<B::Slot>,
        slot: Slot,
        hazard: Option<std::time::Duration>,
        why: &str,
    ) -> Result<(), BackendError> {
        let r = sb.all_off();
        let now = self.now();
        let mut st = self.lock();
        match &r {
            Ok(()) => st.confirm_off(slot),
            Err(e) => {
                tracing::warn!(%slot, error = %e, why, "all-off failed");
                if let Some(g) = hazard {
                    st.mark_unconfirmed(slot, now, g, why);
                }
            }
        }
        r
    }

    /// A slot reported `BusJam` (on its executor, `sb` is its backend):
    /// quarantine it; if HEAT/UV may be on, make the one emergency-off burst
    /// and schedule a controlled power cycle if the off could not be
    /// confirmed (docs/hal.md, "Jammed slot"). No bus recovery here: a bus
    /// that stays blocked is recovered by `hal-maint` (which may reload the
    /// I2C driver, seconds long) while the watchdog keeps toggling.
    pub fn on_jam(self: &Arc<Self>, slot: Slot, detail: &str, sb: &mut Beat<B::Slot>) {
        let now = self.now();
        // While the HAL's own watchdog keeps (or may have kept) the reactors
        // unpowered, a jam says nothing about this slot: without power the
        // whole bus is dead. Not a slot fault; if the pause is not entered yet,
        // enter it so the normal re-initialisation follows.
        {
            let mut st = self.lock();
            let gap = self.cfg.watchdog.enabled
                && st.last_toggle.is_some_and(|t| now - t > POWER_DROP_AFTER);
            if st.paused || st.watchdog_stopped || st.powercycle_until.is_some() || gap {
                tracing::warn!(%slot, detail, paused = st.paused, gap,
                    "bus jam while the reactors may be unpowered by the watchdog: not a slot fault");
                if !st.paused {
                    st.watchdog_stopped = true;
                    st.pause(
                        now,
                        &self.cfg.safety,
                        self.cfg.watchdog.boot_wait + Duration::from_secs(10),
                    );
                }
                return;
            }
        }
        let info =
            self.lock()
                .jam_slot(slot, detail, now, &self.opts.jam_backoff, &self.cfg.safety);
        if !info.hot {
            return;
        }
        tracing::error!(%slot, "jammed reactor may still be heating (HEAT/UV on): emergency off");
        let r = sb.emergency_off();
        let mut st = self.lock();
        let note = match &r {
            Ok(()) => {
                // (A slot that was unconfirmed before stays so: the emergency
                // off does not reach the pumps.)
                tracing::warn!(%slot, "emergency off confirmed");
                "emergency off confirmed".to_string()
            }
            Err(e) => {
                tracing::error!(%slot, error = %e, "emergency off failed");
                // Without a grace the slot is unconfirmed already.
                if let Some(g) = info.grace {
                    st.mark_unconfirmed(slot, now, g, "jammed, and the emergency off failed");
                }
                format!(
                    "HEAT/UV may be on; emergency off failed ({e}); controlled power cycle scheduled"
                )
            }
        };
        if let Some(id) = st.slots.get(&slot).and_then(|k| k.device()).cloned() {
            if let Some(d) = st.devices.get_mut(&id) {
                if let chibio_api::hal::ReactorState::Faulted {
                    reason: FaultReason::BusJam { detail },
                } = &mut d.state
                {
                    detail.push_str("; ");
                    detail.push_str(&note);
                }
            }
        }
    }

    /// Queues a safety pass for `id` at the front of its executor (deduped
    /// by `pass_pending`). Must be called with the state lock held.
    pub fn request_pass(self: &Arc<Self>, st: &mut State, id: &DeviceId) {
        let paused = st.paused;
        if let Some(d) = st.devices.get_mut(id) {
            self.request_pass_for(paused, d);
        }
    }

    /// [`request_pass`](Self::request_pass) for the device `d` of the
    /// locked state, whose `paused` is given.
    pub(crate) fn request_pass_for(self: &Arc<Self>, paused: bool, d: &mut state::Device) {
        if paused || !d.is_ready() || d.pass_pending {
            return;
        }
        let Some(slot) = d.slot else { return };
        d.pass_pending = true;
        let id2 = d.id.clone();
        drop(
            self.submit_slot(slot, "safety_pass", true, move |inner, sb| {
                let _ = inner.safety_pass(sb, slot, &id2);
                Ok(())
            }),
        );
    }

    /// Queues a safety pass for `id` in `slot` regardless of
    /// `pass_pending`, its result to `done` (for `release`,
    /// `force_release`; see [`State::pass_slot`]).
    pub fn queue_pass(self: &Arc<Self>, slot: Slot, id: &DeviceId, done: Done<()>) {
        let id2 = id.clone();
        self.submit_slot_then(slot, "safety_pass", true, move |inner, sb| inner.safety_pass(sb, slot, &id2), done);
    }

    /// Whether to toggle the watchdog: no stuck executor, and no power cut in
    /// progress (controlled power cycle or bus fault). Returns the reason if
    /// not.
    pub fn gate(&self, now: MonoTime) -> Result<(), String> {
        if self.lock().powercycle_until.is_some_and(|u| now < u) {
            return Err(
                "controlled power cycle of all reactors (a jammed reactor may still be heating)"
                    .into(),
            );
        }
        for ex in self.execs.values() {
            let s = ex.status(now, self.cfg.executor_stuck_after);
            if s.stuck {
                return Err(format!(
                    "executor {} stuck in {} for {:.1} s",
                    s.slot,
                    s.current_op.unwrap_or_default(),
                    s.busy_for.as_secs_f64()
                ));
            }
        }
        if matches!(self.lock().bus_fault, Some(state::BusFault::Off { .. })) {
            return Err("bus fault: bus unusable for longer than bus_fault_after".into());
        }
        Ok(())
    }

    /// Whether there is a bus fault, also while the power is back to try again.
    pub fn bus_fault(&self) -> bool {
        self.lock().bus_fault.is_some()
            || self.backend.bus_health().state == chibio_api::hal::BusState::Fault
    }

    /// Starts and ends the power cuts of a bus fault ([`state::BusFault`]).
    /// Each attempt with the power on gets `bus_fault_after` after the boot
    /// wait, the first one after the bus became unusable.
    pub fn bus_fault_tick(&self, now: MonoTime) {
        use state::BusFault;
        let mut st = self.lock();
        let cut = match st.bus_fault {
            Some(BusFault::Off { until }) => {
                if until <= now {
                    tracing::warn!("bus fault: restoring the power to try again");
                    st.bus_fault = Some(BusFault::Retry { since: now });
                }
                false
            }
            Some(BusFault::Retry { since }) => {
                now - since > self.cfg.watchdog.boot_wait + self.cfg.bus_fault_after
            }
            None => st
                .bus_unusable_since
                .is_some_and(|t| now - t > self.cfg.bus_fault_after),
        };
        if cut {
            st.bus_fault = Some(BusFault::Off {
                until: now + self.cfg.safety.powercycle_off_s,
            });
        }
    }
}

pub(crate) fn paused_error() -> HalError {
    HalError::Unavailable {
        message: "reactors are being power-cycled / re-initialised; retry shortly".into(),
    }
}


/// The HAL core. See the crate docs.
pub struct HalCore<B: Backend> {
    inner: Arc<Inner<B>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    exec_threads: Mutex<Vec<JoinHandle<()>>>,
    shut: AtomicBool,
}

/// Spawns a core thread that is a virtual-time participant for its whole
/// life. A [`chibio_clock::Hold`] covers the gap between `spawn` and the
/// registration, so virtual time cannot advance while the thread is starting.
fn spawn(
    clock: &Arc<dyn Clock>,
    hook: &ThreadHook,
    name: String,
    f: impl FnOnce() + Send + 'static,
) -> HalResult<JoinHandle<()>> {
    let hold = clock.hold();
    let c = clock.clone();
    let n = name.clone();
    let hook = hook.0.clone();
    std::thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
            if let Some(h) = hook {
                h(&n);
            }
            let _p = c.participant(&n);
            drop(hold);
            f()
        })
        .map_err(|e| HalError::Internal {
            message: format!("cannot spawn thread {name}: {e}"),
        })
}

impl<B: Backend> HalCore<B> {
    /// Starts the core (see "Start-up order" in the crate docs). Fails with
    /// `InvalidArgument` for an invalid configuration (the HAL refuses to
    /// start) and `Internal` if a slot cannot be opened.
    pub fn start(
        backend: Arc<B>,
        clock: Arc<dyn Clock>,
        cfg: HalConfig,
        opts: HalCoreOptions,
    ) -> HalResult<Self> {
        validate_config(&cfg, &opts)?;
        tracing::info!(safety = ?cfg.safety, backend = ?backend.kind(), "HAL core starting");
        let slots = backend.slots();
        let mut backends = Vec::new();
        let mut execs = BTreeMap::new();
        for s in &slots {
            let sb = backend.open_slot(*s).map_err(|e| HalError::Internal {
                message: format!("cannot open slot {s}: {e}"),
            })?;
            execs.insert(*s, Exec::new(*s));
            backends.push((*s, sb));
        }
        let inner = Arc::new(Inner {
            tuning: InterlockTuning {
                locked_read_window: opts.locked_read_window,
                preheat_read_age: opts.preheat_read_age,
            },
            state: Mutex::new(State::new(&slots, random_seed())),
            execs,
            stop: Signal::new(),
            wake: Signal::new(),
            hub: Arc::new(EventHub::new(random_seed() | 1)),
            maint: Mutex::new(MaintQueue { items: VecDeque::new(), closed: false }),
            maint_wake: Signal::new(),
            watchdog: Mutex::new(WatchdogStatus {
                enabled: cfg.watchdog.enabled,
                kicking: false,
                kicks: 0,
                stopped_reason: None,
            }),
            safety_beat: AtomicU64::new(0),
            started_at: clock.wall(),
            backend,
            clock,
            cfg,
            opts,
        });
        let core = HalCore {
            inner: inner.clone(),
            threads: Mutex::new(Vec::new()),
            exec_threads: Mutex::new(Vec::new()),
            shut: AtomicBool::new(false),
        };
        // 1. Power cycle, then the watchdog: the watchdog thread holds the
        //    pin low for `powercycle_off_s`, so the reactors lose power
        //    whatever a previous HAL left on (a quick respawn, a slot that
        //    probes unidentified); then it toggles, and the reactors are
        //    powered only while it does. The boot wait follows. (The wait
        //    here is on the clock, so a virtual clock needs the watchdog
        //    thread as its participant first.)
        if inner.cfg.watchdog.enabled {
            let off = inner.cfg.safety.powercycle_off_s;
            tracing::info!(off_s = off.as_secs_f64(), "power cycle at start-up: watchdog held low");
            let i = inner.clone();
            core.push_thread(
                spawn(&inner.clock, &inner.opts.thread_start, "hal-watchdog".into(), move || {
                    i.watchdog_loop(off)
                })?,
                false,
            );
            inner.clock.sleep(off + inner.cfg.watchdog.boot_wait);
        }
        // 2. Executors, safety and maintenance threads. On a virtual clock
        //    time must not move until all of them run: from the store
        //    below the watchdog thread expects `hal-safety`'s beats, and
        //    without the hold a slow start-up thread (a loaded test
        //    machine) let the watchdog's own deadlines advance virtual
        //    time past the heartbeat limit before `hal-safety` existed.
        let starting = inner.clock.hold();
        for (s, sb) in backends {
            let ex = inner.execs[&s].clone();
            let c = inner.clock.clone();
            core.push_thread(
                spawn(&inner.clock, &inner.opts.thread_start, format!("hal-exec-{s}"), move || ex.run(sb, c))?,
                true,
            );
        }
        let i = inner.clone();
        // From here on the watchdog thread expects its beats.
        inner.safety_beat.store(1, Ordering::Relaxed);
        core.push_thread(
            spawn(&inner.clock, &inner.opts.thread_start, "hal-safety".into(), move || i.safety_loop())?,
            false,
        );
        let i = inner.clone();
        core.push_thread(
            spawn(&inner.clock, &inner.opts.thread_start, "hal-maint".into(), move || {
                i.maintenance_loop()
            })?,
            false,
        );
        drop(starting);
        // 3. Initial scan.
        if inner.opts.initial_scan {
            if let Err(e) = inner.run_scan(scan::ScanReq::all(), true) {
                tracing::error!(error = %e, "initial scan failed");
            }
        }
        Ok(core)
    }

    fn push_thread(&self, h: JoinHandle<()>, exec: bool) {
        let v = if exec {
            &self.exec_threads
        } else {
            &self.threads
        };
        v.lock().unwrap_or_else(|e| e.into_inner()).push(h);
    }

    /// Clean shutdown: all-off everywhere, then stop the watchdog and
    /// every thread. Idempotent. Later calls fail with `Unavailable`.
    pub fn shutdown(&self) {
        if self.shut.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("HAL core shutting down");
        // First: no operation may start (and switch an output) after the
        // all-off below has run.
        self.inner.lock().shutting_down = true;
        // Long polls are answered (`Unavailable`) instead of waiting out.
        self.inner.hub.close();
        if let Err(e) = self.inner.wait_done(|d| self.inner.all_off_everywhere_then(d)) {
            tracing::warn!(error = %e, "all-off on shutdown incomplete");
        }
        self.inner.stop.raise();
        self.inner.wake.raise();
        self.inner.maint_wake.raise();
        for h in self
            .threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = h.join();
        }
        for ex in self.inner.execs.values() {
            ex.stop();
        }
        for h in self
            .exec_threads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
        {
            let _ = h.join();
        }
    }

    /// The backend (e.g. for fault injection in simulations).
    pub fn backend(&self) -> &Arc<B> {
        &self.inner.backend
    }
}

impl<B: Backend> Drop for HalCore<B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn validate_config(cfg: &HalConfig, opts: &HalCoreOptions) -> HalResult<()> {
    let mut errs = cfg.safety.validate().err().unwrap_or_default();
    if cfg.fault_after_failures == 0 {
        errs.push("fault_after_failures must be >= 1".into());
    }
    if cfg.safety_tick.is_zero() {
        errs.push("safety_tick must be > 0".into());
    }
    if cfg.watchdog.enabled && (cfg.watchdog.high.is_zero() || cfg.watchdog.low.is_zero()) {
        errs.push("watchdog high/low must be > 0".into());
    }
    if cfg.executor_stuck_after.is_zero() || cfg.bus_fault_after.is_zero() {
        errs.push("executor_stuck_after and bus_fault_after must be > 0".into());
    }
    if opts.jam_backoff.is_empty() {
        errs.push("jam_backoff must not be empty".into());
    }
    if cfg.auto_scan.is_some_and(|d| d.is_zero()) {
        errs.push("auto_scan must be > 0".into());
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(HalError::invalid(format!(
            "invalid HAL configuration: {}",
            errs.join("; ")
        )))
    }
}

impl<B: Backend> HalCore<B> {
    /// The [`ReactorHandle`] of `id`, with the completion forms of the
    /// device operations.
    pub fn handle(&self, id: &DeviceId) -> ReactorHandle<B> {
        ReactorHandle::new(self.inner.clone(), id.clone())
    }

    /// The [`Deadline`] `d` from now, on the core's clock (e.g. the time
    /// left of a command-queue request when it arrives).
    pub fn deadline_in(&self, d: Duration) -> MonoTime {
        self.inner.now() + d
    }

    /// `Controller::scan` on `hal-maint` (joined with a queued one).
    pub fn scan_then(&self, deadline: Deadline, done: Done<Vec<DeviceSummary>>) {
        self.inner.scan_then(deadline, done)
    }

    /// `HalAdmin::force_release`: `done` once the safety pass ran.
    pub fn force_release_then(&self, device: &DeviceId, holder_prefix: Option<&str>, done: Done<u32>) {
        if let Err(e) = self.inner.check_running() {
            return done(Err(e));
        }
        self.inner.force_release_then(device, holder_prefix, done)
    }

    /// `HalAdmin::all_off`: `done` once the all-off job ran.
    pub fn all_off_then(&self, device: &DeviceId, done: Done<()>) {
        if let Err(e) = self.inner.check_running() {
            return done(Err(e));
        }
        self.inner.all_off_device_then(device, done)
    }

    /// `HalAdmin::all_off_everywhere`: one job per slot; the last to finish
    /// answers.
    pub fn all_off_everywhere_then(&self, done: Done<()>) {
        if let Err(e) = self.inner.check_running() {
            return done(Err(e));
        }
        self.inner.all_off_everywhere_then(done)
    }

    /// `HalAdmin::reset_fault` on `hal-maint`.
    pub fn reset_fault_then(&self, device: &DeviceId, deadline: Deadline, done: Done<ReactorInfo>) {
        let id = device.clone();
        self.inner.maint_job_then("reset_fault", deadline, move |inner| inner.reset_fault(&id), done)
    }

    /// `HalAdmin::reset_heater_lock`: an IR read on the executor.
    pub fn reset_heater_lock_then(&self, device: &DeviceId, deadline: Deadline, done: Done<()>) {
        if let Err(e) = self.inner.check_running() {
            return done(Err(e));
        }
        self.inner.reset_heater_lock_then(device, deadline, done)
    }

    /// `HalAdmin::reprobe_slot` on `hal-maint` ("re-probe now",
    /// docs/hal.md, "Jammed slot"): runs the scan steps for `slot`
    /// even if it is quarantined and its back-off has not elapsed (or it is
    /// manual-re-admission only).
    pub fn reprobe_slot_then(&self, slot: Slot, deadline: Deadline, done: Done<SlotStatus>) {
        if !self.inner.execs.contains_key(&slot) {
            return done(Err(HalError::invalid(format!("slot {slot} not served by this backend"))));
        }
        self.inner.maint_job_then(
            "reprobe_slot",
            deadline,
            move |inner| {
                let slots = inner.run_scan(
                    scan::ScanReq { only: Some(vec![slot]), force_probe: vec![slot], immediate: true, ..scan::ScanReq::all() },
                    false,
                )?;
                slots
                    .into_iter()
                    .find(|s| s.slot == slot)
                    .ok_or_else(|| HalError::invalid(format!("slot {slot} not served by this backend")))
            },
            done,
        )
    }

    /// `HalAdmin::fault_inject` on `hal-maint`: at most
    /// [`MAX_ACTIVE_FAULTS`](chibio_api::limits::MAX_ACTIVE_FAULTS) active.
    pub fn fault_inject_then(
        &self,
        spec: chibio_api::fault::FaultSpec,
        deadline: Deadline,
        done: Done<chibio_api::fault::FaultId>,
    ) {
        self.inner.maint_job_then("fault_inject", deadline, move |inner| inner.fault_inject_now(spec), done)
    }

    /// `HalAdmin::fault_clear` on `hal-maint`.
    pub fn fault_clear_then(&self, id: Option<chibio_api::fault::FaultId>, deadline: Deadline, done: Done<u32>) {
        self.inner.maint_job_then(
            "fault_clear",
            deadline,
            move |inner| inner.backend.fault_clear(id).map_err(sim_admin_error),
            done,
        )
    }
}

impl<B: Backend> Controller for HalCore<B> {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        Ok(self.inner.lock().summaries())
    }

    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(self.handle(id))
    }

    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        self.inner.wait_done(|d| self.scan_then(None, d))
    }

    fn health(&self) -> HalResult<HalHealth> {
        let i = &self.inner;
        let now = i.now();
        let gate = i.gate(now);
        let mut bus = i.backend.bus_health();
        let contents = i.lock().slot_statuses(now);
        let bus_fault = i.bus_fault();
        if bus_fault {
            bus.state = chibio_api::hal::BusState::Fault;
        }
        if let Some(t) = &mut bus.last_error {
            cut_text(t, MAX_EVENT_TEXT);
        }
        let mut watchdog = i.watchdog.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(t) = &mut watchdog.stopped_reason {
            cut_text(t, MAX_EVENT_TEXT);
        }
        let slots = contents
            .into_iter()
            .map(|c| {
                let stuck = i.execs.get(&c.slot).map(|e| e.status(now, i.cfg.executor_stuck_after)).filter(|s| s.stuck);
                SlotHealth {
                    slot: c.slot,
                    content: c.content,
                    stuck: stuck.map(|s| StuckExecutor {
                        current_op: s.current_op.map(str::to_string),
                        busy_for: s.busy_for,
                        queue_len: s.queue_len,
                    }),
                }
            })
            .collect();
        Ok(HalHealth { healthy: gate.is_ok() && !bus_fault, bus: Some(bus), watchdog: Some(watchdog), slots })
    }

    fn hal_info(&self) -> HalResult<HalInfo> {
        let i = &self.inner;
        Ok(HalInfo {
            backend: i.backend.kind(),
            version: i.opts.version.clone(),
            started_at: i.started_at,
            safety: i.cfg.safety.clone(),
        })
    }
}

impl<B: Backend> HalAdmin for HalCore<B> {
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32> {
        self.inner.wait_done(|d| self.force_release_then(device, holder_prefix, d))
    }

    fn all_off(&self, device: &DeviceId) -> HalResult<()> {
        self.inner.wait_done(|d| self.all_off_then(device, d))
    }

    fn all_off_everywhere(&self) -> HalResult<()> {
        self.inner.wait_done(|d| self.all_off_everywhere_then(d))
    }

    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo> {
        self.inner.wait_done(|d| self.reset_fault_then(device, None, d))
    }

    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()> {
        self.inner.wait_done(|d| self.reset_heater_lock_then(device, None, d))
    }

    fn sim_set_od(&self, device: &DeviceId, od: f64) -> HalResult<()> {
        self.inner.check_running()?;
        let slot = {
            let st = self.inner.lock();
            st.device(device)?.slot.ok_or_else(|| HalError::Absent { device_id: device.clone() })?
        };
        self.inner.backend.sim_set_od(slot, od).map_err(|e| match e {
            BackendError::Unsupported { detail } | BackendError::InvalidArgument { detail } => HalError::invalid(detail),
            BackendError::NoDevice { .. } => HalError::Absent { device_id: device.clone() },
            e => HalError::Internal { message: e.to_string() },
        })
    }

    fn fault_inject(&self, spec: chibio_api::fault::FaultSpec) -> HalResult<chibio_api::fault::FaultId> {
        self.inner.wait_done(|d| self.fault_inject_then(spec, None, d))
    }

    fn fault_clear(&self, id: Option<chibio_api::fault::FaultId>) -> HalResult<u32> {
        self.inner.wait_done(|d| self.fault_clear_then(id, None, d))
    }

    fn fault_list(&self) -> HalResult<Vec<chibio_api::fault::ActiveFault>> {
        self.inner.check_running()?;
        self.inner.backend.fault_list().map_err(sim_admin_error)
    }

    fn sim_snapshot(&self, device: &DeviceId) -> HalResult<chibio_api::fault::SimSnapshot> {
        self.inner.check_running()?;
        let slot = {
            let st = self.inner.lock();
            st.device(device)?.slot.ok_or_else(|| HalError::Absent { device_id: device.clone() })?
        };
        self.inner.backend.sim_snapshot(slot).map_err(|e| match e {
            BackendError::NoDevice { .. } => HalError::Absent { device_id: device.clone() },
            e => sim_admin_error(e),
        })
    }

    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus> {
        self.inner.wait_done(|d| self.reprobe_slot_then(slot, None, d))
    }
}

/// Maps the error of a simulator-only backend call (fault injection,
/// snapshot) to the HAL error: refusals are `InvalidArgument`.
pub(crate) fn sim_admin_error(e: BackendError) -> HalError {
    match e {
        BackendError::Unsupported { detail } | BackendError::InvalidArgument { detail } => HalError::invalid(detail),
        BackendError::NoDevice { detail } => HalError::invalid(detail),
        e => HalError::Internal { message: e.to_string() },
    }
}
