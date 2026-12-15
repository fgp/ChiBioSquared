//! Reactor operations: the [`Reactor`] handle, the safety pass, chip
//! initialisation and the admin operations.

use std::sync::Arc;
use std::time::Duration;

use chibio_api::backend::{
    Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor,
};
use chibio_api::hal::{
    ActionEvents, ActionTag, BandReading, CompletionReason, FaultReason, HalError, HalResult,
    LeaseGrant, OutputLevel, Reactor, ReactorInfo, ReactorState, Spectrum, SpectrumRequest,
    Temperatures, TimedAction,
};
use chibio_api::safety::stir_spinup;
use chibio_api::{DeviceId, Direction, LeaseId, Output, PumpId, Resource, Slot};

use crate::executor::Beat;
use crate::interlock::Reading;
use crate::state::{Lease, OutState, PulseState, Spinup, State, Tagged, drive};
use crate::{Inner, OpError, envelope, scan};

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

impl<B: Backend> Reactor for ReactorHandle<B> {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }

    fn info(&self) -> HalResult<ReactorInfo> {
        let now = self.inner.now();
        Ok(self.inner.lock().device(&self.id)?.info(now))
    }

    fn acquire(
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

    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        let i = &self.inner;
        i.check_running()?;
        envelope::lease_duration(&i.cfg.safety, duration)?;
        {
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
        }
        // Power-loss check: re-initialise if the chips were reset.
        let id = self.id.clone();
        let boot_epoch = i.device_op(&self.id, "renew", move |inner, sb, slot| {
            if sb.power_lost()? {
                tracing::warn!(device = %id, %slot, "power loss detected: re-initialising");
                inner.lock().device_mut(&id)?.init_pending = true;
                inner.init_device(sb, slot, &id)?;
            }
            Ok(inner.lock().device(&id)?.boot_epoch)
        })?;
        Ok(LeaseGrant {
            lease,
            duration,
            boot_epoch,
        })
    }

    fn release(&self, lease: LeaseId) -> HalResult<()> {
        let i = &self.inner;
        i.check_running()?;
        let now = i.now();
        let pass = {
            let mut st = i.lock();
            let d = st.device_mut(&self.id)?;
            let live = d.live_lease(lease, now).is_ok();
            if !d.drop_lease(lease) {
                return Err(HalError::LeaseExpired { lease });
            }
            let p = i.pass_now(&mut st, &self.id);
            if !live {
                return Err(HalError::LeaseExpired { lease });
            }
            p
        };
        match pass {
            Some(p) => i.wait(&p),
            None => Ok(()),
        }
    }

    fn set_outputs(
        &self,
        lease: LeaseId,
        levels: &[OutputLevel],
        ttl: Option<Duration>,
    ) -> HalResult<()> {
        let i = &self.inner;
        envelope::set_outputs(&i.cfg.safety, levels, ttl)?;
        let levels = levels.to_vec();
        let id = self.id.clone();
        i.device_op(&self.id, "set_outputs", move |inner, sb, slot| {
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
                for mut p in plan.into_iter().take(applied) {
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
                        d.complete_pending(Some(Resource::Output(p.output)), t);
                    }
                }
                if err.is_some() {
                    d.dirty.insert(Resource::Output(levels[applied].output));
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
        })
    }

    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        let i = &self.inner;
        envelope::pump_duration(&i.cfg.safety, duration)?;
        let id = self.id.clone();
        i.device_op(&self.id, "run_pump", move |inner, sb, slot| {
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
            if r.is_ok() && d.is_ready() && !paused && d.live_lease(lease, now).is_ok() {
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
        })
    }

    fn pulse(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        let i = &self.inner;
        envelope::pulse(&i.cfg.safety, output, level, duration)?;
        let id = self.id.clone();
        i.device_op(&self.id, "pulse", move |inner, sb, slot| {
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
        })
    }

    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        let i = &self.inner;
        envelope::event_wait(max_wait)?;
        i.check_running()?;
        let deadline = i.now() + max_wait;
        // Registered before the first check: a completion in between raises
        // the signal, so none is missed.
        let sig = i.hub.register();
        let r = (|| loop {
            sig.take();
            {
                let now = i.now();
                let st = i.lock();
                let d = st.device(&self.id)?;
                let (events, truncated) = d.events_after(after_seq, now);
                if !events.is_empty() {
                    return Ok(ActionEvents {
                        instance_id: i.hub.instance_id,
                        events,
                        truncated,
                    });
                }
                if st.shutting_down {
                    return Err(HalError::Unavailable {
                        message: "HAL is shutting down".into(),
                    });
                }
                if now >= deadline {
                    return Ok(ActionEvents {
                        instance_id: i.hub.instance_id,
                        events,
                        truncated: false,
                    });
                }
            }
            i.clock.wait_until(Some(deadline), Some(&sig));
        })();
        i.hub.unregister(&sig);
        r
    }

    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        let id = self.id.clone();
        // A safety operation: never abandoned for a request deadline.
        self.inner
            .device_op_safety(&self.id, "stop_pumps", move |inner, sb, _slot| {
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
                        d.complete_pending(Some(Resource::Pump(p)), inner.now());
                    }
                    if let Err(e) = r {
                        d.dirty.insert(Resource::Pump(p));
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
            })
    }

    fn read_temperatures(&self) -> HalResult<Temperatures> {
        let id = self.id.clone();
        self.inner
            .device_op(&self.id, "read_temperatures", move |inner, sb, _slot| {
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
            })
    }

    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        envelope::spectrum(req)?;
        let req = req.clone();
        let id = self.id.clone();
        self.inner.device_op(&self.id, "measure_spectrum", move |inner, sb, slot| {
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
        })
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
                let res = match next {
                    (Resource::Output(o), Ok(v)) => sb.set_output(o, v),
                    (Resource::Pump(p), Err(dr)) => sb.set_pump(p, dr),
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
                        }
                    }
                    return Err(e.into());
                }
                // A tagged action whose stop was just written ends now.
                {
                    let t = self.now();
                    if let Some(d) = self.lock().devices.get_mut(id) {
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

    pub(crate) fn force_release(
        self: &Arc<Self>,
        id: &DeviceId,
        prefix: Option<&str>,
    ) -> HalResult<u32> {
        let pass = {
            let mut st = self.lock();
            let d = st.device_mut(id)?;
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
            (ids.len() as u32, self.pass_now(&mut st, id))
        };
        if let Some(p) = pass.1 {
            self.wait(&p)?;
        }
        Ok(pass.0)
    }

    /// Submits an all-off job for the device in `slot` (bypassing the Ready
    /// check; never for a jammed slot).
    ///
    /// `hazard`: the caller just dropped bookkeeping of a hazardous output on
    /// this slot (`Dropped::hazard`); if the all-off then fails, that must
    /// stay visible to the jam / fault paths.
    fn submit_all_off(
        self: &Arc<Self>,
        slot: Slot,
        hazard: Option<std::time::Duration>,
    ) -> std::sync::Arc<crate::oneshot::OneShot<HalResult<()>>> {
        self.submit_slot(slot, "all_off", true, move |inner, sb| {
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
        })
    }

    pub(crate) fn all_off_device(self: &Arc<Self>, id: &DeviceId) -> HalResult<()> {
        let job = {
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
                _ if st.paused => return Err(crate::paused_error()),
                Some(s)
                    if !matches!(
                        st.slots.get(&s),
                        Some(crate::state::SlotKind::Jammed { .. })
                    ) =>
                {
                    Some(self.submit_all_off(s, hazard))
                }
                _ => None,
            }
        };
        let r = match job {
            Some(j) => self.wait(&j),
            None => Ok(()),
        };
        // The all-off was applied (or could not be; nothing more can be done
        // for the actions it dropped).
        let t = self.now();
        if let Ok(d) = self.lock().device_mut(id) {
            d.complete_pending(None, t);
        }
        r
    }

    pub(crate) fn all_off_everywhere(self: &Arc<Self>) -> HalResult<()> {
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
            let jobs: Vec<_> = slots
                .into_iter()
                .map(|s| self.submit_all_off(s, hazards.get(&s).copied()))
                .collect();
            (jobs, paused)
        };
        // While paused nothing can be written: no claim of success.
        let (jobs, paused) = jobs;
        let mut first = if paused { Err(crate::paused_error()) } else { Ok(()) };
        for j in jobs {
            if let Err(e) = self.wait(&j) {
                if first.is_ok() {
                    first = Err(e);
                }
            }
        }
        let t = self.now();
        for d in self.lock().devices.values_mut() {
            d.complete_pending(None, t);
        }
        first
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

    pub(crate) fn reset_heater_lock(self: &Arc<Self>, id: &DeviceId) -> HalResult<()> {
        {
            let st = self.lock();
            let d = st.device(id)?;
            if !d.interlock.is_locked() {
                return Ok(());
            }
        }
        let id2 = id.clone();
        self.device_op(id, "reset_heater_lock", move |inner, sb, _slot| {
            let raw = sb.read_temperature(TempSensor::Ir);
            let (r, _) = inner.feed_ir(&id2, raw.as_ref().ok().copied());
            let mut st = inner.lock();
            let d = st.device_mut(&id2)?;
            d.interlock.admin_reset(&inner.cfg.safety, &r)?;
            Ok(())
        })
    }
}
