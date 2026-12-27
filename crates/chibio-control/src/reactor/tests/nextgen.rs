//! The standard scripts (`CHEMOSTAT`), and a variant of them in `nextgen/` (`TWO_CONDITIONS`),
//! against the simulator.

use super::*;
use chibio_api::ids::{Output, PumpId};
use chibio_api::backend::PumpDrive;

type Set = &'static [(&'static str, &'static str)];

const THERMOSTAT: &str = include_str!("../../../../../scripts/std/thermostat.rhai");

/// `stirring` has two conditions (measure, then drain); `turbidostat` pumps.
const TWO_CONDITIONS: Set = &[
    ("thermostat", THERMOSTAT),
    ("stirring", include_str!("nextgen/two_conditions/stirring.rhai")),
    ("od", include_str!("nextgen/two_conditions/od.rhai")),
    ("turbidostat", include_str!("nextgen/two_conditions/turbidostat.rhai")),
    ("fluorescence", include_str!("nextgen/two_conditions/fluorescence.rhai")),
];

/// `chemostat` stirs and pumps; `turbidostat` sets its pump rates.
const CHEMOSTAT: Set = &[
    ("thermostat", THERMOSTAT),
    ("chemostat", include_str!("../../../../../scripts/std/chemostat.rhai")),
    ("od", include_str!("../../../../../scripts/std/od.rhai")),
    ("turbidostat", include_str!("../../../../../scripts/std/turbidostat.rhai")),
    ("fluorescence", include_str!("../../../../../scripts/std/fluorescence.rhai")),
];

struct Run {
    rig: Rig,
    c: Arc<Reactor>,
}

impl Run {
    /// The scripts, on a warm culture of OD `od`, pump 1 being believed
    /// to deliver `flow` ml/s.
    fn new(scripts: Set, od: f64, flow: f64) -> Run {
        let r = Run::uncalibrated(scripts, od, flow);
        if r.c.store().get("od.calibrated").is_ok() {
            r.set("od.zero", Value::Float(20_000.0)); // (the simulator's)
            r.set("od.calibrated", Value::Bool(true));
        }
        r
    }

    fn uncalibrated(scripts: Set, od: f64, flow: f64) -> Run {
        let rig = Rig::with_poll(Duration::from_secs(10));
        rig.sim.set_temp(Slot::M0, 34.0);
        rig.sim.set_od(Slot::M0, od);
        let c = rig.reactor();
        rig.join_and_run(&c, rig.scripts(scripts), &[]);
        if scripts.iter().any(|(n, _)| *n == "turbidostat") {
            let owner = if scripts.iter().any(|(n, _)| *n == "chemostat") { "chemostat" } else { "turbidostat" };
            c.store().write(&format!("{owner}.flow"), Value::Float(flow), crate::store::Writer::Api).unwrap();
        }
        rig.start(&c, scripts);
        Run { rig, c }
    }

    fn od(&self) -> f64 {
        self.rig.sim.snapshot(Slot::M0).unwrap().od
    }

    fn set(&self, name: &str, v: Value) {
        self.c.store().write(name, v, crate::store::Writer::Runtime).unwrap();
    }

    fn calibrate(&self) {
        self.c.set_value("var/od.calibrate", PlainValue::Bool(true)).unwrap();
    }

    fn is(&self, name: &str) -> bool {
        self.c.store().get(name).unwrap() == Value::Bool(true)
    }

    fn var(&self, name: &str) -> f64 {
        self.c.store().get(name).unwrap().as_f64().unwrap()
    }

    /// The true OD, every 7 s for so many minutes.
    fn ods(&self, minutes: f64) -> Vec<f64> {
        (0..(minutes * 60.0 / 7.0) as usize)
            .map(|_| {
                self.rig.run_for(7.0);
                self.od()
            })
            .collect()
    }

    /// Ends the run; no script may have failed or logged a warning.
    fn finish(self) {
        self.finish_expecting(&[]);
    }

    /// Ends the run; no script may have failed or logged a warning other than
    /// one containing one of `expected`.
    fn finish_expecting(self, expected: &[&str]) {
        self.rig.stop(&self.c);
        assert!(failures(&self.rig).is_empty(), "failed runs: {:?}", failures(&self.rig));
        let warnings: Vec<_> = script_warnings(&self.rig)
            .into_iter()
            .filter(|(_, m)| !expected.iter().any(|x| m.contains(x)))
            .collect();
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
    }
}

fn stats(v: &[f64]) -> (f64, f64, f64) {
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    let (lo, hi) = v.iter().fold((f64::MAX, f64::MIN), |(l, h), x| (l.min(*x), h.max(*x)));
    (mean, lo, hi)
}

/// The culture grows to the target and stays there; after a disturbance in
/// either direction it returns.
#[test]
fn nextgen_turbidostat_holds_the_target() {
    turbidostat_holds_the_target(TWO_CONDITIONS);
}

#[test]
fn nextgen_chemostat_turbidostat_holds_the_target() {
    turbidostat_holds_the_target(CHEMOSTAT);
}

fn turbidostat_holds_the_target(scripts: Set) {
    let r = Run::new(scripts, 0.3, 4.0); // (pump 1's flow in the simulator)
    let mut minutes = 0;
    while r.od() < 0.5 {
        r.rig.run_for(60.0);
        minutes += 1;
        assert!(minutes < 120, "no growth: {}", r.od());
    }
    r.rig.run_for(1800.0);
    let (mean, lo, hi) = stats(&r.ods(360.0));
    eprintln!("{}: target 0.5 after {minutes} min; then 6 h: mean {mean:.4}, {lo:.4} .. {hi:.4}; {:.1} C, {:.2} ml", scripts[1].0,
        r.rig.sim.snapshot(Slot::M0).unwrap().temp_c, r.rig.sim.snapshot(Slot::M0).unwrap().volume_ml);
    assert!((mean - 0.5).abs() < 0.015, "mean {mean}");
    assert!(lo > 0.48 && hi < 0.53, "{lo} .. {hi}");
    assert!((r.var("od.value") - r.od()).abs() < 0.03, "{} vs {}", r.var("od.value"), r.od());
    assert!(r.var("fluorescence.emission") > 0.0);

    for od in [0.7, 0.4] {
        r.rig.sim.set_od(Slot::M0, od);
        let mut minutes = 0;
        while (r.od() - 0.5).abs() > 0.02 {
            r.rig.run_for(60.0);
            minutes += 1;
            assert!(minutes < 120, "does not return from {od}: {}", r.od());
        }
        eprintln!("{}: from {od} back at the target in {minutes} min", scripts[1].0);
        r.rig.run_for(600.0);
        let (mean, _, _) = stats(&r.ods(30.0));
        assert!((mean - 0.5).abs() < 0.015, "after {od}: {mean}");
    }

    // Another target.
    r.c.store().write("turbidostat.target", Value::Float(0.8), crate::store::Writer::Api).unwrap();
    r.rig.run_for(7200.0);
    let (mean, _, _) = stats(&r.ods(60.0));
    assert!((mean - 0.8).abs() < 0.025, "target 0.8: {mean}");
    r.finish();
}

/// If pump 1 is thought to deliver 10 ml/s (the simulator's gives 4), the doses are too small: it regulates, but above the target.
#[test]
fn nextgen_turbidostat_with_a_wrong_flow_settles_above_the_target() {
    turbidostat_with_a_wrong_flow_settles_above_the_target(TWO_CONDITIONS);
}

/// The same with legacy's PI controller: its integrals make up for the flow.
#[test]
fn nextgen_chemostat_turbidostat_corrects_a_wrong_flow() {
    let r = Run::new(CHEMOSTAT, 0.5, 10.0);
    r.rig.run_for(3.0 * 3600.0);
    let (mean, lo, hi) = stats(&r.ods(120.0));
    eprintln!("chemostat: flow 10 assumed: mean {mean:.4}, {lo:.4} .. {hi:.4}");
    assert!((mean - 0.5).abs() < 0.015 && hi - lo < 0.05, "{mean}, {lo} .. {hi}");
    r.finish();
}

/// A late run of the handler makes the proportional term smaller: it uses the real time
/// between two runs.
#[test]
fn nextgen_chemostat_turbidostat_uses_the_time_between_runs() {
    let r = Run::new(CHEMOSTAT, 0.5, 4.0);
    r.c.deactivate_script("od").unwrap(); // the test gives the readings
    let reading = |after: f64| {
        r.rig.run_for(after);
        r.c.store().write("od.value", Value::Float(0.52), crate::store::Writer::Runtime).unwrap();
        r.rig.run_for(0.5);
        r.var("chemostat.pump1_rate")
    };
    assert_eq!(reading(10.0), 0.0, "the first reading");
    // Integral 2 adds 0.01 x 0.02 per reading.
    // The share of the time; 240 ml/min is all the time.
    let p = |dt: f64| 0.7 * (0.52f64 / 0.5).ln() * 20.0 / (4.0 * dt);
    for (k, dt) in [60.0, 120.0, 60.0].into_iter().enumerate() {
        let (rate, want) = (reading(dt - 0.5), 240.0 * (p(dt) + 0.0002 * (k + 1) as f64));
        assert!((rate - want).abs() < 5e-3, "after {dt} s: {rate}, not {want}");
    }
    r.rig.stop(&r.c); // (not `finish`: late readings let a hold expire, which is a warning)
}

fn turbidostat_with_a_wrong_flow_settles_above_the_target(scripts: Set) {
    let r = Run::new(scripts, 0.5, 10.0);
    r.rig.run_for(3.0 * 3600.0);
    let (mean, lo, hi) = stats(&r.ods(120.0));
    eprintln!("{}: flow 10 assumed: mean {mean:.4}, {lo:.4} .. {hi:.4}", scripts[1].0);
    assert!((0.51..0.53).contains(&mean) && hi - lo < 0.04, "{mean}, {lo} .. {hi}");
    r.finish();
}

/// The order of things in a pause: settle, measure, drain, stir and feed.
#[test]
fn nextgen_stirring_pauses_for_measuring_and_draining() {
    stirring_pauses_for_measuring_and_draining(TWO_CONDITIONS);
}

#[test]
fn nextgen_chemostat_stirring_pauses_for_measuring_and_draining() {
    stirring_pauses_for_measuring_and_draining(CHEMOSTAT);
}

fn stirring_pauses_for_measuring_and_draining(scripts: Set) {
    let r = Run::new(scripts, 0.6, 4.0); // above the target: drains and feeds
    let sim = &r.rig.sim;
    let mut pauses: Vec<(f64, f64)> = Vec::new(); // (drained, pause) in s
    let (mut pause, mut drained, mut fed) = (0.0, 0.0, 0.0);
    r.rig.run_for(50.0);
    const DT: f64 = 0.1;
    for _ in 0..(300.0 / DT) as usize {
        r.rig.run_for(DT);
        let stirred = sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0;
        let drain = sim.pump_drive(Slot::M0, PumpId::P2).unwrap() == PumpDrive::Forward;
        let feed = sim.pump_drive(Slot::M0, PumpId::P1).unwrap() == PumpDrive::Forward;
        let laser = sim.output_level(Slot::M0, Output::Laser650).unwrap() > 0.0;
        assert!(!(drain && stirred), "drained while stirring");
        assert!(!(laser && (stirred || drain || feed)), "measured while stirring or pumping");
        if scripts[1].0 == "chemostat" {
            assert!(!feed || drain, "fed without draining");
        } else {
            assert!(!(drain && feed), "both pumps at once");
            assert!(!feed || drained > 0.0 || stirred, "fed before draining");
        }
        if feed { fed += DT; }
        if !stirred {
            pause += DT;
            if drain { drained += DT; }
        } else if pause > 0.0 {
            pauses.push((drained, pause));
            (pause, drained) = (0.0, 0.0);
        }
    }
    eprintln!("{}: pauses (drained, length): {pauses:.1?}; fed {fed:.1} s", scripts[1].0);
    assert_eq!(pauses.len(), 5);
    // One pause in five flushes the tubes of pump 2, for 15 s.
    let flushes = pauses.iter().filter(|(drained, _)| (14.0..16.0).contains(drained)).count();
    assert_eq!(flushes, (scripts[1].0 == "chemostat") as usize);
    for (drained, pause) in &pauses {
        assert!((4.0..45.0).contains(drained), "drained for {drained} s");
        // 5 s to settle, the measurements, the drain, and little else.
        assert!((drained + 5.5..drained + 15.0).contains(pause), "a pause of {pause} s");
    }
    assert!(fed > 0.3, "fed {fed} s");
    r.finish();
}

/// No OD, no medium: without `od` the pumps stay off and the stirrer
/// carries on.
#[test]
fn nextgen_no_medium_without_a_reading() {
    let scripts = TWO_CONDITIONS;
    let r = Run::new(scripts, 0.6, 4.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    r.rig.run_for(300.0);
    assert!(on(PumpId::P1) > 0.3);
    r.c.deactivate_script("od").unwrap();
    r.rig.run_for(90.0);
    let before = (on(PumpId::P1), on(PumpId::P2));
    let mut stirred = 0;
    for _ in 0..600 {
        r.rig.run_for(1.0);
        stirred += (r.rig.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0) as u32;
    }
    assert_eq!(before, (on(PumpId::P1), on(PumpId::P2)));
    assert!(stirred > 420, "stirred for {stirred} of 600 s");
    r.finish();
}

/// The same for the chemostat, whose rates would stay as they are.
#[test]
fn nextgen_chemostat_no_medium_without_a_reading() {
    let r = Run::new(CHEMOSTAT, 0.6, 4.0);
    let on = || {
        let p = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
        (p(PumpId::P1), p(PumpId::P2))
    };
    r.rig.run_for(300.0);
    assert!(on().0 > 0.3);
    r.c.deactivate_script("od").unwrap();
    r.rig.run_for(90.0);
    let before = on();
    // Pump 2 stops 10 minutes after the last medium.
    r.rig.run_for(600.0);
    let after = on();
    assert!(after.0 == before.0 && after.1 > before.1 + 30.0, "{before:?} {after:?}");
    r.rig.run_for(600.0);
    assert_eq!(after, on());
    r.rig.stop(&r.c); // (not `finish`: the turbidostat warns that no OD comes)
}

/// The calibration, once the button is pressed: waits for the temperature, then for the readings to settle. Until then
/// there is no OD and no pumping, but the raw readings are published.
#[test]
fn nextgen_od_calibrates_first() {
    let r = Run::uncalibrated(CHEMOSTAT, 0.0, 4.0);
    r.rig.sim.set_temp(Slot::M0, 25.0);
    let status = || r.c.store().get("od.status").unwrap().to_string();
    r.rig.run_for(120.0);
    assert!(status().contains("not calibrated"), "{}", status());
    // The raw readings are published before the calibration; the OD is not.
    assert!(r.var("od.raw") > 0.0 && r.var("od.spread") >= 0.0, "raw {}", r.var("od.raw"));
    assert_eq!(r.var("od.value"), 0.0);
    r.calibrate();
    let mut minutes = 0;
    while !r.is("thermostat.thermalized") {
        r.rig.run_for(60.0);
        minutes += 1;
        assert!(minutes < 60, "not warm");
        assert_eq!(r.var("od.readings"), 0.0);
        assert!(status().contains("waiting for the temperature"), "{}", status());
    }
    let warm = minutes;
    // While the target is not reached it waits, and keeps the readings.
    r.rig.run_for(300.0);
    assert!(r.var("od.readings") >= 4.0, "{}", status());
    r.set("thermostat.target", Value::Float(33.0));
    r.rig.run_for(90.0);
    assert!(!r.is("thermostat.thermalized") && status().contains("waiting for the temperature"), "{}", status());
    let kept = r.var("od.readings");
    assert!(kept >= 4.0);
    while !r.is("thermostat.thermalized") {
        r.rig.run_for(60.0);
        minutes += 1;
        assert!(minutes < 120, "not warm again");
        assert!(r.var("od.readings") >= kept);
    }
    minutes = 0;
    while !r.is("od.calibrated") {
        r.rig.run_for(60.0);
        minutes += 1;
        assert!(minutes < 40, "{}: error {}, drift {}", status(), r.var("od.error"), r.var("od.drift"));
    }
    let zero = r.var("od.zero");
    eprintln!("warm after {warm} min, calibrated {minutes} min after it was warm again: zero {zero:.0}");
    assert!(minutes + kept as u32 >= 19 && (zero / 20_000.0 - 1.0).abs() < 0.005, "{minutes} min, zero {zero}");
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    assert_eq!((on(PumpId::P1), on(PumpId::P2)), (0.0, 0.0));

    // Neither the temperature nor the true OD matters any more.
    r.rig.sim.set_od(Slot::M0, 0.3);
    r.set("od.true_od", Value::Float(1.0));
    r.rig.sim.set_temp(Slot::M0, 30.0);
    r.c.deactivate_script("od").unwrap();
    assert!(matches!(
        r.c.set_value("var/od.calibrate", PlainValue::Bool(true)),
        Err(chibio_api::control::ControlError::InvalidState { .. })
    ));
    r.c.activate_script("od").unwrap();
    r.rig.run_for(180.0);
    assert!((r.var("od.value") - r.od()).abs() < 0.02, "{} vs {}", r.var("od.value"), r.od());
    // Another calibration; switching the script off cancels it.
    r.calibrate();
    r.rig.run_for(90.0);
    assert!(!r.is("od.calibrated") && status().contains("calibration:"), "{}", status());
    r.c.deactivate_script("od").unwrap();
    r.c.activate_script("od").unwrap();
    r.rig.run_for(180.0);
    assert!(r.is("od.calibrated"));
    assert_eq!(r.var("od.zero"), zero);
    r.finish();
}

/// While the readings drift there is no calibration; and the true OD counts.
#[test]
fn nextgen_od_calibration_waits_for_the_drift_to_end() {
    let r = Run::uncalibrated(CHEMOSTAT, 0.0, 4.0);
    r.set("od.true_od", Value::Float(0.1));
    r.calibrate();
    let mut od = 0.2;
    let mut warm = 0;
    for minute in 0..90 {
        if minute == 60 {
            // Within these limits; but the drift is significant.
            r.set("od.max_drift", Value::Float(0.01));
            r.set("od.max_error", Value::Float(0.1));
        }
        od -= 0.001; // per minute
        r.rig.sim.set_od(Slot::M0, od);
        r.rig.run_for(60.0);
        warm += r.is("thermostat.thermalized") as u32;
        assert!(!r.is("od.calibrated"), "calibrated while drifting");
    }
    assert!(warm > 40, "warm for {warm} min");
    assert!((r.var("od.drift").abs() - 0.001).abs() < 0.0005, "{}", r.var("od.drift"));
    assert!(r.is("od.drifting"));
    let mut minutes = 0;
    while !r.is("od.calibrated") {
        r.rig.sim.set_od(Slot::M0, 0.1);
        r.rig.run_for(60.0);
        minutes += 1;
        assert!(minutes < 40, "never calibrated");
    }
    eprintln!("calibrated {minutes} min after the drift: zero {:.0}", r.var("od.zero"));
    assert!((r.var("od.zero") / 20_000.0 - 1.0).abs() < 0.01, "{}", r.var("od.zero"));
    r.finish();
}

/// Without the other scripts, the chemostat pumps at the rates that the user
/// sets.
#[test]
fn nextgen_chemostat_alone_pumps_at_the_set_rates() {
    let r = Run::new(CHEMOSTAT.split_at(2).0, 0.5, 0.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    r.rig.run_for(120.0);
    assert_eq!((on(PumpId::P1), on(PumpId::P2)), (0.0, 0.0));
    for (name, v) in [("chemostat.pump1_rate", 4.8), ("chemostat.pump2_rate", 36.0)] {
        r.c.store().write(name, Value::Float(v), crate::store::Writer::Api).unwrap();
    }
    r.rig.run_for(20.0 * 60.0);
    let (p1, p2) = (on(PumpId::P1), on(PumpId::P2));
    eprintln!("chemostat alone, 20 min: pump 1 {p1:.1} s, pump 2 {p2:.1} s");
    assert!((p1 - 24.0).abs() < 2.0 && (p2 - 204.0).abs() < 14.0, "{p1} s, {p2} s");
    r.finish();
}

/// The chemostat with `pump3_manual` and `pump4_manual`.
const MANUAL_PUMPS: Set = &[
    ("thermostat", THERMOSTAT),
    ("chemostat", include_str!("../../../../../scripts/std/chemostat.rhai")),
    ("pump3_manual", include_str!("../../../../../scripts/std/pump3_manual.rhai")),
    ("pump4_manual", include_str!("../../../../../scripts/std/pump4_manual.rhai")),
];

/// Pumps 3 and 4 run for their set times in every cycle, starting together
/// with the chemostat's pumps; at 0 s they stay off.
#[test]
fn manual_pumps_run_their_time_per_cycle_with_the_chemostat() {
    let r = Run::new(MANUAL_PUMPS, 0.5, 0.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    r.rig.run_for(120.0);
    assert_eq!((on(PumpId::P3), on(PumpId::P4)), (0.0, 0.0));
    for (name, v) in [("chemostat.pump1_rate", 4.8), ("chemostat.pump2_rate", 36.0), ("pump3_manual.on_time", 5.0), ("pump4_manual.on_time", 2.0)] {
        r.c.store().write(name, Value::Float(v), crate::store::Writer::Api).unwrap();
    }
    // The first pumping after the change: pump 3 starts with pump 2 (by default).
    let (p2, p3) = (on(PumpId::P2), on(PumpId::P3));
    while on(PumpId::P2) == p2 {
        r.rig.run_for(1.0);
    }
    r.rig.run_for(2.0);
    assert!(on(PumpId::P3) > p3, "pump 3 did not start with pump 2");
    let (p3, p4) = (on(PumpId::P3), on(PumpId::P4));
    r.rig.run_for(10.0 * 60.0);
    let (d3, d4) = (on(PumpId::P3) - p3, on(PumpId::P4) - p4);
    eprintln!("manual pumps, 10 min: pump 3 {d3:.1} s, pump 4 {d4:.1} s");
    assert!((d3 - 50.0).abs() < 6.0 && (d4 - 20.0).abs() < 3.0, "{d3} s, {d4} s");
    r.set("pump3_manual.on_time", Value::Float(0.0));
    r.rig.run_for(70.0);
    let p3 = on(PumpId::P3);
    r.rig.run_for(5.0 * 60.0);
    assert_eq!(on(PumpId::P3), p3, "pump 3 ran at 0 s");
    r.finish();
}

/// When the pumps of one cycle switched, from the stirrer's stop at its start.
#[derive(Debug, Default, Clone)]
struct Pumping {
    /// Pumps 1 to 4: (on, off), in s from the stop.
    pumps: [Option<(f64, f64)>; 4],
    /// The stirrer's start.
    stir: Option<f64>,
}

/// The chemostat with pumps 3 and 4: medium at 4.8 ml/min (1.2 s per cycle), waste at
/// 36 ml/min (9 s; 15 s in a flush cycle), pump 3 for 5 s and pump 4 for 2 s, each
/// in the phase given. The complete cycles of 6 minutes.
fn pumpings(medium: &str, pump3: &str, pump4: &str) -> Vec<Pumping> {
    let cycles = pumpings_with(medium, pump3, pump4, &[], 360.0);
    assert!(cycles.len() >= 4, "{cycles:?}");
    cycles
}

/// `pumpings`, with other settings on top, for `secs` seconds.
fn pumpings_with(medium: &str, pump3: &str, pump4: &str, settings: &[(&str, Value)], secs: f64) -> Vec<Pumping> {
    let r = Run::new(MANUAL_PUMPS, 0.5, 0.0);
    let sim = &r.rig.sim;
    for (name, v) in [
        ("chemostat.pump1_rate", Value::Float(4.8)),
        ("chemostat.pump2_rate", Value::Float(36.0)),
        ("pump3_manual.on_time", Value::Float(5.0)),
        ("pump4_manual.on_time", Value::Float(2.0)),
        ("chemostat.medium_timing", Value::String(medium.into())),
        ("pump3_manual.timing", Value::String(pump3.into())),
        ("pump4_manual.timing", Value::String(pump4.into())),
    ]
    .into_iter()
    .chain(settings.iter().cloned())
    {
        r.c.store().write(name, v, crate::store::Writer::Api).unwrap();
    }
    const DT: f64 = 0.05;
    let mut cycles: Vec<(f64, Pumping)> = Vec::new();
    let mut was = [false; 5];
    let pumps = [PumpId::P1, PumpId::P2, PumpId::P3, PumpId::P4];
    for i in 1..=(secs / DT) as usize {
        r.rig.run_for(DT);
        let t = i as f64 * DT;
        let mut is = [false; 5];
        for (k, p) in pumps.iter().enumerate() {
            is[k] = sim.pump_drive(Slot::M0, *p).unwrap() == PumpDrive::Forward;
        }
        is[4] = sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0;
        if was[4] && !is[4] {
            cycles.push((t, Pumping::default()));
        }
        if let Some((t0, c)) = cycles.last_mut() {
            for k in 0..4 {
                if is[k] && !was[k] {
                    assert!(c.pumps[k].is_none(), "pump {} started twice in a cycle: {cycles:?}", k + 1);
                    c.pumps[k] = Some((t - *t0, f64::NAN));
                }
                if !is[k] && was[k] {
                    if let Some(p) = c.pumps[k].as_mut() { p.1 = t - *t0; }
                }
            }
            if is[4] && !was[4] {
                c.stir = Some(t - *t0);
            }
        }
        was = is;
    }
    r.finish();
    // The last cycle may be incomplete.
    cycles.pop();
    let cycles: Vec<Pumping> = cycles.into_iter().map(|(_, c)| c).collect();
    eprintln!("medium {medium}, pump 3 {pump3}, pump 4 {pump4}: {cycles:.2?}");
    cycles
}

fn on_off(c: &Pumping, pump: usize) -> (f64, f64) {
    let p = c.pumps[pump - 1].unwrap_or_else(|| panic!("pump {pump} did not run: {c:?}"));
    assert!(!p.1.is_nan(), "pump {pump} did not stop: {c:?}");
    p
}

/// Checks one cycle: the waste pump starts after the settling and the measurement,
/// and the stirrer when it is done; pumps 1, 3 and 4 run for their times in their
/// phases (`t`: ±0.3 s).
fn check_pumping(c: &Pumping, phases: [&str; 3]) {
    check_pumping_with(c, phases, [1.2, 5.0, 2.0]);
}

/// `check_pumping`, pumps 1, 3 and 4 running for `lengths` s.
fn check_pumping_with(c: &Pumping, phases: [&str; 3], lengths: [f64; 3]) {
    let t = |a: f64, b: f64| (a - b).abs() < 0.3;
    let (w_on, w_off) = on_off(c, 2);
    let stir = c.stir.expect("the stirrer did not start");
    assert!(t(stir, w_off), "the stirrer did not start with the end of the waste pump: {c:?}");
    let mut before_end: f64 = 0.0;
    let mut start: f64 = f64::INFINITY;
    for (k, pump) in [1, 3, 4].into_iter().enumerate() {
        let (on, off) = on_off(c, pump);
        assert!(t(off - on, lengths[k]), "pump {pump} ran for {} s: {c:?}", off - on);
        match phases[k] {
            "settled_before_wastepump" => {
                before_end = before_end.max(off);
                start = start.min(on);
                assert!(on < w_on - lengths[k] + 0.3, "pump {pump} was not done before the waste pump: {c:?}");
            }
            "settled_while_wastepump" => assert!(t(on, w_on), "pump {pump} did not start with the waste pump: {c:?}"),
            "stirring_after_wastepump" => assert!(t(on, stir + 5.0), "pump {pump} did not start 5 s into the stirring: {c:?}"),
            p => panic!("{p}"),
        }
    }
    if before_end > 0.0 {
        assert!(t(w_on, before_end), "the waste pump did not start when phase 1 was over: {c:?}");
        // The pumps of phase 1 start together, where the waste pump would start.
        for (k, pump) in [1, 3, 4].into_iter().enumerate() {
            if phases[k] == "settled_before_wastepump" { assert!(t(on_off(c, pump).0, start), "{c:?}"); }
        }
    } else {
        start = w_on;
    }
    // Settling (5 s) and nothing measuring: phase 1 begins about 5 s after the stop.
    assert!((5.0..6.0).contains(&start), "the pumping began {start} s after the stop: {c:?}");
}

/// The default: pumps 1, 3 and 4 run together with the waste pump, as in legacy, and
/// the stirrer starts when the waste pump is done.
#[test]
fn chemostat_pumps_medium_with_the_waste_pump() {
    for c in pumpings("settled_while_wastepump", "settled_while_wastepump", "settled_while_wastepump") {
        check_pumping(&c, ["settled_while_wastepump"; 3]);
    }
}

/// Pumps 1, 3 and 4 run first; the waste pump starts when the longest (pump 3) is done.
#[test]
fn chemostat_pumps_medium_before_the_waste_pump() {
    for c in pumpings("settled_before_wastepump", "settled_before_wastepump", "settled_before_wastepump") {
        check_pumping(&c, ["settled_before_wastepump"; 3]);
    }
}

/// The waste pump runs, the stirrer starts, and 5 s later (stirring steadily) pumps 1,
/// 3 and 4.
#[test]
fn chemostat_pumps_medium_after_the_stirring_restarted() {
    for c in pumpings("stirring_after_wastepump", "stirring_after_wastepump", "stirring_after_wastepump") {
        check_pumping(&c, ["stirring_after_wastepump"; 3]);
    }
}

/// Each pump in its own phase; also with only pump 1 before the waste pump.
#[test]
fn chemostat_pumps_each_in_its_phase() {
    for phases in [["settled_before_wastepump", "settled_while_wastepump", "stirring_after_wastepump"], ["stirring_after_wastepump", "settled_before_wastepump", "settled_while_wastepump"], ["settled_before_wastepump", "stirring_after_wastepump", "stirring_after_wastepump"]] {
        for c in pumpings(phases[0], phases[1], phases[2]) {
            check_pumping(&c, phases);
        }
    }
}

/// Runs before the waste pump that go on past the minute's tick (cycle 6 min): the tick
/// drops pump 1's `done`, but the waste pump still starts when the medium is in, not
/// at the next tick, and the cycle waits for it. Medium 57 s, pumps 3 and 4 5 and 2 s;
/// the waste pump 232 s, whose `done` the ticks drop as well.
#[test]
fn chemostat_pumps_long_runs_before_the_waste_pump() {
    // With a 5-minute cycle the waste pump ends 6 s before the cycle's last tick.
    for cycle in [6, 5] {
        let k = 4.0 / cycle as f64;
        let settings = [
            ("chemostat.cycle", Value::Int(cycle)),
            ("chemostat.pump1_rate", Value::Float(57.0 * k)),
            ("chemostat.pump2_rate", Value::Float((4.0 * 57.0 + 4.2) * k)),
        ];
        let b = "settled_before_wastepump";
        // Ends 2 s after the third cycle's stop, before its pumps start: stopping the
        // rig during a run would end it with `lease_lost`.
        let cycles = pumpings_with(b, b, b, &settings, 3.0 * 60.0 * cycle as f64 + 2.0);
        assert!(cycles.len() >= 2, "cycle {cycle}: {cycles:?}");
        let t = |a: f64, b: f64| (a - b).abs() < 0.3;
        for c in cycles {
            let [p1, p2, p3, p4] = [1, 2, 3, 4].map(|p| on_off(&c, p));
            assert!(t(p1.0, 5.0) && t(p1.1, 62.0), "{c:?}");
            assert!(t(p3.0, 5.0) && t(p3.1, 10.0), "{c:?}");
            assert!(t(p4.0, 5.0) && t(p4.1, 7.0), "{c:?}");
            assert!(t(p2.0, 62.0) && t(p2.1 - p2.0, 232.2), "the waste pump: {c:?}");
            // The ticks at 120, 180 and 240 s dropped `pumped_out`: the stirrer still
            // starts when the waste pump ends.
            assert!(t(c.stir.unwrap(), 294.2), "the stirrer: {c:?}");
        }
    }
}

/// Every run of pumps 1 to 4 and every start and stop of the stirrer, in s of the
/// recording (sampled every 0.05 s).
#[derive(Debug, Default)]
struct Runs {
    t: f64,
    was: [bool; 5],
    pumps: [Vec<(f64, f64)>; 4],
    stir_on: Vec<f64>,
    stir_off: Vec<f64>,
}

impl Runs {
    /// Runs the rig for `secs`, recording.
    fn run_for(&mut self, r: &Run, secs: f64) {
        self.run_until(r, self.t + secs, |_| false);
    }

    /// Runs the rig until `t`, or until `stop` says so; true if `stop` did.
    fn run_until(&mut self, r: &Run, t: f64, stop: impl Fn(&Runs) -> bool) -> bool {
        const DT: f64 = 0.05;
        let sim = &r.rig.sim;
        let pumps = [PumpId::P1, PumpId::P2, PumpId::P3, PumpId::P4];
        while self.t < t - 1e-9 {
            r.rig.run_for(DT);
            self.t += DT;
            let mut is = [false; 5];
            for (k, p) in pumps.iter().enumerate() {
                is[k] = sim.pump_drive(Slot::M0, *p).map(|d| d == PumpDrive::Forward).unwrap_or(false);
            }
            is[4] = sim.output_level(Slot::M0, Output::Stir).map(|l| l > 0.0).unwrap_or(false);
            for k in 0..4 {
                if is[k] && !self.was[k] { self.pumps[k].push((self.t, f64::NAN)); }
                if !is[k] && self.was[k] { self.pumps[k].last_mut().unwrap().1 = self.t; }
            }
            if is[4] && !self.was[4] { self.stir_on.push(self.t); }
            if !is[4] && self.was[4] { self.stir_off.push(self.t); }
            self.was = is;
            if stop(self) { return true; }
        }
        false
    }

    /// The runs of `pump` that started in (`from`, `to`).
    fn of(&self, pump: usize, from: f64, to: f64) -> Vec<(f64, f64)> {
        self.pumps[pump - 1].iter().copied().filter(|r| r.0 > from && r.0 < to).collect()
    }
}

/// The chemostat with pumps 3 and 4 (`MANUAL_PUMPS`, rig poll `poll` s): medium at
/// 4.8 ml/min (1.2 s per cycle), waste at 36 ml/min (9 s; 15 s in a flush cycle),
/// pump 3 for 5 s and pump 4 for 2 s, each in the phase given, other settings on top.
fn manual_pumps(poll: u64, medium: &str, pump3: &str, pump4: &str, settings: &[(&str, Value)]) -> Run {
    let rig = Rig::with_poll(Duration::from_secs(poll));
    rig.sim.set_temp(Slot::M0, 34.0);
    rig.sim.set_od(Slot::M0, 0.5);
    let c = rig.reactor();
    rig.join_and_run(&c, rig.scripts(MANUAL_PUMPS), &[]);
    rig.start(&c, MANUAL_PUMPS);
    for (name, v) in [
        ("chemostat.pump1_rate", Value::Float(4.8)),
        ("chemostat.pump2_rate", Value::Float(36.0)),
        ("pump3_manual.on_time", Value::Float(5.0)),
        ("pump4_manual.on_time", Value::Float(2.0)),
        ("chemostat.medium_timing", Value::String(medium.into())),
        ("pump3_manual.timing", Value::String(pump3.into())),
        ("pump4_manual.timing", Value::String(pump4.into())),
    ]
    .into_iter()
    .chain(settings.iter().cloned())
    {
        c.store().write(name, v, crate::store::Writer::Api).unwrap();
    }
    Run { rig, c }
}

const SPLIT: &str = "stirring_after_wastepump_splitdose";

/// Checks the split of `dose` s of `pump` (shortest sub-dose 0.33 s) in a stirring
/// phase from `t3` to the next stop at `end`: as many sub-doses as fit with 3 s
/// between them and end 5 s before the stop, none shorter than 0.33 s; the first at
/// `t3`, spread to the end; they add up to the dose. Returns their number.
fn check_split(runs: &Runs, pump: usize, dose: f64, t3: f64, end: f64) -> usize {
    let w = end - 5.0 - t3;
    let n = (((w - dose) / 3.0).floor() as usize + 1).min((dose / 0.33).floor() as usize);
    let got = runs.of(pump, t3 - 0.5, end);
    let ctx = format!("pump {pump}, {dose} s from {t3:.2} to {end:.2}: {got:.2?}");
    assert!(n >= 2, "not a split: {ctx}");
    assert_eq!(got.len(), n, "{ctx}");
    assert!((got[0].0 - t3).abs() < 0.3, "the first sub-dose: {ctx}");
    let mut total = 0.0;
    for (k, (on, off)) in got.iter().enumerate() {
        assert!(((off - on) - dose / n as f64).abs() < 0.11, "sub-dose {k}: {ctx}");
        total += off - on;
        if k > 0 { assert!(on - got[k - 1].1 > 3.0 - 0.15, "the gap before sub-dose {k}: {ctx}"); }
    }
    assert!((total - dose).abs() < 0.06 * n as f64 + 0.05, "{total} s in all: {ctx}");
    assert!((got[n - 1].1 - (end - 5.0)).abs() < 0.3, "the last sub-dose did not end 5 s before the stop: {ctx}");
    n
}

/// Split doses (1-minute cycle): pumps 1, 3 and 4 each spread their dose over the
/// stirring phase, from 5 s after the stirrer started to 5 s before the next stop.
/// Pump 1 (1.2 s) and pump 4 (2 s) are limited by the shortest sub-dose (3 and 6
/// sub-doses), pump 3 (5 s) by the 3 s gaps.
#[test]
fn chemostat_splits_doses_over_the_stirring_phase() {
    let r = manual_pumps(10, SPLIT, SPLIT, SPLIT, &[]);
    let mut runs = Runs::default();
    runs.run_for(&r, 360.0);
    r.finish();
    eprintln!("{runs:.2?}");
    let stops = &runs.stir_off;
    assert!(stops.len() >= 5, "{runs:?}");
    for w in stops.windows(2) {
        let (t0, t1) = (w[0], w[1]);
        let waste = runs.of(2, t0, t1);
        assert_eq!(waste.len(), 1, "the waste pump: {runs:?}");
        let stir = runs.stir_on.iter().copied().find(|&s| s > t0 && s < t1).expect("the stirrer did not start");
        assert!((stir - waste[0].1).abs() < 0.3, "the stirrer did not start with the end of the waste pump: {runs:?}");
        let t3 = stir + 5.0;
        assert_eq!(check_split(&runs, 1, 1.2, t3, t1), 3);
        assert_eq!(check_split(&runs, 4, 2.0, t3, t1), 6);
        assert!((8..=11).contains(&check_split(&runs, 3, 5.0, t3, t1)));
        // Nothing runs before phase 3.
        for p in [1, 3, 4] { assert_eq!(runs.of(p, t0, t3 - 0.5).len(), 0, "pump {p}: {runs:?}"); }
    }
}

/// With a 3-minute cycle the split of pump 1 (3.6 s, 10 sub-doses) crosses the minute
/// ticks, which drop the pending one-shot: the ticks arm it again, and the sub-doses
/// come as planned.
#[test]
fn chemostat_split_doses_across_the_ticks() {
    let w = "settled_while_wastepump";
    let r = manual_pumps(10, SPLIT, w, w, &[("chemostat.cycle", Value::Int(3))]);
    let mut runs = Runs::default();
    runs.run_for(&r, 600.0);
    r.finish();
    eprintln!("{runs:.2?}");
    let stops = &runs.stir_off;
    assert!(stops.len() >= 3, "{runs:?}");
    for w in stops.windows(2) {
        let stir = runs.stir_on.iter().copied().find(|&s| s > w[0] && s < w[1]).expect("the stirrer did not start");
        assert_eq!(check_split(&runs, 1, 3.6, stir + 5.0, w[1]), 10);
    }
}

/// A dose is not split if no two sub-doses with a 3 s gap fit into the stirring
/// phase (a waste run of 42.5 s: phase 3 7.5 s before the next stop; pumps 1 and 4),
/// or if it is shorter than two sub-doses of 0.33 s (pump 3, 0.5 s): it runs in one
/// piece at phase 3.
#[test]
fn chemostat_split_doses_that_do_not_fit_run_unsplit() {
    let settings = [("chemostat.pump2_rate", Value::Float(170.0)), ("pump3_manual.on_time", Value::Float(0.5))];
    let r = manual_pumps(10, SPLIT, SPLIT, SPLIT, &settings);
    let mut runs = Runs::default();
    runs.run_for(&r, 360.0);
    r.finish();
    eprintln!("{runs:.2?}");
    let stops = &runs.stir_off;
    assert!(stops.len() >= 5, "{runs:?}");
    for w in stops.windows(2) {
        let stir = runs.stir_on.iter().copied().find(|&s| s > w[0] && s < w[1]).expect("the stirrer did not start");
        for (p, dose) in [(1, 1.2), (3, 0.5), (4, 2.0)] {
            let got = runs.of(p, w[0], w[1]);
            assert_eq!(got.len(), 1, "pump {p}: {got:?}");
            assert!((got[0].0 - (stir + 5.0)).abs() < 0.3 && ((got[0].1 - got[0].0) - dose).abs() < 0.11, "pump {p}: {got:?}");
        }
    }
}

/// Without stirring (`stir_level` 0) phase 3 comes when the waste pump is done, and
/// the dose is split all the same, up to 5 s before the next stop (5 s before the
/// next waste run, no one measuring).
#[test]
fn chemostat_splits_doses_without_stirring() {
    let w = "settled_while_wastepump";
    let r = manual_pumps(10, SPLIT, w, w, &[("chemostat.stir_level", Value::Float(0.0))]);
    let mut runs = Runs::default();
    runs.run_for(&r, 360.0);
    r.finish();
    eprintln!("{runs:.2?}");
    let waste = &runs.pumps[1];
    assert!(waste.len() >= 5 && runs.stir_on.is_empty(), "{runs:?}");
    for w in waste.windows(2) {
        // The stop: the tick, about 5 s before the waste pump starts.
        let end = w[1].0 - 5.0;
        let got = runs.of(1, w[0].0, w[1].0);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!((got[0].0 - w[0].1).abs() < 0.3, "the first sub-dose: {got:?} after {w:?}");
        assert!((got[2].1 - (end - 5.0)).abs() < 0.7, "the last sub-dose: {got:?} before {end}");
    }
}

/// A pause during a split: when it ends, an overdue sub-dose still runs if it ends
/// before the next stop (here in the last 5 s), and the next one 3 s after its end
/// at the earliest. One that would end after the stop is skipped, with the rest of
/// the dose and a warning (pump 1, whose ticks drop the one-shot, and pump 3).
#[test]
fn chemostat_split_doses_after_a_pause() {
    let w = "settled_while_wastepump";
    let r = manual_pumps(1, SPLIT, SPLIT, w, &[("pump3_manual.on_time", Value::Float(1.2))]);
    let mut runs = Runs::default();
    // A stop, and the first sub-dose of its cycle.
    assert!(runs.run_until(&r, 200.0, |s| s.t > 100.0 && s.stir_off.last().is_some_and(|&t| t > 100.0)));
    let t0 = *runs.stir_off.last().unwrap();
    assert!(runs.run_until(&r, t0 + 60.0, |s| !s.of(1, t0, t0 + 60.0).is_empty()));
    let t3 = runs.t;
    runs.run_for(&r, 1.0);
    let key = r.rig.sim.unplug(Slot::M0).unwrap();
    r.rig.hal.scan().unwrap();
    runs.run_until(&r, t0 + 57.5, |_| false);
    r.rig.sim.plug_existing(key, Slot::M0);
    r.rig.hal.scan().unwrap();
    runs.run_for(&r, 15.0);
    eprintln!("{runs:.2?}");
    let warnings = script_warnings(&r.rig);
    r.finish_expecting(&["sub-doses"]);
    for p in [1, 3] {
        let got = runs.of(p, t0, t0 + 60.0);
        assert_eq!(got.len(), 2, "pump {p}: {got:.2?}");
        assert!((got[0].0 - t3).abs() < 0.3, "pump {p}: {got:.2?}");
        assert!(got[1].0 > t0 + 57.4 && got[1].1 < t0 + 60.0, "pump {p}: the late sub-dose: {got:.2?}");
        assert!(runs.of(p, t0 + 59.0, t0 + 65.0).is_empty(), "pump {p}: {runs:.2?}");
        let skipped = warnings.iter().filter(|(_, m)| m.contains(&format!("pump{p}: 1 of 3 sub-doses"))).count();
        assert_eq!(skipped, 1, "pump {p}: {warnings:?}");
    }
}

/// A waste pump rate too low for the medium pump rate is raised, with one warning.
#[test]
fn nextgen_chemostat_raises_a_low_waste_rate() {
    let r = Run::new(CHEMOSTAT.split_at(2).0, 0.5, 0.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    let set = |name: &str, v| r.c.store().write(name, Value::Float(v), crate::store::Writer::Api).unwrap();
    set("chemostat.pump1_rate", 12.0);
    r.rig.run_for(10.0 * 60.0);
    assert!((r.var("chemostat.pump2_rate") - 64.8).abs() < 1e-9);
    let (p1, p2) = (on(PumpId::P1), on(PumpId::P2));
    assert!((p1 - 30.0).abs() < 4.0 && (p2 - 162.0).abs() < 18.0, "{p1} s, {p2} s");
    // The waste pump may run longer, or alone.
    for (p1, p2) in [(12.0, 96.0), (0.0, 24.0)] {
        set("chemostat.pump1_rate", p1);
        set("chemostat.pump2_rate", p2);
        r.rig.run_for(180.0);
        assert_eq!(r.var("chemostat.pump2_rate"), p2);
    }
    r.rig.stop(&r.c);
    assert!(failures(&r.rig).is_empty(), "{:?}", failures(&r.rig));
    assert_eq!(script_warnings(&r.rig).len(), 1, "{:?}", script_warnings(&r.rig));
}

/// With a longer cycle the pumps run less often, and longer.
#[test]
fn nextgen_chemostat_with_a_longer_cycle() {
    let r = Run::new(CHEMOSTAT.split_at(2).0, 0.5, 0.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    r.c.store().write("chemostat.cycle", Value::Int(3), crate::store::Writer::Api).unwrap();
    for (name, v) in [("chemostat.pump1_rate", 4.8), ("chemostat.pump2_rate", 36.0)] {
        r.c.store().write(name, Value::Float(v), crate::store::Writer::Api).unwrap();
    }
    r.rig.run_for(30.0 * 60.0 - 1.0); // (the first cycle starts at once)
    let (p1, p2) = (on(PumpId::P1), on(PumpId::P2));
    assert!((p1 - 36.0).abs() < 1.0 && (p2 - 270.0).abs() < 3.0, "{p1} s, {p2} s");
    r.finish();
}

/// The turbidostat regulates as well with a longer cycle.
#[test]
fn nextgen_chemostat_turbidostat_with_a_longer_cycle() {
    let r = Run::new(CHEMOSTAT, 0.5, 4.0);
    r.c.store().write("chemostat.cycle", Value::Int(3), crate::store::Writer::Api).unwrap();
    r.rig.run_for(2.0 * 3600.0);
    let (mean, lo, hi) = stats(&r.ods(180.0));
    eprintln!("chemostat, 3 min cycle: mean {mean:.4}, {lo:.4} .. {hi:.4}");
    assert!((mean - 0.5).abs() < 0.03 && hi - lo < 0.1, "{mean}, {lo} .. {hi}");
    r.finish();
}

/// The turbidostat owns the chemostat's pump rates, zigzag the turbidostat's target:
/// they are read-only, and afterwards what they were before, also when the
/// process is restarted in between.
#[test]
fn nextgen_owned_variables_go_back() {
    use crate::store::Writer;
    const SCRIPTS: Set = &[
        ("thermostat", THERMOSTAT),
        ("chemostat", include_str!("../../../../../scripts/std/chemostat.rhai")),
        ("od", include_str!("../../../../../scripts/std/od.rhai")),
        ("turbidostat", include_str!("../../../../../scripts/std/turbidostat.rhai")),
        ("zigzag", include_str!("../../../../../scripts/std/zigzag.rhai")),
    ];
    let Run { rig, c } = Run::new(SCRIPTS, 0.6, 4.0);
    let f = |c: &Reactor, n: &str| c.store().get_f64(n).unwrap();
    for s in ["zigzag", "turbidostat"] {
        c.deactivate_script(s).unwrap();
    }
    for (n, v) in [("turbidostat.target", 0.45), ("chemostat.pump1_rate", 1.0)] {
        c.store().write(n, Value::Float(v), Writer::Api).unwrap();
    }
    c.activate_script("turbidostat").unwrap();
    c.activate_script("zigzag").unwrap();
    rig.run_for(240.0);
    let target = f(&c, "turbidostat.target");
    assert!(target != 0.45, "{target}");
    for n in ["turbidostat.target", "chemostat.pump1_rate", "chemostat.pump2_rate"] {
        let e = c.store().write(n, Value::Float(0.3), Writer::Api);
        assert!(matches!(e, Err(chibio_api::control::ControlError::ResourceBusy { .. })), "{n}: {e:?}");
    }

    // A clean shutdown switches the scripts off (the owned variables go
    // back, also in the committed state); the resume switches them on
    // again, and the zigzag sets the target at its next reading.
    rig.shutdown(c);
    let c = rig.reactor();
    rig.resume(&c);
    rig.run_for(150.0);
    assert_eq!(c.store().script_owner_of("turbidostat.target").as_deref(), Some("zigzag"));
    assert!(f(&c, "turbidostat.target") != 0.45);
    c.deactivate_script("zigzag").unwrap();
    assert_eq!(f(&c, "turbidostat.target"), 0.45);
    c.deactivate_script("turbidostat").unwrap();
    assert_eq!(f(&c, "chemostat.pump1_rate"), 1.0);
    rig.run_for(120.0);
    assert_eq!(f(&c, "turbidostat.target"), 0.45);
    rig.stop(&c);
}

/// A rise of the OD by 0.06 a minute is noise at OD 0.5, and growth at OD 2.
#[test]
fn nextgen_chemostat_turbidostat_tells_growth_from_noise() {
    for (od, grows) in [(0.5, false), (2.0, true)] {
        let r = Run::new(CHEMOSTAT, od, 4.0);
        r.set("turbidostat.target", Value::Float(od - 0.1));
        r.rig.run_for(50.0);
        for k in 1..=4 {
            r.rig.sim.set_od(Slot::M0, od + 0.06 * k as f64);
            r.rig.run_for(60.0);
        }
        let fed = r.rig.sim.pump_on_total_s(Slot::M0, PumpId::P1).unwrap();
        assert_eq!(fed > 1.0, grows, "OD {od}: fed {fed} s");
        assert!(grows || fed == 0.0, "OD {od}: fed {fed} s");
        r.finish();
    }
}

/// A rate beyond what the pumps can deliver: they run nearly all the time.
#[test]
fn nextgen_chemostat_runs_the_pumps_at_most_all_the_time() {
    let r = Run::new(CHEMOSTAT.split_at(2).0, 0.5, 0.0);
    let on = |p| r.rig.sim.pump_on_total_s(Slot::M0, p).unwrap();
    for name in ["chemostat.pump1_rate", "chemostat.pump2_rate"] {
        r.c.store().write(name, Value::Float(1e6), crate::store::Writer::Api).unwrap();
    }
    r.rig.run_for(600.0);
    let (p1, p2) = (on(PumpId::P1), on(PumpId::P2));
    assert!(p1 > 500.0 && p2 >= p1 - 2.0, "{p1} s, {p2} s");
    r.rig.stop(&r.c);
    assert!(failures(&r.rig).is_empty(), "{:?}", failures(&r.rig));
}

/// A pause that begins while the chemostat settles: afterwards the next minute starts,
/// and what was pending of the old one is dropped.
#[test]
fn nextgen_chemostat_after_a_pause() {
    for len in [118.0, 125.0] {
        let rig = Rig::with_poll(Duration::from_secs(1));
        rig.sim.set_temp(Slot::M0, 34.0);
        rig.sim.set_od(Slot::M0, 0.7);
        let c = rig.reactor();
        rig.join_and_run(&c, rig.scripts(CHEMOSTAT), &[]);
        rig.start(&c, CHEMOSTAT);
        let r = Run { rig, c };
        r.set("od.zero", Value::Float(20_000.0));
        r.set("od.calibrated", Value::Bool(true));
        r.set("turbidostat.target", Value::Float(0.05)); // always dilutes
        r.rig.run_for(300.3);
        let key = r.rig.sim.unplug(Slot::M0).unwrap();
        r.rig.hal.scan().unwrap();
        r.rig.run_for(len);
        r.rig.sim.plug_existing(key, Slot::M0);
        r.rig.hal.scan().unwrap();
        r.rig.sim.set_slow(Slot::M0, Duration::from_millis(400), None); // (as slow as the device)
        let pumped = r.rig.sim.pump_on_total_s(Slot::M0, PumpId::P2).unwrap();
        r.rig.run_for(150.0);
        let pumped = r.rig.sim.pump_on_total_s(Slot::M0, PumpId::P2).unwrap() - pumped;
        assert!(pumped > 25.0, "{pumped} s"); // in each of the three minutes
        assert!(failures(&r.rig).is_empty(), "{:?}", failures(&r.rig));
        r.rig.stop(&r.c);
    }
}

/// Failing OD measurements: the status says so, and only the first one is logged.
#[test]
fn nextgen_od_shows_failed_measurements() {
    let r = Run::new(CHEMOSTAT, 0.6, 4.0);
    let status = || r.c.store().get("od.status").unwrap().to_string();
    r.rig.run_for(130.0);
    assert!(status().contains("measuring"), "{}", status());
    r.rig.sim.fail_next(Slot::M0, 100_000, chibio_sim::FailKind::Bus, Some(chibio_sim::OpKind::ReadSpectrum));
    r.rig.run_for(240.0);
    assert!(status().contains("measurement failed"), "{}", status());
    r.rig.sim.fail_next(Slot::M0, 0, chibio_sim::FailKind::Bus, None);
    r.rig.run_for(120.0);
    assert!(status().contains("measuring"), "{}", status());
    r.rig.stop(&r.c);
    let logged = script_warnings(&r.rig).into_iter().filter(|(_, m)| m.contains("OD measurement failed")).count();
    assert_eq!(logged, 1);
}

/// A measurement that takes too long counts as failed: the stirrer is on when it ends.
#[test]
fn nextgen_od_ignores_slow_measurements() {
    let r = Run::new(CHEMOSTAT, 0.6, 4.0);
    r.rig.run_for(130.0);
    r.rig.run_for(30.0);
    r.rig.sim.set_slow(Slot::M0, Duration::from_millis(600), None);
    let before = r.var("od.value");
    r.rig.run_for(240.0);
    assert!(r.c.store().get("od.status").unwrap().to_string().contains("measurement failed"));
    assert_eq!(r.var("od.value"), before);
    r.rig.sim.set_slow(Slot::M0, Duration::ZERO, None);
    r.rig.run_for(150.0);
    assert!(r.c.store().get("od.status").unwrap().to_string().contains("measuring"));
    assert!(r.var("od.value") != before);
    r.rig.stop(&r.c);
}

/// `stirring_monitor` with the chemostat and `od`, no pumping.
const MONITORED: Set = &[
    ("thermostat", THERMOSTAT),
    ("chemostat", include_str!("../../../../../scripts/std/chemostat.rhai")),
    ("od", include_str!("../../../../../scripts/std/od.rhai")),
    ("stirring_monitor", include_str!("../../../../../scripts/std/stirring_monitor.rhai")),
];

impl Run {
    fn text(&self, name: &str) -> String {
        match self.c.store().get(name).unwrap() {
            Value::String(s) => s,
            v => panic!("{name} = {v:?}"),
        }
    }

    /// The stuck belief after each of so many minutes.
    fn stuck_per_minute(&self, minutes: usize) -> Vec<f64> {
        (0..minutes)
            .map(|_| {
                self.rig.run_for(60.0);
                self.var("stirring_monitor.stirring_stuck")
            })
            .collect()
    }
}

/// The monitor learns from a turning bar, believes a stuck one within a few
/// cycles, and lets go when it is freed. The simulator's vortex reaches the
/// optics from level 0.4; the chemostat stirs at 0.5.
#[test]
fn stirring_monitor_detects_a_stuck_bar() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    let turning = r.stuck_per_minute(40);
    eprintln!("turning: {turning:.4?}");
    assert!(turning.iter().all(|p| *p < 0.01), "a false alarm: {turning:?}");
    assert_eq!(r.text("stirring_monitor.status"), "watching");
    assert!(r.var("stirring_monitor.detectable") > 1.0);
    assert!(r.var("stirring_monitor.armed") > 0.9, "armed {}", r.var("stirring_monitor.armed"));

    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(15);
    eprintln!("stuck: {stuck:.4?}");
    let first = stuck.iter().position(|p| *p > 0.9).expect("never believed stuck");
    assert!(first < 10, "believed stuck only after {} cycles", first + 1);
    assert!(stuck[first..].iter().all(|p| *p > 0.9), "let go while stuck: {stuck:?}");
    assert!(r.text("stirring_monitor.status").starts_with("the stir bar is stuck: "), "{}", r.text("stirring_monitor.status"));

    r.rig.sim.set_stir_stuck(Slot::M0, false);
    let freed = r.stuck_per_minute(10);
    eprintln!("freed: {freed:.4?}");
    assert!(*freed.last().unwrap() < 0.1, "still believed stuck: {freed:?}");
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// Where the vortex does not reach the optics, a stuck bar cannot be told
/// from a turning one: no alarm, and the monitor says so.
#[test]
fn stirring_monitor_stays_quiet_when_it_cannot_tell() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.set("chemostat.stir_level", Value::Float(0.3)); // below the simulator's vortex
    let turning = r.stuck_per_minute(30);
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(30);
    eprintln!("turning: {turning:.4?}\nstuck: {stuck:.4?}");
    assert!(turning.iter().chain(&stuck).all(|p| *p < 0.05), "an alarm: {turning:?} {stuck:?}");
    assert!(r.var("stirring_monitor.armed") < 0.1, "armed {}", r.var("stirring_monitor.armed"));
    assert!(
        r.text("stirring_monitor.status").starts_with("no vortex seen"),
        "{}",
        r.text("stirring_monitor.status")
    );
    r.finish();
}

/// A bar stuck from the start is not learned as the normal state: the warm-up
/// waits for cycles that show a vortex. Once freed, the monitor learns, and
/// then believes the bar stuck when it sticks again.
#[test]
fn stirring_monitor_does_not_learn_a_bar_stuck_from_the_start() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let early = r.stuck_per_minute(15);
    assert!(early.iter().all(|p| *p < 0.05), "an alarm before anything was learned: {early:?}");
    assert!(r.text("stirring_monitor.status").contains("without a visible vortex"), "{}", r.text("stirring_monitor.status"));
    r.rig.sim.set_stir_stuck(Slot::M0, false);
    let turning = r.stuck_per_minute(40);
    assert!(turning.iter().all(|p| *p < 0.01), "a false alarm: {turning:?}");
    assert_eq!(r.text("stirring_monitor.status"), "watching");
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(15);
    eprintln!("stuck again: {stuck:.4?}");
    assert!(stuck.iter().any(|p| *p > 0.9), "never believed stuck: {stuck:?}");
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// The experiment time of the newest record.
fn now_exp(rig: &Rig, c: &Reactor) -> f64 {
    all_records(rig, c).iter().map(|r| r.t_exp).fold(0.0, f64::max)
}

/// The monitor's wiggles after `t0`, in order: (time, seconds, the pulse time
/// of each train). A wiggle is a history row in which `wiggles` changed; its
/// length and pulse times are the newest values up to that row (a value that
/// did not change has no entry in the row).
fn wiggle_records(recs: &[Record], t0: f64) -> Vec<(f64, f64, Vec<f64>)> {
    let (mut s, mut on) = (0.0, String::new());
    let mut out = Vec::new();
    for r in samples(recs) {
        let RecordBody::Sample { values } = &r.body else { continue };
        if let Some(Value::Float(x)) = values.get("stirring_monitor.wiggle_s") {
            s = *x;
        }
        if let Some(Value::String(x)) = values.get("stirring_monitor.wiggle_on") {
            on = x.clone();
        }
        if values.contains_key("stirring_monitor.wiggles") && r.t_exp > t0 {
            out.push((r.t_exp, s, on.split_whitespace().map(|x| x.parse().unwrap()).collect()));
        }
    }
    out
}

/// A bar that sticks after the warm-up: wiggles of growing effort (1 s after
/// the first still cycle, at most 4 s in at most 3 trains, pulse times
/// 0.05-0.1 s); once it is believed stuck, a 4 s wiggle every cycle. Once the
/// bar is free, the belief falls and no wiggles follow. The override is back
/// at -1 afterwards.
#[test]
fn stirring_monitor_wiggles_until_freed() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    let turning = r.stuck_per_minute(40);
    assert!(turning.iter().all(|p| *p < 0.01), "a false alarm: {turning:?}");
    let t_stuck = now_exp(&r.rig, &r.c);
    let early = wiggle_records(&all_records(&r.rig, &r.c), 1200.0); // after the warm-up (20 cycles)
    assert!(early.is_empty(), "wiggles while the bar turned: {early:?}");

    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(8);
    eprintln!("stuck: {stuck:.4?}");
    let first = stuck.iter().position(|p| *p > 0.9).expect("never believed stuck");
    let wiggles = wiggle_records(&all_records(&r.rig, &r.c), t_stuck);
    eprintln!("wiggles: {wiggles:?}");

    // Growing, the first about 1 s, at most 4 s in at most 3 trains, short pulses.
    assert!(wiggles.len() >= 4, "too few wiggles: {wiggles:?}");
    assert!(wiggles[0].1 >= 1.0 && wiggles[0].1 < 2.0, "first wiggle {}", wiggles[0].1);
    assert!(wiggles[1].1 > wiggles[0].1, "effort does not grow: {wiggles:?}");
    assert!(wiggles.iter().all(|w| w.1 <= 4.0 && !w.2.is_empty() && w.2.len() <= 3), "{wiggles:?}");
    assert!(wiggles.iter().flat_map(|w| w.2.iter()).all(|d| (0.0495..=0.1005).contains(d)), "on-times: {wiggles:?}");
    // Believed stuck: 4 s (3 trains) every cycle from then on.
    let sure: Vec<_> = wiggles.iter().filter(|w| w.0 > t_stuck + 60.0 * (first as f64 + 1.0) + 1.0).collect();
    assert!(sure.len() >= 3 && sure.iter().all(|w| w.1 == 4.0 && w.2.len() == 3), "not 4 s (3 trains) every cycle: {wiggles:?}");
    assert_eq!(r.text("stirring_monitor.status"), "the stir bar is stuck: wiggling it every cycle");

    // Freed: the belief falls, the wiggles stop.
    r.rig.sim.set_stir_stuck(Slot::M0, false);
    let t_free = now_exp(&r.rig, &r.c);
    let freed = r.stuck_per_minute(4);
    eprintln!("freed: {freed:.4?}");
    assert!(*freed.last().unwrap() < 0.01, "still believed stuck: {freed:?}");
    let after = wiggle_records(&all_records(&r.rig, &r.c), t_free + 75.0);
    assert!(after.is_empty(), "wiggles after the bar came free: {after:?}");
    assert_eq!(r.var("chemostat.stir_override"), -1.0);
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// A bar that never comes free: 10 wiggles in a row at full effort (4 s),
/// then the monitor gives up with a warning; it still judges the cycles.
#[test]
fn stirring_monitor_gives_up_after_ten_full_wiggles() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.stuck_per_minute(40);
    let t_stuck = now_exp(&r.rig, &r.c);
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(20);
    eprintln!("stuck: {stuck:.4?}");
    assert!(*stuck.last().unwrap() > 0.9, "not believed stuck: {stuck:?}");
    let wiggles = wiggle_records(&all_records(&r.rig, &r.c), t_stuck);
    eprintln!("wiggles: {wiggles:?}");
    let full = wiggles.iter().filter(|w| w.1 == 4.0).count();
    assert_eq!(full, 10, "{wiggles:?}");
    assert_eq!(wiggles.last().unwrap().1, 4.0, "a wiggle after giving up: {wiggles:?}");
    assert_eq!(r.text("stirring_monitor.status"), "the stir bar is stuck: gave up wiggling (please check it)");
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// Relearn forgets the model: the monitor learns again from scratch (20
/// cycles) and then watches as before.
#[test]
fn stirring_monitor_relearns() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.stuck_per_minute(30);
    assert_eq!(r.text("stirring_monitor.status"), "watching");
    r.c.set_value("var/stirring_monitor.relearn", PlainValue::Bool(true)).unwrap();
    r.rig.run_for(1.0);
    assert_eq!(r.text("stirring_monitor.status"), "relearning");
    assert_eq!(r.var("stirring_monitor.armed"), 0.0);
    r.rig.run_for(5.0 * 60.0);
    assert!(r.text("stirring_monitor.status").starts_with("learning: "), "{}", r.text("stirring_monitor.status"));
    r.stuck_per_minute(20);
    assert_eq!(r.text("stirring_monitor.status"), "watching");
    assert!(r.var("stirring_monitor.armed") > 0.9, "armed {}", r.var("stirring_monitor.armed"));

    // Pressed at all points of the cycle, also in the middle of a stirring
    // phase: no handler fails, and it learns again.
    for _ in 0..25 {
        r.c.set_value("var/stirring_monitor.relearn", PlainValue::Bool(true)).unwrap();
        r.rig.run_for(7.0);
    }
    r.stuck_per_minute(25);
    assert_eq!(r.text("stirring_monitor.status"), "watching");
    r.finish();
}

/// A restart of the reactor process (results in flight are lost) in the
/// middle of a stirring phase: the monitor goes on measuring and still
/// notices a stuck bar.
#[test]
fn stirring_monitor_survives_a_restart() {
    let Run { rig, c } = Run::new(MONITORED, 0.3, 4.0);
    rig.run_for(25.0 * 60.0 + 25.0);
    rig.crash(c);
    let c = rig.reactor();
    rig.resume(&c);
    let r = Run { rig, c };
    let turning = r.stuck_per_minute(10);
    assert!(turning.iter().all(|p| *p < 0.01), "a false alarm: {turning:?}");
    assert_eq!(r.var("chemostat.stir_override"), -1.0);
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    let stuck = r.stuck_per_minute(8);
    assert!(stuck.iter().any(|p| *p > 0.9), "never believed stuck after the restart: {stuck:?}");
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// Without anybody holding `stirring`, the override is ignored: a value left
/// behind (say by a script whose run failed in the middle of a pulse train)
/// cannot move the stirrer. While held, it applies (stirring_monitor_wiggles_until_freed).
#[test]
fn chemostat_ignores_the_stir_override_without_a_hold() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.c.deactivate_script("stirring_monitor").unwrap();
    r.rig.run_for(65.0);
    r.set("chemostat.stir_override", Value::Float(0.0));
    let level = r.var("chemostat.stir_level");
    let mut levels = Vec::new();
    for _ in 0..180 {
        r.rig.run_for(1.0);
        levels.push(r.var("hw.stir.level"));
    }
    assert!(levels.contains(&level), "the override moved the stirrer: {levels:?}");
    assert!(levels.iter().all(|l| *l == level || *l == 0.0), "{levels:?}");
    r.finish();
}

/// Deactivating the monitor in the middle of a wiggle leaves no stirrer
/// pulsing: the runtime sets the override back to -1.
#[test]
fn stirring_monitor_deactivated_while_wiggling_releases_the_override() {
    let r = Run::new(MONITORED, 0.3, 4.0);
    r.stuck_per_minute(40);
    r.rig.sim.set_stir_stuck(Slot::M0, true);
    r.stuck_per_minute(6);
    assert_eq!(r.text("stirring_monitor.status"), "the stir bar is stuck: wiggling it every cycle");
    // Into a stirring phase, where the wiggle pulses.
    for _ in 0..60 {
        r.rig.run_for(1.0);
        if r.var("chemostat.stir_override") >= 0.0 { break; }
    }
    assert!(r.var("chemostat.stir_override") >= 0.0, "no pulses to interrupt");
    r.c.deactivate_script("stirring_monitor").unwrap();
    r.rig.run_for(1.0);
    assert_eq!(r.var("chemostat.stir_override"), -1.0);
    let level = r.var("chemostat.stir_level");
    let mut levels = Vec::new();
    for _ in 0..120 {
        r.rig.run_for(1.0);
        levels.push(r.var("hw.stir.level"));
    }
    assert!(levels.iter().all(|l| *l == level || *l == 0.0), "still pulsing: {levels:?}");
    r.finish_expecting(&["the stir bar is stuck"]);
}

/// Standard scripts added from the experiment's copy of the library while
/// the standard set regulates (`zigzag`, which owns `turbidostat.target`;
/// `stirring_monitor`, which owns `chemostat.stir_override`): the others go
/// on undisturbed (no switch-off, no failed run), the added ones start off,
/// work once switched on, and are still there, on, after a crash.
#[test]
fn standard_scripts_added_during_a_run() {
    let r = Run::new(CHEMOSTAT, 0.3, 4.0);
    r.rig.run_for(10.0 * 60.0);
    let before = r.c.host().active_scripts();
    assert_eq!(before.len(), CHEMOSTAT.len());
    let (e, g) = {
        let l = r.c.lifecycle_state().unwrap();
        (l.experiment.unwrap(), l.generation.unwrap())
    };
    for row in r.rig.library_rows(&[("zigzag", "std/zigzag.rhai"), ("stirring_monitor", "std/stirring_monitor.rhai")]) {
        r.rig.added(&row);
        r.c.add_script(&e, g, row).unwrap();
    }
    r.rig.run_for(5.0 * 60.0);
    assert_eq!(r.c.host().active_scripts(), before, "the others go on, the new ones are off");
    r.c.activate_script("stirring_monitor").unwrap();
    r.c.activate_script("zigzag").unwrap();
    r.rig.run_for(20.0 * 60.0);
    assert_eq!(r.c.host().active_scripts().len(), CHEMOSTAT.len() + 2);
    let recs = all_records(&r.rig, &r.c);
    assert!(events(&recs, "script_deactivated").is_empty(), "nothing was switched off");
    assert_eq!(events(&recs, "script_added").len(), 2);
    // A crash: the resume brings back all seven, on.
    let Run { rig, c } = r;
    rig.run_for(5.0);
    rig.flush();
    rig.crash(c);
    let c = rig.reactor();
    rig.resume(&c);
    let mut active = c.host().active_scripts();
    active.sort();
    let mut want: Vec<String> = CHEMOSTAT.iter().map(|(n, _)| n.to_string()).collect();
    want.extend(["zigzag".to_string(), "stirring_monitor".to_string()]);
    want.sort();
    assert_eq!(active, want);
    let r = Run { rig, c };
    r.rig.run_for(10.0 * 60.0);
    // The emulated crash (the reactor dropped in-process) releases the
    // HAL leases before the script threads stop: one waiting for a pump
    // run still sees it end. (A real crash leaves no thread to see it.)
    r.finish_expecting(&["ended early (lease_lost)"]);
}
