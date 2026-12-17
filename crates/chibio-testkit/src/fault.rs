//! The faults a scenario can inject: the simulator's direct hooks
//! (`FailAll`, `BusJam`, ...) and, since FT-6, [`Fault::Engine`], any
//! `FaultSpec` of FT-1's fault engine (schedules, probabilities, bursts,
//! partial writes, sensor offsets / noise, spectrum scale / dark).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::backend::{Backend, TempSensor};
use chibio_api::fault as spec;
use chibio_sim::{FailKind, HangSpec, OpKind, SensorFault, SimBackend, SpectrumFault};

use chibio_api::Slot;

/// One fault on one reactor (or on the whole bus).
#[derive(Clone, Debug)]
pub enum Fault {
    /// Every operation of this kind (all if `only` is `None`) fails, until
    /// cleared (`for_`). Maps to `SimBackend::fail_next` with a huge count.
    FailAll {
        kind: FailKind,
        only: Option<OpKind>,
    },
    /// The next `count` matching operations fail (a count, not a duration:
    /// nothing to clear).
    FailNext {
        count: u32,
        kind: FailKind,
        only: Option<OpKind>,
    },
    /// The slot jams the bus.
    BusJam,
    /// Every operation takes `delay` extra.
    Slow { delay: Duration },
    /// Operations hang until released.
    Hang { timeout: Option<Duration> },
    /// The whole bus is unusable (affects every reactor).
    BusUnusable,
    /// An instantaneous power cycle of the reactor (chips reset).
    PowerCycle,
    /// The reactor is unpowered until cleared.
    Unpowered,
    /// A thermometer misbehaves.
    Sensor {
        sensor: TempSensor,
        fault: SensorFault,
    },
    /// The spectrometer misbehaves.
    Spectrum(SpectrumFault),
    /// The ID cannot be read (visible at the next scan / re-init).
    IdUnreadable,
    /// The reactor is unplugged (re-plugged into the same slot on clear).
    Unplug,
    /// A fault of the simulator's fault engine (FT-1: `Backend::fault_inject`):
    /// every kind including `AppliedButFailed`, sensor `Offset` / `Noise`,
    /// spectrum `Scale` / `Dark`, with a [`spec::Schedule`] (start delay,
    /// duration, bursts, probability, hit count). Build it with
    /// [`Fault::engine`] and the `with_*` methods. The schedule's clock
    /// starts when the fault is injected.
    Engine(EngineFault),
}

/// The payload of [`Fault::Engine`].
#[derive(Clone, Debug)]
pub struct EngineFault {
    pub kind: spec::FaultKind,
    pub schedule: spec::Schedule,
    /// Slot-level kinds: apply to every slot (target `Bus`) instead of the
    /// reactor's slot.
    pub bus_wide: bool,
    /// Ids of the installed engine faults, shared by the clones of this
    /// value (the `Clear` action carries a clone of the `Inject`'s fault).
    ids: Arc<Mutex<Vec<spec::FaultId>>>,
}

impl Fault {
    /// An engine fault with the default schedule (immediately, always, on
    /// every matching operation).
    pub fn engine(kind: spec::FaultKind) -> Fault {
        Fault::Engine(EngineFault {
            kind,
            schedule: spec::Schedule::always(),
            bus_wide: false,
            ids: Arc::default(),
        })
    }

    fn engine_mut(&mut self, what: &str) -> &mut EngineFault {
        match self {
            Fault::Engine(e) => e,
            other => panic!("{what}: {other:?} is not an engine fault"),
        }
    }

    /// Sets the schedule of an engine fault.
    #[must_use]
    pub fn with_schedule(mut self, schedule: spec::Schedule) -> Fault {
        self.engine_mut("with_schedule").schedule = schedule;
        self
    }

    /// Hits each matching operation with probability `p` (engine faults).
    #[must_use]
    pub fn with_probability(mut self, p: f64) -> Fault {
        self.engine_mut("with_probability").schedule.probability = p;
        self
    }

    /// Repeating `on` / `off` pattern inside the active window (engine faults).
    #[must_use]
    pub fn with_burst(mut self, on: Duration, off: Duration) -> Fault {
        self.engine_mut("with_burst").schedule.burst = Some(spec::Burst { on, off });
        self
    }

    /// At most `n` hits, then the fault is finished (engine faults).
    #[must_use]
    pub fn with_count(mut self, n: u32) -> Fault {
        self.engine_mut("with_count").schedule.count = Some(n);
        self
    }

    /// Becomes active only after this long (engine faults).
    #[must_use]
    pub fn with_start_after(mut self, d: Duration) -> Fault {
        self.engine_mut("with_start_after").schedule.start_after = d;
        self
    }

    /// A slot-level engine fault on every slot at once (target `Bus`).
    #[must_use]
    pub fn on_whole_bus(mut self) -> Fault {
        self.engine_mut("on_whole_bus").bus_wide = true;
        self
    }

    /// Partial write (A2): matching writes take effect on the chip but are
    /// reported as failed. `only`: e.g. `Some(OpKind::SetOutput)`.
    pub fn applied_but_failed(only: Option<spec::OpKind>) -> Fault {
        Fault::engine(spec::FaultKind::AppliedButFailed { only })
    }

    /// The spectrometer's counts are multiplied by `factor` (S6).
    pub fn spectrum_scale(factor: f64) -> Fault {
        Fault::engine(spec::FaultKind::Spectrum {
            fault: spec::SpectrumFault::Scale { factor },
        })
    }

    /// The spectrometer reads 0 everywhere (S6, S7).
    pub fn spectrum_dark() -> Fault {
        Fault::engine(spec::FaultKind::Spectrum {
            fault: spec::SpectrumFault::Dark,
        })
    }

    /// Operations of the given kind fail with `failure` (engine version of
    /// `FailAll` / `FailNext`: schedule, probability, bursts).
    pub fn fail_op(failure: spec::FailKind, only: Option<spec::OpKind>) -> Fault {
        Fault::engine(spec::FaultKind::Fail { failure, only })
    }
}

/// Which part of the system a fault touches (for V13: which reactors may be
/// affected).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Reactor,
    Bus,
}

impl Fault {
    pub fn scope(&self) -> Scope {
        match self {
            Fault::BusUnusable => Scope::Bus,
            Fault::Engine(e) if e.bus_wide || matches!(e.kind, spec::FaultKind::BusUnusable) => {
                Scope::Bus
            }
            _ => Scope::Reactor,
        }
    }

    /// `true` for faults that have no state to clear (`for_` is ignored).
    pub fn is_instant(&self) -> bool {
        match self {
            Fault::Engine(e) => {
                matches!(e.kind, spec::FaultKind::PowerCycle) && e.schedule.burst.is_none()
            }
            _ => matches!(self, Fault::PowerCycle | Fault::FailNext { .. }),
        }
    }

    /// A short description for the fault log.
    pub fn label(&self) -> String {
        match self {
            Fault::FailAll { kind, only } => format!("fail-all {kind:?} {only:?}"),
            Fault::FailNext { count, kind, only } => {
                format!("fail-next {count}x {kind:?} {only:?}")
            }
            Fault::BusJam => "bus-jam".into(),
            Fault::Slow { delay } => format!("slow {delay:?}"),
            Fault::Hang { timeout } => format!("hang {timeout:?}"),
            Fault::BusUnusable => "bus-unusable".into(),
            Fault::PowerCycle => "power-cycle".into(),
            Fault::Unpowered => "unpowered".into(),
            Fault::Sensor { sensor, fault } => format!("sensor {sensor:?} {fault:?}"),
            Fault::Spectrum(f) => format!("spectrum {f:?}"),
            Fault::IdUnreadable => "id-unreadable".into(),
            Fault::Unplug => "unplug".into(),
            Fault::Engine(e) => {
                let s = &e.schedule;
                let mut out = format!("engine {:?}", e.kind);
                if !s.is_always() {
                    out += &format!(
                        " sched[start {:?} dur {:?} burst {:?} p {} count {:?}]",
                        s.start_after,
                        s.duration,
                        s.burst.map(|b| (b.on, b.off)),
                        s.probability,
                        s.count
                    );
                }
                if e.bus_wide {
                    out += " (whole bus)";
                }
                out
            }
        }
    }

    /// Installs the fault. `Unplug` is handled by the rig (it must remember
    /// the reactor's key).
    pub(crate) fn apply(&self, sim: &SimBackend, slot: Slot) {
        match self {
            Fault::FailAll { kind, only } => sim.fail_next(slot, u32::MAX, *kind, *only),
            Fault::FailNext { count, kind, only } => sim.fail_next(slot, *count, *kind, *only),
            Fault::BusJam => sim.set_bus_jam(slot, true),
            Fault::Slow { delay } => sim.set_slow(slot, *delay, None),
            Fault::Hang { timeout } => sim.hang(
                slot,
                HangSpec {
                    ops: None,
                    timeout: *timeout,
                },
            ),
            Fault::BusUnusable => sim.set_bus_unusable(true),
            Fault::PowerCycle => sim.power_cycle(slot),
            Fault::Unpowered => sim.set_powered(slot, false),
            Fault::Sensor { sensor, fault } => sim.set_sensor_fault(slot, *sensor, Some(*fault)),
            Fault::Spectrum(f) => sim.set_spectrum_fault(slot, Some(*f)),
            Fault::IdUnreadable => sim.set_id_unreadable(slot, true),
            Fault::Unplug => unreachable!("handled by the rig"),
            Fault::Engine(e) => {
                let target = if e.bus_wide || matches!(e.kind, spec::FaultKind::BusUnusable) {
                    spec::FaultTarget::Bus
                } else {
                    spec::FaultTarget::Slot { slot }
                };
                let id = sim
                    .fault_inject(spec::FaultSpec {
                        target,
                        fault: e.kind,
                        schedule: e.schedule,
                    })
                    .unwrap_or_else(|err| panic!("fault_inject {:?}: {err}", e.kind));
                e.ids.lock().unwrap_or_else(|p| p.into_inner()).push(id);
            }
        }
    }

    /// Removes the fault again.
    pub(crate) fn revert(&self, sim: &SimBackend, slot: Slot) {
        match self {
            Fault::FailAll { kind, only } | Fault::FailNext { kind, only, .. } => {
                sim.fail_next(slot, 0, *kind, *only)
            }
            Fault::BusJam => sim.set_bus_jam(slot, false),
            Fault::Slow { .. } => sim.set_slow(slot, Duration::ZERO, None),
            Fault::Hang { .. } => sim.release_hangs(slot),
            Fault::BusUnusable => sim.set_bus_unusable(false),
            Fault::PowerCycle => {}
            Fault::Unpowered => sim.set_powered(slot, true),
            Fault::Sensor { sensor, .. } => sim.set_sensor_fault(slot, *sensor, None),
            Fault::Spectrum(_) => sim.set_spectrum_fault(slot, None),
            Fault::IdUnreadable => sim.set_id_unreadable(slot, false),
            Fault::Unplug => unreachable!("handled by the rig"),
            Fault::Engine(e) => {
                let id = e.ids.lock().unwrap_or_else(|p| p.into_inner()).pop();
                if let Some(id) = id {
                    let _ = sim.fault_clear(Some(id));
                }
            }
        }
    }
}
