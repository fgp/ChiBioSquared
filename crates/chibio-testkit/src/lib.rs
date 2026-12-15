//! # chibio-testkit (FT-3): scenarios, rigs, invariants, reports
//!
//! Dev-only test harness of docs/FAULT-TEST-PLAN.md §6.
//!
//! * [`Scenario`]: one description (set-up, a timeline of actions, checks,
//!   waivers) for every tier.
//! * [`Rig`]: the system a scenario drives. [`InProcRig`] (T1): simulator +
//!   HAL core + coordinators in this process on a `VirtualClock`
//!   (accelerated time, deterministic per seed). `StackRig` (T2/T3, FT-7)
//!   implements the same trait over the real binaries: add `src/stack.rs`
//!   and export it here; nothing else changes.
//! * [`invariants`]: V1–V10 and V13 checked continuously, every scenario,
//!   unless waived. V11/V12 need processes (FT-7).
//! * [`report`]: JSON lines and markdown.
//!
//! ```ignore
//! let result = Scenario::new("thermostat-reaches-target")
//!     .scripts(Scripts::Std).initial_temp(30.0).set("thermostat.target", 30.0)
//!     .active(&["thermostat"])
//!     .at(mins(5.0), expect_within(mins(10.0), var_true("thermostat.thermalized")))
//!     .run_for(mins(20.0))
//!     .run_in_proc();
//! result.assert_ok();
//! ```

pub mod chaos;
pub mod device;
pub mod device_stack;
pub mod experiment;
pub mod fault;
pub mod inproc;
pub mod invariants;
pub mod observe;
mod probe;
pub mod report;
pub mod rig;
pub mod runner;
pub mod scenario;
pub mod strace;
pub mod stack;
pub mod stack_invariants;

/// The fault engine's vocabulary (`FaultKind`, `Schedule`, `Burst`, `OpKind`,
/// `FailKind`, `SensorFault`, `SpectrumFault`), for [`Fault::engine`].
pub use chibio_api::fault as spec;
pub use fault::{EngineFault, Fault, Scope};
pub use inproc::{InProcRig, std_scripts};
pub use invariants::{FaultLog, Inv, Invariant, Violation};
pub use observe::{CondCtx, Observation, ReactorObs, Truth};
pub use report::{Outcome, Report, ScenarioResult};
pub use rig::{Applied, Rig, RigError, Tier};
pub use scenario::*;
pub use stack::{Sample, SseEvent, StackOptions, StackRig, WebStream};

// The simulator's fault vocabulary, re-exported for scenario files.
pub use chibio_sim::{FailKind, OpKind, SensorFault, SpectrumFault};

impl Scenario {
    /// Runs the scenario on any rig.
    pub fn run(&self, rig: &mut dyn Rig) -> ScenarioResult {
        runner::run(self, rig)
    }

    /// Runs the scenario in-process on virtual time (tier T1). If the
    /// environment variable `CHIBIO_FAULT_REPORT_DIR` is set, the result is
    /// appended there as a JSON line (`fault-report.jsonl`).
    pub fn run_in_proc(&self) -> ScenarioResult {
        let mut rig = InProcRig::for_scenario(self);
        let result = self.run(&mut rig);
        drop(rig);
        if let Ok(dir) = std::env::var("CHIBIO_FAULT_REPORT_DIR") {
            use std::io::Write;
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(std::path::Path::new(&dir).join("fault-report.jsonl"))
            {
                let _ = writeln!(f, "{}", serde_json::to_string(&result).unwrap_or_default());
            }
        }
        result
    }
}

impl ScenarioResult {
    /// Panics with the markdown description unless the scenario passed.
    #[track_caller]
    pub fn assert_ok(&self) {
        assert!(self.passed(), "scenario failed:\n{}", self.to_markdown());
    }
}
