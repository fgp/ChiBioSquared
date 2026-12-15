//! The simulator's fault engine behind `Backend::fault_inject` & co
//! (docs/FAULT-TEST-PLAN.md §4.1): installed [`api::FaultSpec`]s with
//! schedules, evaluated lazily on the simulator's clock.
//!
//! **Model.** Every installed fault is an [`Entry`] with its own little state
//! machine. Whenever the simulator is touched (every lock of the world, see
//! `SimBackend::w`), [`World::tick`] advances all entries to the clock's
//! current time:
//!
//! * *State faults* (jam, sensor/spectrum modes, unpowered, unplugged, power
//!   cycle, bus unusable, unreadable ID, ambiguous LED version) switch on at
//!   the start of every `on` phase of their schedule (after a probability
//!   draw; a switch-on is one *hit*) and off at its end. The switch-ons and
//!   switch-offs are processed in time order, and the reactor physics is
//!   brought up to the exact time of each (so an unpowered heater stops
//!   heating when the fault starts, not at the next call). Their effect on
//!   the operations is computed from the active ones on every operation
//!   ([`World::fx`]), so several faults of the same kind compose.
//! * *Operation faults* (fail, applied-but-failed, slow, hang) are consulted
//!   by every matching operation while their window is `on`; each hit costs a
//!   probability draw and counts towards `count`.
//!
//! **Randomness** (probabilities, garbage and noise values of injected
//! faults) comes from streams separate from the physics noise, so installing
//! a fault never changes the physics of a seed. **Targets**: `Bus` covers
//! every slot, `Slot` stays with the connector, `Device` is resolved to the
//! physical reactor at installation and follows it when it is moved.
//!
//! Combination rules when several faults are active at once: slot-level
//! operation faults are tried in installation order (the first `Fail` that
//! hits ends the operation; hangs and delays add up). A thermometer reading:
//! `Fail` beats the replacing modes (`Stuck`/`Fixed`/`Garbage`, the latest
//! installed wins), which beat the real value; `Offset`/`Noise` are added on
//! top. The spectrometer likewise (`Fail`; replacing `Stuck`/`Saturated`/
//! `Garbage`/`Dark`; then `Scale` factors multiply the counts).
//!
//! Details: `AppliedButFailed` with `only: None` matches the write
//! operations (init, set_output, set_pump, all_off, emergency_off) and
//! reports `BackendError::Bus`. `Hang` also ends (operations proceed) when
//! its `on` phase ends. `PowerCycle` without a burst pattern is one-shot: it
//! is `Finished` after the hit. A state fault whose probability draw fails at
//! the start of an `on` phase stays off for that phase.

use std::time::Duration;

use chibio_api::backend::{BackendError, PumpDrive, TempSensor};
use chibio_api::fault as api;
use chibio_api::ids::{Output, PumpId, Slot};
use chibio_clock::{MonoTime, Signal};

use crate::faults::{FailKind, OpKind};
use crate::rng::Rng;
use crate::sim::{HangWait, SimBackend, World};

pub(crate) fn fail_kind(k: api::FailKind) -> FailKind {
    match k {
        api::FailKind::Nack => FailKind::Nack,
        api::FailKind::Bus => FailKind::Bus,
        api::FailKind::Timeout => FailKind::Timeout,
    }
}

fn op_kind(k: api::OpKind) -> OpKind {
    match k {
        api::OpKind::Probe => OpKind::Probe,
        api::OpKind::ReadId => OpKind::ReadId,
        api::OpKind::Init => OpKind::Init,
        api::OpKind::PowerLost => OpKind::PowerLost,
        api::OpKind::SetOutput => OpKind::SetOutput,
        api::OpKind::SetPump => OpKind::SetPump,
        api::OpKind::ReadTemperature => OpKind::ReadTemperature,
        api::OpKind::ReadSpectrum => OpKind::ReadSpectrum,
        api::OpKind::AllOff => OpKind::AllOff,
        api::OpKind::EmergencyOff => OpKind::EmergencyOff,
    }
}

fn is_write(op: OpKind) -> bool {
    matches!(op, OpKind::Init | OpKind::SetOutput | OpKind::SetPump | OpKind::AllOff | OpKind::EmergencyOff)
}

/// A resolved target.
#[derive(Clone, Copy, Debug)]
enum Tgt {
    Bus,
    Slot(Slot),
    /// A physical reactor (index into `World::reactors`), wherever it is.
    Reactor(usize),
}

impl Tgt {
    fn covers(self, slot: Slot, slot_of: &[Option<usize>; 8]) -> bool {
        match self {
            Tgt::Bus => true,
            Tgt::Slot(s) => s == slot,
            Tgt::Reactor(k) => slot_of[slot.index()] == Some(k),
        }
    }
}

/// State faults switch on and off; operation faults are consulted per call.
fn is_state(k: &api::FaultKind) -> bool {
    !matches!(
        k,
        api::FaultKind::Fail { .. }
            | api::FaultKind::Slow { .. }
            | api::FaultKind::Hang { .. }
            | api::FaultKind::AppliedButFailed { .. }
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Win {
    Pending,
    On,
    Idle,
    Over,
}

fn window(s: &api::Schedule, rel: Duration) -> Win {
    if rel < s.start_after {
        return Win::Pending;
    }
    let w = rel - s.start_after;
    if s.duration.is_some_and(|d| w >= d) {
        return Win::Over;
    }
    match s.burst {
        None => Win::On,
        Some(b) => {
            if w.as_nanos() % (b.on + b.off).as_nanos() < b.on.as_nanos() {
                Win::On
            } else {
                Win::Idle
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Start,
    End,
}

/// What a state fault holds on to while it is on.
enum Affected {
    /// Reactor (index) with its `engine_unpowered` incremented.
    Unpowered(usize),
    /// Reactor (index) taken out of this slot.
    Unplugged(usize, Slot),
}

pub(crate) struct Entry {
    id: api::FaultId,
    spec: api::FaultSpec,
    tgt: Tgt,
    state: bool,
    installed: MonoTime,
    /// Processed up to here.
    t: MonoTime,
    started: bool,
    /// State faults: currently switched on.
    on: bool,
    /// `count` used up.
    exhausted: bool,
    hits: u32,
    /// Raised when the fault is cleared (releases hung operations).
    signal: Signal,
    affected: Vec<Affected>,
    /// This fault's own random stream (probabilities), so that other faults
    /// do not shift its draws.
    rng: Rng,
}

type Edges = Vec<(MonoTime, usize, Edge)>;

impl Entry {
    fn rel(&self) -> Duration {
        self.t.saturating_duration_since(self.installed)
    }

    fn draw(&mut self) -> bool {
        let p = self.spec.schedule.probability;
        p >= 1.0 || self.rng.uniform() < p
    }

    fn hit(&mut self) {
        self.hits += 1;
        if self.spec.schedule.count.is_some_and(|c| self.hits >= c) {
            self.exhausted = true;
        }
    }

    fn phase(&self) -> api::FaultPhase {
        use api::FaultPhase as P;
        let win = window(&self.spec.schedule, self.rel());
        if self.state {
            let one_shot = matches!(self.spec.fault, api::FaultKind::PowerCycle) && self.spec.schedule.burst.is_none();
            if one_shot && self.hits > 0 {
                P::Finished
            } else if self.on {
                P::Active
            } else if self.exhausted || win == Win::Over {
                P::Finished
            } else if win == Win::Pending {
                P::Pending
            } else {
                P::Idle
            }
        } else if self.exhausted || win == Win::Over {
            P::Finished
        } else {
            match win {
                Win::Pending => P::Pending,
                Win::On => P::Active,
                _ => P::Idle,
            }
        }
    }

    /// The next schedule boundary after `rel`.
    fn next_boundary(&self, rel: Duration) -> Option<Duration> {
        if self.exhausted && !self.on {
            return None;
        }
        let s = &self.spec.schedule;
        if rel < s.start_after {
            return Some(s.start_after);
        }
        let w = rel - s.start_after;
        if s.duration.is_some_and(|d| w >= d) {
            return None;
        }
        let mut best = s.duration.map(|d| s.start_after + d);
        if let Some(b) = s.burst {
            let cycle = (b.on + b.off).as_nanos();
            let base = w.as_nanos() / cycle * cycle;
            for c in [base + b.on.as_nanos(), base + cycle] {
                if c > w.as_nanos() {
                    let t = s.start_after + Duration::from_nanos(c as u64);
                    best = Some(best.map_or(t, |x| x.min(t)));
                    break;
                }
            }
        }
        best
    }

    /// Evaluates the window at `self.t`; for state faults, switches on/off.
    fn step(&mut self, idx: usize, out: &mut Edges) {
        let want = window(&self.spec.schedule, self.rel()) == Win::On;
        if want && !self.on {
            if !self.exhausted && self.draw() {
                self.on = true;
                self.hit();
                out.push((self.t, idx, Edge::Start));
            }
        } else if !want && self.on {
            self.on = false;
            out.push((self.t, idx, Edge::End));
        }
    }

    fn advance(&mut self, idx: usize, now: MonoTime, out: &mut Edges) {
        if self.state {
            if !self.started {
                self.started = true;
                self.t = self.installed;
                self.step(idx, out);
            }
            while let Some(b) = self.next_boundary(self.rel()) {
                let at = self.installed + b;
                if at > now {
                    break;
                }
                self.t = at;
                self.step(idx, out);
            }
        }
        self.started = true;
        self.t = self.t.max(now);
    }

    /// An operation fault: does the current call hit it?
    fn try_hit(&mut self) -> bool {
        if self.exhausted || window(&self.spec.schedule, self.rel()) != Win::On || !self.draw() {
            return false;
        }
        self.hit();
        true
    }

    /// End of the current `on` phase.
    fn on_end(&self) -> Option<MonoTime> {
        let s = &self.spec.schedule;
        let w = self.rel().saturating_sub(s.start_after);
        let mut best = s.duration.map(|d| s.start_after + d);
        if let Some(b) = s.burst {
            let cycle = (b.on + b.off).as_nanos();
            let t = s.start_after + Duration::from_nanos((w.as_nanos() / cycle * cycle + b.on.as_nanos()) as u64);
            best = Some(best.map_or(t, |x| x.min(t)));
        }
        best.map(|d| self.installed + d)
    }
}

pub(crate) struct Engine {
    seed: u64,
    next_id: u64,
    entries: Vec<Entry>,
}

impl Engine {
    pub(crate) fn new(seed: u64) -> Engine {
        Engine { seed, next_id: 0, entries: Vec::new() }
    }
}

/// The effect of the active state faults on one slot's operations.
#[derive(Default)]
pub(crate) struct Fx {
    pub jam: bool,
    pub sensors: Vec<(TempSensor, api::SensorFault)>,
    pub spectrum: Vec<api::SpectrumFault>,
    pub id_unreadable: bool,
    pub led_ambiguous: bool,
}

/// What the operation faults do to one operation.
#[derive(Default)]
pub(crate) struct EngineGate {
    pub fail: Option<FailKind>,
    pub applied_but_failed: bool,
    pub hangs: Vec<HangWait>,
    pub delay: Duration,
}

impl World {
    /// Brings the engine up to `now`.
    pub(crate) fn tick(&mut self, now: MonoTime) {
        if self.engine.entries.is_empty() {
            return;
        }
        let mut entries = std::mem::take(&mut self.engine.entries);
        let mut edges = Vec::new();
        for (i, e) in entries.iter_mut().enumerate() {
            e.advance(i, now, &mut edges);
        }
        edges.sort_by_key(|(t, _, _)| *t);
        for (t, i, edge) in edges {
            self.apply_edge(&mut entries[i], t, edge);
        }
        self.engine.entries = entries;
    }

    /// The reactors (indices) behind `tgt` for reactor-level faults.
    fn target_reactors(&self, tgt: Tgt) -> Vec<usize> {
        match tgt {
            Tgt::Bus => Vec::new(),
            Tgt::Slot(s) => self.slot_of[s.index()].into_iter().collect(),
            Tgt::Reactor(k) => vec![k],
        }
    }

    fn apply_edge(&mut self, e: &mut Entry, t: MonoTime, edge: Edge) {
        match (&e.spec.fault, edge) {
            (api::FaultKind::BusUnusable, Edge::Start) => {
                self.bus.engine += 1;
                self.refresh_unusable();
            }
            (api::FaultKind::BusUnusable, Edge::End) => {
                self.bus.engine = self.bus.engine.saturating_sub(1);
                self.refresh_unusable();
            }
            (api::FaultKind::PowerCycle, Edge::Start) => {
                for k in self.target_reactors(e.tgt) {
                    let r = &mut self.reactors[k];
                    r.state.advance(&r.params, t);
                    r.state.switch_off();
                    r.lost_power = true;
                }
            }
            (api::FaultKind::Unpowered, Edge::Start) => {
                for k in self.target_reactors(e.tgt) {
                    let r = &mut self.reactors[k];
                    r.state.advance(&r.params, t);
                    r.state.switch_off();
                    r.engine_unpowered += 1;
                    e.affected.push(Affected::Unpowered(k));
                }
            }
            (api::FaultKind::Unpowered, Edge::End) => {
                for a in e.affected.drain(..) {
                    if let Affected::Unpowered(k) = a {
                        let r = &mut self.reactors[k];
                        r.state.advance(&r.params, t);
                        r.engine_unpowered = r.engine_unpowered.saturating_sub(1);
                        if !r.dead() {
                            r.lost_power = true; // the chips come back reset
                        }
                    }
                }
            }
            (api::FaultKind::Unplugged, Edge::Start) => {
                let found = match e.tgt {
                    Tgt::Bus => None,
                    Tgt::Slot(s) => self.slot_of[s.index()].map(|k| (k, s)),
                    Tgt::Reactor(k) => {
                        self.slot_of.iter().position(|x| *x == Some(k)).and_then(Slot::from_index).map(|s| (k, s))
                    }
                };
                if let Some((k, s)) = found {
                    self.slot_of[s.index()] = None;
                    e.affected.push(Affected::Unplugged(k, s));
                }
            }
            (api::FaultKind::Unplugged, Edge::End) => {
                for a in e.affected.drain(..) {
                    if let Affected::Unplugged(k, s) = a {
                        if self.slot_of[s.index()].is_none() && !self.slot_of.contains(&Some(k)) {
                            self.slot_of[s.index()] = Some(k);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    /// The effect of the active state faults on `slot`.
    pub(crate) fn fx(&self, slot: Slot) -> Fx {
        let mut fx = Fx::default();
        for e in &self.engine.entries {
            if !e.state || !e.on || !e.tgt.covers(slot, &self.slot_of) {
                continue;
            }
            match e.spec.fault {
                api::FaultKind::Jam => fx.jam = true,
                api::FaultKind::Sensor { sensor, fault } => fx.sensors.push((sensor, fault)),
                api::FaultKind::Spectrum { fault } => fx.spectrum.push(fault),
                api::FaultKind::IdUnreadable => fx.id_unreadable = true,
                api::FaultKind::LedAmbiguous => fx.led_ambiguous = true,
                _ => {}
            }
        }
        fx
    }

    /// Consults the operation faults for one operation on `slot`.
    pub(crate) fn engine_gate(&mut self, slot: Slot, op: OpKind, _now: MonoTime) -> EngineGate {
        let mut g = EngineGate::default();
        let World { engine, slot_of, .. } = self;
        let Engine { entries, .. } = engine;
        let matches = |only: Option<api::OpKind>| only.is_none_or(|o| op_kind(o) == op);
        for e in entries.iter_mut().filter(|e| !e.state && e.tgt.covers(slot, slot_of)) {
            if let api::FaultKind::Fail { failure, only } = e.spec.fault {
                if matches(only) && e.try_hit() {
                    g.fail = Some(fail_kind(failure));
                    return g;
                }
            }
        }
        for e in entries.iter_mut().filter(|e| !e.state && e.tgt.covers(slot, slot_of)) {
            let kind = e.spec.fault;
            match kind {
                api::FaultKind::AppliedButFailed { only }
                    if !g.applied_but_failed && only.map_or(is_write(op), |o| op_kind(o) == op) && e.try_hit() =>
                {
                    g.applied_but_failed = true;
                }
                api::FaultKind::Hang { timeout } if e.try_hit() => {
                    g.hangs.push(HangWait { signal: e.signal.clone(), timeout, until: e.on_end() });
                }
                api::FaultKind::Slow { delay } if e.try_hit() => g.delay += delay,
                _ => {}
            }
        }
        g
    }
}

impl SimBackend {
    fn resolve_target(w: &World, target: &api::FaultTarget) -> Result<Tgt, BackendError> {
        match target {
            api::FaultTarget::Bus => Ok(Tgt::Bus),
            api::FaultTarget::Slot { slot } => Ok(Tgt::Slot(*slot)),
            api::FaultTarget::Device { device } => {
                // Plugged-in reactors first (duplicate IDs), then unplugged ones.
                let plugged = w.slot_of.iter().flatten().copied().find(|&k| &w.reactors[k].id == device);
                plugged
                    .or_else(|| w.reactors.iter().position(|r| &r.id == device))
                    .map(Tgt::Reactor)
                    .ok_or_else(|| BackendError::InvalidArgument { detail: format!("no simulated reactor {device}") })
            }
        }
    }

    /// `Backend::fault_inject`.
    pub(crate) fn inject(&self, spec: api::FaultSpec) -> Result<api::FaultId, BackendError> {
        spec.validate().map_err(|detail| BackendError::InvalidArgument { detail })?;
        let mut w = self.w();
        let tgt = Self::resolve_target(&w, &spec.target)?;
        let now = w.clock.now();
        w.engine.next_id += 1;
        let id = api::FaultId(w.engine.next_id);
        let state = is_state(&spec.fault);
        let seed = w.engine.seed;
        w.engine.entries.push(Entry {
            id,
            spec,
            tgt,
            state,
            installed: now,
            t: now,
            started: false,
            on: false,
            exhausted: false,
            hits: 0,
            signal: Signal::new(),
            affected: Vec::new(),
            rng: Rng::stream(seed, 0x4641_554C_5400_0000 + id.0),
        });
        // Processes a window that is open right away.
        w.tick(now);
        Ok(id)
    }

    /// `Backend::fault_clear`: undoes the effects of the removed faults.
    pub(crate) fn clear(&self, id: Option<api::FaultId>) -> Result<u32, BackendError> {
        let mut w = self.w();
        let now = w.clock.now();
        let all = std::mem::take(&mut w.engine.entries);
        let (gone, keep): (Vec<_>, Vec<_>) = all.into_iter().partition(|e| id.is_none_or(|i| i == e.id));
        w.engine.entries = keep;
        let n = gone.len() as u32;
        for mut e in gone {
            if e.state && e.on {
                w.apply_edge(&mut e, now, Edge::End);
            }
            e.signal.raise();
        }
        Ok(n)
    }

    /// `Backend::fault_list`.
    pub(crate) fn list(&self) -> Result<Vec<api::ActiveFault>, BackendError> {
        let w = self.w();
        Ok(w.engine
            .entries
            .iter()
            .map(|e| api::ActiveFault { id: e.id, spec: e.spec.clone(), phase: e.phase(), hits: e.hits })
            .collect())
    }

    /// `Backend::sim_snapshot`.
    pub(crate) fn sim_snapshot_of(&self, slot: Slot) -> Result<api::SimSnapshot, BackendError> {
        let r = self
            .snapshot(slot)
            .ok_or_else(|| BackendError::NoDevice { detail: format!("no simulated reactor in slot {slot}") })?;
        let outputs = Output::ALL
            .iter()
            .map(|&o| api::SimOutput {
                output: o,
                raw: self.output_raw(slot, o).unwrap_or(0),
                level: self.output_level(slot, o).unwrap_or(0.0),
            })
            .collect();
        let pumps = PumpId::ALL
            .iter()
            .map(|&p| api::SimPump {
                pump: p,
                drive: self.pump_drive(slot, p).unwrap_or(PumpDrive::Off),
                on_total_s: self.pump_on_total_s(slot, p).unwrap_or(0.0),
            })
            .collect();
        Ok(api::SimSnapshot {
            device: r.id,
            slot,
            od: r.od,
            volume_ml: r.volume_ml,
            overflow_ml: r.overflow_ml,
            temp_c: r.temp_c,
            board_c: r.board_c,
            ext_c: r.ext_c,
            ambient_c: r.ambient_c,
            powered: r.powered,
            outputs,
            pumps,
        })
    }
}
