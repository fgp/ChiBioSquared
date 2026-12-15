//! The `Rig` abstraction: one system under test that a scenario drives.
//!
//! * [`crate::InProcRig`] (T1): `SimBackend` + `HalCore` + one `Coordinator`
//!   per reactor, all on a `VirtualClock`. Accelerated, deterministic.
//! * `StackRig` (T2/T3, FT-7): the real binaries (`chibio-supervisor` →
//!   `chibio-hal`, `chibio-reactor`), real time. It implements this same
//!   trait: `apply` maps `Action::Signal` to `kill(2)`, `Inject` to the
//!   `HalAdmin` fault calls, `observe` fills `ProcessObs` and the sim
//!   snapshot as `Truth`. Actions a rig cannot map return
//!   [`Applied::Skipped`] (recorded in the report, never an error).

use std::fmt;
use std::time::Duration;

use chibio_api::safety::SafetyConfig;

use crate::observe::Observation;
use crate::scenario::Action;

/// The tier a rig belongs to (docs/FAULT-TEST-PLAN.md §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier {
    /// In-process on virtual time.
    T1,
    /// Processes on the simulator.
    T2,
    /// The device.
    T3,
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Tier::T1 => "T1",
            Tier::T2 => "T2",
            Tier::T3 => "T3",
        })
    }
}

/// What happened to an action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Applied {
    Done,
    /// The rig cannot do this (e.g. a signal in-process); the reason.
    Skipped(String),
}

#[derive(Clone, Debug)]
pub enum RigError {
    /// An API call the scenario expects to succeed failed.
    Failed(String),
    /// Virtual time cannot advance (a participant is stuck).
    Stalled(String),
}

impl fmt::Display for RigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RigError::Failed(s) => write!(f, "{s}"),
            RigError::Stalled(s) => write!(f, "simulation stalled: {s}"),
        }
    }
}
impl std::error::Error for RigError {}

/// A system a scenario runs against.
pub trait Rig {
    fn tier(&self) -> Tier;
    fn seed(&self) -> u64;
    fn reactors(&self) -> usize;
    /// The HAL's safety configuration.
    fn safety(&self) -> SafetyConfig;
    /// Time since the rig started (virtual in T1, real in T2/T3).
    fn now(&self) -> Duration;
    /// Lets `d` pass (T1: virtual, as fast as possible; T2/T3: sleeps).
    fn advance(&mut self, d: Duration) -> Result<(), RigError>;
    /// Does something to the system.
    fn apply(&mut self, action: &Action) -> Result<Applied, RigError>;
    /// Reads everything the checks need. `Observation::t` and the record
    /// times are in rig time (the runner shifts them in the report).
    fn observe(&mut self) -> Result<Observation, RigError>;
    /// Logs of the processes under test (T2/T3); the tail goes in the
    /// report of a failed scenario.
    fn process_logs(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    /// The runner is in the calibration preamble (`on`), or has left it: script
    /// activations there are not the scenario's (t = 0 comes after it).
    fn preamble(&mut self, _on: bool) {}
}
