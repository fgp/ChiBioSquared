//! Raw-variable adapters (docs/design.md, "Adapters";
//! docs/controlscripts.md, "Raw variables").
//!
//! [`RawAdapters`] keep the hardware (an `Arc<dyn Reactor>`) matching the
//! *desired* values in the variable store, and feed the sensor variables.
//!
//! # How it runs
//! One adapter thread ([`RawAdapters::spawn`], or the reactor's loop through
//! [`RawAdapters::spawn_with`]) loops: `step()` does everything that is due
//! and returns when to wake next; then it waits on the [`Clock`] until that
//! time, until the store's change hook raises its wake signal, or until the
//! HAL connection is readable ([`RawAdapters::ops_fd`]).
//! Tests (and the script runtime's tests) can call [`RawAdapters::step`]
//! directly, on any clock. All waits are `Clock` waits.
//!
//! # HAL calls: never waited for
//! The step makes its HAL calls through [`ops::HalOps`]: in the reactor
//! process split calls on the adapters thread's HAL connection
//! ([`ops::CqHalOps`], docs/datasink.md 3), so the thread never waits for
//! the HAL; with an in-process HAL blocking ones ([`ops::SyncHalOps`]), whose
//! replies are there at once (a step then behaves as with blocking calls).
//! A step handles the replies that came in, then starts what is due; what
//! depends on a reply (the apply after an acquire, the TTL refresh after a
//! renewal, the retry after an unknown outcome) follows in the step that
//! handles it, in the same order as with blocking calls. While a call for
//! an output, a pump or a lease is out, no other call for it is started:
//! the store holds only the newest desired value, which goes out after the
//! reply. A reply about a lease no longer held changes nothing; one to a
//! call that a newer belief overtook (`State::out_gen`) does not overwrite
//! it. A call without a reply times out at its deadline (the blocking
//! call's, docs/hal.md 2.9) and counts as an unknown outcome; not a timed
//! action's start, which waits for the HAL's answer (below).
//!
//! Script threads do not call the HAL through the adapters:
//! [`start_action`](RawAdapters::start_action) and
//! [`apply_now`](RawAdapters::apply_now) ask the adapters thread and wait
//! for its answer: a timed action's start until it is answered (the HAL
//! refuses it after its deadline, [`ACTION_START_DEADLINE`]; a hung HAL
//! is found by the reactor's HAL poll, and the dropped connection,
//! [`RawAdapters::drop_hal_connection`], ends the wait with
//! `Unavailable`), `apply_now` at most [`REPLY_WAIT`].
//!
//! # Locks
//! `st` (the believed state) is the *step lock*: `step`, `shutdown` and
//! the reply collection take it; with split calls never across a wait for
//! the HAL. Everything that serves an API call or a script (`status`,
//! `read_temperatures`, `observe_boot_epoch`) uses leaf locks (`view`,
//! `known_epoch`, ...) instead, so none of them waits for the adapter thread.
//!
//! # Leases
//! Resources owned by a script or by a manual session are leased from the HAL: one
//! lease per owner and *batch* of resources (holder
//! `"<device-id>@<tag>/<owner>"`, the tag random per adapters instance,
//! lease duration `default_lease`, 30 s), taken when the resource is claimed in
//! the store. When a lease's resources are no longer all owned by its owner,
//! the lease is released (the HAL safes the outputs) and the remaining
//! resources get a fresh lease. Leases are renewed every duration/3. `led_v`
//! has no lease of its own: it mixes into `led_b`/`led_i`, which the same
//! owner holds (the store enforces that). A lease the HAL lists (`info`,
//! the HAL poll) with our tag that we do not hold is ours from an acquire
//! whose answer was lost (a timeout, a dropped connection): it is released,
//! so our own re-acquire does not conflict with it until it expires.
//!
//! # Liveness
//! The adapters ask a [`Liveness`] whether an owner is healthy. A manual
//! session is healthy until its own deadline (`manual_session_ttl` after its
//! last renewal, docs/design.md, "Manual control"; [`SessionLiveness`] reads the
//! reactor's session table), so the outputs stop being renewed at the
//! deadline even if the bookkeeping (release, record; the reactor's
//! adapters thread) is late. **Only for healthy
//! owners** do they
//! * renew leases and refresh the TTL of `hw.heater.duty` / `hw.uv.level`
//!   (TTL = `min(max_*_ttl, 30 s)`; both at a third of the shorter of
//!   the lease duration and the TTLs),
//! * start or repeat pump runs, and apply any non-zero output.
//!
//! For an unhealthy owner they do nothing, so the HAL's TTL and lease expiry
//! safe the outputs (≤ 30 s for the lease, the heater's TTL, pumps their
//! remaining run). Writing a zero (heater 0, pump 0) is always applied:
//! it is the safe direction. If the owner becomes healthy again after its
//! lease expired, the renewal fails with `LeaseExpired`, the adapter takes a
//! new lease and re-applies the desired values.
//!
//! # Re-apply after `boot_epoch` changes
//! Every lease grant, `info()` poll (the reactor's 2 s HAL poll, [`RawAdapters::apply_info`]) and (optionally) spectrum
//! reports the HAL's `boot_epoch`. When it differs from the last seen one the
//! chips were re-initialised: all outputs are off, so the adapters forget what
//! they believe is applied and re-apply every desired output and pump.
//!
//! # Outputs
//! * `hw.heater.duty` → `HEAT` with a TTL, refreshed while healthy.
//! * `hw.stir.level` → `STIR` directly (the HAL does the spin-up).
//! * `hw.uv.level` → `UV` with a TTL; `hw.laser.level` → `LASER650`;
//!   `led_a..i.level` → `LEDA..I`.
//! * `led_v`: `LEDB = min(1, led_b + led_v·scale)`, `LEDI = min(1, led_i +
//!   led_v)` (legacy).
//! * `hw.pump{n}.dir`: 1 runs the pump forward, -1 in reverse, until it is set to
//!   0. The HAL only knows timed runs: one of 60 s, repeated every 30 s.
//! * Errors are never fatal: they are recorded in [`RawAdapters::status`]
//!   and retried after `retry_interval` (2 s). A failed apply whose outcome
//!   is unknown (bus/transport error) is treated as "unknown" and re-sent.
//!
//! # Sensors
//! The temperatures are read only on demand ([`RawAdapters::read_temperatures`],
//! for a measurement) into `hw.temp.internal/external/ir` (a sensor that
//! failed keeps its last value; one never read is null on the data stream);
//! there is no periodic sampling (docs/datasink.md 3). `hw.slot`,
//! `hw.led_version`, `hw.boot_epoch` come from the reactor's HAL poll
//! ([`RawAdapters::apply_info`]).
//!
//! Measurement functions live in [`measure`], the standard variable
//! declarations in [`vars`].

pub mod measure;
pub mod ops;
mod steplock;
pub mod vars;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use ops::{Done, HalOps, Op, SyncHalOps};
use steplock::{StepGuard, StepLock};

use chibio_api::RAW_RESOURCES;
use chibio_api::hal::{HalError, HalResult, OutputLevel, Reactor, Temperatures};
use chibio_api::ids::{Direction, LeaseId, Led, Output, PumpId, Resource};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value};
use chibio_clock::{Clock, MonoTime, Signal};

use crate::store::{Store, StoreEvent, Writer};

/// Tells the adapters whether the owner of a resource is healthy.
pub trait Liveness: Send + Sync {
    /// `true` while the owner's handlers run when due and finish within their
    /// deadlines; for a manual session, while its deadline has not passed.
    fn is_healthy(&self, owner: &Owner) -> bool;
    /// Registers a signal to raise when health changes (so the adapter
    /// thread re-evaluates).
    fn subscribe(&self, _wake: Signal) {}
}

/// The live manual-control sessions: id -> the time by which the session
/// must be renewed (docs/design.md, "Manual control"). Owned by the reactor, read by
/// the adapters through [`SessionLiveness`].
pub type ManualTable = Arc<Mutex<BTreeMap<chibio_api::ids::ManualSession, MonoTime>>>;

/// [`Liveness`] for the reactor: a script is as healthy as the `base`
/// registry says; a manual session is healthy exactly while it is in the
/// table and its deadline is in the future. Independent of any thread that
/// expires sessions.
pub struct SessionLiveness {
    base: Arc<dyn Liveness>,
    manual: ManualTable,
    clock: Arc<dyn Clock>,
}

impl SessionLiveness {
    pub fn new(base: Arc<dyn Liveness>, manual: ManualTable, clock: Arc<dyn Clock>) -> Self {
        SessionLiveness { base, manual, clock }
    }
}

impl Liveness for SessionLiveness {
    fn is_healthy(&self, owner: &Owner) -> bool {
        match owner {
            Owner::Manual(s) => {
                let now = self.clock.now();
                self.manual
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(s)
                    .is_some_and(|d| *d > now)
            }
            _ => self.base.is_healthy(owner),
        }
    }
    fn subscribe(&self, wake: Signal) {
        self.base.subscribe(wake);
    }
}

/// A [`Liveness`] where everybody is healthy.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct AlwaysHealthy;

#[cfg(test)]
impl Liveness for AlwaysHealthy {
    fn is_healthy(&self, _owner: &Owner) -> bool {
        true
    }
}

/// A settable [`Liveness`]: owners are healthy unless marked otherwise. The
/// script runtime updates it; tests use it directly.
#[derive(Default)]
pub struct HealthRegistry {
    unhealthy: Mutex<HashSet<Owner>>,
    wakes: Mutex<Vec<Signal>>,
}

impl HealthRegistry {
    pub fn new() -> Arc<HealthRegistry> {
        Arc::new(HealthRegistry::default())
    }

    /// Marks `owner` healthy or unhealthy.
    pub fn set_healthy(&self, owner: &Owner, healthy: bool) {
        {
            let mut u = self.unhealthy.lock().unwrap_or_else(|e| e.into_inner());
            if healthy {
                u.remove(owner);
            } else {
                u.insert(owner.clone());
            }
        }
        let wakes: Vec<Signal> = self.wakes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for w in wakes {
            w.raise();
        }
    }
}

impl Liveness for HealthRegistry {
    fn is_healthy(&self, owner: &Owner) -> bool {
        !self
            .unhealthy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(owner)
    }
    fn subscribe(&self, wake: Signal) {
        self.wakes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(wake);
    }
}

/// Adapter timing, derived from the HAL's safety config.
#[derive(Clone, Debug)]
pub struct AdapterConfig {
    /// Lease duration requested from the HAL (default 30 s, clamped to the
    /// safety config's lease bounds). Renewed at a third of it, or of a
    /// shorter TTL ([`AdapterConfig::renew_every`]).
    pub lease_duration: Duration,
    /// TTL used for `hw.heater.duty > 0` (`min(max_heat_ttl, 30 s)`).
    pub heat_ttl: Duration,
    /// TTL used for `hw.uv.level > 0` (`min(max_uv_ttl, 30 s)`).
    pub uv_ttl: Duration,
    /// Longest single pump run the HAL accepts.
    pub max_pump_run: Duration,
    /// Delay before retrying a failed HAL operation (2 s).
    pub retry_interval: Duration,
}

impl AdapterConfig {
    pub fn from_safety(s: &SafetyConfig) -> Self {
        let cap30 = Duration::from_secs(30);
        AdapterConfig {
            lease_duration: s.default_lease.clamp(s.min_lease, s.max_lease),
            heat_ttl: s.max_heat_ttl.min(cap30),
            uv_ttl: s.max_uv_ttl.min(cap30),
            max_pump_run: s.max_pump_run,
            retry_interval: Duration::from_secs(2),
        }
    }

    /// How often leases are renewed and the TTL outputs refreshed: a third
    /// of the shorter of the lease duration and the TTLs, so a heater or UV
    /// TTL shorter than the lease never runs out between refreshes.
    fn renew_every(&self) -> Duration {
        self.lease_duration.min(self.heat_ttl).min(self.uv_ttl) / 3
    }
}

/// What the adapters currently know (for the UI / diagnostics).
#[derive(Clone, Debug, PartialEq, Default)]
pub struct AdapterStatus {
    /// Live leases held.
    pub leases: usize,
    /// Last error per key (`"HEAT"`, `"PUMP1"`, `"acquire"`, `"renew"`,
    /// `"read_temperatures"`, ...); cleared on the next success of that
    /// operation.
    pub errors: BTreeMap<String, String>,
    /// The last seen HAL `boot_epoch`.
    pub boot_epoch: Option<u64>,
}

#[derive(Clone)]
struct LeaseRec {
    id: LeaseId,
    owner: Owner,
    resources: Vec<Resource>,
    renew_at: MonoTime,
}

#[derive(Default)]
struct PumpState {
    /// Last direction started (0 = believed stopped; NaN = unknown).
    dir: f64,
    next_due: Option<MonoTime>,
}

struct State {
    leases: Vec<LeaseRec>,
    /// What the HAL is believed to have per output (absent = 0; NaN = unknown).
    applied: HashMap<Output, f64>,
    pumps: HashMap<PumpId, PumpState>,
    /// Leases whose `release` failed with an unknown outcome: retried on the
    /// next passes (bounded), so a stopped script's outputs are not left on
    /// until the lease expires.
    pending_release: Vec<(LeaseId, u32)>,
    dropped: bool,
    /// The HAL calls: split calls on the adapters thread (the reactor
    /// process), or blocking ones ([`SyncHalOps`]).
    ops: Box<dyn HalOps>,
    /// The calls out, by ticket.
    out: HashMap<u64, Pending>,
    /// Replies read by [`RawAdapters::collect_ops`], handled by the next
    /// step.
    ready: Vec<(u64, HalResult<Done>)>,
    /// Timed actions waiting for the acquire of their lease.
    actions: Vec<ActionReq>,
    /// A call failed since the step began: the next one in
    /// `retry_interval`.
    failed: bool,
    /// Counts the times the device was gone (a pass stops there).
    gone: u64,
    /// Counts the shutdowns: a grant of an acquire started before the last
    /// one is released.
    shutdowns: u64,
    /// Per output and pump: raised whenever the believed state is
    /// replaced while a call may be out (a TTL refresh, a re-apply, a
    /// timed action, a shutdown). A reply to a call started under an older
    /// value does not overwrite the belief.
    out_gen: HashMap<Output, u64>,
    pump_gen: HashMap<PumpId, u64>,
}

impl State {
    fn new(ops: Box<dyn HalOps>) -> State {
        State {
            leases: Vec::new(),
            applied: HashMap::new(),
            pumps: HashMap::new(),
            pending_release: Vec::new(),
            dropped: false,
            ops,
            out: HashMap::new(),
            ready: Vec::new(),
            actions: Vec::new(),
            failed: false,
            gone: 0,
            shutdowns: 0,
            out_gen: HashMap::new(),
            pump_gen: HashMap::new(),
        }
    }
}

/// A call out, and what its reply means.
enum Pending {
    Acquire { owner: Owner, resources: Vec<Resource>, shutdowns: u64 },
    Renew { lease: LeaseId, resources: Vec<Resource> },
    /// `attempts`: of this release before this one.
    Release { lease: LeaseId, attempts: u32 },
    /// The levels, each with its output's `out_gen` at the start.
    Outputs { lease: LeaseId, levels: Vec<(OutputLevel, u64)> },
    /// A run of `hw.pumpN.dir` (`dir`; 0: the stop), started at `at`.
    Pump { lease: LeaseId, pump: PumpId, dir: f64, run: Duration, at: MonoTime, stamp: u64 },
    /// A timed action of a script, whose thread waits for `reply`.
    Action { lease: LeaseId, resource: Resource, reply: Arc<Reply<HalResult<()>>> },
}

/// A timed action asked for by a script thread ([`RawAdapters::start_action`]).
struct ActionReq {
    owner: Owner,
    action: chibio_api::hal::TimedAction,
    duration: Duration,
    tag: Option<chibio_api::hal::ActionTag>,
    reply: Arc<Reply<HalResult<()>>>,
    /// The acquire it waits for (its lease was not there yet).
    wait_for: Option<u64>,
    /// The start's absolute deadline: the HAL call's (the HAL refuses the
    /// start after it).
    deadline: MonoTime,
}

/// An answer another thread waits for, through the clock.
struct Reply<T> {
    v: Mutex<Option<T>>,
    sig: Signal,
}

impl<T> Reply<T> {
    fn new() -> Arc<Reply<T>> {
        Arc::new(Reply { v: Mutex::new(None), sig: Signal::new() })
    }
    fn set(&self, v: T) {
        *lock(&self.v) = Some(v);
        self.sig.raise();
    }
    fn take(&self) -> Option<T> {
        lock(&self.v).take()
    }
    /// The answer, however long it takes.
    fn wait_answer(&self, clock: &dyn Clock) -> T {
        loop {
            self.sig.clear();
            if let Some(v) = self.take() {
                return v;
            }
            clock.wait_until(None, Some(&self.sig));
        }
    }
    /// The answer, once it is there; `None` at `until`.
    fn wait(&self, clock: &dyn Clock, until: MonoTime) -> Option<T> {
        loop {
            self.sig.clear();
            if let Some(v) = self.take() {
                return Some(v);
            }
            if clock.now() >= until {
                return None;
            }
            clock.wait_until(Some(until), Some(&self.sig));
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn gen_of<K: std::hash::Hash + Eq>(m: &HashMap<K, u64>, k: K) -> u64 {
    m.get(&k).copied().unwrap_or(0)
}

fn bump<K: std::hash::Hash + Eq>(m: &mut HashMap<K, u64>, k: K) {
    *m.entry(k).or_default() += 1;
}

/// How long a measurement waits for the outputs to be applied
/// ([`RawAdapters::apply_now`]): the HAL call's deadline (30 s,
/// docs/hal.md 2.9) and a margin. The adapters thread answers by then (a
/// call without a reply times out at its deadline); the bound is for an
/// adapters thread that does not.
pub const REPLY_WAIT: Duration = Duration::from_secs(35);

/// The default deadline of a timed action's start
/// ([`RawAdapters::start_action`]), from the script's request: the HAL
/// call carries it, and the HAL does not start the action after it
/// (`Timeout`); the adapters do not check it themselves. The HAL answers
/// in milliseconds; an OD measurement of many samples can hold the bus
/// for seconds.
pub const ACTION_START_DEADLINE: Duration = Duration::from_secs(10);

/// While calls are out, the step looks for their replies at least this
/// often.
const OPS_RECHECK: Duration = Duration::from_millis(500);

/// How often a failed `release` is retried before it is left to the lease
/// expiry (≤ 30 s) and the output TTLs.
const MAX_RELEASE_ATTEMPTS: u32 = 5;

/// Length of the HAL runs that keep a pump going (`hw.pumpN.dir`), each
/// replaced half-way by the next.
const PUMP_RUN: Duration = Duration::from_secs(60);

/// What [`RawAdapters::status`] reports. A leaf lock, never held across a HAL
/// call: `status()` must not wait for the adapter thread.
#[derive(Default)]
struct View {
    leases: usize,
    /// The ids of the leases held (for [`RawAdapters::apply_info`]).
    lease_ids: Vec<LeaseId>,
    errors: BTreeMap<String, String>,
}

struct Desired {
    levels: HashMap<Output, f64>,
    pumps: HashMap<PumpId, f64>,
}

#[derive(PartialEq)]
enum ErrClass {
    LeaseGone,
    DeviceGone,
    /// Outcome of the call unknown (transport / bus).
    Ambiguous,
    /// Rejected, nothing changed.
    Rejected,
}

fn classify(e: &HalError) -> ErrClass {
    match e {
        HalError::LeaseExpired { .. } | HalError::NotLeased { .. } => ErrClass::LeaseGone,
        HalError::Absent { .. } | HalError::Faulted { .. } => ErrClass::DeviceGone,
        HalError::Bus { .. }
        | HalError::Unavailable { .. }
        | HalError::Timeout { .. }
        | HalError::Internal { .. } => ErrClass::Ambiguous,
        _ => ErrClass::Rejected,
    }
}

fn led_ns(l: Led) -> String {
    format!("led_{}", l.letter().to_ascii_lowercase())
}

fn output_ns(o: Output) -> String {
    match o {
        Output::Led(l) => led_ns(l),
        Output::Uv => "uv".into(),
        Output::Laser650 => "laser".into(),
        Output::Stir => "stir".into(),
        Output::Heat => "heater".into(),
    }
}

/// The desired-value variable of an output.
fn output_var(o: Output) -> String {
    match o {
        Output::Heat => "hw.heater.duty".into(),
        o => format!("hw.{}.level", output_ns(o)),
    }
}

/// The holder name of `owner`'s leases: `"<device-id>@<tag>/<owner>"`,
/// `prefix` being `"<device-id>@<tag>/"` ([`RawAdapters::holder_prefix`]).
fn holder_name(prefix: &str, owner: &Owner) -> String {
    match owner {
        Owner::Script(s) => format!("{prefix}{s}"),
        Owner::Manual(m) => format!("{prefix}manual-{m}"),
        _ => format!("{prefix}runtime"),
    }
}

/// A tag for one adapters instance (8 hex digits): random per process
/// (the command queue's process instance id), different for each
/// instance in a process.
fn new_holder_tag() -> String {
    static N: AtomicU64 = AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let x = chibio_cq::process_instance() ^ n.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    format!("{:08x}", (x ^ (x >> 32)) as u32)
}

/// The raw-variable adapters of one reactor. See the module docs.
pub struct RawAdapters {
    store: Arc<Store>,
    reactor: Arc<dyn Reactor>,
    clock: Arc<dyn Clock>,
    liveness: Arc<dyn Liveness>,
    cfg: AdapterConfig,
    wake: Signal,
    stopped: AtomicBool,
    reapply: AtomicBool,
    /// The HAL was found hung: the next step drops the HAL connection
    /// ([`drop_hal_connection`](Self::drop_hal_connection)).
    drop_conn: AtomicBool,
    known_epoch: Mutex<Option<u64>>,
    /// `"<device-id>@<tag>/"`: the start of the holder name of every
    /// lease these adapters take ([`holder_name`]). The tag is this
    /// instance's own, so a lease of this name the adapters do not know
    /// is theirs, from an acquire whose answer they never got
    /// ([`apply_info`](Self::apply_info)); other processes' leases never
    /// carry it.
    holder_prefix: String,
    /// Leases the HAL listed with our holder prefix that we do not hold
    /// (from the last `info`), with their holders: released by the next
    /// step unless an acquire of that holder is out.
    orphans: Mutex<Vec<(LeaseId, String)>>,
    /// The step lock: `step` and `shutdown` take it (and
    /// `start_action` / `apply_now` without the adapters thread). With
    /// split calls it is never held across a wait for the HAL; with
    /// [`SyncHalOps`] (an in-process HAL) across its calls. It waits
    /// through the clock (see [`steplock`]), so it may be held across HAL
    /// calls that wait on virtual time. Status reads use `view`.
    st: StepLock<State>,
    view: Mutex<View>,
    /// The timed actions asked for and not yet seen by a step.
    requests: Mutex<Vec<ActionReq>>,
    /// The adapters thread runs (see [`RawAdapters::spawn_with`]).
    thread_running: AtomicBool,
    /// The ops are split calls (only the adapters thread may use them).
    split: AtomicBool,
    /// Counts the `apply_now` requests; the waiting ones by number.
    apply_req: AtomicU64,
    apply_waiters: Mutex<Vec<(u64, Arc<Reply<()>>)>>,
}

impl RawAdapters {
    /// Creates the adapters and hooks them into the store. The standard
    /// variables must be declared ([`vars::declare_standard`]).
    pub fn new(
        store: Arc<Store>,
        reactor: Arc<dyn Reactor>,
        clock: Arc<dyn Clock>,
        liveness: Arc<dyn Liveness>,
        cfg: AdapterConfig,
    ) -> Arc<RawAdapters> {
        let wake = Signal::new();
        let w = wake.clone();
        store.subscribe(Arc::new(move |ev: &StoreEvent| {
            let relevant = match ev {
                StoreEvent::Value { name, .. } => {
                    RAW_RESOURCES.iter().any(|(ns, _)| Some(*ns) == name.group())
                }
                StoreEvent::Owner { .. } => true,
                StoreEvent::Layout | StoreEvent::Meta { .. } => false,
            };
            if relevant {
                w.raise();
            }
        }));
        liveness.subscribe(wake.clone());
        Arc::new(RawAdapters {
            store,
            clock,
            liveness,
            cfg,
            wake,
            stopped: AtomicBool::new(false),
            reapply: AtomicBool::new(false),
            drop_conn: AtomicBool::new(false),
            known_epoch: Mutex::new(None),
            holder_prefix: format!("{}@{}/", reactor.device_id(), new_holder_tag()),
            orphans: Mutex::new(Vec::new()),
            st: StepLock::new(State::new(Box::new(SyncHalOps::new(reactor.clone())))),
            view: Mutex::new(View::default()),
            requests: Mutex::new(Vec::new()),
            thread_running: AtomicBool::new(false),
            split: AtomicBool::new(false),
            apply_req: AtomicU64::new(0),
            apply_waiters: Mutex::new(Vec::new()),
            reactor,
        })
    }

    /// Current status.
    pub fn status(&self) -> AdapterStatus {
        let (leases, errors) = {
            let v = self.lock_view();
            (v.leases, v.errors.clone())
        };
        AdapterStatus {
            leases,
            errors,
            boot_epoch: *self.known_epoch.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    fn lock_view(&self) -> MutexGuard<'_, View> {
        self.view.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_err(&self, key: &str, msg: String) {
        self.lock_view().errors.insert(key.to_string(), msg);
    }

    fn clear_err(&self, key: &str) {
        self.lock_view().errors.remove(key);
    }

    fn publish(&self, st: &State) {
        let mut v = self.lock_view();
        v.leases = st.leases.len();
        if v.lease_ids.len() != st.leases.len() || v.lease_ids.iter().zip(&st.leases).any(|(a, b)| *a != b.id) {
            v.lease_ids = st.leases.iter().map(|l| l.id).collect();
        }
    }

    /// The start of the holder name of this instance's leases,
    /// `"<device-id>@<tag>/"` (the owner follows).
    pub fn holder_prefix(&self) -> &str {
        &self.holder_prefix
    }

    fn lock_st(&self) -> StepGuard<'_, State> {
        self.st.lock(&*self.clock)
    }

    fn healthy(&self, owner: &Owner) -> bool {
        self.liveness.is_healthy(owner)
    }

    // ---- boot_epoch --------------------------------------------------------

    /// Makes the next `step` re-apply every desired output, e.g. after the
    /// HAL process restarted. Also forgets the last seen `boot_epoch`: it
    /// starts at 1 again in a new HAL process.
    pub fn force_reapply(&self) {
        *self.known_epoch.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.reapply.store(true, Ordering::SeqCst);
        self.wake.raise();
    }

    /// The HAL was found hung (the reactor's HAL poll failed three times
    /// in a row, docs/design.md 6.2, 6.5): the next step drops the HAL
    /// connection. Every call still out on it ends as with a lost connection
    /// (`Unavailable`, outcome unknown): a script waiting for a timed
    /// action's start gets its answer, the other calls are retried as any
    /// unknown outcome (on a new connection, by the usual rules). Nothing
    /// waits for the old connection's late replies: they are never read.
    /// With blocking calls (an in-process HAL) nothing happens. From any
    /// thread; it wakes the adapters thread.
    pub fn drop_hal_connection(&self) {
        self.drop_conn.store(true, Ordering::SeqCst);
        self.wake.raise();
    }

    /// Reports a `boot_epoch` seen anywhere (`info`, spectrum). Only an
    /// *increase* makes the next `step` re-apply every desired output; a
    /// stale (lower) report that overtook a newer one on another thread is
    /// ignored, so one re-initialisation causes one re-apply and one pump
    /// dose.
    pub fn observe_boot_epoch(&self, epoch: u64) {
        self.note_epoch(epoch, false);
    }

    /// Like [`observe_boot_epoch`](Self::observe_boot_epoch) for a lease
    /// grant on the adapter thread, which is ordered against the HAL: any
    /// difference counts (a lower epoch means the HAL restarted).
    fn observe_grant_epoch(&self, epoch: u64) {
        self.note_epoch(epoch, true);
    }

    fn note_epoch(&self, epoch: u64, authoritative: bool) {
        let changed = {
            let mut k = self.known_epoch.lock().unwrap_or_else(|e| e.into_inner());
            match *k {
                Some(old) if epoch < old && !authoritative => return,
                Some(old) if epoch == old => false,
                Some(_) => {
                    *k = Some(epoch);
                    true
                }
                None => {
                    *k = Some(epoch);
                    false
                }
            }
        };
        let _ = self.store.write(
            "hw.boot_epoch",
            Value::Int(epoch as i64),
            Writer::Runtime,
        );
        if changed {
            tracing::warn!(
                epoch,
                "HAL boot_epoch changed: re-applying all desired outputs"
            );
            self.reapply.store(true, Ordering::SeqCst);
            self.wake.raise();
        }
    }

    /// The signal that wakes the adapter thread (the store's hook raises it
    /// for raw values and owners; the reactor's adapters thread waits on it).
    pub fn wake_signal(&self) -> &Signal {
        &self.wake
    }

    // ---- sensors and info ---------------------------------------------------------

    /// Reads the thermometers now (on demand) and updates `hw.temp.*`. A sensor
    /// that failed keeps its last value; an error is returned only if the HAL
    /// call failed.
    pub fn read_temperatures(&self) -> HalResult<Temperatures> {
        let res = self.reactor.read_temperatures();
        match &res {
            Ok(t) => {
                for (name, v) in [
                    ("hw.temp.internal", t.internal),
                    ("hw.temp.external", t.external),
                    ("hw.temp.ir", t.ir),
                ] {
                    if let Some(x) = v {
                        let _ = self.store.write(name, Value::Float(x), Writer::Runtime);
                    }
                }
                self.clear_err("read_temperatures");
            }
            Err(e) => {
                self.set_err("read_temperatures", e.to_string());
            }
        }
        res
    }

    /// The device facts of an `info()` answer (the reactor's HAL poll):
    /// `hw.slot`, `hw.led_version`, and the boot epoch (a change re-applies
    /// the outputs).
    pub fn apply_info(&self, info: &chibio_api::hal::ReactorInfo) {
        let slot = info.slot.map(|s| s.to_string()).unwrap_or_default();
        let ver = match info.led_version {
            None => 0,
            Some(chibio_api::hal::LedVersion::V1) => 1,
            Some(chibio_api::hal::LedVersion::V2) => 2,
        };
        let _ = self.store.write("hw.slot", Value::String(slot), Writer::Runtime);
        let _ = self.store.write("hw.led_version", Value::Int(ver), Writer::Runtime);
        self.observe_boot_epoch(info.boot_epoch);
        // Leases of ours we do not know: granted to an acquire whose
        // answer was lost (a timeout, a dropped or lost connection). They
        // would block our own re-acquire (`LeaseConflict`) until they
        // expire: the next step releases them.
        let known = self.lock_view().lease_ids.clone();
        let orphans: Vec<(LeaseId, String)> = info
            .leases
            .iter()
            .filter(|l| l.holder.starts_with(&self.holder_prefix) && !known.contains(&l.id))
            .map(|l| (l.id, l.holder.clone()))
            .collect();
        let any = !orphans.is_empty();
        *self.orphans.lock().unwrap_or_else(|e| e.into_inner()) = orphans;
        if any {
            self.wake.raise();
        }
    }

    // ---- desired state -----------------------------------------------------

    fn read_desired(&self) -> Option<Desired> {
        let mut names: Vec<String> = Vec::new();
        for o in Output::ALL {
            names.push(output_var(o));
        }
        names.push("hw.led_v.level".into());
        names.push("hw.led_v.scale".into());
        for p in PumpId::ALL {
            names.push(format!("hw.pump{}.dir", p.number()));
        }
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let vals = self.store.get_many(&refs).ok()?;
        let f: HashMap<&str, f64> = refs
            .iter()
            .copied()
            .zip(vals.iter().map(|v| v.as_f64().unwrap_or(0.0)))
            .collect();
        let mut levels = HashMap::new();
        for o in Output::ALL {
            let mut l = f[output_var(o).as_str()];
            match o {
                Output::Led(Led::B) => l = (l + f["hw.led_v.level"] * f["hw.led_v.scale"]).min(1.0),
                Output::Led(Led::I) => l = (l + f["hw.led_v.level"]).min(1.0),
                _ => {}
            }
            levels.insert(o, l);
        }
        let mut pumps = HashMap::new();
        for p in PumpId::ALL {
            pumps.insert(p, f[format!("hw.pump{}.dir", p.number()).as_str()]);
        }
        Some(Desired { levels, pumps })
    }

    fn owned_resources(&self) -> BTreeMap<Resource, Owner> {
        let mut m = BTreeMap::new();
        for (ns, resources) in RAW_RESOURCES {
            if let Some(o @ (Owner::Script(_) | Owner::Manual(_))) = self.store.owner_of(ns) {
                for r in *resources {
                    m.insert(*r, o.clone());
                }
            }
        }
        m
    }

    // ---- error bookkeeping -------------------------------------------------------

    fn note(&self, key: &str, e: &HalError) {
        let msg = e.to_string();
        let mut v = self.lock_view();
        if v.errors.get(key) != Some(&msg) {
            tracing::warn!(key, error = %msg, "adapter HAL operation failed");
        }
        v.errors.insert(key.to_string(), msg);
    }

    // ---- requests of other threads -----------------------------------------------

    /// Whether the adapters thread runs (and serves the requests of
    /// [`start_action`](Self::start_action) and [`apply_now`](Self::apply_now)).
    /// Without it (tests that step by hand) they are served on the caller's
    /// thread.
    fn on_thread(&self) -> bool {
        self.thread_running.load(Ordering::SeqCst)
    }

    /// Starts a tagged timed action for `owner` under its lease
    /// (`pump_run` / `pulse` of a script, docs/controlscripts.md, "Timed actions"): a pump run
    /// or a pulse of an output, stopped by the HAL at its deadline, whose end
    /// the HAL reports with `tag`. A pump run of 0 s stops the pump.
    ///
    /// The adapters thread makes the call (its next step, at once: the
    /// request wakes it) and this waits for the answer, without a timeout
    /// of its own. The HAL call carries `deadline` (absolute, normally the
    /// script's request plus [`ACTION_START_DEADLINE`]; the time left when
    /// it is sent), and the HAL does not start the action after it
    /// (`Timeout`: not started); the adapters do not check it themselves
    /// and wait for the HAL's answer, however late it comes. A dropped
    /// connection to the HAL fails the call (`Unavailable`; the outcome is
    /// unknown), the adapters' shutdown fails what waits; so does a hung
    /// HAL, whose connection is dropped once the HAL poll finds it hung
    /// ([`drop_hal_connection`](Self::drop_hal_connection)). If `owner` has no lease of the resource yet
    /// (a script only just switched on: its first handler can run before
    /// the lease is taken), the action waits for the lease being acquired
    /// and is sent once it is there (the HAL refuses it if that was too
    /// late).
    ///
    /// The caller has checked that the pump's `dir` / the output's level is
    /// 0, so the reconciliation leaves it alone; the
    /// believed state is set to "stopped / 0" accordingly (the action replaces
    /// whatever ran). Fails with the HAL's error, `NotLeased` if no lease of
    /// `owner` covers the resource and none can be taken, or `InvalidArgument` for an unhealthy
    /// owner.
    pub fn start_action(
        &self,
        owner: &Owner,
        action: &chibio_api::hal::TimedAction,
        duration: Duration,
        tag: Option<chibio_api::hal::ActionTag>,
        deadline: MonoTime,
    ) -> HalResult<()> {
        if !self.healthy(owner) {
            return Err(HalError::InvalidArgument {
                message: format!("{owner} is not healthy: no new actions"),
            });
        }
        let reply = Reply::new();
        let req = ActionReq {
            owner: owner.clone(),
            action: *action,
            duration,
            tag,
            reply: reply.clone(),
            wait_for: None,
            deadline,
        };
        lock(&self.requests).push(req);
        if !self.on_thread() {
            if self.split.load(Ordering::SeqCst) {
                return Err(HalError::Unavailable {
                    message: "the adapters thread is not running".into(),
                });
            }
            let mut st = self.lock_st();
            let now = self.clock.now();
            self.drain(&mut st, now);
            self.serve_actions(&mut st, now, true);
            self.publish(&st);
            drop(st);
            return reply.take().unwrap_or_else(|| {
                Err(HalError::Internal {
                    message: "the action was not served".into(),
                })
            });
        }
        self.wake.raise();
        reply.wait_answer(&*self.clock)
    }

    /// Brings the HAL in line with the store, e.g. before a measurement:
    /// asks the adapters thread for a step and waits (at most
    /// [`REPLY_WAIT`]) until it has no call that changes an output out any
    /// more (acquire, release, output levels, pump runs, timed actions),
    /// i.e. until what the store held when this was called is applied, or
    /// failed (as a step does, a failure is retried later; the
    /// measurement goes on). Without the adapters thread: a step on the
    /// caller's thread.
    pub fn apply_now(&self) {
        if !self.on_thread() {
            if !self.split.load(Ordering::SeqCst) {
                self.step();
            }
            return;
        }
        let reply = Reply::new();
        {
            // Numbered under the lock, so the list stays in order.
            let mut w = lock(&self.apply_waiters);
            let n = self.apply_req.fetch_add(1, Ordering::SeqCst) + 1;
            w.push((n, reply.clone()));
        }
        self.wake.raise();
        let until = self.clock.now() + REPLY_WAIT;
        if reply.wait(&*self.clock, until).is_none() {
            tracing::warn!("the outputs were not applied in time before a measurement");
        }
    }

    /// Serves the timed actions: the new requests and those waiting for
    /// their lease. `reconcile`: take a missing lease here (the caller's
    /// thread, without the adapters thread; the step has just reconciled).
    fn serve_actions(&self, st: &mut State, now: MonoTime, reconcile: bool) {
        use chibio_api::hal::TimedAction;
        let mut queue = std::mem::take(&mut st.actions);
        queue.append(&mut lock(&self.requests));
        for mut a in queue {
            let resource = match a.action {
                TimedAction::Pump { pump, .. } => Resource::Pump(pump),
                TimedAction::Pulse { output, .. } => Resource::Output(output),
            };
            // Its deadline is the HAL's to check: sent even if late.
            let find = |st: &State| {
                st.leases
                    .iter()
                    .find(|l| l.owner == a.owner && l.resources.contains(&resource))
                    .map(|l| l.id)
            };
            let mut lease = find(st);
            if lease.is_none() && reconcile {
                self.reconcile(st, now);
                self.drain(st, now);
                self.publish(st);
                lease = find(st);
            }
            if let Some(id) = lease {
                self.start_timed(st, id, resource, a, now);
                continue;
            }
            // An acquire for it is out: wait for that one (only: if it
            // fails, so does the action, as without split calls).
            let acquiring = |t: &u64| {
                matches!(st.out.get(t), Some(Pending::Acquire { owner, resources, .. })
                    if *owner == a.owner && resources.contains(&resource))
            };
            if a.wait_for.is_none() {
                a.wait_for = st.out.keys().copied().find(|t| acquiring(t));
            }
            if a.wait_for.as_ref().is_some_and(|t| st.out.contains_key(t)) {
                st.actions.push(a);
                continue;
            }
            a.reply.set(Err(HalError::InvalidArgument {
                message: format!("no lease of {} covers {resource}", a.owner),
            }));
        }
    }

    fn start_timed(&self, st: &mut State, id: LeaseId, resource: Resource, a: ActionReq, now: MonoTime) {
        use chibio_api::hal::TimedAction;
        // The request's own deadline, as the time left now (the call goes
        // out now; the step's calls before it took time). Zero if it has
        // passed: the HAL refuses it.
        let deadline = Some(a.deadline.saturating_duration_since(self.clock.now()));
        let op = match a.action {
            TimedAction::Pump { pump, direction } => {
                st.pumps.insert(pump, PumpState::default());
                bump(&mut st.pump_gen, pump);
                Op::RunPump { lease: id, pump, direction, duration: a.duration, tag: a.tag, deadline }
            }
            TimedAction::Pulse { output, level } => {
                st.applied.insert(output, 0.0);
                bump(&mut st.out_gen, output);
                Op::Pulse { lease: id, output, level, duration: a.duration, tag: a.tag, deadline }
            }
        };
        self.start(st, op, Pending::Action { lease: id, resource, reply: a.reply });
        self.drain(st, now);
    }

    fn drop_lease(&self, st: &mut State, id: LeaseId) {
        if let Some(pos) = st.leases.iter().position(|l| l.id == id) {
            let rec = st.leases.remove(pos);
            self.forget_resources(st, &rec.resources);
            st.dropped = true;
        }
    }

    /// After a lease is gone the HAL has safed its resources.
    fn forget_resources(&self, st: &mut State, resources: &[Resource]) {
        for r in resources {
            match r {
                Resource::Output(o) => {
                    st.applied.remove(o);
                }
                Resource::Pump(p) => {
                    st.pumps.remove(p);
                }
            }
        }
    }

    fn device_gone(&self, st: &mut State) {
        st.leases.clear();
        st.pending_release.clear();
        st.applied.clear();
        st.pumps.clear();
        st.gone += 1;
    }

    // ---- HAL calls ------------------------------------------------------------------

    /// Starts `op` (never waits for the HAL); its reply is handled by a
    /// later [`drain`](Self::drain).
    fn start(&self, st: &mut State, op: Op, p: Pending) {
        let t = st.ops.start(op);
        st.out.insert(t, p);
    }

    /// Handles every reply that is there (with [`SyncHalOps`]: the calls
    /// just made).
    fn drain(&self, st: &mut State, now: MonoTime) {
        loop {
            let mut done = std::mem::take(&mut st.ready);
            done.append(&mut st.ops.collect());
            if done.is_empty() {
                return;
            }
            for (t, r) in done {
                if let Some(p) = st.out.remove(&t) {
                    self.finish(st, p, r, now);
                }
            }
        }
    }

    /// Reads the replies that are there without handling them (the next
    /// step does): the adapters thread calls it after the other reads of
    /// its HAL connection (the poll), which may have taken them off the
    /// connection, so none waits for a readable connection that never
    /// comes. Returns whether there were any.
    pub fn collect_ops(&self) -> bool {
        let mut st = self.lock_st();
        let mut r = st.ops.collect();
        let any = !r.is_empty();
        st.ready.append(&mut r);
        any
    }

    /// The connection to wait for while calls are out (`None`: none out,
    /// or not split calls).
    pub fn ops_fd(&self) -> Option<std::os::fd::RawFd> {
        let st = self.lock_st();
        if st.out.is_empty() { None } else { st.ops.fd() }
    }

    /// Replaces the HAL calls (default: [`SyncHalOps`] over the reactor
    /// handle). Before the adapters thread starts.
    pub fn set_ops(&self, ops: Box<dyn HalOps>) {
        let mut st = self.lock_st();
        self.split.store(ops.is_split(), Ordering::SeqCst);
        st.ops = ops;
    }

    /// Handles the reply `r` to the call `p`. A reply about a lease the
    /// adapters no longer hold changes nothing but the error status (its
    /// resources were forgotten with it); one that a newer belief
    /// overtook (a TTL refresh, a re-apply, a timed action:
    /// [`State::out_gen`]) does not overwrite it.
    fn finish(&self, st: &mut State, p: Pending, r: HalResult<Done>, now: MonoTime) {
        let live = |st: &State, id: LeaseId| st.leases.iter().any(|l| l.id == id);
        match p {
            Pending::Acquire { owner, resources, shutdowns } => match r {
                Ok(Done::Grant(g)) if shutdowns != st.shutdowns => {
                    // Asked for before a shutdown released everything.
                    self.start(st, Op::Release { lease: g.lease }, Pending::Release { lease: g.lease, attempts: 0 });
                }
                Ok(Done::Grant(g)) => {
                    self.clear_err("acquire");
                    self.forget_resources(st, &resources);
                    st.leases.push(LeaseRec {
                        id: g.lease,
                        owner,
                        resources,
                        renew_at: now + self.cfg.renew_every(),
                    });
                    self.observe_grant_epoch(g.boot_epoch);
                }
                Ok(Done::Unit) => {}
                Err(e) => {
                    self.note("acquire", &e);
                    st.failed = true;
                    if classify(&e) == ErrClass::DeviceGone {
                        self.device_gone(st);
                    }
                }
            },
            Pending::Renew { lease, resources } => match r {
                Ok(Done::Grant(g)) => {
                    self.clear_err("renew");
                    if live(st, lease) {
                        if let Some(l) = st.leases.iter_mut().find(|l| l.id == lease) {
                            l.renew_at = now + self.cfg.renew_every();
                        }
                        // TTL outputs are re-set with a fresh TTL: forget the
                        // believed state so the apply pass sends them again
                        // (one whose set is out: after its reply).
                        for r in &resources {
                            if let Resource::Output(o @ (Output::Heat | Output::Uv)) = r {
                                let setting = st.out.values().any(|p| {
                                    matches!(p, Pending::Outputs { levels, .. } if levels.iter().any(|(l, _)| l.output == *o && l.level != 0.0))
                                });
                                if setting || st.applied.get(o).is_some_and(|v| *v != 0.0) {
                                    st.applied.insert(*o, f64::NAN);
                                    bump(&mut st.out_gen, *o);
                                }
                            }
                        }
                    }
                    self.observe_grant_epoch(g.boot_epoch);
                }
                Ok(Done::Unit) => {}
                Err(e) => {
                    self.note("renew", &e);
                    st.failed = true;
                    match classify(&e) {
                        ErrClass::LeaseGone => self.drop_lease(st, lease),
                        ErrClass::DeviceGone => self.device_gone(st),
                        _ => {
                            if let Some(l) = st.leases.iter_mut().find(|l| l.id == lease) {
                                l.renew_at = now + self.cfg.retry_interval;
                            }
                        }
                    }
                }
            },
            Pending::Release { lease, attempts } => match r {
                Ok(_) => self.clear_err("release"),
                // Gone (expired or released before), device gone (the HAL
                // safed it) or rejected: nothing more to do. Unknown
                // outcome: retried on the next passes, a few times (the
                // HAL may never have seen it).
                Err(e) if classify(&e) == ErrClass::Ambiguous => {
                    self.note("release", &e);
                    st.failed = true;
                    if attempts + 1 < MAX_RELEASE_ATTEMPTS {
                        st.pending_release.push((lease, attempts + 1));
                    } else {
                        tracing::error!(lease = ?lease, "giving up releasing a lease; it expires by itself");
                    }
                }
                Err(_) => {}
            },
            Pending::Outputs { lease, levels } => match r {
                Ok(_) => {
                    let current = live(st, lease);
                    for (l, g) in &levels {
                        if current && gen_of(&st.out_gen, l.output) == *g {
                            st.applied.insert(l.output, l.level);
                        }
                        self.clear_err(&l.output.to_string());
                    }
                }
                Err(e) => {
                    st.failed = true;
                    for (l, _) in &levels {
                        self.note(&l.output.to_string(), &e);
                    }
                    match classify(&e) {
                        ErrClass::LeaseGone => self.drop_lease(st, lease),
                        ErrClass::DeviceGone => self.device_gone(st),
                        ErrClass::Ambiguous => {
                            if live(st, lease) {
                                for (l, _) in &levels {
                                    st.applied.insert(l.output, f64::NAN);
                                }
                            }
                        }
                        ErrClass::Rejected => {}
                    }
                }
            },
            Pending::Pump { lease, pump, dir, run, at, stamp: g } => {
                let key = pump.to_string();
                match r {
                    Ok(_) => {
                        if live(st, lease) && gen_of(&st.pump_gen, pump) == g {
                            let ps = st.pumps.entry(pump).or_default();
                            if dir == 0.0 {
                                ps.dir = 0.0;
                                ps.next_due = None;
                            } else {
                                ps.dir = dir;
                                ps.next_due = Some(at + run / 2);
                            }
                        }
                        self.clear_err(&key);
                    }
                    Err(e) => {
                        st.failed = true;
                        self.note(&key, &e);
                        match classify(&e) {
                            ErrClass::LeaseGone => self.drop_lease(st, lease),
                            ErrClass::DeviceGone => self.device_gone(st),
                            _ => {
                                if live(st, lease) {
                                    if let Some(ps) = st.pumps.get_mut(&pump) {
                                        ps.dir = f64::NAN;
                                        ps.next_due = None;
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Pending::Action { lease, resource, reply } => {
                if let Err(e) = &r {
                    self.note(&resource.to_string(), e);
                    match classify(e) {
                        ErrClass::LeaseGone => self.drop_lease(st, lease),
                        ErrClass::DeviceGone => self.device_gone(st),
                        _ => {}
                    }
                    self.wake.raise();
                }
                reply.set(r.map(|_| ()));
            }
        }
    }

    fn output_busy(st: &State, o: Output) -> bool {
        st.out.values().any(|p| match p {
            Pending::Outputs { levels, .. } => levels.iter().any(|(l, _)| l.output == o),
            Pending::Action { resource, .. } => *resource == Resource::Output(o),
            _ => false,
        })
    }

    fn pump_busy(st: &State, pump: PumpId) -> bool {
        st.out.values().any(|p| match p {
            Pending::Pump { pump: q, .. } => *q == pump,
            Pending::Action { resource, .. } => *resource == Resource::Pump(pump),
            _ => false,
        })
    }

    fn renewing(st: &State, lease: LeaseId) -> bool {
        st.out.values().any(|p| matches!(p, Pending::Renew { lease: l, .. } if *l == lease))
    }

    // ---- the step -----------------------------------------------------------------

    /// Does everything that is due now and returns the time of the next
    /// wake-up (never earlier than now; `None`: nothing is due until the
    /// next wake). Never waits for the HAL (with split calls): it handles
    /// the replies that are there and starts the calls that are due. Safe
    /// to call from several threads (calls are serialised), but normally
    /// only the adapters thread calls it (split calls must).
    pub fn step(&self) -> Option<MonoTime> {
        let req = self.apply_req.load(Ordering::SeqCst);
        let now = self.clock.now();
        let mut st = self.lock_st();
        st.failed = false;
        if self.drop_conn.swap(false, Ordering::SeqCst) {
            let out = st.out.len();
            tracing::warn!(calls_out = out, "the HAL does not answer: dropping the HAL connection");
            st.ops.drop_connection("dropped: the HAL does not answer");
        }
        self.drain(&mut st, now);
        self.apply(&mut st, now);

        let mut next: Option<MonoTime> = None;
        let mut at = |t: MonoTime| next = Some(next.map_or(t, |n: MonoTime| n.min(t)));
        for rec in &st.leases {
            if self.healthy(&rec.owner) && !Self::renewing(&st, rec.id) {
                at(rec.renew_at);
            }
        }
        let owners: HashMap<Resource, &Owner> = st
            .leases
            .iter()
            .flat_map(|l| l.resources.iter().map(move |r| (*r, &l.owner)))
            .collect();
        for (p, ps) in &st.pumps {
            if let (Some(d), Some(o)) = (ps.next_due, owners.get(&Resource::Pump(*p))) {
                if ps.dir != 0.0 && self.healthy(o) && !Self::pump_busy(&st, *p) {
                    at(d);
                }
            }
        }
        if st.failed || st.dropped {
            at(now + self.cfg.retry_interval);
        }
        if !st.out.is_empty() {
            // Replies are also looked for without a readable connection
            // (another read of it may have taken them; a timeout leaves
            // none).
            at(now + OPS_RECHECK);
        }
        let settled = !st.out.values().any(|p| !matches!(p, Pending::Renew { .. }));
        drop(st);
        if settled {
            let mut w = lock(&self.apply_waiters);
            let k = w.iter().take_while(|(n, _)| *n <= req).count();
            for (_, r) in w.drain(..k) {
                r.set(());
            }
        }
        next.map(|n| n.max(now))
    }

    /// Reconciles the leases and applies the desired outputs, as far as no
    /// call for them is out (a value that changed meanwhile goes out after
    /// the reply: the store holds only the newest).
    fn apply(&self, st: &mut State, now: MonoTime) {
        for _ in 0..4 {
            if self.reapply.swap(false, Ordering::SeqCst) {
                st.applied.clear();
                st.pumps.clear();
                for o in Output::ALL {
                    bump(&mut st.out_gen, o);
                }
                for p in PumpId::ALL {
                    bump(&mut st.pump_gen, p);
                }
            }
            st.dropped = false;
            self.reconcile(st, now);
            self.publish(st);
            self.serve_actions(st, now, false);
            self.renew(st, now);
            self.publish(st);
            if st.dropped || self.reapply.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(desired) = self.read_desired() {
                self.apply_outputs(st, &desired, now);
                self.apply_pumps(st, &desired, now);
            }
            self.publish(st);
            if !st.dropped && !self.reapply.load(Ordering::SeqCst) {
                break;
            }
        }
    }

    fn retry_releases(&self, st: &mut State) {
        for (id, attempts) in std::mem::take(&mut st.pending_release) {
            self.start(st, Op::Release { lease: id }, Pending::Release { lease: id, attempts });
        }
    }

    /// Releases the orphans [`apply_info`](Self::apply_info) found: leases
    /// of ours that we neither hold nor release already. Not while an
    /// acquire of the same holder is out (the lease may be its grant, its
    /// answer still on the way); a later `info` lists it again if it is an
    /// orphan. A lease released twice (an `info` older than our release)
    /// is answered `LeaseExpired`: harmless.
    fn release_orphans(&self, st: &mut State) {
        let orphans = std::mem::take(&mut *self.orphans.lock().unwrap_or_else(|e| e.into_inner()));
        for (id, holder) in orphans {
            let ours = st.leases.iter().any(|l| l.id == id)
                || st.pending_release.iter().any(|(l, _)| *l == id)
                || st.out.values().any(|p| match p {
                    Pending::Release { lease, .. } => *lease == id,
                    Pending::Acquire { owner, .. } => holder_name(&self.holder_prefix, owner) == holder,
                    _ => false,
                });
            if !ours {
                tracing::warn!(lease = ?id, holder, "releasing a lease of ours whose grant never reached us");
                self.start(st, Op::Release { lease: id }, Pending::Release { lease: id, attempts: 0 });
            }
        }
    }

    /// Takes leases for newly owned resources and releases leases whose
    /// resources changed owner. Resources whose acquire is out count as
    /// leased.
    fn reconcile(&self, st: &mut State, now: MonoTime) {
        self.retry_releases(st);
        self.release_orphans(st);
        let owned = self.owned_resources();
        // Release leases that no longer match ownership.
        let mut i = 0;
        while i < st.leases.len() {
            let rec = &st.leases[i];
            if rec
                .resources
                .iter()
                .any(|r| owned.get(r) != Some(&rec.owner))
            {
                let rec = st.leases.remove(i);
                self.start(st, Op::Release { lease: rec.id }, Pending::Release { lease: rec.id, attempts: 0 });
                self.forget_resources(st, &rec.resources);
                continue;
            }
            i += 1;
        }
        self.drain(st, now);
        // Lease what is owned but not yet leased.
        let mut leased: HashSet<Resource> = st
            .leases
            .iter()
            .flat_map(|l| l.resources.iter().copied())
            .collect();
        for p in st.out.values() {
            if let Pending::Acquire { resources, .. } = p {
                leased.extend(resources.iter().copied());
            }
        }
        let mut groups: BTreeMap<Owner, Vec<Resource>> = BTreeMap::new();
        for (r, o) in &owned {
            if !leased.contains(r) {
                groups.entry(o.clone()).or_default().push(*r);
            }
        }
        let gone = st.gone;
        for (owner, resources) in groups {
            if !self.healthy(&owner) {
                continue;
            }
            let op = Op::Acquire {
                holder: holder_name(&self.holder_prefix, &owner),
                resources: resources.clone(),
                duration: self.cfg.lease_duration,
            };
            let shutdowns = st.shutdowns;
            self.start(st, op, Pending::Acquire { owner, resources, shutdowns });
            self.drain(st, now);
            if st.gone != gone {
                return;
            }
        }
    }

    /// Renews due leases of healthy owners and schedules the TTL refresh.
    fn renew(&self, st: &mut State, now: MonoTime) {
        let due: Vec<LeaseRec> = st
            .leases
            .iter()
            .filter(|l| l.renew_at <= now && self.healthy(&l.owner) && !Self::renewing(st, l.id))
            .cloned()
            .collect();
        let gone = st.gone;
        for rec in due {
            if !st.leases.iter().any(|l| l.id == rec.id) {
                continue;
            }
            let op = Op::Renew { lease: rec.id, duration: self.cfg.lease_duration };
            self.start(st, op, Pending::Renew { lease: rec.id, resources: rec.resources });
            self.drain(st, now);
            if st.gone != gone {
                return;
            }
        }
    }

    fn ttl_for(&self, o: Output) -> Option<Duration> {
        match o {
            Output::Heat => Some(self.cfg.heat_ttl),
            Output::Uv => Some(self.cfg.uv_ttl),
            _ => None,
        }
    }

    fn apply_outputs(&self, st: &mut State, desired: &Desired, now: MonoTime) {
        let recs: Vec<LeaseRec> = st.leases.clone();
        let gone = st.gone;
        for rec in recs {
            if !st.leases.iter().any(|l| l.id == rec.id) {
                continue; // dropped meanwhile
            }
            let healthy = self.healthy(&rec.owner);
            // Three kinds of call: the switch-offs together (all levels
            // 0, so the HAL treats the call as `safety`: no deadline,
            // never stale), the other levels together, and each TTL output
            // on its own. A zero batched with a switch-on would make the
            // whole call a `mutate`. An output whose call is out waits
            // for its reply.
            let mut offs: Vec<OutputLevel> = Vec::new();
            let mut plain: Vec<OutputLevel> = Vec::new();
            let mut ttl_calls: Vec<OutputLevel> = Vec::new();
            for r in &rec.resources {
                let Resource::Output(o) = r else { continue };
                let Some(&want) = desired.levels.get(o) else {
                    continue;
                };
                let have = st.applied.get(o).copied().unwrap_or(0.0);
                if want == have || (want != 0.0 && !healthy) || Self::output_busy(st, *o) {
                    continue;
                }
                let lvl = OutputLevel::new(*o, want);
                if want == 0.0 {
                    offs.push(lvl);
                } else if self.ttl_for(*o).is_some() {
                    ttl_calls.push(lvl);
                } else {
                    plain.push(lvl);
                }
            }
            let mut batches: Vec<(Vec<OutputLevel>, Option<Duration>)> = Vec::new();
            if !offs.is_empty() {
                batches.push((offs, None));
            }
            if !plain.is_empty() {
                batches.push((plain, None));
            }
            for l in ttl_calls {
                let ttl = self.ttl_for(l.output);
                batches.push((vec![l], ttl));
            }
            for (levels, ttl) in batches {
                if st.gone != gone {
                    return;
                }
                if !st.leases.iter().any(|l| l.id == rec.id) {
                    break; // the lease is gone (its last call said so)
                }
                let tagged = levels.iter().map(|l| (*l, gen_of(&st.out_gen, l.output))).collect();
                self.start(st, Op::SetOutputs { lease: rec.id, levels, ttl }, Pending::Outputs { lease: rec.id, levels: tagged });
                self.drain(st, now);
            }
        }
    }

    fn apply_pumps(&self, st: &mut State, desired: &Desired, now: MonoTime) {
        let recs: Vec<LeaseRec> = st.leases.clone();
        let gone = st.gone;
        for rec in recs {
            if !st.leases.iter().any(|l| l.id == rec.id) {
                continue;
            }
            let healthy = self.healthy(&rec.owner);
            for r in &rec.resources {
                let Resource::Pump(p) = r else { continue };
                if st.gone != gone {
                    return;
                }
                if !st.leases.iter().any(|l| l.id == rec.id) {
                    break;
                }
                let Some(&dir) = desired.pumps.get(p) else {
                    continue;
                };
                if Self::pump_busy(st, *p) {
                    continue;
                }
                let ps = st.pumps.entry(*p).or_default();
                let (direction, run) = if dir == 0.0 {
                    if ps.dir == 0.0 {
                        continue;
                    }
                    (Direction::Forward, Duration::ZERO)
                } else if healthy {
                    if ps.dir == dir && ps.next_due.is_some_and(|d| now < d) {
                        continue;
                    }
                    let d = if dir > 0.0 { Direction::Forward } else { Direction::Reverse };
                    (d, PUMP_RUN.min(self.cfg.max_pump_run))
                } else {
                    continue;
                };
                let g = gen_of(&st.pump_gen, *p);
                let op = Op::RunPump { lease: rec.id, pump: *p, direction, duration: run, tag: None, deadline: None };
                self.start(st, op, Pending::Pump { lease: rec.id, pump: *p, dir, run, at: now, stamp: g });
                self.drain(st, now);
            }
        }
    }

    /// Releases every lease (the HAL safes all outputs and stops the pumps).
    /// Called on shutdown, on the caller's thread (the adapters thread may
    /// be stopped or stuck): blocking `release` calls, without the step
    /// lock. A grant for an acquire still out is released when it arrives
    /// (if the adapters thread still runs; else the lease expires).
    /// Waiting timed actions fail. Idempotent.
    pub fn shutdown(&self) {
        let (ids, waiting) = {
            let mut st = self.lock_st();
            st.shutdowns += 1;
            let recs = std::mem::take(&mut st.leases);
            let mut ids: Vec<LeaseId> = std::mem::take(&mut st.pending_release)
                .into_iter()
                .map(|(id, _)| id)
                .collect();
            ids.extend(recs.iter().map(|r| r.id));
            st.applied.clear();
            st.pumps.clear();
            for o in Output::ALL {
                bump(&mut st.out_gen, o);
            }
            for p in PumpId::ALL {
                bump(&mut st.pump_gen, p);
            }
            self.publish(&st);
            let mut waiting: Vec<Arc<Reply<HalResult<()>>>> = std::mem::take(&mut st.actions).into_iter().map(|a| a.reply).collect();
            waiting.extend(lock(&self.requests).drain(..).map(|a| a.reply));
            // The actions whose call is out: nobody collects their replies
            // any more (their callers wait without a timeout).
            for p in st.out.values() {
                if let Pending::Action { reply, .. } = p {
                    waiting.push(reply.clone());
                }
            }
            (ids, waiting)
        };
        for (_, r) in lock(&self.apply_waiters).drain(..) {
            r.set(());
        }
        for r in waiting {
            r.set(Err(HalError::Unavailable {
                message: "the adapters are shutting down".into(),
            }));
        }
        for id in ids {
            let _ = self.reactor.release(id);
        }
    }

    // ---- thread ------------------------------------------------------------------

    /// Starts the adapter thread. Stop it with [`AdapterThread::stop`] (or by
    /// dropping the handle).
    ///
    /// The thread is registered as a clock participant before this returns
    /// (so a virtual-time driver never advances past its first step).
    pub fn spawn(self: &Arc<Self>) -> AdapterThread {
        self.spawn_with(|this| {
            while !this.is_stopped() {
                // Clear first: changes made during the step raise it again.
                this.wake.clear();
                let next = this.step();
                if this.is_stopped() {
                    break;
                }
                this.clock.wait_until(next, Some(&this.wake));
            }
        })
        .expect("spawn adapter thread")
    }

    /// Starts the adapter thread with the loop `body` (the reactor's, which
    /// does more on the thread: docs/datasink.md 2). `body` calls
    /// [`step`](Self::step) and waits on [`wake_signal`](Self::wake_signal)
    /// until [`is_stopped`](Self::is_stopped). Returns once the thread is
    /// registered with the clock.
    pub fn spawn_with(self: &Arc<Self>, body: impl FnOnce(&Arc<RawAdapters>) + Send + 'static) -> std::io::Result<AdapterThread> {
        let this = self.clone();
        let (reg_tx, reg_rx) = std::sync::mpsc::channel::<()>();
        let handle = std::thread::Builder::new().name("adapters".into()).spawn(chibio_cq::logging::inherit(move || {
            chibio_cq::rt::set_current("adapters", chibio_cq::rt::prio::REACTOR);
            let _p = this.clock.participant("adapters");
            this.thread_running.store(true, Ordering::SeqCst);
            let _ = reg_tx.send(());
            body(&this);
            this.thread_running.store(false, Ordering::SeqCst);
        }))?;
        let _ = reg_rx.recv();
        Ok(AdapterThread { adapters: self.clone(), handle: Some(handle) })
    }

    /// The thread is to end ([`AdapterThread::stop`]).
    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// Handle of the adapter thread.
pub struct AdapterThread {
    adapters: Arc<RawAdapters>,
    handle: Option<JoinHandle<()>>,
}

impl AdapterThread {
    /// Stops the thread and releases all leases (outputs go safe).
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        if let Some(h) = self.handle.take() {
            self.adapters.stopped.store(true, Ordering::SeqCst);
            self.adapters.wake.raise();
            let _ = h.join();
            self.adapters.shutdown();
        }
    }
}

impl Drop for AdapterThread {
    fn drop(&mut self) {
        self.stop_inner();
    }
}
