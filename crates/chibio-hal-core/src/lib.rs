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
//! Validate the config → open the slots → start the watchdog → wait
//! `watchdog.boot_wait` (only if the watchdog is enabled) → start executors,
//! safety and maintenance threads → initial scan.
//!
//! # Decisions not fixed by the spec (documented here)
//! * **Bus jam: no general all-off, but an emergency off when hot.** A
//!   jammed slot is never selected except by the backed-off re-probe
//!   (docs/hal.md, "Jammed slot"; FORK-ROBUSTNESS §6.1), so the best-effort all-off
//!   on fault entry is skipped for `BusJam`. **Exception** (docs/hal.md,
//!   "Jammed slot"): if HEAT or UV may be on, the executor makes ONE
//!   [`SlotBackend::emergency_off`] burst right away, then
//!   [`Backend::recover_bus`] whatever the outcome. If that fails, a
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

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long before the deadline of a slot without a confirmed off the last
/// all-off is made (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
pub(crate) const LAST_OFF_LEAD: Duration = Duration::from_secs(1);

/// The reactors drop out about 1.5–1.9 s after the last watchdog toggle
/// (measured, docs/hal.md "Watchdog"): a longer gap between toggles, or a
/// jam later than this after the last toggle, may mean they lost power.
pub(crate) const POWER_DROP_AFTER: Duration = Duration::from_millis(1500);

use chibio_api::backend::{Backend, BackendError, SlotBackend};
use chibio_api::hal::{
    Controller, FaultReason, HalAdmin, HalConfig, HalError, HalHealth, HalResult, Reactor,
    ReactorInfo, ScanResult, SlotStatus, WatchdogStatus,
};
use chibio_api::{DeviceId, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, Signal};

use crate::executor::{Beat, Exec};
use crate::interlock::InterlockTuning;
use crate::oneshot::{OneShot, Reply};
use crate::state::{EventHub, State};

pub use crate::ops::ReactorHandle;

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
    /// Reported as `HalHealth::version`. Default: this crate's version.
    pub version: String,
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
    /// Wakes `wait_events` callers; holds the instance id.
    pub hub: Arc<EventHub>,
    pub started_at: EpochMs,
    pub started_mono: MonoTime,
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
        match self.execs.get(&slot) {
            Some(ex) => {
                let me = self.clone();
                ex.push(
                    name,
                    front,
                    Box::new(move |sb: &mut Beat<B::Slot>| {
                        let r = f(&me, sb);
                        reply.send(r);
                    }),
                );
            }
            None => reply.send(Err(HalError::Internal {
                message: format!("no executor for slot {slot}"),
            })),
        }
        os
    }

    pub fn wait<T>(&self, os: &OneShot<HalResult<T>>) -> HalResult<T> {
        os.wait_take(&*self.clock)
    }

    fn check_running(&self) -> HalResult<()> {
        if self.lock().shutting_down {
            Err(HalError::Unavailable {
                message: "HAL is shutting down".into(),
            })
        } else {
            Ok(())
        }
    }

    /// Runs `f` on the executor of `id`'s current slot, with the device
    /// checked to be Ready (and still in that slot) when the job starts.
    /// Backend failures are counted ([`finish`](Self::finish)). If the
    /// device moved between routing and execution, the call is re-routed.
    pub fn device_op<T, F>(
        self: &Arc<Self>,
        id: &DeviceId,
        name: &'static str,
        f: F,
    ) -> HalResult<T>
    where
        T: Send + 'static,
        F: Fn(&Arc<Self>, &mut Beat<B::Slot>, Slot) -> Result<T, OpError> + Send + Sync + 'static,
    {
        self.device_op_until(chibio_clock::request_deadline(), id, name, f)
    }

    /// [`device_op`](Self::device_op) for safety operations (pump stops):
    /// never abandoned because of a request deadline.
    pub fn device_op_safety<T, F>(
        self: &Arc<Self>,
        id: &DeviceId,
        name: &'static str,
        f: F,
    ) -> HalResult<T>
    where
        T: Send + 'static,
        F: Fn(&Arc<Self>, &mut Beat<B::Slot>, Slot) -> Result<T, OpError> + Send + Sync + 'static,
    {
        self.device_op_until(None, id, name, f)
    }

    /// Runs `f` on the device's slot executor (re-routing if the device
    /// moved) and waits for the result.
    ///
    /// `deadline` is the deadline of the request on whose behalf this runs
    /// a job that gets to start after it does not
    /// run (`Timeout`; nothing was done), and the caller stops waiting at it,
    /// so a request whose client has given up can neither act later nor park
    /// a thread behind a stuck executor.
    fn device_op_until<T, F>(
        self: &Arc<Self>,
        deadline: Option<Instant>,
        id: &DeviceId,
        name: &'static str,
        f: F,
    ) -> HalResult<T>
    where
        T: Send + 'static,
        F: Fn(&Arc<Self>, &mut Beat<B::Slot>, Slot) -> Result<T, OpError> + Send + Sync + 'static,
    {
        self.check_running()?;
        let f = Arc::new(f);
        let expired = |name: &str| HalError::Timeout {
            message: format!("{name}: the request's deadline passed before the operation ran"),
        };
        for _ in 0..3 {
            let slot = {
                let st = self.lock();
                let d = st.device(id)?;
                if let Some(e) = d.not_ready_error() {
                    return Err(e);
                }
                d.slot.ok_or_else(|| HalError::Absent {
                    device_id: id.clone(),
                })?
            };
            let (f2, id2) = (f.clone(), id.clone());
            let os = self.submit_slot(slot, name, false, move |inner, sb| {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return Err(HalError::Timeout {
                        message: format!("{name}: the request's deadline passed before the operation started"),
                    });
                }
                {
                    let st = inner.lock();
                    if st.paused {
                        return Err(paused_error());
                    }
                    let d = st.device(&id2)?;
                    if let Some(e) = d.not_ready_error() {
                        return Err(e);
                    }
                    if d.slot != Some(slot) {
                        return Ok(None); // moved: re-route
                    }
                }
                let r = f2(inner, sb, slot);
                inner.finish(&id2, slot, sb, r).map(Some)
            });
            match os.wait_take_until(&*self.clock, deadline) {
                Some(r) => {
                    if let Some(v) = r? {
                        return Ok(v);
                    }
                }
                None => return Err(expired(name)),
            }
        }
        Err(HalError::Unavailable {
            message: format!("device {id} keeps moving between slots; retry"),
        })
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
                        tracing::debug!(device = %id, n = d.consecutive_failures, error = %msg, "operation failed");
                        if d.is_ready() && d.consecutive_failures >= self.cfg.fault_after_failures {
                            let dropped = d.fault(
                                FaultReason::OperationFailures {
                                    consecutive: d.consecutive_failures,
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
    /// quarantine it; if HEAT/UV may be on, make the one emergency-off burst,
    /// reset the mux whatever the outcome, and schedule a controlled power
    /// cycle if the off could not be confirmed (docs/hal.md, "Jammed slot").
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
        if let Err(e) = self.backend.recover_bus() {
            tracing::warn!(error = %e, "mux reset after emergency off failed");
        }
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
        if st.paused {
            return;
        }
        let Some(d) = st.devices.get_mut(id) else {
            return;
        };
        if !d.is_ready() || d.pass_pending {
            return;
        }
        let Some(slot) = d.slot else { return };
        d.pass_pending = true;
        let id2 = id.clone();
        drop(
            self.submit_slot(slot, "safety_pass", true, move |inner, sb| {
                let _ = inner.safety_pass(sb, slot, &id2);
                Ok(())
            }),
        );
    }

    /// Queues a safety pass regardless of `pass_pending` and returns its
    /// completion (for `release`, `force_release`).
    pub fn pass_now(
        self: &Arc<Self>,
        st: &mut State,
        id: &DeviceId,
    ) -> Option<Arc<OneShot<HalResult<()>>>> {
        let d = st.devices.get_mut(id)?;
        if !d.is_ready() {
            return None;
        }
        let slot = d.slot?;
        let id2 = id.clone();
        Some(
            self.submit_slot(slot, "safety_pass", true, move |inner, sb| {
                inner.safety_pass(sb, slot, &id2)
            }),
        )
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
    name: String,
    f: impl FnOnce() + Send + 'static,
) -> HalResult<JoinHandle<()>> {
    let hold = clock.hold();
    let c = clock.clone();
    let n = name.clone();
    std::thread::Builder::new()
        .name(name.clone())
        .spawn(move || {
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
            watchdog: Mutex::new(WatchdogStatus {
                enabled: cfg.watchdog.enabled,
                kicking: false,
                kicks: 0,
                stopped_reason: None,
            }),
            started_at: clock.wall(),
            started_mono: clock.now(),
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
        // 1. Watchdog first: the reactors are powered only while it toggles.
        if inner.cfg.watchdog.enabled {
            let i = inner.clone();
            core.push_thread(
                spawn(&inner.clock, "hal-watchdog".into(), move || {
                    i.watchdog_loop()
                })?,
                false,
            );
            inner.clock.sleep(inner.cfg.watchdog.boot_wait);
        }
        // 2. Executors, safety and maintenance threads.
        for (s, sb) in backends {
            let ex = inner.execs[&s].clone();
            let c = inner.clock.clone();
            core.push_thread(
                spawn(&inner.clock, format!("hal-exec-{s}"), move || ex.run(sb, c))?,
                true,
            );
        }
        let i = inner.clone();
        core.push_thread(
            spawn(&inner.clock, "hal-safety".into(), move || i.safety_loop())?,
            false,
        );
        let i = inner.clone();
        core.push_thread(
            spawn(&inner.clock, "hal-maint".into(), move || {
                i.maintenance_loop()
            })?,
            false,
        );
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
        // Long polls return (with `Unavailable`) instead of waiting out.
        self.inner.hub.notify();
        if let Err(e) = self.inner.all_off_everywhere() {
            tracing::warn!(error = %e, "all-off on shutdown incomplete");
        }
        self.inner.stop.raise();
        self.inner.wake.raise();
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

impl<B: Backend> Controller for HalCore<B> {
    fn devices(&self) -> HalResult<Vec<ReactorInfo>> {
        let now = self.inner.now();
        Ok(self.inner.lock().infos(now))
    }

    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(ReactorHandle::new(self.inner.clone(), id.clone()))
    }

    fn scan(&self) -> HalResult<ScanResult> {
        self.inner.check_running()?;
        self.inner.run_scan(scan::ScanReq::all(), true)
    }

    fn health(&self) -> HalResult<HalHealth> {
        let i = &self.inner;
        let now = i.now();
        let gate = i.gate(now);
        let mut bus = i.backend.bus_health();
        let slots = i.lock().slot_statuses(now);
        let bus_fault = i.bus_fault();
        if bus_fault {
            bus.state = chibio_api::hal::BusState::Fault;
        }
        Ok(HalHealth {
            backend: i.backend.kind(),
            version: i.opts.version.clone(),
            started_at: i.started_at,
            uptime: now - i.started_mono,
            safety: i.cfg.safety.clone(),
            healthy: gate.is_ok() && !bus_fault,
            bus,
            watchdog: i.watchdog.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            slots,
            executors: i
                .execs
                .values()
                .map(|e| e.status(now, i.cfg.executor_stuck_after))
                .collect(),
        })
    }
}

impl<B: Backend> HalAdmin for HalCore<B> {
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32> {
        self.inner.check_running()?;
        self.inner.force_release(device, holder_prefix)
    }

    fn all_off(&self, device: &DeviceId) -> HalResult<()> {
        self.inner.check_running()?;
        self.inner.all_off_device(device)
    }

    fn all_off_everywhere(&self) -> HalResult<()> {
        self.inner.check_running()?;
        self.inner.all_off_everywhere()
    }

    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo> {
        self.inner.check_running()?;
        self.inner.reset_fault(device)
    }

    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()> {
        self.inner.check_running()?;
        self.inner.reset_heater_lock(device)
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
        self.inner.check_running()?;
        spec.validate().map_err(HalError::invalid)?;
        self.inner.backend.fault_inject(spec).map_err(sim_admin_error)
    }

    fn fault_clear(&self, id: Option<chibio_api::fault::FaultId>) -> HalResult<u32> {
        self.inner.check_running()?;
        self.inner.backend.fault_clear(id).map_err(sim_admin_error)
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

    /// "Re-probe now" (research/FORK-ROBUSTNESS.md §6.5): runs the scan steps for `slot`
    /// even if it is quarantined and its back-off has not elapsed (or it is
    /// manual-re-admission only).
    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus> {
        self.inner.check_running()?;
        if !self.inner.execs.contains_key(&slot) {
            return Err(HalError::invalid(format!(
                "slot {slot} not served by this backend"
            )));
        }
        let r = self.inner.run_scan(
            scan::ScanReq {
                only: Some(vec![slot]),
                force_probe: vec![slot],
                immediate: true,
                ..scan::ScanReq::all()
            },
            false,
        )?;
        r.slots
            .into_iter()
            .find(|s| s.slot == slot)
            .ok_or_else(|| HalError::invalid(format!("slot {slot} not served by this backend")))
    }
}

/// Maps the error of a simulator-only backend call (fault injection,
/// snapshot) to the HAL error: refusals are `InvalidArgument`.
fn sim_admin_error(e: BackendError) -> HalError {
    match e {
        BackendError::Unsupported { detail } | BackendError::InvalidArgument { detail } => HalError::invalid(detail),
        BackendError::NoDevice { detail } => HalError::invalid(detail),
        e => HalError::Internal { message: e.to_string() },
    }
}
