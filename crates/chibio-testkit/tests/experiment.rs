//! A whole experiment on eight reactors, in-process on virtual time, without faults:
//! whether the standard scripts control the cultures.

use std::sync::{Arc, Mutex};

use chibio_testkit::experiment::{self, REACTORS, Sample, THIN_DOUBLING_MIN};
use chibio_testkit::*;

const HOURS: f64 = 3.0;

#[test]
fn eight_reactors_with_the_default_settings() {
    let mut scripts = std_scripts();
    scripts.push(("zigzag".into(), include_str!("../../../scripts/std/zigzag.rhai").into()));
    let cultures = Arc::new(Mutex::new(vec![Vec::<Sample>::new(); REACTORS]));
    let seen = cultures.clone();
    // Always true; takes a sample.
    let tap = cond("tap", move |cx| {
        for r in &cx.obs.reactors {
            let truth = r.truth.as_ref().unwrap();
            let f = |n: &str| r.vars.get(n).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
            seen.lock().unwrap()[r.index].push(Sample { t: cx.obs.t, od: truth.od, temp_c: truth.temp_c, measured: f("od.value"), growth: f("zigzag.growth_rate") });
        }
        true
    });
    let mut s = Scenario::new("eight-reactors")
        .reactors(REACTORS)
        .scripts(Scripts::Inline(scripts))
        .initial_temp(36.5)
        .doubling_time(THIN_DOUBLING_MIN)
        .calibrated()
        .active(&["chemostat", "od", "turbidostat"])
        .at(secs(0.0), always(tap))
        .check_interval(secs(5.0))
        .run_for(hours(HOURS));
    for r in 0..REACTORS {
        // Different ODs, so that the reactors are not in step.
        s = s.at(secs(0.0), sim_od(0.30 + 0.02 * r as f64).on(r));
        if experiment::zigzags(r) {
            s = s.at(secs(0.0), activate("zigzag").on(r));
        }
    }
    let result = s.run_in_proc();
    println!("{HOURS} h of 8 reactors took {:.0} s", result.wall_s);
    let mut bad = Vec::new();
    for (r, all) in cultures.lock().unwrap().iter_mut().enumerate() {
        // From the experiment's start (`t` counts from the rig's).
        let start = all.first().map_or(0.0, |s| s.t);
        all.iter_mut().for_each(|s| s.t -= start);
        let (text, problems) = experiment::judge(r, all, HOURS * 3600.0, false);
        println!("{text}");
        bad.extend(problems);
    }
    result.assert_ok();
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The eight-reactor experiment with the chemostat's medium ramp off (1 cycle) and on
/// (4 cycles): temperature and OD of each reactor, for the thermostat-v2 report. Prints
/// only. Slow: `cargo test --release -p chibio-testkit --test experiment -- --ignored --nocapture`.
#[test]
#[ignore]
fn medium_ramp_comparison() {
    for smoothing in [1i64, 4] {
        let mut scripts = std_scripts();
        scripts.push(("zigzag".into(), include_str!("../../../scripts/std/zigzag.rhai").into()));
        let cultures = Arc::new(Mutex::new(vec![Vec::<Sample>::new(); REACTORS]));
        let seen = cultures.clone();
        let tap = cond("tap", move |cx| {
            for r in &cx.obs.reactors {
                let truth = r.truth.as_ref().unwrap();
                let f = |n: &str| r.vars.get(n).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                seen.lock().unwrap()[r.index].push(Sample { t: cx.obs.t, od: truth.od, temp_c: truth.temp_c, measured: f("od.value"), growth: f("zigzag.growth_rate") });
            }
            true
        });
        let mut s = Scenario::new(&format!("medium-ramp-{smoothing}"))
            .reactors(REACTORS)
            .scripts(Scripts::Inline(scripts))
            .initial_temp(36.5)
            .doubling_time(THIN_DOUBLING_MIN)
            .calibrated()
            .active(&["chemostat", "od", "turbidostat"])
            .at(secs(0.0), always(tap))
            .check_interval(secs(5.0))
            .run_for(hours(HOURS));
        for r in 0..REACTORS {
            s = s.at(secs(0.0), sim_od(0.30 + 0.02 * r as f64).on(r));
            s = s.at(secs(0.0), set("chemostat.pump1_smoothing", chibio_api::vars::Value::Int(smoothing)).on(r));
            if experiment::zigzags(r) {
                s = s.at(secs(0.0), activate("zigzag").on(r));
            }
        }
        let result = s.run_in_proc();
        for (r, all) in cultures.lock().unwrap().iter_mut().enumerate() {
            let start = all.first().map_or(0.0, |s| s.t);
            all.iter_mut().for_each(|s| s.t -= start);
            let (text, problems) = experiment::judge(r, all, HOURS * 3600.0, false);
            // 1-min means of the temperature from the first hour on.
            let late: Vec<&Sample> = all.iter().filter(|s| s.t > 3600.0).collect();
            let per_min = (60.0 / 5.0) as usize;
            let means: Vec<f64> = late.chunks(per_min).map(|c| c.iter().map(|s| s.temp_c - 37.0).sum::<f64>() / c.len() as f64).collect();
            let rms = (means.iter().map(|x| x * x).sum::<f64>() / means.len() as f64).sqrt();
            let (lo, hi) = means.iter().fold((f64::MAX, f64::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
            println!("ramp {smoothing}: {text}; 1-min mean temp - 37: rms {rms:.2} [{lo:+.2}, {hi:+.2}]; {} problems", problems.len());
            for p in problems {
                println!("    {p}");
            }
        }
        result.assert_ok();
    }
}
