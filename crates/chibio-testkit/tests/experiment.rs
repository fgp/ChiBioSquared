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
