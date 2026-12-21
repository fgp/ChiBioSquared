//! Raw-variable adapters (docs/design.md, "Adapters";
//! docs/controlscripts.md, "Raw variables").
//!
//! [`RawAdapters`] keep the hardware (an `Arc<dyn Reactor>`) matching the
//! *desired* values in the variable store, and feed the sensor variables.
//!
//! # How it runs
//! One adapter thread ([`RawAdapters::spawn`]) loops: `step()` does everything
//! that is due and returns when to wake next; then it waits on the [`Clock`]
//! until that time or until the store's change hook raises its wake signal.
//! Tests (and the script runtime's tests) can call [`RawAdapters::step`]
//! directly, on any clock. All waits are `Clock` waits.
//!
//! # Locks
//! `st` (the believed state) is the *step lock*: only `step` and `shutdown`
//! take it, and they hold it across their HAL calls. Everything that serves an
//! API call or a script (`status`, `read_temperatures`, `observe_boot_epoch`)
//! uses the leaf locks `view`, `sampler` and `known_epoch` instead, so none of
//! them waits for a HAL call of the adapter thread.
//!
//! # Leases
//! Resources owned by a script or by a manual session are leased from the HAL: one
//! lease per owner and *batch* of resources (holder `"<device-id>/<owner>"`,
//! lease duration `default_lease`, 30 s), taken when the resource is claimed in
//! the store. When a lease's resources are no longer all owned by its owner,
//! the lease is released (the HAL safes the outputs) and the remaining
//! resources get a fresh lease. Leases are renewed every duration/3. `led_v`
//! has no lease of its own: it mixes into `led_b`/`led_i`, which the same
//! owner holds (the store enforces that).
//!
//! # Liveness
//! The adapters ask a [`Liveness`] whether an owner is healthy. A manual
//! session is healthy until its own deadline (`manual_session_ttl` after its
//! last renewal, docs/design.md, "Manual control"; [`SessionLiveness`] reads the
//! coordinator's session table), so the outputs stop being renewed at the
//! deadline even if the coordinator's maintenance thread, which only does
//! the bookkeeping (release, record), is late or gone. **Only for healthy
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
mod steplock;
pub mod vars;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod testutil;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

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
/// must be renewed (docs/design.md, "Manual control"). Owned by the coordinator, read by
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
    /// `"sampler"`, ...); cleared on the next success of that operation.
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

#[derive(Default)]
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
}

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

fn holder_name(dev: &str, owner: &Owner) -> String {
    match owner {
        Owner::Script(s) => format!("{dev}/{s}"),
        Owner::Manual(m) => format!("{dev}/manual-{m}"),
        _ => format!("{dev}/runtime"),
    }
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
    known_epoch: Mutex<Option<u64>>,
    /// The step lock: `step`, `shutdown` and `start_action` (script threads)
    /// take it and hold it across their HAL calls, which also serialises
    /// concurrent steps. It waits through the clock (see [`steplock`]), so
    /// it may be held across HAL calls that wait on virtual time. Status
    /// reads use `view`.
    st: StepLock<State>,
    view: Mutex<View>,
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
            reactor,
            clock,
            liveness,
            cfg,
            wake,
            stopped: AtomicBool::new(false),
            reapply: AtomicBool::new(false),
            known_epoch: Mutex::new(None),
            st: StepLock::new(State::default()),
            view: Mutex::new(View::default()),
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
        self.lock_view().leases = st.leases.len();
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
                self.clear_err("sampler");
            }
            Err(e) => {
                self.set_err("sampler", e.to_string());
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

    /// Starts a tagged timed action for `owner` under its lease
    /// (`pump_run` / `pulse` of a script, docs/controlscripts.md, "Timed actions"): a pump run
    /// or a pulse of an output, stopped by the HAL at its deadline, whose end
    /// the HAL reports with `tag`. A pump run of 0 s stops the pump.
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
    ) -> HalResult<()> {
        use chibio_api::hal::TimedAction;
        if !self.healthy(owner) {
            return Err(HalError::InvalidArgument {
                message: format!("{owner} is not healthy: no new actions"),
            });
        }
        let resource = match action {
            TimedAction::Pump { pump, .. } => Resource::Pump(*pump),
            TimedAction::Pulse { output, .. } => Resource::Output(*output),
        };
        let mut st = self.lock_st();
        let find = |st: &State| {
            st.leases
                .iter()
                .find(|l| &l.owner == owner && l.resources.contains(&resource))
                .map(|l| l.id)
        };
        let mut lease = find(&st);
        if lease.is_none() {
            // A script that was only just switched on: its first handler can
            // run before the adapter thread has taken the lease.
            self.reconcile(&mut st, self.clock.now(), &mut false);
            self.publish(&st);
            lease = find(&st);
        }
        let Some(id) = lease else {
            return Err(HalError::InvalidArgument {
                message: format!("no lease of {owner} covers {resource}"),
            });
        };
        let r = match action {
            TimedAction::Pump { pump, direction } => {
                let r = self.reactor.run_pump(id, *pump, *direction, duration, tag);
                st.pumps.insert(*pump, PumpState::default());
                r
            }
            TimedAction::Pulse { output, level } => {
                let r = self.reactor.pulse(id, *output, *level, duration, tag);
                st.applied.insert(*output, 0.0);
                r
            }
        };
        if let Err(e) = &r {
            self.note(&resource.to_string(), e);
            match classify(e) {
                ErrClass::LeaseGone => self.drop_lease(&mut st, id),
                ErrClass::DeviceGone => self.device_gone(&mut st),
                _ => {}
            }
            self.wake.raise();
        }
        r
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
    }

    // ---- the step -----------------------------------------------------------------

    /// Does everything that is due now and returns the time of the next
    /// wake-up (never earlier than now; `None`: nothing is due until the
    /// next wake). Safe to call from several threads
    /// (calls are serialised), but normally only the adapter thread calls it.
    pub fn step(&self) -> Option<MonoTime> {
        let now = self.clock.now();
        let mut st = self.lock_st();
        let failed = self.apply(&mut st, now);

        let mut next: Option<MonoTime> = None;
        let mut at = |t: MonoTime| next = Some(next.map_or(t, |n: MonoTime| n.min(t)));
        for rec in &st.leases {
            if self.healthy(&rec.owner) {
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
                if ps.dir != 0.0 && self.healthy(o) {
                    at(d);
                }
            }
        }
        if failed || st.dropped {
            at(now + self.cfg.retry_interval);
        }
        next.map(|n| n.max(now))
    }

    /// Brings the HAL in line with the store now, e.g. before a measurement.
    pub fn apply_now(&self) {
        let mut st = self.lock_st();
        let now = self.clock.now();
        self.apply(&mut st, now);
    }

    /// Reconciles the leases and applies the desired outputs. Returns whether
    /// something failed and is to be tried again.
    fn apply(&self, st: &mut State, now: MonoTime) -> bool {
        let mut failed = false;
        for _ in 0..4 {
            if self.reapply.swap(false, Ordering::SeqCst) {
                st.applied.clear();
                st.pumps.clear();
            }
            st.dropped = false;
            self.reconcile(st, now, &mut failed);
            self.publish(st);
            self.renew(st, now, &mut failed);
            self.publish(st);
            if st.dropped || self.reapply.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(desired) = self.read_desired() {
                self.apply_outputs(st, &desired, &mut failed);
                self.apply_pumps(st, &desired, now, &mut failed);
            }
            self.publish(st);
            if !st.dropped && !self.reapply.load(Ordering::SeqCst) {
                break;
            }
        }
        failed
    }

    /// Releases a lease the adapters no longer want. If the outcome is
    /// unknown (transport / bus error, timeout) the release is retried on the
    /// next passes, a few times: the HAL may never have seen it.
    fn release_lease(&self, st: &mut State, id: LeaseId, failed: &mut bool) {
        match self.reactor.release(id) {
            Ok(()) => {
                self.clear_err("release");
            }
            // Gone (expired or released before), device gone (the HAL safed
            // it) or rejected: nothing more to do. Unknown outcome: retry.
            Err(e) if classify(&e) == ErrClass::Ambiguous => {
                self.note("release", &e);
                *failed = true;
                st.pending_release.push((id, 1));
            }
            Err(_) => {}
        }
    }

    fn retry_releases(&self, st: &mut State, failed: &mut bool) {
        for (id, attempts) in std::mem::take(&mut st.pending_release) {
            match self.reactor.release(id) {
                Ok(()) => {
                    self.clear_err("release");
                }
                Err(e) if classify(&e) == ErrClass::Ambiguous => {
                    self.note("release", &e);
                    *failed = true;
                    if attempts + 1 < MAX_RELEASE_ATTEMPTS {
                        st.pending_release.push((id, attempts + 1));
                    } else {
                        tracing::error!(lease = ?id, "giving up releasing a lease; it expires by itself");
                    }
                }
                Err(_) => {}
            }
        }
    }

    /// Takes leases for newly owned resources and releases leases whose
    /// resources changed owner.
    fn reconcile(&self, st: &mut State, now: MonoTime, failed: &mut bool) {
        self.retry_releases(st, failed);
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
                self.release_lease(st, rec.id, failed);
                self.forget_resources(st, &rec.resources);
                continue;
            }
            i += 1;
        }
        // Lease what is owned but not yet leased.
        let leased: HashSet<Resource> = st
            .leases
            .iter()
            .flat_map(|l| l.resources.iter().copied())
            .collect();
        let mut groups: BTreeMap<Owner, Vec<Resource>> = BTreeMap::new();
        for (r, o) in &owned {
            if !leased.contains(r) {
                groups.entry(o.clone()).or_default().push(*r);
            }
        }
        let dev = self.reactor.device_id().to_string();
        for (owner, resources) in groups {
            if !self.healthy(&owner) {
                continue;
            }
            match self.reactor.acquire(
                &holder_name(&dev, &owner),
                &resources,
                self.cfg.lease_duration,
            ) {
                Ok(g) => {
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
                Err(e) => {
                    self.note("acquire", &e);
                    *failed = true;
                    if classify(&e) == ErrClass::DeviceGone {
                        self.device_gone(st);
                        return;
                    }
                }
            }
        }
    }

    /// Renews due leases of healthy owners and schedules the TTL refresh.
    fn renew(&self, st: &mut State, now: MonoTime, failed: &mut bool) {
        let due: Vec<LeaseRec> = st
            .leases
            .iter()
            .filter(|l| l.renew_at <= now && self.healthy(&l.owner))
            .cloned()
            .collect();
        for rec in due {
            match self.reactor.renew(rec.id, self.cfg.lease_duration) {
                Ok(g) => {
                    self.clear_err("renew");
                    if let Some(l) = st.leases.iter_mut().find(|l| l.id == rec.id) {
                        l.renew_at = now + self.cfg.renew_every();
                    }
                    // TTL outputs are re-set with a fresh TTL: forget the
                    // believed state so the apply pass sends them again.
                    for r in &rec.resources {
                        if let Resource::Output(o @ (Output::Heat | Output::Uv)) = r {
                            if st.applied.get(o).is_some_and(|v| *v != 0.0) {
                                st.applied.insert(*o, f64::NAN);
                            }
                        }
                    }
                    self.observe_grant_epoch(g.boot_epoch);
                }
                Err(e) => {
                    self.note("renew", &e);
                    *failed = true;
                    match classify(&e) {
                        ErrClass::LeaseGone => self.drop_lease(st, rec.id),
                        ErrClass::DeviceGone => {
                            self.device_gone(st);
                            return;
                        }
                        _ => {
                            if let Some(l) = st.leases.iter_mut().find(|l| l.id == rec.id) {
                                l.renew_at = now + self.cfg.retry_interval;
                            }
                        }
                    }
                }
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

    fn apply_outputs(&self, st: &mut State, desired: &Desired, failed: &mut bool) {
        let recs: Vec<LeaseRec> = st.leases.clone();
        for rec in recs {
            if !st.leases.iter().any(|l| l.id == rec.id) {
                continue; // dropped meanwhile
            }
            let healthy = self.healthy(&rec.owner);
            // Three kinds of call: the switch-offs together (all levels
            // 0, so the HAL treats the call as `safety`: no deadline,
            // never stale), the other levels together, and each TTL output
            // on its own. A zero batched with a switch-on would make the
            // whole call a `mutate`.
            let mut offs: Vec<OutputLevel> = Vec::new();
            let mut plain: Vec<OutputLevel> = Vec::new();
            let mut ttl_calls: Vec<OutputLevel> = Vec::new();
            for r in &rec.resources {
                let Resource::Output(o) = r else { continue };
                let Some(&want) = desired.levels.get(o) else {
                    continue;
                };
                let have = st.applied.get(o).copied().unwrap_or(0.0);
                if want == have || (want != 0.0 && !healthy) {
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
                match self.reactor.set_outputs(rec.id, &levels, ttl) {
                    Ok(()) => {
                        for l in &levels {
                            st.applied.insert(l.output, l.level);
                            self.clear_err(&l.output.to_string());
                        }
                    }
                    Err(e) => {
                        *failed = true;
                        for l in &levels {
                            self.note(&l.output.to_string(), &e);
                        }
                        match classify(&e) {
                            ErrClass::LeaseGone => {
                                self.drop_lease(st, rec.id);
                                break;
                            }
                            ErrClass::DeviceGone => {
                                self.device_gone(st);
                                return;
                            }
                            ErrClass::Ambiguous => {
                                for l in &levels {
                                    st.applied.insert(l.output, f64::NAN);
                                }
                            }
                            ErrClass::Rejected => {}
                        }
                    }
                }
            }
        }
    }

    fn apply_pumps(&self, st: &mut State, desired: &Desired, now: MonoTime, failed: &mut bool) {
        let recs: Vec<LeaseRec> = st.leases.clone();
        for rec in recs {
            if !st.leases.iter().any(|l| l.id == rec.id) {
                continue;
            }
            let healthy = self.healthy(&rec.owner);
            for r in &rec.resources {
                let Resource::Pump(p) = r else { continue };
                let Some(&dir) = desired.pumps.get(p) else {
                    continue;
                };
                let key = p.to_string();
                let ps = st.pumps.entry(*p).or_default();
                let result = if dir == 0.0 {
                    if ps.dir == 0.0 {
                        continue;
                    }
                    self.reactor
                        .run_pump(rec.id, *p, Direction::Forward, Duration::ZERO, None)
                        .map(|()| {
                            ps.dir = 0.0;
                            ps.next_due = None;
                        })
                } else if healthy {
                    if ps.dir == dir && ps.next_due.is_some_and(|d| now < d) {
                        continue;
                    }
                    let d = if dir > 0.0 { Direction::Forward } else { Direction::Reverse };
                    let run = PUMP_RUN.min(self.cfg.max_pump_run);
                    self.reactor.run_pump(rec.id, *p, d, run, None).map(|()| {
                        ps.dir = dir;
                        ps.next_due = Some(now + run / 2);
                    })
                } else {
                    continue;
                };
                match result {
                    Ok(()) => {
                        self.clear_err(&key);
                    }
                    Err(e) => {
                        *failed = true;
                        self.note(&key, &e);
                        match classify(&e) {
                            ErrClass::LeaseGone => {
                                self.drop_lease(st, rec.id);
                                break;
                            }
                            ErrClass::DeviceGone => {
                                self.device_gone(st);
                                return;
                            }
                            _ => {
                                if let Some(ps) = st.pumps.get_mut(p) {
                                    ps.dir = f64::NAN;
                                    ps.next_due = None;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Releases every lease (the HAL safes all outputs and stops the pumps).
    /// Called on shutdown; idempotent.
    pub fn shutdown(&self) {
        let mut st = self.lock_st();
        let recs = std::mem::take(&mut st.leases);
        let mut ids: Vec<LeaseId> = std::mem::take(&mut st.pending_release)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        ids.extend(recs.iter().map(|r| r.id));
        for id in ids {
            let _ = self.reactor.release(id);
        }
        st.applied.clear();
        st.pumps.clear();
        self.publish(&st);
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
            let _ = reg_tx.send(());
            body(&this);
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
