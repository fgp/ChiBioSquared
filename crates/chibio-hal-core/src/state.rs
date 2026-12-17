//! The core's bookkeeping: devices, routing, slots, leases, outputs.
//!
//! All of it lives in one `Mutex<State>` that is held only for short,
//! non-blocking critical sections (never across a backend call or a wait).
//!
//! **Desired vs. hardware state.** `Device::outputs`/`pumps` hold the
//! *desired* state. Hardware writes happen only on the slot's executor.
//! Safety transitions (lease expiry/release, TTL expiry, pump stop, interlock
//! trip, spin-up steps) change the desired state immediately, under the lock,
//! and add the resource to `Device::dirty`; a front-of-queue safety pass on
//! the executor then writes the desired values. A `set_outputs` job that
//! raced with such a transition re-checks its lease before recording, so the
//! safe value always wins.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::backend::PumpDrive;
use chibio_api::hal::{
    ActionCompletion, ActionEvents, ActionTag, CompletionReason, DeviceState, DeviceSummary, FaultReason, HalError, HalResult,
    LeaseInfo, LedVersion, OutputState, PulseRun, PumpRun, ReactorInfo, ReactorState, SlotContent, SlotStatus,
    TimedAction,
};
use chibio_api::{DeviceId, Direction, LeaseId, Output, PumpId, Resource, Slot};
use chibio_clock::{EpochMs, MonoTime};

use crate::interlock::Interlock;

/// Ring buffer size of the completion log (per device).
pub(crate) const EVENT_BUFFER: usize = 1024;

/// A tagged timed action that is running (docs/hal.md, "Timed actions").
#[derive(Clone, Debug)]
pub(crate) struct Tagged {
    pub tag: ActionTag,
    pub action: TimedAction,
    pub requested: Duration,
    /// When the start write returned.
    pub started: MonoTime,
}

/// A tagged action whose bookkeeping is gone but whose stop has not been
/// applied (written) yet; it completes when that happens.
#[derive(Clone, Debug)]
pub(crate) struct Pending {
    pub res: Resource,
    pub tagged: Tagged,
    pub reason: CompletionReason,
}

#[derive(Clone, Debug)]
struct StoredEvent {
    seq: u64,
    tag: ActionTag,
    action: TimedAction,
    requested: Duration,
    stopped: MonoTime,
    ran: Duration,
    reason: CompletionReason,
    /// [`ActionCompletion::size_bound`].
    size: usize,
}

impl StoredEvent {
    fn completion(&self, now: MonoTime) -> ActionCompletion {
        ActionCompletion {
            seq: self.seq,
            tag: self.tag,
            action: self.action,
            requested: self.requested,
            ran: self.ran,
            age: now.saturating_duration_since(self.stopped),
            reason: self.reason,
        }
    }
}

/// The per-device completion log: a ring buffer of the last
/// [`EVENT_BUFFER`] completions.
#[derive(Debug, Default)]
pub(crate) struct EventLog {
    /// The seq of the newest event (0: none yet).
    last_seq: u64,
    buf: VecDeque<StoredEvent>,
}

/// The answer of a `wait_events` long poll.
pub(crate) type EventsDone = Box<dyn FnOnce(HalResult<ActionEvents>) + Send + 'static>;

/// One `wait_events` long poll waiting for completions.
struct Waiter {
    device: DeviceId,
    after: u64,
    /// When it is answered with no completions.
    deadline: MonoTime,
    done: EventsDone,
}

/// The `wait_events` long polls (proposal 4.6): each waits here with its
/// answer until its device has a completion after its `after_seq`
/// ([`notify`](Self::notify), under the state lock, where the completion is
/// recorded) or its deadline passes ([`expire`](Self::expire), on
/// `hal-safety`). No thread waits for them. Also holds the per-process
/// instance id.
pub(crate) struct EventHub {
    pub instance_id: u64,
    waiters: Mutex<Vec<Waiter>>,
}

impl std::fmt::Debug for EventHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.waiters.lock().unwrap_or_else(|e| e.into_inner()).len();
        f.debug_struct("EventHub").field("instance_id", &self.instance_id).field("waiters", &n).finish()
    }
}

impl EventHub {
    pub fn new(instance_id: u64) -> Self {
        EventHub { instance_id, waiters: Mutex::new(Vec::new()) }
    }

    fn answer(&self, events: Vec<ActionCompletion>, truncated: bool) -> ActionEvents {
        ActionEvents { instance_id: self.instance_id, events, truncated }
    }

    /// Adds a waiter for completions of `device` after `after`, answered
    /// empty at `deadline`. Call under the state lock, after checking that
    /// the device has no such completion yet: completions are recorded
    /// under that lock too, so none is missed. With
    /// [`MAX_EVENT_WAITERS`](crate::MAX_EVENT_WAITERS) already waiting on
    /// the device it is not added: `done` comes back, for the caller to
    /// refuse (outside the state lock).
    pub fn register(&self, device: DeviceId, after: u64, deadline: MonoTime, done: EventsDone) -> Result<(), EventsDone> {
        let mut w = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
        if w.iter().filter(|x| x.device == device).count() >= crate::MAX_EVENT_WAITERS {
            return Err(done);
        }
        w.push(Waiter { device, after, deadline, done });
        Ok(())
    }

    /// `device` has new completions: answers each of its waiters whose
    /// `after` they come after, with `events(after)`.
    pub fn notify(&self, device: &DeviceId, last_seq: u64, events: impl Fn(u64) -> (Vec<ActionCompletion>, bool)) {
        let ready = self.take(|x| &x.device == device && x.after < last_seq);
        for x in ready {
            let (ev, truncated) = events(x.after);
            (x.done)(Ok(self.answer(ev, truncated)));
        }
    }

    /// The earliest deadline of a waiter.
    pub fn next_deadline(&self) -> Option<MonoTime> {
        self.waiters.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|x| x.deadline).min()
    }

    /// The waiters `f` selects, taken out. Allocates nothing when it
    /// selects none (every `hal-safety` tick expires: proposal 10, no
    /// allocation in the HAL's loops); the waiters keep their buffer.
    fn take(&self, f: impl Fn(&Waiter) -> bool) -> Vec<Waiter> {
        let mut w = self.waiters.lock().unwrap_or_else(|e| e.into_inner());
        let mut taken = Vec::new();
        let mut i = 0;
        while i < w.len() {
            if f(&w[i]) {
                taken.push(w.swap_remove(i));
            } else {
                i += 1;
            }
        }
        taken
    }

    /// Answers every waiter whose deadline has passed: no completions.
    pub fn expire(&self, now: MonoTime) {
        let due = self.take(|x| x.deadline <= now);
        for x in due {
            (x.done)(Ok(self.answer(Vec::new(), false)));
        }
    }

    /// Answers every waiter with `Unavailable` (the HAL shuts down).
    pub fn close(&self) {
        let all = std::mem::take(&mut *self.waiters.lock().unwrap_or_else(|e| e.into_inner()));
        for x in all {
            (x.done)(Err(HalError::Unavailable { message: "HAL is shutting down".into() }));
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Spinup {
    pub steps: Vec<(f64, Duration)>,
    pub idx: usize,
    /// When the current step ends (meaningless while `awaiting_write`).
    pub step_until: MonoTime,
    /// The step `idx` is due to be written but its write has not returned
    /// yet; its hold is timed from that write, and no step is ever skipped.
    pub awaiting_write: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct OutState {
    /// Desired level (for STIR during spin-up: the target). Always > 0
    /// (zero outputs are not stored).
    pub level: f64,
    pub ttl: Option<MonoTime>,
    pub spinup: Option<Spinup>,
    /// Set by `Reactor::pulse`: the output goes off at this deadline.
    pub pulse: Option<PulseState>,
}

#[derive(Clone, Debug)]
pub(crate) struct PulseState {
    pub until: MonoTime,
    pub tagged: Option<Tagged>,
}

impl OutState {
    /// The level the hardware should have right now.
    pub fn effective(&self) -> f64 {
        match &self.spinup {
            Some(s) => s.steps.get(s.idx).map(|x| x.0).unwrap_or(self.level),
            None => self.level,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PumpState {
    pub dir: Direction,
    pub until: MonoTime,
    pub tagged: Option<Tagged>,
}

pub(crate) fn drive(d: Direction) -> PumpDrive {
    match d {
        Direction::Forward => PumpDrive::Forward,
        Direction::Reverse => PumpDrive::Reverse,
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Lease {
    pub holder: String,
    pub resources: Vec<Resource>,
    pub expires: MonoTime,
    /// The highest sequence number applied (proposal 4.8); 0: none yet.
    pub seq: u64,
}

/// A request on a lease refused because a newer one was applied already
/// (proposal 4.8): `refused: stale` on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stale;

#[derive(Debug)]
pub(crate) struct Device {
    pub id: DeviceId,
    pub slot: Option<Slot>,
    pub state: ReactorState,
    pub led_version: Option<LedVersion>,
    pub boot_epoch: u64,
    pub leases: BTreeMap<LeaseId, Lease>,
    pub outputs: BTreeMap<Output, OutState>,
    pub pumps: BTreeMap<PumpId, PumpState>,
    /// Resources whose hardware value must be (re)written by a safety pass.
    pub dirty: BTreeSet<Resource>,
    /// A safety pass is queued and has not started yet.
    pub pass_pending: bool,
    /// An init job is queued for this device (set by scans/renew).
    pub init_pending: bool,
    pub interlock: Interlock,
    pub consecutive_failures: u32,
    /// Failed writes of an unconfirmed switch-off of HEAT, UV or a pump
    /// (its safe value is still `dirty`), per resource: reset only by a
    /// successful write of that resource (or when the bookkeeping is
    /// dropped), not by other operations that succeed. Feeds
    /// `fault_after_failures` like [`consecutive_failures`](Self::consecutive_failures)
    /// (docs/hal.md, "Failure counting"). Empty unless an off-write failed.
    pub off_failures: BTreeMap<Resource, u32>,
    pub last_ok: Option<EpochMs>,
    /// Tagged actions that ended but whose stop is not applied yet.
    pub pending: Vec<Pending>,
    pub events: EventLog,
    pub hub: Arc<EventHub>,
}

impl Device {
    pub fn new(id: DeviceId, hub: Arc<EventHub>) -> Self {
        Device {
            id,
            slot: None,
            state: ReactorState::Absent,
            led_version: None,
            boot_epoch: 0,
            leases: BTreeMap::new(),
            outputs: BTreeMap::new(),
            pumps: BTreeMap::new(),
            dirty: BTreeSet::new(),
            pass_pending: false,
            init_pending: false,
            interlock: Interlock::default(),
            consecutive_failures: 0,
            off_failures: BTreeMap::new(),
            last_ok: None,
            pending: Vec::new(),
            events: EventLog::default(),
            hub,
        }
    }

    pub fn is_ready(&self) -> bool {
        self.state == ReactorState::Ready
    }

    /// The error for an operation on a device that is not Ready.
    pub fn not_ready_error(&self) -> Option<HalError> {
        match &self.state {
            ReactorState::Ready => None,
            ReactorState::Absent => Some(HalError::Absent {
                device_id: self.id.clone(),
            }),
            ReactorState::Faulted { reason } => Some(HalError::Faulted {
                device_id: self.id.clone(),
                reason: reason.clone(),
            }),
        }
    }

    /// HEAT is desired on, or its switch-off is not confirmed yet (the 0
    /// is still to be written): the IR reads and the interlock go on until
    /// the off is confirmed.
    pub fn heating(&self) -> bool {
        self.outputs.contains_key(&Output::Heat) || self.dirty.contains(&Resource::Output(Output::Heat))
    }

    /// A write of `r` to its safe value failed (not a jam or a mux error:
    /// those have their own paths): counts it if `r` is HEAT, UV or a pump
    /// ([`off_failures`](Self::off_failures)).
    pub fn off_write_failed(&mut self, r: Resource) {
        if matches!(r, Resource::Output(Output::Heat | Output::Uv) | Resource::Pump(_)) {
            *self.off_failures.entry(r).or_insert(0) += 1;
        }
    }

    /// A write of `r` succeeded: its unconfirmed switch-off (if any) is
    /// confirmed.
    pub fn write_ok(&mut self, r: Resource) {
        if !self.off_failures.is_empty() {
            self.off_failures.remove(&r);
        }
    }

    /// The count that `fault_after_failures` is compared with: the
    /// consecutive failures of the device's operations, or the failed
    /// writes of its longest unconfirmed switch-off, whichever is higher.
    pub fn failure_count(&self) -> u32 {
        self.off_failures.values().copied().fold(self.consecutive_failures, u32::max)
    }

    /// Whether a hazardous output (HEAT, UV or a pump) may be on in the
    /// hardware, and if so how long until the first of them would have gone
    /// off anyway: the earliest of the remaining TTLs and pump runs (each
    /// capped by `cfg`); zero for a pending safe-off write. Used whenever
    /// the bookkeeping is about to be dropped without a confirmed off
    /// (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
    pub fn hazard(&self, now: MonoTime, cfg: &chibio_api::safety::SafetyConfig) -> Option<Duration> {
        hazard_of(&self.outputs, &self.pumps, &self.dirty, now, cfg, false)
    }

    /// Like [`hazard`](Self::hazard), for the pumps only (running, or with a
    /// pending stop): what the emergency off of a jammed slot cannot reach
    /// (docs/hal.md 7.5).
    pub fn pump_hazard(&self, now: MonoTime, cfg: &chibio_api::safety::SafetyConfig) -> Option<Duration> {
        hazard_of(&self.outputs, &self.pumps, &self.dirty, now, cfg, true)
    }
}

/// Output bookkeeping dropped by [`Device::reset_outputs`] or
/// [`Device::fault`]. The invariant (docs/hal.md, "Dropped output bookkeeping needs a confirmed off"): bookkeeping of a
/// hazardous output (HEAT, UV, pump) is only dropped together with a
/// confirmed off — an init or all-off that succeeded, or the power loss of a
/// pause or power cycle — otherwise the slot becomes `unconfirmed_off` and a
/// controlled power cycle is scheduled.
#[must_use = "dropped output bookkeeping: confirm an off or escalate (docs/hal.md)"]
pub(crate) struct Dropped {
    outputs: BTreeMap<Output, OutState>,
    pumps: BTreeMap<PumpId, PumpState>,
    dirty: BTreeSet<Resource>,
}

impl Dropped {
    /// See [`Device::hazard`].
    pub fn hazard(&self, now: MonoTime, cfg: &chibio_api::safety::SafetyConfig) -> Option<Duration> {
        hazard_of(&self.outputs, &self.pumps, &self.dirty, now, cfg, false)
    }

    /// The outputs are known to be off, or another path is responsible for
    /// them (the caller says which in a comment).
    pub fn handled(self) {}
}

/// The slot's deadline is the *earliest* of its hazardous outputs'
/// deadlines (docs/hal.md 7.8): the power cycle cuts all of them at once,
/// and waiting for the latest would let e.g. a pump run on until the
/// heater's TTL is over.
fn hazard_of(
    outputs: &BTreeMap<Output, OutState>,
    pumps: &BTreeMap<PumpId, PumpState>,
    dirty: &BTreeSet<Resource>,
    now: MonoTime,
    cfg: &chibio_api::safety::SafetyConfig,
    pumps_only: bool,
) -> Option<Duration> {
    {
        let mut grace: Option<Duration> = None;
        let mut add = |left: Duration| grace = Some(grace.map_or(left, |g: Duration| g.min(left)));
        let heat_uv: &[(Output, Duration)] = if pumps_only {
            &[]
        } else {
            &[(Output::Heat, cfg.max_heat_ttl), (Output::Uv, cfg.max_uv_ttl)]
        };
        for &(o, cap) in heat_uv {
            match outputs.get(&o) {
                // A pulse is bounded by its own deadline, but never by more
                // than the output's TTL cap (what a lease-bound
                // `set_outputs` would have been allowed): when the off cannot
                // be confirmed the lease is already gone, and a pulse of up to
                // `max_pulse` (1 h) must not delay the power cycle that long.
                Some(s) if s.pulse.is_some() && s.ttl.is_none() => {
                    add((s.pulse.as_ref().map_or(now, |p| p.until) - now).min(cap))
                }
                Some(s) => add(s.ttl.map(|t| t - now).unwrap_or(cap).min(cap)),
                None if dirty.contains(&Resource::Output(o)) => add(Duration::ZERO),
                None => {}
            }
        }
        for p in pumps.values() {
            add((p.until - now).min(cfg.max_pump_run));
        }
        if dirty.iter().any(|r| matches!(r, Resource::Pump(_))) {
            add(Duration::ZERO);
        }
        grace
    }
}

impl Device {

    /// Sets a resource's desired value to safe (0 / off) and marks it dirty.
    /// A tagged action on it ends with `reason` once the write is applied.
    pub fn safe_resource(&mut self, r: Resource, reason: CompletionReason) {
        match r {
            Resource::Output(o) => self.retire_output(o, reason),
            Resource::Pump(p) => self.retire_pump(p, reason),
        }
        self.dirty.insert(r);
    }

    /// Removes the pump's bookkeeping; a tagged run becomes pending.
    pub fn retire_pump(&mut self, p: PumpId, reason: CompletionReason) {
        if let Some(t) = self.pumps.remove(&p).and_then(|s| s.tagged) {
            self.pending.push(Pending { res: Resource::Pump(p), tagged: t, reason });
        }
    }

    /// Removes the output's bookkeeping; a tagged pulse becomes pending.
    pub fn retire_output(&mut self, o: Output, reason: CompletionReason) {
        self.retire_pulse(o, reason);
        self.outputs.remove(&o);
    }

    /// Takes the pulse off an output's bookkeeping (the output state stays);
    /// a tagged pulse becomes pending.
    pub fn retire_pulse(&mut self, o: Output, reason: CompletionReason) {
        if let Some(t) = self
            .outputs
            .get_mut(&o)
            .and_then(|s| s.pulse.take())
            .and_then(|p| p.tagged)
        {
            self.pending.push(Pending { res: Resource::Output(o), tagged: t, reason });
        }
    }

    /// The stop of `res` (or, with `None`, of everything) was applied at
    /// `t`: records the pending completions and wakes `wait_events` callers.
    pub fn complete_pending(&mut self, res: Option<Resource>, t: MonoTime) {
        let mut any = false;
        let mut i = 0;
        while i < self.pending.len() {
            if res.is_none_or(|r| r == self.pending[i].res) {
                let p = self.pending.remove(i);
                self.events.push(p, t);
                any = true;
            } else {
                i += 1;
            }
        }
        if any {
            let hub = self.hub.clone();
            hub.notify(&self.id, self.events.last_seq, |after| self.events_after(after, t));
        }
    }

    /// The per-lease sequence number of an output request (proposal 4.8),
    /// checked when its job starts: a switch-on (`off == false`) older than
    /// the highest number applied on its lease is [`Stale`]; a switch-off
    /// never is. Either raises the highest number to `seq`. `seq` 0 (no
    /// number) passes and changes nothing; so does an unknown lease (the
    /// operation reports it).
    pub fn check_seq(&mut self, lease: LeaseId, seq: u64, off: bool) -> Result<(), Stale> {
        if seq == 0 {
            return Ok(());
        }
        let Some(l) = self.leases.get_mut(&lease) else { return Ok(()) };
        if !off && seq < l.seq {
            return Err(Stale);
        }
        l.seq = l.seq.max(seq);
        Ok(())
    }

    /// Records a tagged action that ended as soon as it started (e.g. its
    /// lease was lost during the start write); the stop is still to be
    /// written.
    pub fn push_pending(&mut self, res: Resource, tagged: Tagged, reason: CompletionReason) {
        self.pending.push(Pending { res, tagged, reason });
    }

    /// The completions with `seq > after`, the oldest, as many as fit
    /// one reply ([`ActionEvents::EVENTS_BUDGET`], by their sizes; at least
    /// one if there is one: the caller continues after the last), with
    /// `age` computed at `now`, and whether some after `after` were
    /// already dropped from the ring buffer.
    pub fn events_after(&self, after: u64, now: MonoTime) -> (Vec<ActionCompletion>, bool) {
        let ev = &self.events;
        let oldest = ev.last_seq + 1 - ev.buf.len() as u64;
        let truncated = after < ev.last_seq && oldest > after + 1;
        let mut used = 0;
        let out = ev
            .buf
            .iter()
            .filter(|e| e.seq > after)
            .take_while(|e| {
                used += e.size;
                used <= ActionEvents::EVENTS_BUDGET
            })
            .map(|e| e.completion(now))
            .collect();
        (out, truncated)
    }

    /// Removes a lease and safes its resources. Returns whether it existed.
    pub fn drop_lease(&mut self, id: LeaseId) -> bool {
        match self.leases.remove(&id) {
            Some(l) => {
                for r in l.resources {
                    self.safe_resource(r, CompletionReason::LeaseLost);
                }
                true
            }
            None => false,
        }
    }

    /// The live lease `id` (not expired at `now`), else `LeaseExpired`.
    pub fn live_lease(&self, id: LeaseId, now: MonoTime) -> Result<&Lease, HalError> {
        match self.leases.get(&id) {
            Some(l) if l.expires > now => Ok(l),
            _ => Err(HalError::LeaseExpired { lease: id }),
        }
    }

    /// Forgets all output/pump state: the chips were (re)initialised or are
    /// unreachable. Leases are kept. The caller must deal with what was
    /// dropped (see [`Dropped`]).
    ///
    /// Tagged actions that were running become pending with reason `Fault`
    /// (the chips are off or unreachable, or a safety action is switching
    /// everything off); the caller records them with
    /// [`complete_pending`](Self::complete_pending) when that is applied.
    pub fn reset_outputs(&mut self) -> Dropped {
        let running: Vec<(Resource, Tagged)> = self
            .pumps
            .iter()
            .filter_map(|(p, s)| s.tagged.clone().map(|t| (Resource::Pump(*p), t)))
            .chain(self.outputs.iter().filter_map(|(o, s)| {
                s.pulse.as_ref().and_then(|p| p.tagged.clone()).map(|t| (Resource::Output(*o), t))
            }))
            .collect();
        for (res, tagged) in running {
            self.pending.push(Pending { res, tagged, reason: CompletionReason::Fault });
        }
        self.off_failures.clear();
        Dropped {
            outputs: std::mem::take(&mut self.outputs),
            pumps: std::mem::take(&mut self.pumps),
            dirty: std::mem::take(&mut self.dirty),
        }
    }

    /// Enters `Faulted`: drops leases and output state. The caller confirms
    /// an off or escalates (see [`Dropped`]; a bus jam has its own path).
    ///
    /// Tagged actions complete now (`Fault`, or the reason they already
    /// ended with): the device cannot be written to any more.
    pub fn fault(&mut self, mut reason: FaultReason, now: MonoTime) -> Dropped {
        reason.cut_texts();
        tracing::warn!(device = %self.id, slot = ?self.slot, %reason, "reactor faulted");
        self.state = ReactorState::Faulted { reason };
        self.leases.clear();
        self.pass_pending = false;
        let d = self.reset_outputs();
        self.complete_pending(None, now);
        d
    }

    pub fn info(&self, now: MonoTime) -> ReactorInfo {
        ReactorInfo {
            device_id: self.id.clone(),
            slot: self.slot,
            state: self.state.clone(),
            led_version: self.led_version,
            boot_epoch: self.boot_epoch,
            leases: self
                .leases
                .iter()
                .filter(|(_, l)| l.expires > now)
                .map(|(id, l)| LeaseInfo {
                    id: *id,
                    holder: l.holder.clone(),
                    resources: l.resources.clone(),
                    expires_in: l.expires - now,
                })
                .collect(),
            outputs: self
                .outputs
                .iter()
                .map(|(o, s)| OutputState {
                    output: *o,
                    level: s.level,
                    ttl_remaining: s.ttl.map(|t| t - now),
                    spinning_up: s.spinup.is_some(),
                })
                .collect(),
            pulses: self
                .outputs
                .iter()
                .filter_map(|(o, s)| {
                    s.pulse.as_ref().map(|p| PulseRun {
                        output: *o,
                        level: s.level,
                        remaining: p.until - now,
                    })
                })
                .collect(),
            pumps: self
                .pumps
                .iter()
                .map(|(p, s)| PumpRun {
                    pump: *p,
                    direction: s.dir,
                    remaining: s.until - now,
                })
                .collect(),
            heater_lock: self.interlock.info(),
            consecutive_failures: self.failure_count(),
            last_ok: self.last_ok,
        }
    }
}

impl EventLog {
    /// Records a completion. One that wouldn't fit a `wait_events` reply
    /// on its own is dropped (logged; it can't happen: a completion has
    /// no free text).
    fn push(&mut self, p: Pending, stopped: MonoTime) {
        let mut e = StoredEvent {
            seq: self.last_seq + 1,
            tag: p.tagged.tag,
            action: p.tagged.action,
            requested: p.tagged.requested,
            stopped,
            ran: stopped.saturating_duration_since(p.tagged.started),
            reason: p.reason,
            size: 0,
        };
        e.size = e.completion(stopped).size_bound();
        if e.size > ActionEvents::EVENTS_BUDGET {
            tracing::error!(tag = e.tag, size = e.size, "a completion too large for a wait_events reply; dropped");
            return;
        }
        self.last_seq += 1;
        if self.buf.len() >= EVENT_BUFFER {
            self.buf.pop_front();
        }
        self.buf.push_back(e);
    }
}

/// What the core believes is in a slot.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SlotKind {
    Empty,
    Device(DeviceId),
    Unidentified(String),
    Duplicate(DeviceId),
    /// Quarantined (bus jam). Never selected except by the backed-off
    /// re-probe, an explicit re-probe request, and the single emergency-off
    /// burst right after a jam with HEAT/UV possibly on.
    Jammed {
        device: Option<DeviceId>,
        next_probe: MonoTime,
        attempts: u32,
    },
}

impl SlotKind {
    pub fn device(&self) -> Option<&DeviceId> {
        match self {
            SlotKind::Device(d) | SlotKind::Duplicate(d) => Some(d),
            SlotKind::Jammed { device, .. } => device.as_ref(),
            _ => None,
        }
    }

    pub fn status(&self, slot: Slot, now: MonoTime) -> SlotStatus {
        let content = match self {
            SlotKind::Empty => SlotContent::Empty,
            SlotKind::Device(d) => SlotContent::Device {
                device_id: d.clone(),
            },
            SlotKind::Unidentified(detail) => SlotContent::Unidentified {
                detail: detail.clone(),
            },
            SlotKind::Duplicate(d) => SlotContent::Duplicate {
                device_id: d.clone(),
            },
            SlotKind::Jammed {
                device,
                next_probe,
                ..
            } => {
                let left = *next_probe - now;
                SlotContent::Jammed {
                    device_id: device.clone(),
                    retry_in_s: left.as_secs() + u64::from(left.subsec_nanos() > 0),
                }
            }
        };
        SlotStatus { slot, content }
    }
}

pub(crate) struct State {
    pub devices: BTreeMap<DeviceId, Device>,
    pub slots: BTreeMap<Slot, SlotKind>,
    pub next_lease: u64,
    /// The running scan, joined by concurrent `scan` calls.
    pub scan: Option<
        std::sync::Arc<
            crate::oneshot::OneShot<chibio_api::hal::HalResult<Vec<SlotStatus>>>,
        >,
    >,
    /// The core's own view of bus usability: set on the first `Mux` error,
    /// cleared by any successful slot operation or `recover_bus`.
    pub bus_unusable_since: Option<MonoTime>,
    /// A bus fault: the bus was unusable for `bus_fault_after`.
    pub bus_fault: Option<BusFault>,
    /// The watchdog stopped toggling (bus fault, stuck executor): every
    /// reactor lost power; once healthy again all are re-initialised.
    pub watchdog_stopped: bool,
    /// No bus traffic except the re-initialisation scan: the reactors are
    /// (or are about to be) unpowered because the watchdog stopped. Device
    /// operations fail with `Unavailable` meanwhile.
    pub paused: bool,
    /// A controlled power cycle is running: the watchdog is held off until
    /// this time.
    pub powercycle_until: Option<MonoTime>,
    /// When the watchdog toggled last (`None` while it is stopped or before
    /// the first toggle). A gap beyond [`POWER_DROP_AFTER`](crate::POWER_DROP_AFTER)
    /// means the reactors lost power.
    pub last_toggle: Option<MonoTime>,
    /// Since when the watchdog has been stopped (`None` while it toggles).
    pub wd_stopped_at: Option<MonoTime>,
    /// Slots where HEAT, UV or a pump may be on although the core no longer
    /// tracks them (the bookkeeping was dropped without a confirmed off).
    /// A successful all-off or init of the slot removes it; a slot that is
    /// still here at its deadline causes a controlled power cycle
    /// (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
    pub unconfirmed_off: BTreeMap<Slot, Unconfirmed>,
    pub shutting_down: bool,
}

/// See [`State::unconfirmed_off`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct Unconfirmed {
    /// When the power is cycled unless an off is confirmed before.
    pub deadline: MonoTime,
    /// The last all-off before the deadline was made.
    pub last_off_made: bool,
}

/// What a bus fault does: the power is cut, restored after a while to try the
/// bus again (it cannot work without power: the multiplexer is off too), and
/// cut again if that did not help.
#[derive(Clone, Copy, Debug)]
pub(crate) enum BusFault {
    /// The watchdog is held off until then.
    Off { until: MonoTime },
    /// The power is back since then.
    Retry { since: MonoTime },
}

/// What [`State::jam_slot`] found.
pub(crate) struct JamInfo {
    /// HEAT or UV may be on in the jammed reactor.
    pub hot: bool,
    /// How long the hot output(s) would have stayed on anyway: the remaining
    /// TTL (capped); zero if the hardware state is unknown or the TTL has
    /// already run out (a pending safe-off write). `None` if the slot was
    /// already in [`State::unconfirmed_off`] (keep its deadline).
    pub grace: Option<Duration>,
}

impl State {
    pub fn new(slots: &[Slot], lease_seed: u64) -> Self {
        State {
            devices: BTreeMap::new(),
            slots: slots.iter().map(|s| (*s, SlotKind::Empty)).collect(),
            next_lease: lease_seed,
            scan: None,
            bus_unusable_since: None,
            bus_fault: None,
            watchdog_stopped: false,
            paused: false,
            powercycle_until: None,
            last_toggle: None,
            wd_stopped_at: None,
            unconfirmed_off: BTreeMap::new(),
            shutting_down: false,
        }
    }

    /// The bus works (again).
    pub fn bus_works(&mut self) {
        self.bus_unusable_since = None;
        self.bus_fault = None;
    }

    pub fn device(&self, id: &DeviceId) -> Result<&Device, HalError> {
        self.devices.get(id).ok_or_else(|| HalError::Absent {
            device_id: id.clone(),
        })
    }

    pub fn device_mut(&mut self, id: &DeviceId) -> Result<&mut Device, HalError> {
        self.devices.get_mut(id).ok_or_else(|| HalError::Absent {
            device_id: id.clone(),
        })
    }

    /// Records that hazardous outputs may still be on in `slot` without a
    /// confirmed off: a controlled power cycle follows `grace` from now (or
    /// at the slot's deadline, if it has an earlier one) unless the off is
    /// confirmed first ([`confirm_off`](Self::confirm_off)).
    pub fn mark_unconfirmed(&mut self, slot: Slot, now: MonoTime, grace: Duration, why: &str) {
        let deadline = now + grace;
        match self.unconfirmed_off.entry(slot) {
            Entry::Occupied(mut e) => {
                let e = e.get_mut();
                e.deadline = e.deadline.min(deadline);
            }
            Entry::Vacant(e) => {
                e.insert(Unconfirmed { deadline, last_off_made: false });
                tracing::error!(%slot, why, in_s = grace.as_secs_f64(),
                    "HEAT/UV/pump may be on without a confirmed off: controlled power cycle scheduled unless an off succeeds");
            }
        }
    }

    /// An all-off or init of `slot` succeeded: its outputs are known off.
    pub fn confirm_off(&mut self, slot: Slot) {
        if self.unconfirmed_off.remove(&slot).is_some() {
            tracing::info!(%slot, "off confirmed");
        }
    }

    pub fn new_lease_id(&mut self) -> LeaseId {
        self.next_lease = self.next_lease.wrapping_add(1);
        LeaseId(self.next_lease)
    }

    /// Quarantines `slot` (bus jam): the device there (if any) becomes
    /// `Faulted (bus jam)`; no all-off (selecting the slot jams the bus).
    /// Reports whether HEAT or UV may still be on there (`cfg` gives the TTL
    /// caps used when the remaining TTL is unknown).
    pub fn jam_slot(
        &mut self,
        slot: Slot,
        detail: &str,
        now: MonoTime,
        backoff: &[Duration],
        cfg: &chibio_api::safety::SafetyConfig,
    ) -> JamInfo {
        let (device, attempts) = match self.slots.get(&slot) {
            Some(SlotKind::Jammed {
                device, attempts, ..
            }) => (device.clone(), attempts + 1),
            Some(k) => (k.device().cloned(), 0),
            None => (None, 0),
        };
        let mut hot = self.unconfirmed_off.contains_key(&slot);
        let mut grace: Option<Duration> = None;
        let mut pumps = None;
        if let Some(d) = device.as_ref().and_then(|id| self.devices.get(id)) {
            if d.slot == Some(slot) {
                if let Some(g) = d.hazard(now, cfg) {
                    hot = true;
                    grace = Some(g);
                }
                // The emergency off writes only the reactor's PWM chip, not
                // the pump board: a running pump needs a confirmed all-off
                // (a later successful re-probe and init) or a power cycle
                // when its run would have ended.
                pumps = d.pump_hazard(now, cfg);
            }
        }
        if let Some(g) = pumps {
            self.mark_unconfirmed(slot, now, g, "bus jam with a pump running");
        }
        let delay = backoff
            .get(attempts as usize)
            .or(backoff.last())
            .copied()
            .unwrap_or(Duration::from_secs(300));
        tracing::warn!(%slot, attempts, retry_in = ?delay, detail, "slot jams the bus: quarantined");
        if let Some(id) = &device {
            if let Some(d) = self.devices.get_mut(id) {
                if d.slot == Some(slot) {
                    if !matches!(
                        d.state,
                        ReactorState::Faulted {
                            reason: FaultReason::BusJam { .. }
                        }
                    ) {
                        // Handled by the jam path: `hot` / `pumps` above,
                        // then the emergency off and, if that fails,
                        // `mark_unconfirmed`.
                        d.fault(
                            FaultReason::BusJam {
                                detail: detail.to_string(),
                            },
                            now,
                        )
                        .handled();
                    }
                    d.init_pending = false;
                }
            }
        }
        self.slots.insert(
            slot,
            SlotKind::Jammed {
                device,
                next_probe: now + delay,
                attempts,
            },
        );
        JamInfo { hot, grace }
    }

    /// The reactors were unpowered for at least the power-cycle off time
    /// (watchdog stopped, process stopped): that was the controlled power
    /// cycle. Every output is off, nothing is left to cover.
    pub fn power_was_cycled(&mut self) {
        self.unconfirmed_off.clear();
    }

    /// Enters the pause (the watchdog stopped: the reactors lose power).
    /// Output bookkeeping is reset (the chips are off after the power loss;
    /// clients re-apply after the `boot_epoch` bump). Leases are kept.
    ///
    /// The reactors lose power only ≈ 1.5–2 s after the last toggle, so a
    /// short stop may leave outputs on: every slot with a hazardous output
    /// stays unconfirmed until the re-initialisation (which zeroes all
    /// channels) succeeds there, with at least `min_grace` before a power
    /// cycle.
    pub fn pause(&mut self, now: MonoTime, cfg: &chibio_api::safety::SafetyConfig, min_grace: Duration) {
        if !self.paused {
            self.paused = true;
            let mut hazards = Vec::new();
            for d in self.devices.values_mut() {
                let dropped = d.reset_outputs();
                // The power is going away: the actions end here.
                d.complete_pending(None, now);
                if let (Some(s), Some(g)) = (d.slot, dropped.hazard(now, cfg)) {
                    hazards.push((s, g.max(min_grace)));
                }
                d.pass_pending = false;
            }
            for (s, g) in hazards {
                self.mark_unconfirmed(s, now, g, "watchdog pause");
            }
        }
    }

    pub fn slot_statuses(&self, now: MonoTime) -> Vec<SlotStatus> {
        self.slots.iter().map(|(s, k)| k.status(*s, now)).collect()
    }

    /// The slot of `id` if it is Ready: where a safety pass for it runs.
    pub fn pass_slot(&self, id: &DeviceId) -> Option<Slot> {
        let d = self.devices.get(id)?;
        if !d.is_ready() {
            return None;
        }
        d.slot
    }

    /// The devices in a slot, ordered by slot (`Controller::devices`).
    pub fn summaries(&self) -> Vec<DeviceSummary> {
        // Per slot: the device read there (a duplicate id in each of its
        // slots, a jammed slot with the device it had).
        self.slots
            .iter()
            .filter_map(|(&slot, k)| {
                let d = self.devices.get(k.device()?)?;
                let state = match k {
                    SlotKind::Duplicate(_) => DeviceState::Faulted,
                    _ => (&d.state).into(),
                };
                Some(DeviceSummary { device_id: d.id.clone(), slot, state, led_version: d.led_version })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::safety::SafetyConfig;

    fn s(x: u64) -> Duration {
        Duration::from_secs(x)
    }

    fn heat(ttl: MonoTime) -> BTreeMap<Output, OutState> {
        [(Output::Heat, OutState { level: 0.5, ttl: Some(ttl), spinup: None, pulse: None })].into()
    }

    fn pump(until: MonoTime) -> BTreeMap<PumpId, PumpState> {
        [(PumpId::P1, PumpState { dir: Direction::Forward, until, tagged: None })].into()
    }

    /// A pump whose run ends long before the heater's TTL is cut when its
    /// run would have ended, not when the TTL runs out (docs/hal.md 7.8).
    #[test]
    fn the_slot_deadline_is_the_earliest_of_its_outputs() {
        let cfg = SafetyConfig::default();
        let now = MonoTime::ZERO + s(100);
        let none = BTreeSet::new();
        let g = hazard_of(&heat(now + s(27)), &pump(now + s(4)), &none, now, &cfg, false);
        assert_eq!(g, Some(s(4)));
        let g = hazard_of(&heat(now + s(3)), &pump(now + s(20)), &none, now, &cfg, false);
        assert_eq!(g, Some(s(3)));
        // A pending stop write of a pump (its run is over): at once.
        let dirty: BTreeSet<_> = [Resource::Pump(PumpId::P1)].into();
        let g = hazard_of(&heat(now + s(27)), &BTreeMap::new(), &dirty, now, &cfg, false);
        assert_eq!(g, Some(Duration::ZERO));
        // Only the heater: its TTL.
        let g = hazard_of(&heat(now + s(27)), &BTreeMap::new(), &none, now, &cfg, false);
        assert_eq!(g, Some(s(27)));
        assert_eq!(hazard_of(&BTreeMap::new(), &BTreeMap::new(), &none, now, &cfg, false), None);
    }

    /// For a jammed slot whose emergency off reached the PWM chip, only the
    /// pumps count.
    #[test]
    fn the_pump_hazard_ignores_heat_and_uv() {
        let cfg = SafetyConfig::default();
        let now = MonoTime::ZERO + s(100);
        let none = BTreeSet::new();
        let g = hazard_of(&heat(now + s(3)), &pump(now + s(20)), &none, now, &cfg, true);
        assert_eq!(g, Some(s(20)));
        assert_eq!(hazard_of(&heat(now + s(3)), &BTreeMap::new(), &none, now, &cfg, true), None);
    }
}
