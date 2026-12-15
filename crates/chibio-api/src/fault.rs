//! Fault injection into the **simulated** hardware (docs/FAULT-TEST-PLAN.md
//! §4.1, §8), and the ground truth of the simulation.
//!
//! Everything here is *simulator only*: `HalAdmin::fault_inject` and friends
//! (and the `Backend` counterparts) fail on the real backend, which keeps the
//! trait defaults (`Unsupported`; the HAL core reports `InvalidArgument`).
//! There is no raw/real-hardware fault in this vocabulary: on the device,
//! faults are injected from outside (`strace`).
//!
//! A [`FaultSpec`] says **where** ([`FaultTarget`]), **what** ([`FaultKind`])
//! and **when** ([`Schedule`]). Installing one returns a [`FaultId`]; the
//! fault stays installed until it is cleared. Randomness (probability) comes
//! from a seeded stream of the simulator, so scenarios are reproducible;
//! time is the simulator's clock.
//!
//! JSON (RPC) form: durations are seconds (see [`crate::serde_util`]); enums
//! with fields are internally tagged with `"kind"` (so a variant's own field
//! is never called `kind`: `failure` is used for [`FailKind`]).

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::backend::{PumpDrive, TempSensor};
use crate::ids::{DeviceId, Output, PumpId, Slot};
use crate::serde_util::{opt_secs, secs};

/// Handle of an installed fault. Unique within one HAL process (starts at 1,
/// never reused). JSON: the integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct FaultId(pub u64);

impl std::fmt::Display for FaultId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fault#{}", self.0)
    }
}

/// The raw backend operations (one per `SlotBackend` method), for targeting
/// a fault at one kind of operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpKind {
    Probe,
    ReadId,
    Init,
    PowerLost,
    SetOutput,
    SetPump,
    ReadTemperature,
    ReadSpectrum,
    AllOff,
    EmergencyOff,
}

/// How an injected failure presents itself to the backend caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailKind {
    /// A NACK (`BackendError::NoDevice`; a probe reports "absent").
    Nack,
    /// A failed transfer (`BackendError::Bus`).
    Bus,
    /// A transfer timeout (`BackendError::Timeout`).
    Timeout,
}

/// Where a fault applies.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultTarget {
    /// The whole bus: the multiplexer, or (for the slot-level kinds) every
    /// slot at once.
    Bus,
    /// One multiplexer channel (connector, cable, whatever is plugged in
    /// there). Slot-level faults stay with the slot when the reactor moves.
    Slot { slot: Slot },
    /// One reactor: travels with it when it is moved to another slot (the
    /// simulator resolves the ID itself). Slot-level kinds apply to the slot
    /// it is in.
    Device { device: DeviceId },
}

/// A misbehaving thermometer (the ground truth is not changed, only what the
/// sensor reports).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SensorFault {
    /// Frozen: keeps returning the last value (a *stale* sensor).
    Stuck,
    /// Always this value (e.g. an implausible 1000 or -40).
    Fixed { value: f64 },
    /// Random garbage, uniform in `[min, max)` on every read.
    Garbage { min: f64, max: f64 },
    /// Every read fails.
    Fail { failure: FailKind },
    /// The true value plus a constant offset (°C).
    Offset { delta: f64 },
    /// The true value plus Gaussian noise (standard deviation, °C).
    Noise { sd: f64 },
}

/// A misbehaving spectrometer.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SpectrumFault {
    /// Every channel reads this constant.
    Stuck { counts: u16 },
    /// Every channel reads 65535 (and `saturated` is set).
    Saturated,
    /// Random 16-bit garbage on every channel.
    Garbage,
    /// Every shot fails.
    Fail { failure: FailKind },
    /// All channels multiplied by this factor (a drifting or dirty sensor).
    Scale { factor: f64 },
    /// All channels read 0 (dark).
    Dark,
}

/// What goes wrong. Which targets a kind accepts: see [`FaultKind::scope`]
/// and [`FaultSpec::validate`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultKind {
    // ----- slot level (target Bus = every slot) -------------------------
    /// Matching operations fail with `failure`. `only`: just that operation
    /// kind (others pass through and are not counted by the schedule).
    Fail { failure: FailKind, only: Option<OpKind> },
    /// The slot jams the bus (`BackendError::BusJam`; mux reset).
    Jam,
    /// Every matching operation takes `delay` extra (sim clock).
    Slow {
        #[serde(with = "secs")]
        delay: Duration,
    },
    /// Operations block until the fault is cleared, or until `timeout` has
    /// passed (then they fail with `Timeout`); `None`: until cleared.
    Hang {
        #[serde(default, with = "opt_secs")]
        timeout: Option<Duration>,
    },
    /// **Partial write:** the operation takes effect on the chip but is
    /// reported as failed (lost ack). `only`: as for `Fail` (in practice
    /// `SetOutput` / `SetPump`).
    AppliedButFailed { only: Option<OpKind> },

    // ----- bus level (target Bus) ---------------------------------------
    /// The multiplexer is unusable: every operation fails with `Mux`,
    /// `recover_bus` fails.
    BusUnusable,

    // ----- reactor level (target Slot or Device) --------------------------
    /// One thermometer misbehaves.
    Sensor { sensor: TempSensor, fault: SensorFault },
    /// The spectrometer misbehaves.
    Spectrum { fault: SpectrumFault },
    /// The reactor loses power for an instant (chips reset, `power_lost`
    /// until the next `init`). One-shot: applied when the schedule starts,
    /// nothing to undo on clear.
    PowerCycle,
    /// The reactor is unpowered while the fault is active (outputs off, bus
    /// jammed); power returns (chips reset) when it ends or is cleared.
    Unpowered,
    /// The reactor is unplugged while the fault is active; plugged back into
    /// the same slot (if still empty) when it ends or is cleared.
    Unplugged,
    /// The ID chip cannot be read (probe still works): an unidentified slot.
    IdUnreadable,
    /// LED-version detection is ambiguous (reports V1, guessed).
    LedAmbiguous,
}

/// The kind of target a [`FaultKind`] needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultScope {
    /// Any target: `Bus` applies it to every slot.
    Slot,
    /// Only [`FaultTarget::Bus`].
    Bus,
    /// Only [`FaultTarget::Slot`] or [`FaultTarget::Device`].
    Reactor,
}

impl FaultKind {
    pub fn scope(&self) -> FaultScope {
        match self {
            FaultKind::Fail { .. }
            | FaultKind::Jam
            | FaultKind::Slow { .. }
            | FaultKind::Hang { .. }
            | FaultKind::AppliedButFailed { .. } => FaultScope::Slot,
            FaultKind::BusUnusable => FaultScope::Bus,
            FaultKind::Sensor { .. }
            | FaultKind::Spectrum { .. }
            | FaultKind::PowerCycle
            | FaultKind::Unpowered
            | FaultKind::Unplugged
            | FaultKind::IdUnreadable
            | FaultKind::LedAmbiguous => FaultScope::Reactor,
        }
    }
}

/// A repeating on/off pattern inside the active window of a [`Schedule`].
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Burst {
    /// The fault is active this long ...
    #[serde(with = "secs")]
    pub on: Duration,
    /// ... then inactive this long, and so on (starting with `on`).
    #[serde(with = "secs")]
    pub off: Duration,
}

/// When a fault is active. All times are on the simulator's clock, measured
/// from the installation of the fault. The default is "immediately and
/// always, on every matching operation".
///
/// A fault *hits* an operation if it is inside the active window (after
/// `start_after`, before `start_after + duration`, in an `on` phase of the
/// burst pattern), the operation matches, a draw of the seeded RNG is below
/// `probability`, and fewer than `count` hits have happened. State faults
/// (jam, unpowered, sensor modes, ...) count as one hit when they switch on.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Schedule {
    /// Delay from installation until the fault may become active.
    #[serde(with = "secs")]
    pub start_after: Duration,
    /// How long the window lasts; `None`: until cleared.
    #[serde(with = "opt_secs")]
    pub duration: Option<Duration>,
    /// Repeating on/off pattern inside the window; `None`: always on.
    pub burst: Option<Burst>,
    /// Probability (0..=1) that a matching operation is hit while active.
    pub probability: f64,
    /// At most this many hits; the fault is then finished. `None`: no limit.
    pub count: Option<u32>,
}

impl Default for Schedule {
    fn default() -> Self {
        Schedule::always()
    }
}

impl Schedule {
    /// Active at once, forever, on every matching operation.
    pub fn always() -> Schedule {
        Schedule { start_after: Duration::ZERO, duration: None, burst: None, probability: 1.0, count: None }
    }

    /// Hits the next `n` matching operations, then is finished.
    pub fn next(n: u32) -> Schedule {
        Schedule { count: Some(n), ..Schedule::always() }
    }

    /// Hits each matching operation with probability `p`.
    pub fn with_probability(p: f64) -> Schedule {
        Schedule { probability: p, ..Schedule::always() }
    }

    /// Active for `d` from installation.
    pub fn for_duration(d: Duration) -> Schedule {
        Schedule { duration: Some(d), ..Schedule::always() }
    }

    /// `true` for the default schedule (no timing, no randomness, no limit).
    pub fn is_always(&self) -> bool {
        *self == Schedule::always()
    }

    /// Checks the numbers: probability in `[0, 1]`, burst phases > 0,
    /// count > 0, duration > 0.
    pub fn validate(&self) -> Result<(), String> {
        if !(0.0..=1.0).contains(&self.probability) {
            return Err(format!("probability {} not in 0..=1", self.probability));
        }
        if let Some(b) = &self.burst {
            if b.on.is_zero() || b.off.is_zero() {
                return Err("burst on/off must be > 0".into());
            }
        }
        if self.count == Some(0) {
            return Err("count must be > 0".into());
        }
        if self.duration.is_some_and(|d| d.is_zero()) {
            return Err("duration must be > 0".into());
        }
        Ok(())
    }
}

/// A fault to install.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FaultSpec {
    pub target: FaultTarget,
    pub fault: FaultKind,
    #[serde(default)]
    pub schedule: Schedule,
}

impl FaultSpec {
    /// A fault with the default schedule.
    pub fn new(target: FaultTarget, fault: FaultKind) -> FaultSpec {
        FaultSpec { target, fault, schedule: Schedule::always() }
    }

    pub fn with_schedule(mut self, schedule: Schedule) -> FaultSpec {
        self.schedule = schedule;
        self
    }

    /// Structural validation shared by every implementation: the schedule's
    /// numbers, the target/kind combination, finite parameters.
    pub fn validate(&self) -> Result<(), String> {
        self.schedule.validate()?;
        match (self.fault.scope(), &self.target) {
            (FaultScope::Bus, FaultTarget::Bus) => {}
            (FaultScope::Bus, _) => return Err("bus_unusable needs target bus".into()),
            (FaultScope::Reactor, FaultTarget::Bus) => {
                return Err("reactor-level faults need a slot or device target".into());
            }
            _ => {}
        }
        let finite = |x: f64, what: &str| if x.is_finite() { Ok(()) } else { Err(format!("{what} not finite")) };
        match &self.fault {
            FaultKind::Sensor { fault, .. } => match fault {
                SensorFault::Fixed { value } => finite(*value, "value")?,
                SensorFault::Garbage { min, max } => {
                    finite(*min, "min")?;
                    finite(*max, "max")?;
                    if min >= max {
                        return Err("garbage needs min < max".into());
                    }
                }
                SensorFault::Offset { delta } => finite(*delta, "delta")?,
                SensorFault::Noise { sd } => {
                    finite(*sd, "sd")?;
                    if *sd < 0.0 {
                        return Err("sd must be >= 0".into());
                    }
                }
                SensorFault::Stuck | SensorFault::Fail { .. } => {}
            },
            FaultKind::Spectrum { fault: SpectrumFault::Scale { factor } } => {
                finite(*factor, "factor")?;
                if *factor < 0.0 {
                    return Err("factor must be >= 0".into());
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Where an installed fault is in its schedule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultPhase {
    /// `start_after` has not passed yet.
    Pending,
    /// In the window and in an `on` phase.
    Active,
    /// In the window but in the `off` phase of a burst pattern.
    Idle,
    /// Duration or count used up; it does nothing any more but stays listed
    /// until cleared.
    Finished,
}

/// An installed fault, as listed by `fault_list`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActiveFault {
    pub id: FaultId,
    pub spec: FaultSpec,
    pub phase: FaultPhase,
    /// How many operations (or state switch-ons) it has hit so far.
    pub hits: u32,
}

/// One output of a simulated reactor, as it really is.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimOutput {
    pub output: Output,
    /// Register value (`OFF` count or DAC code).
    pub raw: u16,
    /// Effective level 0..=1 after register quantisation.
    pub level: f64,
}

/// One pump of a simulated reactor, as it really is.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimPump {
    pub pump: PumpId,
    /// The H-bridge state right now.
    pub drive: PumpDrive,
    /// Total time the pump has been driven (forward or reverse) since the
    /// simulation started, in seconds on the simulator's clock.
    pub on_total_s: f64,
}

/// Ground truth of one simulated reactor: what the "hardware" really did,
/// independent of what the sensors report (`sim_snapshot`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SimSnapshot {
    pub device: DeviceId,
    /// The slot it is plugged into.
    pub slot: Slot,
    /// True culture density.
    pub od: f64,
    pub volume_ml: f64,
    /// Total volume that overflowed (spilled out of the vial) so far, ml.
    pub overflow_ml: f64,
    /// True vial temperature (what the IR thermometer measures), °C.
    pub temp_c: f64,
    pub board_c: f64,
    pub ext_c: f64,
    pub ambient_c: f64,
    /// `false` while unpowered or while the simulated watchdog has cut power.
    pub powered: bool,
    /// All 13 outputs, in `Output::ALL` order.
    pub outputs: Vec<SimOutput>,
    /// The four pumps, P1 to P4.
    pub pumps: Vec<SimPump>,
}

impl SimSnapshot {
    pub fn output(&self, output: Output) -> Option<&SimOutput> {
        self.outputs.iter().find(|o| o.output == output)
    }

    pub fn pump(&self, pump: PumpId) -> Option<&SimPump> {
        self.pumps.iter().find(|p| p.pump == pump)
    }
}
