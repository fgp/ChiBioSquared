//! The control loop on the simulator, in-process on virtual time: the
//! turbidostat and the zigzag (legacy: `Zigzag`, app.py:2064). CI runs this one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chibio_api::data::RecordBody;
use chibio_testkit::*;

/// The variables right after an OD reading, and what the turbidostat made of it.
struct Samp {
    t: f64,
    vars: BTreeMap<String, f64>,
    volume: f64,
}

impl Samp {
    fn f(&self, name: &str) -> f64 {
        self.vars[name]
    }
    fn od(&self) -> f64 {
        self.f("od.value")
    }
    fn p1(&self) -> f64 {
        self.f("chemostat.pump1_rate")
    }
}

/// Number of complete zigzags in an OD series: a reading >= `hi`, then one <= `lo`.
fn count_zigzags(ods: impl Iterator<Item = f64>, hi: f64, lo: f64) -> usize {
    let (mut n, mut up) = (0, false);
    for o in ods {
        if !up && o >= hi {
            up = true;
        } else if up && o <= lo {
            up = false;
            n += 1;
        }
    }
    n
}

/// A culture inoculated near the target temperature (sim OD 0.47), turbidostat + zigzag:
/// the OD rises to the upper zigzag target, the dilution brings it down, and again. About 53 min of virtual time.
#[test]
fn ci_turbidostat_two_zigzags() {
    two_zigzags("ci-turbidostat-two-zigzags", 1, 27.5);
}

/// The same with the chemostat's medium ramp (4 cycles): the turbidostat counts the medium
/// still pending, and the thermostat heats ahead of the ramp, so the doses of the zigzags
/// cool the vial much less.
#[test]
fn ci_turbidostat_two_zigzags_with_a_medium_ramp() {
    two_zigzags("ci-turbidostat-two-zigzags-ramp", 4, 29.2);
}

/// `lowest`: the true temperature never goes below it (target 30 C).
fn two_zigzags(name: &str, smoothing: i64, lowest: f64) {
    let samps: Arc<Mutex<Vec<Samp>>> = Arc::default();
    let (tap, tap2) = (samps.clone(), samps.clone());
    let seen = Mutex::new(None);
    // Always true; takes a sample whenever `od` has a new reading (its
    // history row of `od.value`).
    let tap = cond("tap", move |cx| {
        let mut seen = seen.lock().unwrap();
        // (What is there at the start is from the calibration.)
        for r in &cx.log[seen.unwrap_or(cx.log.len())..] {
            let RecordBody::Sample { values } = &r.record.body else { continue };
            if !values.contains_key("od.value") {
                continue;
            }
            let o = cx.reactor_obs(0).unwrap();
            let vars = o.vars.vars.iter().filter_map(|e| Some((e.meta.name.to_string(), e.value.as_f64()?))).collect();
            tap.lock().unwrap().push(Samp { t: r.t, vars, volume: o.truth.as_ref().unwrap().volume_ml });
        }
        *seen = Some(cx.log.len());
        true
    });
    let two_zigzags = cond("two zigzags (OD >= 0.54, then <= 0.47)", move |_| {
        count_zigzags(tap2.lock().unwrap().iter().map(Samp::od), 0.54, 0.47) >= 2
    });
    let mut scripts = std_scripts();
    scripts.push(("zigzag".into(), include_str!("../../../scripts/std/zigzag.rhai").into()));
    let r = Scenario::new(name)
        .scripts(Scripts::Inline(scripts))
        .initial_temp(29.5)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.47)
        .set("chemostat.pump1_smoothing", chibio_api::vars::Value::Int(smoothing))
        .active(&["chemostat", "od", "turbidostat", "zigzag"])
        .at(secs(0.0), always(tap))
        .at(secs(0.0), expect_within(mins(55.0), two_zigzags))
        // The waste tube at 20 ml: after the second zigzag's two doses the OD is 0.39.
        // (One dose of 5 ml more, which the turbidostat may give, makes it 0.31.)
        .at(secs(0.0), always(truth_od_between(0.30, 0.65)))
        // (A zigzag's doses of medium at the ambient 25 °C cool the vial.)
        .at(secs(30.0), always(truth_temp_between(lowest, 31.0)))
        .bound("chemostat.pump1_rate", 0.0, 5.0)
        .bound("turbidostat.target", 0.44 - 1e-9, 0.69 + 1e-9)
        .check_interval(secs(2.0))
        .run_for(mins(55.0))
        .run_in_proc();
    let s = samps.lock().unwrap();
    for x in s.iter() {
        println!("{:6.0} s: OD {:.3}, pump 1 {:.4}, growth {:.3}/h", x.t, x.od(), x.p1(), x.f("zigzag.growth_rate"));
    }
    r.assert_ok();
    println!("{name}: wall {:.2} s, virtual {:.0} s", r.wall_s, r.virtual_s);

    let growth = |x: &Samp| x.f("zigzag.growth_rate");
    let n = count_zigzags(s.iter().map(Samp::od), 0.54, 0.47);
    assert!((2..=4).contains(&n), "about three zigzags in 55 min: {n}");
    // Every minute a reading.
    for w in s.windows(2) {
        assert!((w[1].t - w[0].t - 60.0).abs() <= 2.0, "period {:.1} s at t={:.0}", w[1].t - w[0].t, w[1].t);
    }
    // No pumping in the growth phase before the first peak.
    let first_peak = s.iter().position(|x| x.od() >= 0.54).expect("a first peak");
    assert!(s[..first_peak].iter().all(|x| x.p1() == 0.0), "pump 1 stays off while growing to the upper target");
    // The dilution pumps (at most at the maximum rate: the bound above).
    assert!(s.iter().any(|x| x.p1() > 0.0));
    // The estimate starts at 2.0, and stays there for the first 6 readings and while diluting.
    assert!(s[..6].iter().all(|x| growth(x) == 2.0));
    let g_end = growth(s.last().unwrap());
    assert!(g_end < 2.0 && g_end > 0.8, "the estimate moves from 2.0 towards the true rate (~1.1 /h): {g_end}");
    for w in s.windows(2) {
        if w[1].p1() > 0.0 && w[0].p1() > 0.0 {
            assert_eq!(growth(&w[0]), growth(&w[1]), "no update during dilution (t={:.0})", w[1].t);
        }
    }
    // Volume never above the vessel, culture always there.
    assert!(s.iter().all(|x| x.volume <= 20.0 + 1e-6 && x.volume >= 18.0));
}
