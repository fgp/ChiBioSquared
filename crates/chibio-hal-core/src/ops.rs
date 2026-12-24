//! Reactor operations: the [`Reactor`] handle, the safety pass, chip
//! initialisation and the admin operations.
//!
//! Every operation that runs a job has a completion form (`…_then`,
//! hal.md 9.2): it validates, queues the job and returns at once; whoever
//! finishes the job (an executor, the event hub, `hal-safety`, `hal-maint`)
//! calls `done`. The blocking [`Reactor`] and `HalAdmin` methods call the
//! completion form and wait for `done` through the `Clock`, so the
//! virtual-clock tests and the in-process users keep their interface. The
//! command-queue server answers from `done` without a thread waiting.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::backend::{
    Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor,
};
use chibio_api::hal::{
    ActionEvents, ActionTag, BandReading, CompletionReason, FaultReason, HalError, HalResult,
    LeaseGrant, OutputLevel, Reactor, ReactorInfo, ReactorState, Spectrum, SpectrumRequest,
    Temperatures, TimedAction,
};
use chibio_api::limits::MAX_ACTIVE_FAULTS;
use chibio_api::safety::stir_spinup;
use chibio_api::{DeviceId, Direction, LeaseId, Output, PumpId, Resource, Slot};

use crate::executor::Beat;
use crate::interlock::Reading;
use crate::state::{Lease, OutState, PulseState, Spinup, State, Tagged, drive};
use crate::{Deadline, Done, Inner, Join, OpError, SeqCheck, SeqDone, envelope, scan};

/// A [`Reactor`] handle: routes every call by device ID.
pub struct ReactorHandle<B: Backend> {
    inner: Arc<Inner<B>>,
    id: DeviceId,
}

impl<B: Backend> ReactorHandle<B> {
    pub(crate) fn new(inner: Arc<Inner<B>>, id: DeviceId) -> Self {
        ReactorHandle { inner, id }
    }
}

/// A backend error after which the slot must not be selected again by this
/// job (the bus is jammed or the mux unusable).
fn stops_slot_use(e: &BackendError) -> bool {
    matches!(e, BackendError::BusJam { .. } | BackendError::Mux { .. })
}

fn covers(l: &Lease, lease: LeaseId, r: Resource) -> Result<(), HalError> {
    if l.resources.contains(&r) {
        Ok(())
    } else {
        Err(HalError::NotLeased { lease, resource: r })
    }
}

/// One planned output change of a `set_outputs` call.
struct Planned {
    output: Output,
    level: f64,
    /// The value to write now (`None`: keep the current spin-up step).
    write: Option<f64>,
    spinup: Option<Spinup>,
    /// When the write returned (a new spin-up is timed from it).
    written_at: Option<chibio_clock::MonoTime>,
}

/// Whether `set_outputs` with these levels only switches off (all 0, or
/// none): `safety`, never refused as stale (hal.md 2.10).
pub fn levels_off(levels: &[OutputLevel]) -> bool {
    levels.iter().all(|l| l.level == 0.0)
}

impl<B: Backend> ReactorHandle<B> {
    /// `Reactor::info`.
    pub fn info_now(&self) -> HalResult<ReactorInfo> {
        let now = self.inner.now();
        Ok(self.inner.lock().device(&self.id)?.info(now))
    }

    /// `Reactor::acquire` (answered at once: it only takes the state lock).
    pub fn acquire_now(
        &self,
        holder: &str,
        resources: &[Resource],
        duration: Duration,
    ) -> HalResult<LeaseGrant> {
        let i = &self.inner;
        i.check_running()?;
        envelope::holder(holder)?;
        envelope::resources(resources)?;
        envelope::lease_duration(&i.cfg.safety, duration)?;
        let now = i.now();
        let mut st = i.lock();
        let lease = st.new_lease_id();
        let d = st.device_mut(&self.id)?;
        if let Some(e) = d.not_ready_error() {
            return Err(e);
        }
        // Reap expired leases first (they do not conflict).
        let expired: Vec<_> = d
            .leases
            .iter()
            .filter(|(_, l)| l.expires <= now)
            .map(|(k, _)| *k)
            .collect();
        for l in &expired {
            d.drop_lease(*l);
        }
        for r in resources {
            if let Some(l) = d.leases.values().find(|l| l.resources.contains(r)) {
                let e = HalError::LeaseConflict {
                    resource: *r,
                    holder: l.holder.clone(),
                };
                if !expired.is_empty() {
                    i.request_pass(&mut st, &self.id);
                }
                return Err(e);
            }
        }
        d.leases.insert(
            lease,
            Lease {
                holder: holder.to_string(),
                resources: resources.to_vec(),
                expires: now + duration,
                seq: 0,
            },
        );
        let boot_epoch = d.boot_epoch;
        if !expired.is_empty() {
            i.request_pass(&mut st, &self.id);
        }
        tracing::debug!(device = %self.id, %lease, holder, ?resources, "lease acquired");
        Ok(LeaseGrant {
            lease,
            duration,
            boot_epoch,
        })
    }

    /// `Reactor::renew`: the lease is extended at once; the power-loss
    /// check runs on the executor.
    pub fn renew_then(&self, lease: LeaseId, duration: Duration, deadline: Deadline, done: Done<LeaseGrant>) {
        let i = &self.inner;
        let extended = (|| {
            i.check_running()?;
            envelope::lease_duration(&i.cfg.safety, duration)?;
            let now = i.now();
            let mut st = i.lock();
            let d = st.device_mut(&self.id)?;
            if let Some(e) = d.not_ready_error() {
                return Err(e);
            }
            if d.live_lease(lease, now).is_err() {
                if d.drop_lease(lease) {
                    i.request_pass(&mut st, &self.id);
                }
                return Err(HalError::LeaseExpired { lease });
            }
            if let Some(l) = d.leases.get_mut(&lease) {
                l.expires = now + duration;
            }
            Ok(())
        })();
        if let Err(e) = extended {
            return done(Err(e));
        }
        // Power-loss check: re-initialise if the chips were reset.
        let id = self.id.clone();
        i.device_op_then(
            deadline,
            &self.id,
            "renew",
            None,
            move |inner, sb, slot| {
                if sb.power_lost()? {
                    tracing::warn!(device = %id, %slot, "power loss detected: re-initialising");
                    inner.lock().device_mut(&id)?.init_pending = true;
                    inner.init_device(sb, slot, &id)?;
                }
                Ok(inner.lock().device(&id)?.boot_epoch)
            },
            crate::plain(Box::new(move |r: HalResult<u64>| {
                done(r.map(|boot_epoch| LeaseGrant { lease, duration, boot_epoch }))
            })),
        );
    }

    /// `Reactor::release`: the lease is dropped at once; `done` once the
    /// safety pass that safes its resources ran (a `safety` request: no
    /// deadline).
    pub fn release_then(&self, lease: LeaseId, done: Done<()>) {
        let i = &self.inner;
        let now = i.now();
        let r = i.check_running().and_then(|()| {
            let mut st = i.lock();
            let d = st.device_mut(&self.id)?;
            let live = d.live_lease(lease, now).is_ok();
            if !d.drop_lease(lease) {
                return Err(HalError::LeaseExpired { lease });
            }
            Ok((live, st.pass_slot(&self.id)))
        });
        match r {
            Err(e) => done(Err(e)),
            Ok((live, slot)) => {
                if !live {
                    if let Some(s) = slot {
                        i.queue_pass(s, &self.id, Box::new(|_| ()));
                    }
                    return done(Err(HalError::LeaseExpired { lease }));
                }
                match slot {
                    Some(s) => i.queue_pass(s, &self.id, done),
                    None => done(Ok(())),
                }
            }
        }
    }

    /// `Reactor::set_outputs`, with the per-lease sequence number `seq` (0:
    /// none). All levels 0 is a switch-off: never stale.
    pub fn set_outputs_then(
        &self,
        lease: LeaseId,
        levels: Vec<OutputLevel>,
        ttl: Option<Duration>,
        seq: u64,
        deadline: Deadline,
        done: SeqDone<()>,
    ) {
        let i = &self.inner;
        if let Err(e) = envelope::set_outputs(&i.cfg.safety, &levels, ttl) {
            return done(Ok(Err(e)));
        }
        let check = SeqCheck { lease, seq, off: levels_off(&levels) };
        let id = self.id.clone();
        i.device_op_then(deadline, &self.id, "set_outputs", Some(check), move |inner, sb, slot| {
            let now = inner.now();
            let wall = inner.clock.wall();
            let cfg = &inner.cfg.safety;
            // Validate against leases and the interlock; plan the writes.
            let mut plan: Vec<Planned> = {
                let mut st = inner.lock();
                let d = st.device_mut(&id)?;
                let l = d.live_lease(lease, now)?;
                for lv in &levels {
                    covers(l, lease, Resource::Output(lv.output))?;
                }
                if levels
                    .iter()
                    .any(|l| l.output == Output::Heat && l.level > 0.0)
                {
                    d.interlock.heater_allowed()?;
                    if d.interlock.check_before_heating(cfg, &inner.tuning, now, wall) {
                        d.safe_resource(Resource::Output(Output::Heat), CompletionReason::Fault);
                        let e = d.interlock.heater_allowed().unwrap_err();
                        inner.request_pass(&mut st, &id);
                        return Err(e.into());
                    }
                }
                levels
                    .iter()
                    .map(|lv| {
                        let (write, spinup) = match (lv.output, d.outputs.get(&lv.output)) {
                            (Output::Stir, cur) if lv.level > 0.0 => {
                                match cur.and_then(|c| c.spinup.clone()) {
                                    // Spinning up: replace the target (and the step list).
                                    Some(sp) => {
                                        let steps = stir_spinup(lv.level);
                                        if sp.idx < steps.len() {
                                            (
                                                None,
                                                Some(Spinup {
                                                    steps,
                                                    idx: sp.idx,
                                                    step_until: sp.step_until,
                                                    awaiting_write: sp.awaiting_write,
                                                }),
                                            )
                                        } else {
                                            (Some(lv.level), None)
                                        }
                                    }
                                    // Running: change directly.
                                    None if cur.is_some() => (Some(lv.level), None),
                                    // From standstill: legacy spin-up.
                                    None => {
                                        let steps = stir_spinup(lv.level);
                                        let (first, hold) = steps[0];
                                        (
                                            Some(first),
                                            Some(Spinup {
                                                steps,
                                                idx: 0,
                                                step_until: now + hold,
                                                awaiting_write: false,
                                            }),
                                        )
                                    }
                                }
                            }
                            _ => (Some(lv.level), None),
                        };
                        Planned {
                            output: lv.output,
                            level: lv.level,
                            write,
                            spinup,
                            written_at: None,
                        }
                    })
                    .collect()
            };
            // Apply in order.
            let mut applied = 0;
            let mut err = None;
            for p in plan.iter_mut() {
                if let Some(v) = p.write {
                    if let Err(e) = sb.set_output(p.output, v) {
                        err = Some(e);
                        break;
                    }
                    p.written_at = Some(inner.now());
                }
                applied += 1;
            }
            // Record (unless the lease was revoked meanwhile: then the safe
            // value wins and the safety pass re-writes it).
            let mut st = inner.lock();
            let paused = st.paused;
            let d = st.device_mut(&id)?;
            if d.is_ready() && !paused && d.live_lease(lease, now).is_ok() {
                // The interlock may have tripped during the unlocked write:
                // then the heater write must not be recorded; safing it makes the next pass write 0.
                let mut heat_blocked = None;
                let mut spinning = false;
                let unapplied = plan.split_off(applied);
                for mut p in plan.into_iter() {
                    // A new spin-up: its first step starts when the kick
                    // write returned, not when the request arrived.
                    if let (Some(sp), Some(t), Some(_)) = (&mut p.spinup, p.written_at, p.write) {
                        if sp.idx == 0 {
                            sp.step_until = t + sp.steps[0].1;
                        }
                    }
                    spinning |= p.spinup.is_some();
                    if p.output == Output::Heat && p.level > 0.0 {
                        if let Err(e) = d.interlock.heater_allowed() {
                            d.safe_resource(Resource::Output(Output::Heat), CompletionReason::Fault);
                            heat_blocked = Some(e);
                            continue;
                        }
                    }
                    if p.level > 0.0 {
                        let ttl = ttl.map(|t| now + t);
                        // A pulse on this output is replaced.
                        d.retire_pulse(p.output, CompletionReason::Replaced);
                        d.outputs.insert(
                            p.output,
                            OutState {
                                level: p.level,
                                ttl,
                                spinup: p.spinup,
                                pulse: None,
                            },
                        );
                    } else {
                        d.safe_resource(Resource::Output(p.output), CompletionReason::Stopped);
                        d.dirty.remove(&Resource::Output(p.output));
                    }
                    // The write that replaced / stopped the pulse returned.
                    if let Some(t) = p.written_at {
                        d.write_ok(Resource::Output(p.output));
                        d.complete_pending(Some(Resource::Output(p.output)), t);
                    }
                }
                if let Some(e) = &err {
                    d.dirty.insert(Resource::Output(levels[applied].output));
                    if levels[applied].level <= 0.0 && !stops_slot_use(e) {
                        d.off_write_failed(Resource::Output(levels[applied].output));
                    }
                    // A switch-off is never dropped: every off item that was
                    // not applied (the failed write, and those after it)
                    // becomes off in the bookkeeping, so the safety pass
                    // retries the 0 instead of re-writing the old level.
                    for p in unapplied.iter().filter(|p| p.level <= 0.0) {
                        d.safe_resource(Resource::Output(p.output), CompletionReason::Stopped);
                    }
                }
                if spinning {
                    inner.wake.raise();
                }
                if let Some(e) = heat_blocked {
                    inner.request_pass(&mut st, &id);
                    return Err(e.into());
                }
            } else {
                for lv in &levels {
                    d.dirty.insert(Resource::Output(lv.output));
                }
                let hazardous = plan.iter().any(|p| p.level > 0.0 && matches!(p.output, Output::Heat | Output::Uv));
                if paused && hazardous {
                    // The watchdog gate failed during the write and the pause
                    // reset the bookkeeping: the write may have switched
                    // something on that nobody tracks any more. Not recorded;
                    // the re-initialisation confirms an off, else a power
                    // cycle (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
                    inner.unconfirmed_after_paused_write(&mut st, slot);
                }
                inner.request_pass(&mut st, &id);
            }
            match err {
                Some(e) => Err(e.into()),
                None => Ok(()),
            }
        }, done)
    }

    /// `Reactor::run_pump`, with the per-lease sequence number `seq`.
    /// Duration 0 is a switch-off: never stale.
    #[allow(clippy::too_many_arguments)]
    pub fn run_pump_then(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
        seq: u64,
        deadline: Deadline,
        done: SeqDone<()>,
    ) {
        let i = &self.inner;
        if let Err(e) = envelope::pump_duration(&i.cfg.safety, duration) {
            return done(Ok(Err(e)));
        }
        let check = SeqCheck { lease, seq, off: duration.is_zero() };
        let id = self.id.clone();
        i.device_op_then(deadline, &self.id, "run_pump", Some(check), move |inner, sb, slot| {
            let now = inner.now();
            {
                let st = inner.lock();
                let l = st.device(&id)?.live_lease(lease, now)?;
                covers(l, lease, Resource::Pump(pump))?;
            }
            let drv = if duration.is_zero() {
                PumpDrive::Off
            } else {
                drive(direction)
            };
            let r = sb.set_pump(pump, drv);
            // The run is timed from the end of the write that switched the
            // pump on, not from the arrival of the request.
            let t_on = inner.now();
            let mut st = inner.lock();
            let paused = st.paused;
            let d = st.device_mut(&id)?;
            let tagged = tag.map(|tag| Tagged {
                tag,
                action: TimedAction::Pump { pump, direction },
                requested: duration,
                started: t_on,
            });
            let bookable = d.is_ready() && !paused && d.live_lease(lease, now).is_ok();
            if let (Err(e), true, true) = (&r, duration.is_zero(), bookable) {
                // A switch-off is never dropped: the run ends in the
                // bookkeeping although the write failed, so the safety pass
                // (dirty below) retries the off instead of the old drive.
                d.retire_pump(pump, CompletionReason::Stopped);
                if !stops_slot_use(e) {
                    d.off_write_failed(Resource::Pump(pump));
                }
            }
            if r.is_ok() && bookable {
                if duration.is_zero() {
                    d.retire_pump(pump, CompletionReason::Stopped);
                } else {
                    d.retire_pump(pump, CompletionReason::Replaced);
                    d.pumps.insert(
                        pump,
                        crate::state::PumpState {
                            dir: direction,
                            until: t_on + duration,
                            tagged,
                        },
                    );
                    tracing::debug!(device = %id, %pump, ?direction, ?duration, "pump on");
                    inner.wake.raise();
                }
                // The write that stopped / replaced the old run returned.
                d.write_ok(Resource::Pump(pump));
                d.complete_pending(Some(Resource::Pump(pump)), t_on);
            } else {
                if r.is_ok() && !duration.is_zero() {
                    // Started, but the bookkeeping cannot take it (the lease
                    // was lost during the write, or the device is gone): the
                    // safety pass switches it off again; the action ends
                    // when that write returns.
                    if let Some(t) = tagged {
                        let why = if d.is_ready() && !paused {
                            CompletionReason::LeaseLost
                        } else {
                            CompletionReason::Fault
                        };
                        d.push_pending(Resource::Pump(pump), t, why);
                    }
                }
                d.dirty.insert(Resource::Pump(pump));
                if paused && !duration.is_zero() {
                    // As in `set_outputs`.
                    inner.unconfirmed_after_paused_write(&mut st, slot);
                }
                inner.request_pass(&mut st, &id);
            }
            r.map_err(OpError::from)
        }, done)
    }

    /// `Reactor::pulse`, with the per-lease sequence number `seq`: a
    /// switch-on, checked.
    #[allow(clippy::too_many_arguments)]
    pub fn pulse_then(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
        seq: u64,
        deadline: Deadline,
        done: SeqDone<()>,
    ) {
        let i = &self.inner;
        if let Err(e) = envelope::pulse(&i.cfg.safety, output, level, duration) {
            return done(Ok(Err(e)));
        }
        let check = SeqCheck { lease, seq, off: false };
        let id = self.id.clone();
        i.device_op_then(deadline, &self.id, "pulse", Some(check), move |inner, sb, slot| {
            let now = inner.now();
            {
                let st = inner.lock();
                let l = st.device(&id)?.live_lease(lease, now)?;
                covers(l, lease, Resource::Output(output))?;
            }
            let r = sb.set_output(output, level);
            // The pulse is timed from the end of the write that switched the
            // output on, not from the arrival of the request.
            let t_on = inner.now();
            let mut st = inner.lock();
            let paused = st.paused;
            let d = st.device_mut(&id)?;
            let tagged = tag.map(|tag| Tagged {
                tag,
                action: TimedAction::Pulse { output, level },
                requested: duration,
                started: t_on,
            });
            if r.is_ok() && d.is_ready() && !paused && d.live_lease(lease, now).is_ok() {
                d.retire_pulse(output, CompletionReason::Replaced);
                d.outputs.insert(
                    output,
                    OutState {
                        level,
                        ttl: None,
                        spinup: None,
                        pulse: Some(PulseState { until: t_on + duration, tagged }),
                    },
                );
                // The write that replaced the old pulse returned.
                d.write_ok(Resource::Output(output));
                d.complete_pending(Some(Resource::Output(output)), t_on);
                tracing::debug!(device = %id, %output, level, ?duration, "pulse on");
                inner.wake.raise();
            } else {
                if r.is_ok() {
                    // As in `run_pump`: switched on, but not recorded.
                    if let Some(t) = tagged {
                        let why = if d.is_ready() && !paused {
                            CompletionReason::LeaseLost
                        } else {
                            CompletionReason::Fault
                        };
                        d.push_pending(Resource::Output(output), t, why);
                    }
                }
                d.dirty.insert(Resource::Output(output));
                if paused && output == Output::Uv {
                    inner.unconfirmed_after_paused_write(&mut st, slot);
                }
                inner.request_pass(&mut st, &id);
            }
            r.map_err(OpError::from)
        }, done)
    }

    /// `Reactor::wait_events`: answered at once if there are completions
    /// after `after_seq` (as many as fit one reply), else registered
    /// with the event hub, which answers when one is recorded; `hal-safety`
    /// answers it empty after `max_wait`.
    pub fn wait_events_then(&self, after_seq: u64, max_wait: Duration, done: Done<ActionEvents>) {
        let i = &self.inner;
        if let Err(e) = envelope::event_wait(max_wait).and_then(|()| i.check_running()) {
            return done(Err(e));
        }
        let now = i.now();
        let found = {
            let st = i.lock();
            if st.shutting_down {
                Err(HalError::Unavailable { message: "HAL is shutting down".into() })
            } else {
                match st.device(&self.id) {
                    Err(e) => Err(e),
                    Ok(d) => {
                        let (events, truncated) = d.events_after(after_seq, now);
                        if events.is_empty() && !max_wait.is_zero() {
                            // Under the state lock, where completions are
                            // recorded: none is missed.
                            match i.hub.register(self.id.clone(), after_seq, now + max_wait, done) {
                                Ok(()) => {
                                    drop(st);
                                    i.wake.raise();
                                }
                                Err(done) => {
                                    drop(st);
                                    done(Err(crate::queue_full("the event polls of this device", crate::MAX_EVENT_WAITERS)));
                                }
                            }
                            return;
                        }
                        Ok((events, truncated))
                    }
                }
            }
        };
        done(found.map(|(events, truncated)| ActionEvents { instance_id: i.hub.instance_id, events, truncated }));
    }

    /// `Reactor::stop_pumps`, with the per-lease sequence number `seq`: a
    /// switch-off (a `safety` request: no deadline, never stale).
    pub fn stop_pumps_then(&self, lease: LeaseId, seq: u64, done: SeqDone<()>) {
        let id = self.id.clone();
        let check = SeqCheck { lease, seq, off: true };
        self.inner
            .device_op_then(None, &self.id, "stop_pumps", Some(check), move |inner, sb, _slot| {
                let now = inner.now();
                let pumps: Vec<PumpId> = {
                    let st = inner.lock();
                    let l = st.device(&id)?.live_lease(lease, now)?;
                    l.resources
                        .iter()
                        .filter_map(|r| {
                            if let Resource::Pump(p) = r {
                                Some(*p)
                            } else {
                                None
                            }
                        })
                        .collect()
                };
                let mut first_err: Option<BackendError> = None;
                let mut jammed = false;
                for p in pumps {
                    // After a jam no further select: the remaining
                    // pumps are left to the safety pass / the jam path.
                    let r = if jammed {
                        Ok(())
                    } else {
                        sb.set_pump(p, PumpDrive::Off)
                    };
                    let mut st = inner.lock();
                    let d = st.device_mut(&id)?;
                    d.retire_pump(p, CompletionReason::Stopped);
                    if jammed {
                        d.dirty.insert(Resource::Pump(p));
                        continue;
                    }
                    if r.is_ok() {
                        d.write_ok(Resource::Pump(p));
                        d.complete_pending(Some(Resource::Pump(p)), inner.now());
                    }
                    if let Err(e) = r {
                        d.dirty.insert(Resource::Pump(p));
                        if !stops_slot_use(&e) {
                            d.off_write_failed(Resource::Pump(p));
                        }
                        if stops_slot_use(&e) {
                            // A jam outranks an earlier ordinary error: it
                            // must reach `on_jam`.
                            jammed = true;
                            first_err = Some(e);
                        } else {
                            first_err.get_or_insert(e);
                        }
                    }
                }
                match first_err {
                    Some(e) => {
                        inner.request_pass(&mut inner.lock(), &id);
                        Err(e.into())
                    }
                    None => Ok(()),
                }
            }, done)
    }

    /// `Reactor::read_temperatures`.
    pub fn read_temperatures_then(&self, deadline: Deadline, done: Done<Temperatures>) {
        let id = self.id.clone();
        self.inner
            .device_op_then(deadline, &self.id, "read_temperatures", None, move |inner, sb, _slot| {
                // Slot- or bus-level errors win over everything else, and end
                // the job at once: no further select of a jammed slot.
                let int = sb.read_temperature(TempSensor::Internal);
                if let Err(e) = &int {
                    if stops_slot_use(e) {
                        return Err(e.clone().into());
                    }
                }
                let ext = sb.read_temperature(TempSensor::External);
                if let Err(e) = &ext {
                    if stops_slot_use(e) {
                        return Err(e.clone().into());
                    }
                }
                let ir = sb.read_temperature(TempSensor::Ir);
                if let Err(e) = &ir {
                    if stops_slot_use(e) {
                        return Err(e.clone().into());
                    }
                }
                let (reading, prev) = inner.feed_ir(&id, ir.as_ref().ok().copied());
                let (ir_val, ir_glitch) = match reading {
                    Reading::Failed => (None, false),
                    Reading::Glitch(raw) => {
                        tracing::debug!(device = %id, raw, "IR glitch discarded");
                        (prev, true)
                    }
                    Reading::Good(v) => (Some(v), false),
                };
                if let (Err(e), Ok(_)) = (&int, &ir) {
                    return Err(OpError::Fault(FaultReason::InternalThermometer {
                        detail: e.to_string(),
                    }));
                }
                if let (Err(e), Err(_), Err(_)) = (&int, &ext, &ir) {
                    return Err(e.clone().into());
                }
                Ok(Temperatures {
                    internal: int.ok(),
                    external: ext.ok(),
                    ir: ir_val,
                    ir_glitch,
                })
            }, crate::plain(done))
    }

    /// `Reactor::measure_spectrum`.
    pub fn measure_spectrum_then(&self, req: SpectrumRequest, deadline: Deadline, done: Done<Spectrum>) {
        if let Err(e) = envelope::spectrum(&req) {
            return done(Err(e));
        }
        let id = self.id.clone();
        self.inner.device_op_then(deadline, &self.id, "measure_spectrum", None, move |inner, sb, slot| {
            // 1. Remember and plan the illumination changes.
            let (changes, boot_epoch) = {
                let st = inner.lock();
                let d = st.device(&id)?;
                let eff = |o: Output| d.outputs.get(&o).map(|s| s.effective()).unwrap_or(0.0);
                let mut ch: Vec<(Output, f64)> = req.illumination.iter().map(|l| (l.output, l.level)).collect();
                if req.exclusive_optics {
                    for o in Output::ALL {
                        if o.is_optical() && !ch.iter().any(|c| c.0 == o) && eff(o) != 0.0 {
                            ch.push((o, 0.0));
                        }
                    }
                }
                (ch, d.boot_epoch)
            };
            // 2./3. Illuminate and measure.
            let mut touched = Vec::new();
            let result = (|| -> Result<(Vec<u16>, bool), OpError> {
                for (o, l) in &changes {
                    touched.push(*o);
                    sb.set_output(*o, *l)?;
                }
                let mut counts = Vec::with_capacity(req.bands.len());
                let mut saturated = false;
                for chunk in req.bands.chunks(envelope::BANDS_PER_SHOT) {
                    // Pump stops, spin-up steps and safe-offs queued meanwhile
                    // run here, between two backend calls.
                    if sb.service_urgent() > 0 {
                        let st = inner.lock();
                        let gone = st.device(&id).map_or(true, |d| !d.is_ready() || d.boot_epoch != boot_epoch)
                            || st.paused
                            || matches!(st.slots.get(&slot), Some(crate::state::SlotKind::Jammed { .. }));
                        if gone {
                            return Err(HalError::Unavailable {
                                message: "reactor became unavailable during the measurement".into(),
                            }
                            .into());
                        }
                    }
                    let shot = SpectrumShot { bands: chunk.to_vec(), gain: req.gain, steps: req.steps };
                    let r = sb.read_spectrum(&shot)?;
                    if r.counts.len() != chunk.len() {
                        return Err(HalError::Internal {
                            message: format!("backend returned {} counts for {} bands", r.counts.len(), chunk.len()),
                        }
                        .into());
                    }
                    counts.extend(r.counts);
                    saturated |= r.saturated;
                }
                Ok((counts, saturated))
            })();
            // 4. Restore every touched output to its *current* desired level,
            //    also on failure (a TTL/lease expiry meanwhile is honoured).
            //    After a jam or mux error no further select: the rest is
            //    marked dirty for the safety pass, and the jam reaches `on_jam`
            //    through the returned error.
            let mut restore_err = None;
            let mut jammed = matches!(&result, Err(OpError::Backend(e)) if stops_slot_use(e))
                || inner.slot_jammed(slot);
            for o in touched {
                if jammed {
                    if let Ok(d) = inner.lock().device_mut(&id) {
                        d.dirty.insert(Resource::Output(o));
                    }
                    continue;
                }
                let v = inner.lock().device(&id).ok().and_then(|d| d.outputs.get(&o).map(|s| s.effective())).unwrap_or(0.0);
                if let Err(e) = sb.set_output(o, v) {
                    tracing::warn!(device = %id, output = %o, error = %e, "restoring output after measurement failed");
                    if let Ok(d) = inner.lock().device_mut(&id) {
                        d.dirty.insert(Resource::Output(o));
                    }
                    jammed = stops_slot_use(&e);
                    restore_err.get_or_insert(e);
                }
            }
            let (counts, saturated) = result?;
            if let Some(e) = restore_err {
                return Err(e.into());
            }
            Ok(Spectrum {
                readings: req.bands.iter().zip(counts).map(|(b, c)| BandReading { band: *b, counts: c }).collect(),
                gain: req.gain,
                steps: req.steps,
                saturated,
                slot,
                boot_epoch,
            })
        }, crate::plain(done))
    }
}

impl<B: Backend> Reactor for ReactorHandle<B> {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        self.info_now()
    }
    fn acquire(&self, holder: &str, resources: &[Resource], duration: Duration) -> HalResult<LeaseGrant> {
        self.acquire_now(holder, resources, duration)
    }
    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        self.inner.wait_done(|d| self.renew_then(lease, duration, None, d))
    }
    fn release(&self, lease: LeaseId) -> HalResult<()> {
        self.inner.wait_done(|d| self.release_then(lease, d))
    }
    fn set_outputs(&self, lease: LeaseId, levels: &[OutputLevel], ttl: Option<Duration>) -> HalResult<()> {
        self.inner.wait_seq(|d| self.set_outputs_then(lease, levels.to_vec(), ttl, 0, None, d))
    }
    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        self.inner.wait_seq(|d| self.run_pump_then(lease, pump, direction, duration, tag, 0, None, d))
    }
    fn pulse(&self, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> HalResult<()> {
        self.inner.wait_seq(|d| self.pulse_then(lease, output, level, duration, tag, 0, None, d))
    }
    /// The deadline goes to the executor: a start whose turn comes after it
    /// does not run (as over the command queue).
    fn run_pump_by(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Instant,
    ) -> HalResult<()> {
        self.inner.wait_seq(|d| self.run_pump_then(lease, pump, direction, duration, tag, 0, Some(deadline), d))
    }
    fn pulse_by(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Instant,
    ) -> HalResult<()> {
        self.inner.wait_seq(|d| self.pulse_then(lease, output, level, duration, tag, 0, Some(deadline), d))
    }
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        self.inner.wait_done(|d| self.wait_events_then(after_seq, max_wait, d))
    }
    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        self.inner.wait_seq(|d| self.stop_pumps_then(lease, 0, d))
    }
    fn read_temperatures(&self) -> HalResult<Temperatures> {
        self.inner.wait_done(|d| self.read_temperatures_then(None, d))
    }
    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        self.inner.wait_done(|d| self.measure_spectrum_then(req.clone(), None, d))
    }
}

impl<B: Backend> Inner<B> {
    /// Feeds an IR read attempt to the interlock; on a trip HEAT is safed
    /// and a pass queued. Returns the classification and the previous good
    /// value (for the glitch filter).
    pub(crate) fn feed_ir(
        self: &Arc<Self>,
        id: &DeviceId,
        raw: Option<f64>,
    ) -> (Reading, Option<f64>) {
        let now = self.now();
        let wall = self.clock.wall();
        let mut st = self.lock();
        let Some(d) = st.devices.get_mut(id) else {
            return (Reading::Failed, None);
        };
        let prev = d.interlock.last_good.map(|(v, _)| v);
        let heating = d.heating();
        let (r, tripped) =
            d.interlock
                .on_read(&self.cfg.safety, raw, now, wall, heating);
        if tripped {
            d.safe_resource(Resource::Output(Output::Heat), CompletionReason::Fault);
            self.request_pass(&mut st, id);
        }
        (r, prev)
    }

    /// Whether `slot` is quarantined now (checked by jobs when they run, not
    /// only when they were submitted).
    pub(crate) fn slot_jammed(&self, slot: Slot) -> bool {
        matches!(self.lock().slots.get(&slot), Some(crate::state::SlotKind::Jammed { .. }))
    }

    /// A write completed while the core was paused: the pause already reset
    /// the bookkeeping, so the write is not recorded, but it may have
    /// switched something on. Treated like the pause itself (docs/hal.md,
    /// "Dropped output bookkeeping needs a confirmed off"): an off is confirmed by the re-initialisation, else a power
    /// cycle follows `boot_wait` + 10 s later.
    pub(crate) fn unconfirmed_after_paused_write(&self, st: &mut State, slot: Slot) {
        let now = self.now();
        let grace = self.cfg.watchdog.boot_wait + std::time::Duration::from_secs(10);
        st.mark_unconfirmed(slot, now, grace, "write completed during the watchdog pause");
    }

    /// The safety pass (front of the queue): interlock read if due, then
    /// write every dirty resource's desired value.
    pub(crate) fn safety_pass(
        self: &Arc<Self>,
        sb: &mut Beat<B::Slot>,
        slot: Slot,
        id: &DeviceId,
    ) -> HalResult<()> {
        let due = {
            let mut st = self.lock();
            let paused = st.paused;
            let Some(d) = st.devices.get_mut(id) else {
                return Ok(());
            };
            d.pass_pending = false;
            if paused || !d.is_ready() || d.slot != Some(slot) || d.init_pending {
                return Ok(());
            }
            d.interlock
                .read_due(&self.cfg.safety, &self.tuning, self.now(), d.heating())
        };
        let r = (|| -> Result<(), OpError> {
            let mut read_err = None;
            if due {
                let raw = sb.read_temperature(TempSensor::Ir);
                self.feed_ir(id, raw.as_ref().ok().copied());
                if let Err(e) = raw {
                    if matches!(e, BackendError::BusJam { .. } | BackendError::Mux { .. }) {
                        return Err(e.into());
                    }
                    read_err = Some(e);
                }
            }
            loop {
                let mut step_idx = None;
                let next = {
                    let mut st = self.lock();
                    let Some(d) = st.devices.get_mut(id) else {
                        return Ok(());
                    };
                    if !d.is_ready() {
                        return Ok(());
                    }
                    let Some(r) = d.dirty.pop_first() else { break };
                    if let Resource::Output(o) = r {
                        step_idx = d
                            .outputs
                            .get(&o)
                            .and_then(|s| s.spinup.as_ref())
                            .filter(|sp| sp.awaiting_write)
                            .map(|sp| sp.idx);
                    }
                    let v = match r {
                        Resource::Output(o) => {
                            Ok(d.outputs.get(&o).map(|s| s.effective()).unwrap_or(0.0))
                        }
                        Resource::Pump(p) => Err(d
                            .pumps
                            .get(&p)
                            .map(|s| drive(s.dir))
                            .unwrap_or(PumpDrive::Off)),
                    };
                    (r, v)
                };
                let (res, off) = match next {
                    (Resource::Output(o), Ok(v)) => (sb.set_output(o, v), v <= 0.0),
                    (Resource::Pump(p), Err(dr)) => (sb.set_pump(p, dr), dr == PumpDrive::Off),
                    _ => unreachable!("value kind matches resource kind"),
                };
                if let Err(e) = res {
                    // Not while paused: the pause dropped the bookkeeping
                    // (the chips lose power), a re-queued write would make
                    // the jam path think HEAT is on.
                    let mut st = self.lock();
                    if !st.paused {
                        if let Some(d) = st.devices.get_mut(id) {
                            d.dirty.insert(next.0);
                            // An unconfirmed switch-off counts on its own
                            // towards the fault (`Inner::backend_failure`).
                            if off && !stops_slot_use(&e) {
                                d.off_write_failed(next.0);
                            }
                        }
                    }
                    return Err(e.into());
                }
                // A tagged action whose stop was just written ends now.
                {
                    let t = self.now();
                    if let Some(d) = self.lock().devices.get_mut(id) {
                        d.write_ok(next.0);
                        d.complete_pending(Some(next.0), t);
                    }
                }
                // A spin-up step's hold counts from the end of its write.
                if let (Some(idx), Resource::Output(o)) = (step_idx, next.0) {
                    let t = self.now();
                    if let Some(sp) = self
                        .lock()
                        .devices
                        .get_mut(id)
                        .and_then(|d| d.outputs.get_mut(&o))
                        .and_then(|s| s.spinup.as_mut())
                    {
                        if sp.awaiting_write && sp.idx == idx {
                            sp.awaiting_write = false;
                            sp.step_until = t + sp.steps[idx].1;
                        }
                    }
                    self.wake.raise();
                }
            }
            // A failed interlock read does not count towards the failure
            // counter (and is no success).
            match read_err {
                Some(e) => Err(HalError::Bus {
                    message: format!("interlock IR read failed: {e}"),
                }
                .into()),
                None => Ok(()),
            }
        })();
        let r = self.finish(id, slot, sb, r);
        if let Err(e) = &r {
            tracing::warn!(device = %id, %slot, error = %e, "safety pass failed (will retry)");
        }
        r
    }

    /// (Re)initialises the chips of `id` in `slot` (on the executor):
    /// Ready, `boot_epoch` + 1, outputs forgotten (they are off now).
    pub(crate) fn init_device(
        self: &Arc<Self>,
        sb: &mut Beat<B::Slot>,
        slot: Slot,
        id: &DeviceId,
    ) -> Result<(), OpError> {
        {
            let st = self.lock();
            match st.devices.get(id) {
                Some(d) if d.slot == Some(slot) && d.init_pending => {}
                _ => return Ok(()),
            }
        }
        match sb.init() {
            Ok(si) => {
                let wall = self.clock.wall();
                let mut st = self.lock();
                st.bus_works();
                st.confirm_off(slot);
                if let Some(d) = st.devices.get_mut(id) {
                    // The lock was not held during `init`: a scan may have
                    // moved or faulted the device meanwhile. The chips are
                    // off (confirmed above) but this init is stale: leave
                    // the state to whoever changed it.
                    if d.slot != Some(slot) || !d.init_pending {
                        tracing::warn!(device = %id, %slot, "initialisation superseded; not marking Ready");
                        return Ok(());
                    }
                    d.state = ReactorState::Ready;
                    d.boot_epoch += 1;
                    d.led_version = Some(si.led_version);
                    // `init` set every channel to 0.
                    d.reset_outputs().handled();
                    d.complete_pending(None, self.now());
                    d.consecutive_failures = 0;
                    d.last_ok = Some(wall);
                    d.init_pending = false;
                    tracing::info!(device = %id, %slot, boot_epoch = d.boot_epoch, led = ?si.led_version, "reactor initialised");
                    if si.led_version_guessed {
                        tracing::warn!(device = %id, "LED board version ambiguous; assuming V1 (legacy)");
                    }
                }
                Ok(())
            }
            Err(BackendError::BusJam { detail }) => {
                self.on_jam(slot, &detail, sb);
                Err(HalError::Bus {
                    message: format!("slot jams the bus: {detail}"),
                }
                .into())
            }
            Err(e) => {
                let reason = FaultReason::InitFailed {
                    detail: e.to_string(),
                };
                let now = self.now();
                let hazard = {
                    let mut st = self.lock();
                    if matches!(e, BackendError::Mux { .. }) {
                        st.bus_unusable_since.get_or_insert(now);
                    }
                    st.devices.get_mut(id).and_then(|d| {
                        d.init_pending = false;
                        d.fault(reason.clone(), now).hazard(now, &self.cfg.safety)
                    })
                };
                // (The scan that queued the init marked a hazardous slot
                // `unconfirmed_off` already; a successful off confirms it.)
                if !matches!(e, BackendError::Mux { .. }) {
                    let _ = self.off_or_escalate(sb, slot, hazard, "init failed");
                } else if let Some(g) = hazard {
                    self.lock().mark_unconfirmed(slot, now, g, "init failed (bus unusable)");
                }
                Err(HalError::Faulted {
                    device_id: id.clone(),
                    reason,
                }
                .into())
            }
        }
    }

    /// `HalAdmin::force_release`: the leases are dropped at once; `done`
    /// once the safety pass that safes their resources ran.
    pub(crate) fn force_release_then(self: &Arc<Self>, id: &DeviceId, prefix: Option<&str>, done: Done<u32>) {
        let r = {
            let mut st = self.lock();
            st.device_mut(id).map(|d| {
                let ids: Vec<_> = d
                    .leases
                    .iter()
                    .filter(|(_, l)| prefix.is_none_or(|p| l.holder.starts_with(p)))
                    .map(|(k, _)| *k)
                    .collect();
                for l in &ids {
                    d.drop_lease(*l);
                }
                tracing::info!(device = %id, n = ids.len(), ?prefix, "leases force-released");
                ids.len() as u32
            })
            .map(|n| (n, st.pass_slot(id)))
        };
        match r {
            Err(e) => done(Err(e)),
            Ok((n, None)) => done(Ok(n)),
            Ok((n, Some(slot))) => self.queue_pass(slot, id, Box::new(move |r| done(r.map(|()| n)))),
        }
    }

    /// Submits an all-off job for the device in `slot` (bypassing the Ready
    /// check; never for a jammed slot).
    ///
    /// `hazard`: the caller just dropped bookkeeping of a hazardous output on
    /// this slot (`Dropped::hazard`); if the all-off then fails, that must
    /// stay visible to the jam / fault paths.
    fn submit_all_off(self: &Arc<Self>, slot: Slot, hazard: Option<std::time::Duration>, done: Done<()>) {
        self.submit_slot_then(slot, "all_off", true, move |inner, sb| {
            // Quarantined meanwhile (a job ahead of this one jammed the
            // slot): do not select it again; the jam path covers it.
            if inner.slot_jammed(slot) {
                // The jam path saw only the bookkeeping left after this
                // all-off dropped it, so it may have judged the slot cold.
                // Outputs that were on are unconfirmed: escalate (docs/hal.md, "Dropped output bookkeeping needs a confirmed off").
                if let Some(g) = hazard {
                    let now = inner.now();
                    let mut st = inner.lock();
                    st.mark_unconfirmed(slot, now, g, "all-off skipped: the slot jammed meanwhile");
                    return Err(HalError::Bus {
                        message: "the slot jammed before the all-off ran; outputs may be on (power cycle scheduled unless an off succeeds)".into(),
                    });
                }
                return Ok(());
            }
            let r = sb.all_off();
            let e = match r {
                Ok(()) => {
                    inner.lock().confirm_off(slot);
                    return Ok(());
                }
                Err(e) => e,
            };
            let jam = matches!(e, BackendError::BusJam { .. });
            // Hardware state unknown: let the safety pass retry. (Not for a
            // jam with nothing hazardous on: the slot is quarantined and the
            // pump/heat "may be on" escalation would be spurious.)
            if !jam || hazard.is_some() {
                let mut st = inner.lock();
                if let Some(id) = st.slots.get(&slot).and_then(|k| k.device()).cloned() {
                    if let Some(d) = st.devices.get_mut(&id) {
                        d.dirty.extend(Resource::all());
                    }
                }
            }
            // First to see the jam: quarantine, emergency off.
            if let BackendError::BusJam { detail } = &e {
                inner.on_jam(slot, detail, sb);
            }
            Err(HalError::Bus {
                message: e.to_string(),
            })
        }, done)
    }

    /// `HalAdmin::all_off`: leases and bookkeeping dropped at once, `done`
    /// once the all-off job ran.
    pub(crate) fn all_off_device_then(self: &Arc<Self>, id: &DeviceId, done: Done<()>) {
        let slot = (|| {
            let mut st = self.lock();
            let d = st.device_mut(id)?;
            d.leases.clear();
            // A failed all-off below marks everything dirty again (the
            // safety pass retries, and a later fault sees the hazard); a
            // paused or jammed slot is covered by its own path.
            let hazard = d.reset_outputs().hazard(self.now(), &self.cfg.safety);
            let slot = d.slot;
            match slot {
                // While paused no bus traffic is allowed (the reactors are
                // being powered down and re-initialised): nothing can be
                // written, so do not claim success (docs/hal.md, "Pause while
                // unpowered": device operations fail with `Unavailable` meanwhile). The
                // bookkeeping is gone; the pause marked any hazard for a
                // confirmed off or a power cycle.
                _ if st.paused => Err(crate::paused_error()),
                Some(s)
                    if !matches!(
                        st.slots.get(&s),
                        Some(crate::state::SlotKind::Jammed { .. })
                    ) =>
                {
                    Ok(Some((s, hazard)))
                }
                _ => Ok(None),
            }
        })();
        let slot = match slot {
            Err(e) => return done(Err(e)),
            Ok(s) => s,
        };
        // Once the all-off was applied (or could not be; nothing more can be
        // done for the actions it dropped).
        let me = self.clone();
        let id2 = id.clone();
        let finish: Done<()> = Box::new(move |r| {
            let t = me.now();
            if let Ok(d) = me.lock().device_mut(&id2) {
                d.complete_pending(None, t);
            }
            done(r)
        });
        match slot {
            None => finish(Ok(())),
            Some((s, hazard)) => self.submit_all_off(s, hazard, finish),
        }
    }

    /// `HalAdmin::all_off_everywhere`: one all-off job per slot, joined; the
    /// last to finish answers.
    pub(crate) fn all_off_everywhere_then(self: &Arc<Self>, done: Done<()>) {
        let jobs = {
            let mut st = self.lock();
            let now = self.now();
            let mut hazards: std::collections::BTreeMap<Slot, std::time::Duration> = Default::default();
            for d in st.devices.values_mut() {
                d.leases.clear();
                // As in `all_off_device`.
                let hz = d.reset_outputs().hazard(now, &self.cfg.safety);
                if let (Some(s), Some(g)) = (d.slot, hz) {
                    let e = hazards.entry(s).or_insert(g);
                    *e = (*e).max(g);
                }
            }
            let paused = st.paused;
            let slots: Vec<Slot> = st
                .slots
                .iter()
                .filter(|(_, k)| {
                    // While paused the reactors are (being) powered down.
                    !paused
                        && !matches!(
                            k,
                            crate::state::SlotKind::Empty | crate::state::SlotKind::Jammed { .. }
                        )
                })
                .map(|(s, _)| *s)
                .collect();
            let jobs: Vec<_> = slots.into_iter().map(|s| (s, hazards.get(&s).copied())).collect();
            (jobs, paused)
        };
        let (jobs, paused) = jobs;
        let me = self.clone();
        let parts = Join::parts(jobs.len(), Box::new(move |r: HalResult<()>| {
            let t = me.now();
            for d in me.lock().devices.values_mut() {
                d.complete_pending(None, t);
            }
            // While paused nothing can be written: no claim of success.
            done(if paused { Err(crate::paused_error()) } else { r })
        }));
        for ((s, hazard), part) in jobs.into_iter().zip(parts) {
            self.submit_all_off(s, hazard, part);
        }
    }

    pub(crate) fn reset_fault(self: &Arc<Self>, id: &DeviceId) -> HalResult<ReactorInfo> {
        let force: Vec<Slot> = {
            let st = self.lock();
            let d = st.device(id)?;
            if d.is_ready() {
                return Ok(d.info(self.now()));
            }
            // A jammed slot of this device is re-probed now.
            st.slots
                .iter()
                .filter(|(_, k)| matches!(k, crate::state::SlotKind::Jammed { device: Some(x), .. } if x == id))
                .map(|(s, _)| *s)
                .collect()
        };
        self.run_scan(
            scan::ScanReq {
                force_probe: force,
                ..scan::ScanReq::all()
            },
            false,
        )?;
        let st = self.lock();
        let d = st.device(id)?;
        match d.not_ready_error() {
            None => Ok(d.info(self.now())),
            Some(e) => Err(e),
        }
    }

    /// `HalAdmin::reset_heater_lock`: an IR read on the executor.
    pub(crate) fn reset_heater_lock_then(self: &Arc<Self>, id: &DeviceId, deadline: Deadline, done: Done<()>) {
        let locked = self.lock().device(id).map(|d| d.interlock.is_locked());
        match locked {
            Err(e) => return done(Err(e)),
            Ok(false) => return done(Ok(())),
            Ok(true) => {}
        }
        let id2 = id.clone();
        self.device_op_then(deadline, id, "reset_heater_lock", None, move |inner, sb, _slot| {
            let raw = sb.read_temperature(TempSensor::Ir);
            let (r, _) = inner.feed_ir(&id2, raw.as_ref().ok().copied());
            let mut st = inner.lock();
            let d = st.device_mut(&id2)?;
            d.interlock.admin_reset(&inner.cfg.safety, &r)?;
            Ok(())
        }, crate::plain(done))
    }

    /// `HalAdmin::fault_inject` (on `hal-maint`): at most
    /// [`MAX_ACTIVE_FAULTS`] at a time.
    pub(crate) fn fault_inject_now(&self, spec: chibio_api::fault::FaultSpec) -> HalResult<chibio_api::fault::FaultId> {
        spec.validate().map_err(HalError::invalid)?;
        if self.backend.fault_list().map_err(crate::sim_admin_error)?.len() >= MAX_ACTIVE_FAULTS {
            return Err(HalError::invalid(format!("at most {MAX_ACTIVE_FAULTS} active faults")));
        }
        self.backend.fault_inject(spec).map_err(crate::sim_admin_error)
    }
}
