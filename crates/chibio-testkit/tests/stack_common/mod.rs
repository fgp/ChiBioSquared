//! Helpers shared by the T2 test files (`lockups.rs`, `stack_faults.rs`).
#![allow(dead_code)]

use chibio_testkit::*;

/// Period of the chemostat.
pub const PERIOD: f64 = 60.0;

/// The standard scenario of the T2 tests: one reactor, thermostat (the std
/// script with a 40 s "thermalized" hold, see `fast_std_scripts`) at 30 C in
/// a vial that starts at 30 C, a fast OD calibration as the preamble (about
/// 3 minutes of real time), a culture of OD 0.6 (above the target: pumps), and
/// `CULTURE` switched on at t = 0.
///
/// The chemostat's minute `k` (1-based) starts at about t = 60 (k - 1) s: settling for 5 s,
/// then the measurement (`od.measured`), pump2's run (from minute 2 on), stirring again.
pub fn base(name: &str) -> Scenario {
    Scenario::new(name)
        .scripts(Scripts::Std)
        .initial_temp(30.0)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.6)
        .active(&CULTURE)
        .check_interval(secs(1.0))
        .check_config(CheckConfig { recovery_window_s: 120.0, ..CheckConfig::default() })
}

/// Fails the test with the scenario report and the problems found by the
/// post-hoc checks.
#[track_caller]
pub fn verdict(r: &ScenarioResult, problems: &[String]) {
    if !r.passed() || !problems.is_empty() {
        let mut s = String::new();
        if !problems.is_empty() {
            s.push_str("post-hoc checks failed:\n");
            for p in problems {
                s.push_str(&format!("  - {p}\n"));
            }
        }
        panic!("{s}\n{}", r.to_markdown());
    }
}

/// Rig time of the first action whose `Debug` text contains `needle`, at or
/// after rig time `after`.
pub fn action_time(rig: &StackRig, needle: &str, after: f64) -> Option<f64> {
    rig.action_log().iter().find(|(t, a)| *t >= after && a.contains(needle)).map(|(t, _)| *t)
}

/// `od.measured` times of reactor `r`, in rig seconds.
pub fn measured(rig: &StackRig, r: usize) -> Vec<f64> {
    rig.event_times(r, "od.measured")
}

/// The cycle is back on its 60 s grid: from `from` on, successive
/// measurements are `PERIOD` +/- `tol` apart, and there are at least `min`.
pub fn period_ok(rig: &StackRig, r: usize, from: f64, to: f64, tol: f64, min: usize) -> Result<(), String> {
    let ts: Vec<f64> = measured(rig, r).into_iter().filter(|t| *t >= from && *t <= to).collect();
    if ts.len() < min {
        return Err(format!("reactor {r}: only {} od.measured in [{from:.0}, {to:.0}] (expected >= {min}): {ts:.1?}", ts.len()));
    }
    for w in ts.windows(2) {
        if (w[1] - w[0] - PERIOD).abs() > tol {
            return Err(format!("reactor {r}: cycle period {:.1} s at t={:.0} (nominal {PERIOD} s, tolerance {tol} s)", w[1] - w[0], w[1]));
        }
    }
    Ok(())
}

/// Events of reactor `r` (system and derived), with rig times.
pub fn events_of(rig: &StackRig, r: usize, name: &str) -> Vec<f64> {
    rig.event_times(r, name)
}

/// The `boot_epoch` of reactor `r` in the last sample at or before `t`.
pub fn epoch_at(rig: &StackRig, r: usize, t: f64) -> Option<u64> {
    rig.trace().iter().rev().filter(|s| s.t <= t).find_map(|s| s.reactors[r].boot_epoch)
}

/// Total pump `p` (0-based) on-time in the last sample at or before `t`.
pub fn pump_total_at(rig: &StackRig, r: usize, p: usize, t: f64) -> Option<f64> {
    rig.trace().iter().rev().filter(|s| s.t <= t).find_map(|s| s.reactors[r].pump_on_total_s.map(|v| v[p]))
}

/// First sample at or after `t` in which reactor `r` is `Ready` in the HAL,
/// joined, and its process answers.
pub fn first_healthy_after(rig: &StackRig, r: usize, t: f64) -> Option<f64> {
    use chibio_api::control::RunState;
    use chibio_api::hal::ReactorState;
    rig.trace()
        .iter()
        .filter(|s| s.t >= t)
        .find(|s| {
            let x = &s.reactors[r];
            s.hal_reachable && x.reachable && x.hal_state == Some(ReactorState::Ready) && x.run_state == Some(RunState::Joined)
        })
        .map(|s| s.t)
}
