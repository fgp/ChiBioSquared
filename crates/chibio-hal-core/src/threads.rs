//! The safety, maintenance and watchdog threads.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use chibio_api::backend::{Backend, BackendError};
use chibio_api::hal::{BusState, CompletionReason};
use chibio_api::{Output, PumpId, Resource, Slot};
use chibio_clock::{MonoTime, WaitOutcome};

use crate::{Inner, LAST_OFF_LEAD, POWER_DROP_AFTER, SAFETY_STALL};
use crate::scan::ScanReq;
use crate::state::{SlotKind, State};

impl<B: Backend> Inner<B> {
    /// Sleeps until `t` or the stop signal; `false` if stopping.
    fn sleep_until(&self, t: MonoTime) -> bool {
        self.clock.wait_until(Some(t), Some(&self.stop)) == WaitOutcome::DeadlineReached
    }

    // -----------------------------------------------------------------
    // Safety thread (never touches the bus)
    // -----------------------------------------------------------------

    pub(crate) fn safety_loop(self: Arc<Self>) {
        let mut next = self.now();
        loop {
            next = next + self.cfg.safety_tick;
            let now = self.now();
            if next < now {
                next = now; // fell behind (e.g. suspended): don't burst
            }
            // Until the next tick, fire pump / spin-up deadlines as they
            // fall due (the tick itself is only the backstop for them).
            loop {
                // The heartbeat the watchdog thread checks.
                self.safety_beat.fetch_add(1, Ordering::Relaxed);
                // Clear before computing the deadline: a wake raised after
                // this point is seen by the wait below.
                self.wake.take();
                // The wake just taken may have been the shutdown's: it
                // raises `stop` before `wake`, so check it here.
                if self.stop.is_raised() {
                    return;
                }
                let target = self.next_timer().map_or(next, |t| t.min(next));
                if target > self.now()
                    && {
                                        self.clock.wait_until(Some(target), Some(&self.wake)) == WaitOutcome::Signalled
                    }
                {
                    if self.stop.is_raised() {
                        return;
                    }
                    continue; // new deadline recorded: recompute
                }
                if self.stop.is_raised() {
                    return;
                }
                if self.now() >= next {
                    break;
                }
                self.timer_tick();
                // A deadline that is still due (nothing could consume it)
                // must not spin: retry in 1 ms.
                if self.next_timer().is_some_and(|t| t <= self.now())
                    && !self.sleep_until(self.now() + Duration::from_millis(1))
                {
                    return;
                }
            }
            self.safety_tick();
        }
    }

    /// The earliest pump end, pulse end or spin-up step over all devices,
    /// or `wait_events` deadline.
    fn next_timer(&self) -> Option<MonoTime> {
        let polls = self.hub.next_deadline();
        let st = self.lock();
        let t = st.devices
            .values()
            .flat_map(|d| {
                let pumps = d.pumps.values().map(|p| p.until);
                let pulses = d.outputs.values().filter_map(|s| s.pulse.as_ref().map(|p| p.until));
                let spin = d
                    .outputs
                    .get(&Output::Stir)
                    .and_then(|s| s.spinup.as_ref())
                    .filter(|sp| !sp.awaiting_write)
                    .map(|sp| sp.step_until);
                pumps.chain(pulses).chain(spin)
            })
            .min();
        t.into_iter().chain(polls).min()
    }

    /// Fires the pump / spin-up deadlines that are due and queues the safety
    /// passes that write them (at the front of the slot's executor).
    /// Allocates nothing unless something is due (design.md 11.6).
    pub(crate) fn timer_tick(self: &Arc<Self>) {
        let now = self.now();
        // Long polls whose `max_wait` ran out are answered empty.
        self.hub.expire(now);
        let mut st = self.lock();
        let paused = st.paused;
        for d in st.devices.values_mut() {
            fire_timers(d, now);
            if !d.is_ready() {
                d.dirty.clear();
                d.complete_pending(None, now);
                continue;
            }
            if !d.dirty.is_empty() {
                self.request_pass_for(paused, d);
            }
        }
    }

    /// One safety tick: lease expiry, TTLs, pump stops, spin-up steps, the
    /// over-temperature reads; queues safety passes for devices that need one.
    /// Allocates nothing unless something is due (design.md 11.6; the
    /// collects below are empty then).
    pub(crate) fn safety_tick(self: &Arc<Self>) {
        let now = self.now();
        let cfg = &self.cfg.safety;
        self.hub.expire(now);
        let mut st = self.lock();
        let paused = st.paused;
        for d in st.devices.values_mut() {
            let expired: Vec<_> = d
                .leases
                .iter()
                .filter(|(_, l)| l.expires <= now)
                .map(|(k, _)| *k)
                .collect();
            for l in expired {
                tracing::info!(device = %d.id, lease = %l, "lease expired: resources safed");
                d.drop_lease(l);
            }
            let ttl_out: Vec<Output> = d
                .outputs
                .iter()
                .filter(|(_, s)| s.ttl.is_some_and(|t| t <= now))
                .map(|(o, _)| *o)
                .collect();
            for o in ttl_out {
                tracing::debug!(device = %d.id, output = %o, "TTL expired");
                d.safe_resource(Resource::Output(o), CompletionReason::Completed);
            }
            fire_timers(d, now);
            if !d.is_ready() {
                d.dirty.clear();
                d.complete_pending(None, now);
                continue;
            }
            let due = d.interlock.read_due(cfg, &self.tuning, now, d.heating());
            if due || !d.dirty.is_empty() {
                self.request_pass_for(paused, d);
            }
        }
        self.last_offs(&mut st, now);
    }

    /// Makes one last all-off on every slot whose power cycle is
    /// [`LAST_OFF_LEAD`] away: the reactor may be reachable again by now, and
    /// an off spares the other reactors the power cycle. It does not delay
    /// the power cycle. Not on a jammed slot (selecting it jams the bus).
    fn last_offs(self: &Arc<Self>, st: &mut State, now: MonoTime) {
        if st.paused {
            return;
        }
        let State { slots, unconfirmed_off, .. } = st;
        for (slot, u) in unconfirmed_off {
            let slot = *slot;
            if u.last_off_made
                || now >= u.deadline
                || now + LAST_OFF_LEAD < u.deadline
                || matches!(slots.get(&slot), Some(SlotKind::Jammed { .. }))
            {
                continue;
            }
            u.last_off_made = true;
            drop(self.submit_slot(slot, "last_off", true, move |inner, sb| {
                {
                    // Something may have happened while the job was queued,
                    // e.g. the reactor was initialised and is in use again.
                    let st = inner.lock();
                    if st.paused
                        || !st.unconfirmed_off.contains_key(&slot)
                        || matches!(st.slots.get(&slot), Some(SlotKind::Jammed { .. }))
                    {
                        return Ok(());
                    }
                }
                if let Err(BackendError::BusJam { detail }) =
                    inner.off_or_escalate(sb, slot, None, "last attempt before the power cycle")
                {
                    inner.on_jam(slot, &detail, sb);
                }
                Ok(())
            }));
        }
    }

    // -----------------------------------------------------------------
    // Maintenance thread (bus recovery, re-probes, auto-scan, re-init)
    // -----------------------------------------------------------------

    pub(crate) fn maintenance_loop(self: Arc<Self>) {
        self.maintenance(); // returns when stopping
        self.close_maint_queue();
    }

    /// The maintenance loop: what is queued for `hal-maint` (requested
    /// scans, re-probes, fault injection) as it comes, the periodic work
    /// every `safety_tick`.
    fn maintenance(self: &Arc<Self>) {
        let mut last_recover: Option<MonoTime> = None;
        let mut reinit_at: Option<MonoTime> = None;
        let mut next_auto = self.cfg.auto_scan.map(|d| self.now() + d);
        let mut next_tick = self.now() + self.cfg.safety_tick;
        loop {
            // Lowered before the queue is read: a request queued after
            // this is seen by the wait below.
            self.maint_wake.take();
            if self.stop.is_raised() {
                return;
            }
            self.run_maint_queue();
            if self.now() < next_tick {
                        self.clock.wait_until(Some(next_tick), Some(&self.maint_wake));
                continue;
            }
            next_tick = self.now() + self.cfg.safety_tick;
            let now = self.now();

            // Bus recovery: at most once per `bus_recover_interval` while the
            // bus is unusable. Not while the power is off or only just back.
            let bh = self.backend.bus_health();
            let unusable = {
                let mut st = self.lock();
                if bh.unusable_for.is_some() || bh.state == BusState::Fault {
                    st.bus_unusable_since.get_or_insert(now);
                }
                st.bus_unusable_since.is_some()
                    && !st.watchdog_stopped
                    && reinit_at.is_none_or(|t| t <= now)
            };
            if unusable && last_recover.is_none_or(|t| now - t >= self.opts.bus_recover_interval) {
                last_recover = Some(now);
                match self.backend.recover_bus() {
                    Ok(()) => {
                        tracing::info!("bus recovered");
                        self.lock().bus_works();
                    }
                    Err(e) => tracing::warn!(error = %e, "bus recovery failed"),
                }
            }

            // Controlled power cycle (docs/hal.md, "Jammed slot").
            self.powercycle_tick(now);

            // After the watchdog was stopped, every reactor lost power: once
            // healthy again, wait for the boot delay and re-initialise all.
            {
                let mut st = self.lock();
                if st.watchdog_stopped
                    && self
                        .watchdog
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .kicking
                {
                    st.watchdog_stopped = false;
                    reinit_at = Some(now + self.cfg.watchdog.boot_wait);
                } else if st.watchdog_stopped {
                    // The watchdog stopped again before the boot delay ran
                    // out: the reactors are unpowered; a scan now would
                    // probe them and report spurious Absent/Jammed states.
                    reinit_at = None;
                }
            }
            // Only once the bus works again.
            if reinit_at.is_some_and(|t| t <= now) && self.lock().bus_unusable_since.is_none() {
                reinit_at = None;
                tracing::info!("watchdog resumed: re-initialising all reactors");
                // Every reactor was unpowered, so the quarantined slots get
                // their probe now too (a still-jammed slot costs one select
                // and goes back into quarantine).
                let force_probe: Vec<Slot> = self
                    .lock()
                    .slots
                    .iter()
                    .filter(|(_, k)| matches!(k, SlotKind::Jammed { .. }))
                    .map(|(s, _)| *s)
                    .collect();
                let req = ScanReq {
                    force_reinit: true,
                    ignore_pause: true,
                    force_probe,
                    ..ScanReq::all()
                };
                if let Err(e) = self.run_scan(req, false) {
                    tracing::warn!(error = %e, "re-initialisation scan failed");
                }
                let mut st = self.lock();
                // Only if the watchdog did not stop again meanwhile.
                if !st.watchdog_stopped {
                    st.paused = false;
                }
            }
            if self.lock().paused {
                continue;
            }

            // Backed-off re-probes of quarantined slots: the only place a
            // jammed slot is selected.
            let due: Vec<Slot> = self
                .lock()
                .slots
                .iter()
                .filter(|(_, k)| {
                    matches!(k, SlotKind::Jammed { next_probe, .. } if *next_probe <= now)
                })
                .map(|(s, _)| *s)
                .collect();
            for s in due {
                tracing::info!(slot = %s, "re-probing quarantined slot");
                let req = ScanReq {
                    only: Some(vec![s]),
                    force_probe: vec![s],
                    ..ScanReq::all()
                };
                if let Err(e) = self.run_scan(req, false) {
                    tracing::warn!(slot = %s, error = %e, "re-probe failed");
                }
            }

            if let (Some(t), Some(period)) = (next_auto, self.cfg.auto_scan) {
                if t <= now {
                    next_auto = Some(now + period);
                    if let Err(e) = self.run_scan(ScanReq::all(), true) {
                        tracing::warn!(error = %e, "automatic scan failed");
                    }
                }
            }
        }
    }

    /// Starts a due controlled power cycle: holds the watchdog off for
    /// `safety.powercycle_off_s` (via [`gate`](Self::gate)); the watchdog
    /// thread then pauses traffic, and the maintenance loop re-initialises
    /// everything after it resumed. Covers every slot without a confirmed off.
    fn powercycle_tick(self: &Arc<Self>, now: MonoTime) {
        let mut st = self.lock();
        if st.powercycle_until.is_some_and(|u| u <= now) {
            st.powercycle_until = None;
            tracing::warn!("controlled power cycle: watchdog resumes");
        }
        let hot: Vec<Slot> = st
            .unconfirmed_off
            .iter()
            .filter(|(_, u)| u.deadline <= now)
            .map(|(s, _)| *s)
            .collect();
        if hot.is_empty() || st.powercycle_until.is_some() {
            return;
        }
        // The watchdog has been stopped for the off time already (the reactors
        // are unpowered since): that is the power cycle.
        if st
            .wd_stopped_at
            .is_some_and(|t| now - t >= self.cfg.safety.powercycle_off_s)
        {
            tracing::warn!(?hot, "controlled power cycle not needed: the watchdog has been stopped long enough (power is off)");
            st.power_was_cycled();
            return;
        }
        if !self.cfg.watchdog.enabled {
            tracing::error!(
                ?hot,
                "a reactor may still be heating, but the watchdog is disabled: cannot power-cycle"
            );
            for s in &hot {
                st.unconfirmed_off.remove(s);
            }
            return;
        }
        let off = self.cfg.safety.powercycle_off_s;
        st.powercycle_until = Some(now + off);
        // Every output is off once the power is gone.
        st.unconfirmed_off.clear();
        tracing::error!(
            ?hot,
            off_s = off.as_secs_f64(),
            "CONTROLLED POWER CYCLE of all reactors: a reactor may still be heating and could not be switched off"
        );
    }

    // -----------------------------------------------------------------
    // Watchdog thread
    // -----------------------------------------------------------------

    /// Holds the pin low for `off` (the power cycle at start-up), then
    /// toggles it while the gate allows.
    pub(crate) fn watchdog_loop(self: Arc<Self>, off: Duration) {
        let wd = &self.cfg.watchdog;
        let mut pin_error = false;
        let mut set_pin = |high: bool| match self.backend.set_watchdog_pin(high) {
            Ok(()) => pin_error = false,
            Err(e) => {
                if !pin_error {
                    tracing::error!(error = %e, "cannot drive the watchdog pin");
                }
                pin_error = true;
            }
        };
        set_pin(false);
        if !self.sleep_until(self.now() + off) {
            return;
        }
        let mut beat = SafetyBeat::default();
        loop {
            let now = self.now();
            if let Some(stalled) = beat.check(self.safety_beat.load(Ordering::Relaxed), now) {
                let limit = SAFETY_STALL + self.cfg.safety_tick;
                if stalled > limit && !self.stop.is_raised() {
                    // Like a panic in hal-safety: the HAL's panic hook
                    // logs without blocking and aborts; the supervisor
                    // respawns the HAL, which power-cycles at its start.
                    set_pin(false);
                    {
                        let mut w = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
                        w.kicking = false;
                        w.stopped_reason = Some("hal-safety stalled".into());
                    }
                    panic!(
                        "hal-safety has not run for {:.1} s (limit {:.1} s): aborting the HAL",
                        stalled.as_secs_f64(),
                        limit.as_secs_f64()
                    );
                }
            }
            self.bus_fault_tick(now);
            match self.gate(now) {
                Ok(()) => {
                    {
                        let mut st = self.lock();
                        // A gap beyond the drop-out time (process stopped,
                        // thread starved) cut the reactors' power: handled
                        // like a watchdog stop.
                        let gap = st.last_toggle.map(|t| now - t).filter(|g| *g > POWER_DROP_AFTER);
                        if let Some(g) = gap {
                            if !st.paused {
                                tracing::error!(gap_s = g.as_secs_f64(),
                                    "watchdog was not toggled for longer than the drop-out time: reactors lost power");
                                st.watchdog_stopped = true;
                                st.pause(now, &self.cfg.safety, wd.boot_wait + Duration::from_secs(10));
                            }
                        }
                        // The power was off for the off time: that is a power cycle.
                        let off_for = gap.or_else(|| st.wd_stopped_at.map(|t| now - t));
                        if off_for.is_some_and(|d| d >= self.cfg.safety.powercycle_off_s) {
                            st.power_was_cycled();
                        }
                        st.wd_stopped_at = None;
                        st.last_toggle = Some(now);
                    }
                    {
                        let mut w = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
                        if !w.kicking {
                            tracing::info!("watchdog toggling");
                        }
                        w.kicking = true;
                        w.stopped_reason = None;
                    }
                    set_pin(true);
                    if !self.sleep_until(self.now() + wd.high) {
                        break;
                    }
                    set_pin(false);
                    self.watchdog
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .kicks += 1;
                    if !self.sleep_until(self.now() + wd.low) {
                        break;
                    }
                }
                Err(reason) => {
                    {
                        let mut w = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
                        if w.kicking || w.stopped_reason.is_none() {
                            tracing::error!(%reason, "HAL unhealthy: watchdog stopped (reactors lose power)");
                        }
                        w.kicking = false;
                        w.stopped_reason = Some(reason);
                    }
                    {
                        let mut st = self.lock();
                        st.watchdog_stopped = true;
                        st.last_toggle = None;
                        st.wd_stopped_at.get_or_insert(now);
                        // Re-initialisation follows `boot_wait` after the
                        // watchdog resumes; give it time before escalating.
                        st.pause(now, &self.cfg.safety, wd.boot_wait + Duration::from_secs(10));
                    }
                    if !self.sleep_until(self.now() + wd.high + wd.low) {
                        break;
                    }
                }
            }
        }
        set_pin(false);
        let mut w = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
        w.kicking = false;
        w.stopped_reason = Some("HAL shut down".into());
    }
}

/// The watchdog thread's view of `hal-safety`'s heartbeat: how long the
/// beat has not moved, counted in the watchdog thread's own rounds. A
/// round that came later than [`POWER_DROP_AFTER`] (the whole process was
/// stopped, e.g. suspended) doesn't count: it says nothing about
/// `hal-safety` alone.
#[derive(Default)]
struct SafetyBeat {
    last: u64,
    prev_check: Option<MonoTime>,
    stalled: Duration,
}

impl SafetyBeat {
    /// Feeds the beat seen at `now`; how long it has not moved, `None`
    /// before `hal-safety` started (beat 0).
    fn check(&mut self, beat: u64, now: MonoTime) -> Option<Duration> {
        if beat == 0 {
            return None;
        }
        if beat != self.last {
            self.last = beat;
            self.stalled = Duration::ZERO;
        } else if let Some(p) = self.prev_check {
            let d = now - p;
            if d <= POWER_DROP_AFTER {
                self.stalled += d;
            }
        }
        self.prev_check = Some(now);
        Some(self.stalled)
    }
}

/// Pump runs and pulses that ended and spin-up steps that are due at `now`: the pump is
/// safed (dirty), the spin-up advances by one step (dirty); the hold of that
/// step is timed from the end of its write, so no step is skipped.
fn fire_timers(d: &mut crate::state::Device, now: MonoTime) {
    let done: Vec<PumpId> = d
        .pumps
        .iter()
        .filter(|(_, p)| p.until <= now)
        .map(|(p, _)| *p)
        .collect();
    for p in done {
        tracing::debug!(device = %d.id, pump = %p, "pump run ended: stopping");
        d.safe_resource(Resource::Pump(p), CompletionReason::Completed);
    }
    let pulses_done: Vec<Output> = d
        .outputs
        .iter()
        .filter(|(_, s)| s.pulse.as_ref().is_some_and(|p| p.until <= now))
        .map(|(o, _)| *o)
        .collect();
    for o in pulses_done {
        tracing::debug!(device = %d.id, output = %o, "pulse ended: switching off");
        d.safe_resource(Resource::Output(o), CompletionReason::Completed);
    }
    let mut advanced = false;
    if let Some(s) = d.outputs.get_mut(&Output::Stir) {
        if let Some(sp) = &mut s.spinup {
            // One step per firing; the pass that writes it starts the next
            // hold (see `safety_pass`), so no level is ever skipped.
            if !sp.awaiting_write && sp.step_until <= now {
                advanced = true;
                sp.idx += 1;
                if sp.idx < sp.steps.len() {
                    sp.awaiting_write = true;
                } else {
                    s.spinup = None;
                }
            }
        }
    }
    if advanced {
        d.dirty.insert(Resource::Output(Output::Stir));
    }
}
