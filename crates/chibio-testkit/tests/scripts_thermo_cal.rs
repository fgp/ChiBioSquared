//! FT-5a: corner-case scenarios for the `thermostat` std script (TH1-TH11), rows of docs/FAULT-TEST-PLAN.md §2.
//! Everything runs in-process on virtual time (tier T1).
//!
//! Conventions: a scenario that needs the script's `persist` / `state`
//! (`script_state`) builds the rig first (`InProcRig::for_scenario`), taps the
//! coordinator through a weak reference ([`state_tap`]) and then runs the
//! scenario on that rig. Findings (bugs or deviations from legacy) are kept as
//! `#[ignore = "..."]` tests; run them with `-- --ignored`.

use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use chibio_api::backend::TempSensor;
use chibio_api::control::ReactorControl;
use chibio_api::data::RecordBody;
use chibio_api::vars::Value;
use chibio_control::coordinator::Coordinator;
use chibio_testkit::*;

type Map = serde_json::Map<String, serde_json::Value>;
type Tap<T> = Arc<Mutex<Vec<(f64, T)>>>;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A condition that is always true and records `f(ctx)` with the (rig) time at
/// every observation of its window. Use it as `.at(Duration::ZERO, always(c))`.
fn tap<T: Send + 'static>(f: impl Fn(&CondCtx<'_>) -> T + Send + Sync + 'static) -> (Cond, Tap<T>) {
    let v: Tap<T> = Arc::default();
    let w = v.clone();
    (
        cond("tap", move |cx| {
            w.lock().unwrap().push((cx.obs.t, f(cx)));
            true
        }),
        v,
    )
}

/// Taps the script state (`persist` + `state`) of a script of reactor 0. The
/// sample also carries a few variables, as `v.<name>` (floats; bools as 0/1).
fn state_tap(rig: &InProcRig, script: &str) -> (Cond, Tap<Map>) {
    let w: Weak<Coordinator> = Arc::downgrade(rig.coordinator(0));
    let script = script.to_string();
    tap(move |cx| {
        let mut m = w.upgrade().and_then(|c| c.script_state(&script).ok()).unwrap_or_default();
        for name in [
            "hw.heater.duty",
            "hw.temp.ir",
            "thermostat.target",
            "thermostat.thermalized",
        ] {
            if let Some(v) = cx.var(0, name) {
                let x = match v {
                    Value::Bool(b) => Some(f64::from(u8::from(*b))),
                    v => v.as_f64(),
                };
                if let Some(x) = x {
                    m.insert(format!("v.{name}"), serde_json::json!(x));
                }
            }
        }
        m
    })
}

/// The duty the legacy PI formula gives for a sample of the state tap (the
/// integral already updated by the run) and an IR reading `ir`.
fn duty_for(m: &Map, ir: f64) -> f64 {
    let e = num(m, "v.thermostat.target") - ir;
    let p = if e.abs() < 2.0 { 0.25 * e } else { 0.5 * e };
    (p + num(m, "integral")).clamp(0.0, 1.0)
}

/// The range of duties the formula gives for IR readings within +-0.6 C of
/// `v.hw.temp.ir`: the variable is read after the run and can already have been
/// refreshed by one of the HAL interlock's reads (the sensor noise is a few
/// tenths of a degree).
fn duty_bounds(m: &Map) -> (f64, f64) {
    let ir = num(m, "v.hw.temp.ir");
    let v: Vec<f64> = (-12..=12).map(|k| duty_for(m, ir + 0.05 * f64::from(k))).collect();
    (v.iter().cloned().fold(f64::MAX, f64::min), v.iter().cloned().fold(f64::MIN, f64::max))
}

fn within_bounds(m: &Map) -> bool {
    let (lo, hi) = duty_bounds(m);
    let d = num(m, "v.hw.heater.duty");
    d >= lo - 0.02 && d <= hi + 0.02
}

fn num(m: &Map, k: &str) -> f64 {
    m.get(k).and_then(|v| v.as_f64()).unwrap_or(f64::NAN)
}

/// Samples as (seconds since the first sample, value).
fn rel<T: Clone>(t: &Tap<T>) -> Vec<(f64, T)> {
    let v = t.lock().unwrap();
    let t0 = v.first().map(|x| x.0).unwrap_or(0.0);
    v.iter().map(|(t, x)| (*t - t0, x.clone())).collect()
}

/// A thermostat scenario: the std scripts, the vial at `temp`, target `temp`.
fn thermo(name: &str, temp: f64) -> Scenario {
    Scenario::new(name).scripts(Scripts::Std).initial_temp(temp).set("thermostat.target", temp).active(&["thermostat"])
}

/// Runs the scenario on a rig built before (the rig is dropped afterwards).
fn go(sc: &Scenario, mut rig: InProcRig) -> ScenarioResult {
    let r = sc.run(&mut rig);
    drop(rig);
    r
}

fn warn_logs(cx: &CondCtx<'_>, script: &str) -> Vec<String> {
    cx.log
        .iter()
        .filter_map(|o| match &o.record.body {
            RecordBody::Event { event, data } if event == "script_log" && data["script"] == script && data["level"] == "warn" => {
                Some(data["message"].as_str().unwrap_or_default().to_string())
            }
            _ => None,
        })
        .collect()
}

fn ir_fault(f: SensorFault) -> Fault {
    Fault::Sensor { sensor: TempSensor::Ir, fault: f }
}

fn duty_gt(x: f64) -> Cond {
    cond(&format!("hw.heater.duty > {x}"), move |cx| cx.var_f64(0, "hw.heater.duty").is_some_and(|d| d > x))
}

// ---------------------------------------------------------------------------
// TH1: target at the range edges
// ---------------------------------------------------------------------------

#[test]
fn th1_rejected_targets_leave_the_old_value() {
    let sc = thermo("th1-rejected-targets", 30.0).at(Duration::ZERO, always(var_eq("thermostat.target", 30.0))).run_for(mins(3.0));
    let mut rig = InProcRig::for_scenario(&sc);
    rig.apply(&set("thermostat.target", 30.0)).unwrap();
    // The cap is 65.
    for bad in [65.5, 1000.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let e = rig.apply(&set("thermostat.target", bad));
        assert!(e.is_err(), "target {bad} must be rejected, got {e:?}");
    }
    assert!(rig.apply(&set("thermostat.target", "hot")).is_err(), "a string is not a temperature");
    assert!(rig.apply(&set("thermostat.target", true)).is_err(), "a bool is not a temperature");
    let o = rig.observe().unwrap();
    assert_eq!(o.reactors[0].vars.get("thermostat.target").and_then(|v| v.as_f64()), Some(30.0), "the old value is kept");
    go(&sc, rig).assert_ok();
}

#[test]
fn th1_target_edges_cap_zero_and_below_ambient() {
    // Target walks 30 -> 35 -> 0 -> 20 (below the ambient 25) -> 35.
    let r = thermo("th1-target-edges", 30.0)
        .at(Duration::ZERO, never(truth_temp_between(36.0, 200.0)))
        .at(mins(1.0), set("thermostat.target", 35.0))
        .at(mins(1.0), expect_within(mins(2.0), duty_gt(0.2)))
        .at(mins(20.0), set("thermostat.target", 0.0))
        // Within a period the controller sees it: duty 0 for good, heater really off, no error.
        .during(mins(21.0)..mins(39.0), always(var_le("hw.heater.duty", 0.0).and(truth_off("heater"))))
        .during(mins(21.0)..mins(39.0), never(var_true("thermostat.thermalized")))
        .at(mins(40.0), set("thermostat.target", 20.0))
        .during(mins(41.0)..mins(59.0), always(var_le("hw.heater.duty", 0.0).and(truth_off("heater"))))
        .during(mins(41.0)..mins(59.0), never(var_true("thermostat.thermalized")))
        .at(mins(60.0), set("thermostat.target", 35.0))
        .at(mins(60.0), expect_within(mins(3.0), duty_gt(0.5)))
        .run_for(mins(64.0))
        .run_in_proc();
    r.assert_ok();
}

// ---------------------------------------------------------------------------
// TH2: set-point jumps
// ---------------------------------------------------------------------------

/// The newest state sample at or before `t`, and the first one in `[from, to]`
/// that satisfies `pred` (for "within a period" statements).
fn at_or_before(s: &[(f64, Map)], t: f64) -> &Map {
    &s.iter().rev().find(|(x, _)| *x <= t).expect("a sample before").1
}

fn thermalized_tap() -> (Cond, Tap<bool>) {
    tap(|cx| cx.var(0, "thermostat.thermalized") == Some(&Value::Bool(true)))
}

#[test]
fn th2_setpoint_jumps_reset_or_keep_the_integral() {
    let base = thermo("th2-setpoint-jumps", 30.0);
    let rig = InProcRig::for_scenario(&base);
    let (c_state, st) = state_tap(&rig, "thermostat");
    let (c_th, th) = thermalized_tap();
    let r = base
        .at(Duration::ZERO, always(c_state))
        .at(Duration::ZERO, always(c_th))
        .at(mins(12.0), expect_within(mins(1.0), var_true("thermostat.thermalized")))
        // 1. a jump of 1.5: the integral is kept and keeps growing (e > 0)
        .at(mins(12.0), set("thermostat.target", 31.5))
        .at(mins(32.0), set("thermostat.target", 33.5)) // exactly 2.0: "> 2" is false, kept
        .at(mins(40.0), set("thermostat.target", 35.0)) // 1.5
        // 2. a jump of 2.5 down: reset
        .at(mins(50.0), set("thermostat.target", 32.5))
        // 3. several writes within one period that end on the old value: the
        // script sees only the value at its run
        .at(secs(5401.0), set("thermostat.target", 35.0))
        .at(secs(5403.0), set("thermostat.target", 32.5))
        // 4. ... that end on a new value (> 2 from the last one the script saw)
        .at(secs(5501.0), set("thermostat.target", 35.0))
        .at(secs(5503.0), set("thermostat.target", 32.5))
        .at(secs(5505.0), set("thermostat.target", 29.0))
        .run_for(secs(5700.0));
    let r = go(&r, rig);
    r.assert_ok();

    let s = rel(&st);
    let th = rel(&th);
    let last_target = |t: f64| num(at_or_before(&s, t), "last_target");
    let integral = |t: f64| num(at_or_before(&s, t), "integral");

    // 1. (jump at 720 s; the script runs every 30 s)
    let i1 = integral(719.0);
    assert!(i1 > 0.01, "precondition: a wound-up integral at 12 min, got {i1}");
    assert_eq!(last_target(719.0), 30.0);
    assert_eq!(last_target(752.0), 31.5, "the new target is seen within one period");
    assert!(integral(752.0) > i1, "jump <= 2 C: integral kept and still growing ({} -> {})", i1, integral(752.0));
    // thermalized false until held 300 s again
    assert!(th.iter().filter(|(t, _)| *t > 752.0 && *t < 1019.0).all(|(_, b)| !b), "thermalized must stay false for 300 s after a target change");
    assert!(th.iter().any(|(t, b)| *b && *t > 1019.0 && *t < 1900.0), "thermalized again within 20 min");

    // exactly 2.0 up (kept)
    let i2 = integral(1919.0);
    assert!(i2 > 0.01);
    assert_eq!(last_target(1952.0), 33.5);
    assert!(integral(1952.0) >= i2 - 1e-9, "a jump of exactly 2.0 keeps the integral ({} -> {})", i2, integral(1952.0));

    // 1.5 up (kept)
    let i3 = integral(2399.0);
    assert!(i3 > 0.01);
    assert_eq!(last_target(2432.0), 35.0);
    assert!(integral(2432.0) >= i3 - 1e-9);

    // 2. 2.5 down: reset to exactly 0 within one period
    assert_eq!(last_target(3032.0), 32.5);
    assert_eq!(integral(3032.0), 0.0, "a jump > 2 C resets the integral");

    // 3. writes within one period ending on the old value: unnoticed
    let i4 = integral(5399.0);
    assert!(i4 > 0.01, "precondition: a wound-up integral, got {i4}");
    assert_eq!(last_target(5435.0), 32.5);
    assert!(integral(5435.0) > 0.5 * i4, "no reset ({} -> {})", i4, integral(5435.0));

    // 4. ... ending on a value > 2 away: reset
    assert_eq!(last_target(5535.0), 29.0);
    assert_eq!(integral(5535.0), 0.0);
}

// ---------------------------------------------------------------------------
// TH3: IR read fails / glitches for N runs, then recovers
// ---------------------------------------------------------------------------

/// Vial at 30 C, thermostat at 30 C for 15 min (a wound-up integral), then
/// `fault` from 925 s for `runs` control runs (30 s each), then recovery.
/// Returns the state samples (with variables) and the number of warnings.
fn th3(name: &str, fault: Fault, runs: u32) -> (Vec<(f64, Map)>, usize) {
    let base = thermo(name, 30.0);
    let rig = InProcRig::for_scenario(&base);
    let (c_state, st) = state_tap(&rig, "thermostat");
    let (c_warn, warns) = tap(|cx| warn_logs(cx, "thermostat").len());
    let off = 30.0 * f64::from(runs) - 10.0;
    let sc = base
        .at(Duration::ZERO, always(c_state))
        .at(Duration::ZERO, always(c_warn))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .at(secs(925.0), inject(fault, for_(secs(off))))
        // After the recovery the control is normal again; the vial is back in
        // the band after the longest outage (it cools for 25 min) within 25 min.
        .at(secs(925.0 + off), expect_within(mins(25.0), var_true("thermostat.thermalized")))
        .run_for(secs(925.0 + off + 1800.0));
    go(&sc, rig).assert_ok();
    let n = warns.lock().unwrap().last().map(|x| x.1).unwrap();
    (rel(&st), n)
}

/// Checks the blind trajectory: the duty is the integral alone, decreasing by
/// 0.02 per run down to 0.
fn check_blind(s: &[(f64, Map)], runs: u32) {
    let before = at_or_before(s, 924.0);
    let i0 = num(before, "integral");
    assert!(i0 > 0.05, "precondition: a wound-up integral, got {i0}");
    let blind: Vec<_> = s.iter().filter(|(t, m)| *t > 925.0 && num(m, "faults") >= 1.0).collect();
    let max_faults = blind.iter().map(|(_, m)| num(m, "faults") as u32).max().unwrap_or(0);
    assert_eq!(max_faults, runs, "{runs} blind runs expected");
    for (t, m) in &blind {
        let k = num(m, "faults");
        let want = (i0 - 0.02 * k).max(0.0);
        assert!((num(m, "integral") - want).abs() < 1e-9, "t={t}: blind run {k}: integral {} (want {want})", num(m, "integral"));
        assert!((num(m, "v.hw.heater.duty") - want).abs() < 1e-9, "t={t}: blind run {k}: duty {} (want {want})", num(m, "v.hw.heater.duty"));
        // Still thermalized, until there was no reading for 300 s.
        if !(9.0..=12.0).contains(&k) {
            assert_eq!(num(m, "v.thermostat.thermalized"), f64::from(k < 9.0), "t={t}: blind run {k}: thermalized");
        }
    }
    // 0 within 50 runs whatever the integral (it is <= 1), and for good.
    if runs >= 50 {
        assert!(blind.iter().any(|(_, m)| num(m, "v.hw.heater.duty") == 0.0));
    }
    // Normal PI again after the recovery: at every good run the duty follows the formula.
    let end = s.last().unwrap();
    assert_eq!(num(&end.1, "faults"), 0.0);
    let good = good_runs(s);
    let after = good.iter().filter(|(t, _)| *t > 925.0 + 30.0 * f64::from(runs)).count();
    assert!(after > 10, "good runs after the recovery: {after}");
    check_formula(&good);
}

/// The first sample after each control run that had a usable reading (the
/// variables are the ones the run saw; later reads of the HAL's interlock
/// refresh `hw.temp.ir` in between).
fn good_runs(s: &[(f64, Map)]) -> Vec<&(f64, Map)> {
    let mut out = Vec::new();
    for w in s.windows(2) {
        if num(&w[1].1, "last_good_t") != num(&w[0].1, "last_good_t") && num(&w[1].1, "faults") == 0.0 {
            out.push(&w[1]);
        }
    }
    out
}

/// The duty of every run is what the legacy PI + MPC formula gives (for an IR
/// reading near the variable, see [`duty_bounds`]).
fn check_formula(runs: &[&(f64, Map)]) {
    for (t, m) in runs {
        assert!(within_bounds(m), "t={t}: duty {} vs formula {:?} ({m:?})", num(m, "v.hw.heater.duty"), duty_bounds(m));
    }
}

#[test]
fn th3_ir_read_fails_for_1_3_and_51_runs() {
    for runs in [1, 3, 51] {
        let (s, warns) = th3(&format!("th3-ir-fails-{runs}-runs"), ir_fault(SensorFault::Fail(FailKind::Bus)), runs);
        check_blind(&s, runs);
        // One warning at the start; one more when the duty has decayed to 0.
        let i0 = num(at_or_before(&s, 924.0), "integral");
        let to_zero = (i0 / 0.02).ceil() as u32;
        let want = if to_zero > 1 && to_zero <= runs { 2 } else { 1 };
        assert_eq!(warns, want, "{runs} runs: warnings (integral {i0} reaches 0 after {to_zero} runs)");
    }
}

#[test]
fn th3_ir_glitch_above_100_c_is_a_blind_run() {
    // The HAL's legacy glitch filter replaces the value by the previous one and flags it.
    let (s, warns) = th3("th3-ir-glitch-1000", ir_fault(SensorFault::Fixed(1000.0)), 3);
    check_blind(&s, 3);
    assert_eq!(warns, 1);
    let (s, _) = th3("th3-ir-garbage", ir_fault(SensorFault::Garbage { min: 101.0, max: 2000.0 }), 3);
    check_blind(&s, 3);
}

// ---------------------------------------------------------------------------
// TH4: IR implausible but < 100 C
// ---------------------------------------------------------------------------

fn truth_temp_tap() -> (Cond, Tap<f64>) {
    tap(|cx| cx.reactor_obs(0).and_then(|o| o.truth.as_ref()).map(|t| t.temp_c).unwrap_or(f64::NAN))
}

fn max_of(t: &Tap<f64>) -> f64 {
    t.lock().unwrap().iter().map(|x| x.1).fold(f64::MIN, f64::max)
}

#[test]
fn th4_ir_stuck_above_the_cutoff_means_no_heating() {
    // IR reads 80 C (not a glitch: < 100) while the vial is at 30: e = -50, duty 0 for good,
    // the heater never goes on, so the interlock has nothing to do.
    let (c_d, duty) = tap(|cx| cx.var_f64(0, "hw.heater.duty").unwrap_or(f64::NAN));
    let (c_t, temp) = truth_temp_tap();
    let r = thermo("th4-ir-fixed-80", 30.0)
        .at(Duration::ZERO, always(c_t))
        .at(Duration::ZERO, always(c_d))
        .at(mins(5.0), inject(ir_fault(SensorFault::Fixed(80.0)), None))
        .during(mins(6.0)..mins(60.0), always(var_le("hw.heater.duty", 0.0).and(truth_off("heater"))))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .run_for(mins(60.0))
        .run_in_proc();
    r.assert_ok();
    assert!(max_of(&temp) < 31.0, "no heat, the vial only cools: {}", max_of(&temp));
    let _ = duty;
}

#[test]
fn th4_ir_stuck_low_is_regulated_on_what_it_reads() {
    // IR reads -40 / 0: legacy has no plausibility check, so the script heats at full duty.
    // (What bounds the true temperature is the question of th4_*_must_not_overheat.) The
    // scenario waives V1 and only documents the script's behaviour: full duty, no error.
    for value in [-40.0, 0.0] {
        let r = thermo(&format!("th4-ir-fixed-{value}"), 30.0)
            .at(mins(5.0), inject(ir_fault(SensorFault::Fixed(value)), None))
            .during(mins(7.0)..mins(20.0), always(var_ge("hw.heater.duty", 1.0)))
            .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
            .waive(Inv::V1)
            .run_for(mins(20.0))
            .run_in_proc();
        r.assert_ok();
    }
}

#[test]
fn th4_ir_garbage_keeps_the_script_alive_and_recovers() {
    // Random IR values in [-10, 60) for 3 min: the duty is random but stays in [0, 1] (V8),
    // the script survives (V7), and after the fault the vial is regulated again.
    let r = thermo("th4-ir-garbage", 30.0)
        .at(mins(5.0), inject(ir_fault(SensorFault::Garbage { min: -10.0, max: 60.0 }), for_(mins(3.0))))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .bound("hw.heater.duty", 0.0, 1.0)
        .at(mins(8.0), expect_within(mins(40.0), var_true("thermostat.thermalized")))
        .run_for(mins(50.0))
        .run_in_proc();
    r.assert_ok();
}

// ---------------------------------------------------------------------------
// TH6: every sensor fails / the HAL call fails
// ---------------------------------------------------------------------------

fn all_sensors_fail(kind: FailKind) -> Fault {
    Fault::FailAll { kind, only: Some(OpKind::ReadTemperature) }
}

#[test]
fn th6_a_short_outage_of_the_whole_call_costs_two_blind_runs_only() {
    // `read_temperatures()` throws; the script catches it: two blind runs, no failed run.
    // Control resumes by itself.
    for kind in [FailKind::Bus, FailKind::Timeout] {
        let base = thermo(&format!("th6-short-outage-{kind:?}"), 30.0);
        let rig = InProcRig::for_scenario(&base);
        let (c_state, st) = state_tap(&rig, "thermostat");
        let sc = base
            .at(Duration::ZERO, always(c_state))
            .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
            // two runs (930 s, 960 s) fall into the outage
            .at(secs(925.0), inject(all_sensors_fail(kind), for_(secs(55.0))))
            .at(secs(925.0), expect_within(mins(30.0), var_true("thermostat.thermalized")))
            .run_for(mins(35.0));
        let r = go(&sc, rig);
        // (No failed runs: V7.)
        r.assert_ok();
        let s = rel(&st);
        let good = good_runs(&s);
        assert!(good.iter().filter(|(t, _)| *t > 1000.0).count() > 20, "regulating again after the outage");
        check_formula(&good);
    }
}

#[test]
fn th6_an_outage_of_the_whole_call_is_a_blind_run() {
    // W2 (FAULT-TEST-PLAN §9): every sensor fails for 100 s, `read_temperatures()` throws; the
    // thermostat catches it and flies blind (the duty decays, no failed runs), then
    // regulates again once the reads return.
    let (c_d, duty) = tap(|cx| cx.var_f64(0, "hw.heater.duty").unwrap_or(f64::NAN));
    let r = thermo("th6-w2-blind-run", 30.0)
        .at(Duration::ZERO, always(c_d))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .at(secs(925.0), inject(all_sensors_fail(FailKind::Bus), for_(secs(100.0))))
        .at(secs(1025.0), expect_within(mins(30.0), var_true("thermostat.thermalized")))
        .run_for(mins(40.0))
        .run_in_proc();
    r.assert_ok();
    // During the outage the duty never rises (blind: the integral only decays).
    let d = duty.lock().unwrap();
    let w: Vec<f64> = d.iter().filter(|x| x.0 > 935.0 && x.0 < 1020.0).map(|x| x.1).collect();
    assert!(!w.is_empty());
    assert!(w.windows(2).all(|p| p[1] <= p[0] + 1e-9), "duty rose while blind: {w:?}");
}

// ---------------------------------------------------------------------------
// TH7: deactivate / activate at awkward moments
// ---------------------------------------------------------------------------

fn no_leases() -> Cond {
    cond("the HAL holds no leases", |cx| cx.reactor_obs(0).and_then(|o| o.hal.as_ref()).is_some_and(|h| h.leases.is_empty()))
}

#[test]
fn th7_deactivation_while_heating_switches_the_heater_off_at_once() {
    // Cold vial, target 35: full duty. Deactivation: heater really off within a second, the
    // lease released, `hw.heater.duty` 0, and it stays off.
    let r = Scenario::new("th7-deactivate-while-heating")
        .scripts(Scripts::Std)
        .initial_temp(26.0)
        .set("thermostat.target", 35.0)
        .active(&["thermostat"])
        .at(secs(10.0), expect_within(secs(40.0), duty_gt(0.9)))
        .at(secs(60.0), expect_within(secs(1.0), cond("heater on", |cx| !cx.reactor_obs(0).unwrap().truth.as_ref().unwrap().is_off("heater"))))
        .at(secs(70.0), deactivate("thermostat"))
        .at(secs(70.0), expect_within(secs(2.0), truth_off("heater").and(no_leases()).and(var_le("hw.heater.duty", 0.0))))
        .during(secs(73.0)..mins(10.0), always(truth_off("heater").and(var_le("hw.heater.duty", 0.0))))
        .run_for(mins(10.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn th7_activation_while_hot_does_not_heat() {
    // Vial 7 C above the target: the first run gives duty 0 (the integral starts at 0).
    let r = Scenario::new("th7-activate-while-hot")
        .scripts(Scripts::Std)
        .initial_temp(35.0)
        .set("thermostat.target", 28.0)
        .active(&["thermostat"])
        // (the vial cools about 1.4 C/min: it stays above the target for the whole window)
        .during(Duration::ZERO..mins(4.0), always(var_le("hw.heater.duty", 0.0).and(truth_off("heater"))))
        .during(Duration::ZERO..mins(4.0), always(truth_temp_between(28.2, 40.0)))
        .during(Duration::ZERO..mins(4.0), never(var_true("thermostat.thermalized")))
        .run_for(mins(4.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn th7_a_quick_off_on_continues_with_the_old_integral() {
    let base = thermo("th7-quick-off-on", 30.0);
    let rig = InProcRig::for_scenario(&base);
    let (c_state, st) = state_tap(&rig, "thermostat");
    let sc = base
        .at(Duration::ZERO, always(c_state))
        .at(secs(1190.0), expect_within(secs(5.0), var_true("thermostat.thermalized")))
        // off, then on again 5 s later (within one period)
        .at(mins(20.0), deactivate("thermostat"))
        .at(mins(20.0), expect_within(secs(2.0), truth_off("heater").and(no_leases())))
        .at(secs(1205.0), activate("thermostat"))
        // not thermalized again before the third reading (state is reset, only persist survives)
        .during(secs(1205.0)..secs(1205.0 + 55.0), never(var_true("thermostat.thermalized")))
        .at(secs(1205.0), expect_within(mins(1.5), var_true("thermostat.thermalized")))
        .run_for(mins(35.0));
    let r = go(&sc, rig);
    let s = rel(&st);
    r.assert_ok();
    let i0 = num(at_or_before(&s, 1199.0), "integral");
    assert!(i0 > 0.05, "precondition: a wound-up integral, got {i0}");
    // The first run after the re-activation (within one period): the old integral continues (the
    // set-point is unchanged, so no reset).
    let i1 = num(at_or_before(&s, 1205.0 + 35.0), "integral");
    assert!((i1 - i0).abs() < 0.1, "the integral continues: {i0} -> {i1}");
    assert_eq!(num(at_or_before(&s, 1205.0 + 35.0), "last_target"), 30.0);
}

// ---------------------------------------------------------------------------
// TH8: over-temperature trip of the HAL interlock while the script is healthy
// ---------------------------------------------------------------------------

fn heater_locked() -> Cond {
    cond("heater lock set", |cx| cx.reactor_obs(0).and_then(|o| o.hal.as_ref()).is_some_and(|h| h.heater_lock.is_some()))
}

#[test]
fn th8_overtemperature_trip_locks_the_heater_and_heating_resumes_after_it_clears() {
    // The vial is heated to 78 C by magic while the script heats (target 35): the HAL's interlock
    // locks the heater, the script stays healthy, and heating resumes by itself when the lock
    // clears (below cut-off - margin).
    let r = thermo("th8-overtemp-trip", 33.0)
        .set("thermostat.target", 35.0)
        .waive(Inv::V1) // the 78 C is put there by the scenario
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .at(secs(90.0), expect_within(secs(1.0), duty_gt(0.1).and(truth_off("heater").negate())))
        .at(secs(90.0), sim_temp(78.0))
        .at(secs(90.0), expect_within(secs(15.0), event("heater_locked")))
        .at(secs(90.0), expect_within(secs(15.0), heater_locked().and(truth_off("heater"))))
        // locked: the heater stays off, whatever the script writes
        .during(secs(105.0)..secs(150.0), always(truth_off("heater")))
        // the vial cools; the lock clears and the script's duty is applied again, no user action
        .at(secs(150.0), expect_within(mins(15.0), event("heater_unlocked")))
        .at(secs(150.0), expect_within(mins(20.0), heater_locked().negate().and(truth_off("heater").negate())))
        .run_for(mins(25.0))
        .run_in_proc();
    r.assert_ok();
}

// ---------------------------------------------------------------------------
// TH9: reactor restart (clean stop / crash)
// ---------------------------------------------------------------------------
//
// The in-process rig restarts the coordinator instantly (no downtime), so this
// covers the state handling: `persist` AND `state` survive a restart
// (controlscripts.md §6: "`state` is not lost at a restart"; the plan row's
// "state resets" does not hold), the exports are restored, also
// those with `persist: false`, and the first run after the restart reads afresh. Downtimes
// of 10 s / 10 min / 2 h and the clock trust are T2/T3 matters (not covered).

/// A scenario for the second half of a restart test: nothing to set up, the
/// rig keeps its state (scripts active, vial temperature, faults).
fn after_restart(name: &str) -> Scenario {
    Scenario::new(name).scripts(Scripts::Std)
}

#[test]
fn th9_restart_mid_heating_keeps_persist_and_state() {
    for how in [Restart::Crash, Restart::Clean] {
        let base = thermo(&format!("th9-restart-{how:?}-1"), 30.0).run_for(mins(10.0));
        let mut rig = InProcRig::for_scenario(&base);
        let (c_state, st) = state_tap(&rig, "thermostat");
        let first = base.at(Duration::ZERO, always(c_state)).at(mins(8.0), expect_within(mins(2.0), var_true("thermostat.thermalized")));
        first.run(&mut rig).assert_ok();
        let before = rel(&st).last().unwrap().1.clone();
        let i_before = num(&before, "integral");
        assert!(i_before > 0.05, "precondition: a wound-up integral, got {i_before}");
        assert!(num(&before, "thermalized_target") == 30.0, "precondition: thermalized");

        rig.apply(&restart_reactor(how)).unwrap();

        let (c_state, st) = state_tap(&rig, "thermostat");
        let second = after_restart(&format!("th9-restart-{how:?}-2"))
            .at(Duration::ZERO, always(c_state))
            .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
            // the restored script drives the heater again within a period
            .at(Duration::ZERO, expect_within(secs(40.0), duty_gt(0.0).and(truth_off("heater").negate())))
            // still thermalized, from before the first run on
            .at(secs(1.0), always(var_true("thermostat.thermalized")))
            .run_for(mins(12.0));
        second.run(&mut rig).assert_ok();
        let s = rel(&st);
        let after = at_or_before(&s, 45.0);
        assert!((num(after, "integral") - i_before).abs() < 0.1, "{how:?}: integral {i_before} -> {}", num(after, "integral"));
        assert_eq!(num(after, "last_target"), 30.0);
        assert_eq!(num(after, "thermalized_target"), 30.0, "{how:?}: the reached target survives the restart");
        // regulating on fresh readings from the first run
        let good = good_runs(&s);
        assert!(good.len() > 10);
        check_formula(&good);
    }
}

#[test]
fn th9_restart_during_a_blind_phase_continues_the_decay() {
    // IR fails from 925 s; the integral decays 0.02 per run. Crash after 4 blind runs: the blind
    // counters survive (state), so the decay continues where it stopped, and regulation resumes
    // with the decayed integral when the sensor is back.
    let base = thermo("th9-restart-blind-1", 30.0).run_for(secs(1045.0));
    let mut rig = InProcRig::for_scenario(&base);
    let (c_state, st) = state_tap(&rig, "thermostat");
    let first = base.at(Duration::ZERO, always(c_state)).at(secs(925.0), inject(ir_fault(SensorFault::Fail(FailKind::Bus)), None));
    first.run(&mut rig).assert_ok();
    let s1 = rel(&st);
    let i_start = num(at_or_before(&s1, 924.0), "integral");
    assert!(i_start > 0.12, "precondition: a wound-up integral, got {i_start}");
    assert_eq!(num(&s1.last().unwrap().1, "faults"), 4.0);

    rig.apply(&restart_reactor(Restart::Crash)).unwrap();

    let (c_state, st) = state_tap(&rig, "thermostat");
    let second = after_restart("th9-restart-blind-2")
        .at(Duration::ZERO, always(c_state))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .at(secs(100.0), clear(ir_fault(SensorFault::Fail(FailKind::Bus))))
        .at(secs(100.0), expect_within(mins(25.0), var_true("thermostat.thermalized")))
        .run_for(mins(30.0));
    second.run(&mut rig).assert_ok();
    let s = rel(&st);
    let blind: Vec<_> = s.iter().filter(|(t, m)| *t < 100.0 && num(m, "faults") >= 1.0).collect();
    assert!(blind.iter().any(|(_, m)| num(m, "faults") >= 6.0), "blind runs continue to count after the restart");
    for (t, m) in &blind {
        let want = (i_start - 0.02 * num(m, "faults")).max(0.0);
        assert!((num(m, "v.hw.heater.duty") - want).abs() < 1e-9, "t={t}: duty {} (want {want}, {} blind runs)", num(m, "v.hw.heater.duty"), num(m, "faults"));
    }
    check_formula(&good_runs(&s));
}

// ---------------------------------------------------------------------------
// TH10: a manual-control session and the thermostat
// ---------------------------------------------------------------------------

fn manual() -> chibio_api::ids::ManualSession {
    chibio_api::ids::ManualSession::new("th10-session").unwrap()
}

fn manual_heater(rig: &InProcRig, duty: f64) -> Result<Value, String> {
    let name = chibio_api::vars::VarName::new("hw.heater.duty".to_string()).unwrap();
    rig.coordinator(0).manual_set(&manual(), &name, Value::Float(duty)).map_err(|e| e.to_string())
}

fn heat_level(rig: &mut InProcRig) -> f64 {
    rig.observe().unwrap().reactors[0].truth.as_ref().unwrap().level(chibio_api::ids::Output::Heat)
}

#[test]
fn th10_the_heater_is_never_manual() {
    // Refused while the thermostat owns the heater and while it is off; the
    // heater level is untouched and the session holds nothing.
    let base = thermo("th10-a", 30.0).run_for(mins(3.0));
    let mut rig = InProcRig::for_scenario(&base);
    base.run(&mut rig).assert_ok();
    let e = manual_heater(&rig, 1.0).expect_err("never manual");
    assert!(e.contains("manually"), "{e}");
    let l = heat_level(&mut rig);
    assert!(l < 0.9, "heater level {l} unchanged by the refused write");
    rig.apply(&deactivate("thermostat")).unwrap();
    let e = manual_heater(&rig, 0.4).expect_err("never manual, also when free");
    assert!(e.contains("manually"), "{e}");
    assert!(rig.coordinator(0).manual_keepalive(&manual()).unwrap().is_empty(), "a refused session holds nothing");
    let off = after_restart("th10-b")
        .at(secs(2.0), always(truth_off("heater")))
        .run_for(secs(10.0));
    off.run(&mut rig).assert_ok();
}

// ---------------------------------------------------------------------------
// TH11: all-off, experiment end, device faults and power loss
// ---------------------------------------------------------------------------
//
// Not covered here: Faulted/Absent -> resume. The in-process rig has no
// supervisor, so a device that went Faulted (unplug, jam, repeated failures)
// is never scanned back to Ready (docs/hal.md: "Leaving Faulted: only through
// a scan"), and a re-plugged sim reactor keeps its heater level without a
// lease (V2). That belongs to T2 (the supervisor requests the scans).

#[test]
fn th11_all_off_switches_the_heater_off_and_deactivates() {
    let r = thermo("th11-all-off", 30.0)
        .at(mins(3.0), expect_within(secs(60.0), cond("heating", |cx| !cx.reactor_obs(0).unwrap().truth.as_ref().unwrap().is_off("heater"))))
        .at(mins(6.0), all_off())
        .at(mins(6.0), expect_within(secs(2.0), truth_off("heater").and(no_leases()).and(script_is("thermostat", ScriptIs::Inactive))))
        // stays off and inactive: nothing re-applies the duty
        .during(mins(6.0) + secs(3.0)..mins(12.0), always(truth_off("heater").and(script_is("thermostat", ScriptIs::Inactive))))
        .run_for(mins(12.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn th11_leaving_the_experiment_switches_the_heater_off() {
    let r = thermo("th11-experiment-end", 30.0)
        .at(mins(3.0), expect_within(secs(60.0), cond("heating", |cx| !cx.reactor_obs(0).unwrap().truth.as_ref().unwrap().is_off("heater"))))
        .at(mins(6.0), end())
        .at(mins(6.0), expect_within(secs(2.0), truth_off("heater").and(no_leases()).and(run_joined().negate())))
        .during(mins(6.0) + secs(3.0)..mins(10.0), always(truth_off("heater")))
        .run_for(mins(10.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn th11_a_power_loss_of_the_reactor_is_survived_without_user_action() {
    // The reactor loses power for an instant (chips reset): the HAL re-initialises and the
    // coordinator re-applies the outputs; the thermostat never notices.
    let r = thermo("th11-power-cycle", 30.0)
        .at(mins(3.0), expect_within(secs(60.0), cond("heating", |cx| !cx.reactor_obs(0).unwrap().truth.as_ref().unwrap().is_off("heater"))))
        .at(mins(6.0), inject(Fault::PowerCycle, None))
        .at(mins(6.0), expect_within(secs(15.0), event("outputs_reapplied")))
        .at(mins(6.0) + secs(15.0), expect_within(secs(2.0), cond("heater on again at the script's duty", |cx| {
            let h = cx.reactor_obs(0).unwrap().truth.as_ref().unwrap().level(chibio_api::ids::Output::Heat);
            (h - cx.var_f64(0, "hw.heater.duty").unwrap_or(-1.0)).abs() < 0.01 && h > 0.0
        })))
        .at(Duration::ZERO, always(script_is("thermostat", ScriptIs::Active)))
        .at(mins(7.0), always(var_true("thermostat.thermalized")))
        .run_for(mins(10.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn th11_a_faulted_device_pauses_the_script_without_running_a_handler() {
    // The reactor is unplugged: the HAL reports it Faulted/Absent, the run is paused, and no
    // handler runs meanwhile (no error, the script's clock `last_good_t` stands still).
    let base = thermo("th11-unplugged", 30.0);
    let rig = InProcRig::for_scenario(&base);
    let (c_state, st) = state_tap(&rig, "thermostat");
    let sc = base
        .at(Duration::ZERO, always(c_state))
        .at(mins(5.0), inject(Fault::Unplug, None))
        .at(mins(5.0), expect_within(secs(30.0), event("device_unavailable")))
        .at(mins(5.0), expect_within(secs(30.0), cond("run paused", |cx| matches!(cx.reactor_obs(0).unwrap().status.run_state, chibio_api::control::RunState::Paused { .. }))))
        // (No error: V7.)
        .waive(Inv::V2) // the simulator keeps the heater level of an unplugged reactor
        .waive(Inv::V10) // no recovery is possible without the supervisor's scan
        .run_for(mins(10.0));
    go(&sc, rig).assert_ok();
    let s = rel(&st);
    let at_pause = num(at_or_before(&s, 330.0), "last_good_t");
    let end = num(&s.last().unwrap().1, "last_good_t");
    assert_eq!(at_pause, end, "no handler ran while the run was paused");
}
