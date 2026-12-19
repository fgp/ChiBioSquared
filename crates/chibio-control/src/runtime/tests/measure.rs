//! `measure(request, "handler")` (docs/controlscripts.md, "Measurements").

use super::*;
use crate::adapters::testutil::Call;
use chibio_api::hal::HalError;
use chibio_api::ids::Output;

fn timeout() -> HalError {
    HalError::Timeout { message: "x".into() }
}

/// One measurement of 5 readings (1 s) every 100 s; logs `[now, time,
/// number of readings, error]`.
const ONE: &str = r#"
on(every(100.0), "run");
persist.log = [];
fn run(info) { measure(#{ od: 5 }, "done"); }
fn done(info, result) {
    let n = if result.od == () { 0 } else { result.od.len() };
    persist.log.push([now(), info.time, n, info.error]);
}
"#;

fn log(h: &H) -> Vec<serde_json::Value> {
    h.state("m")["log"].as_array().unwrap().clone()
}

#[test]
fn every_part_is_delivered() {
    let h = harness();
    h.reactor.set_spectrum_fn(|r| vec![6500; r.bands.len()]);
    h.run(&[(
        "m",
        r#"on(every(60.0), "run"); state.r = #{};
           fn run(info) {
               measure(#{
                   od: 2, temperatures: true,
                   fp: #{ a: #{ led: "LEDD", bands: ["CLEAR", "nm510"], gain: 1 },
                          b: #{ led: "LEDB", bands: ["CLEAR"], gain: 10, level: 0.3 } },
                   spectra: #{ dark: #{ bands: ["nm510", "CLEAR"], gain: 1, steps: 255 },
                               lit: #{ bands: ["NIR"], gain: 2, steps: 10, light: #{ LEDC: 0.2 } } },
               }, "done");
           }
           fn done(info, result) {
               let r = result;
               if info.error != () { throw info.error; }
               state.r = #{ od: r.od[1], n: r.od.len(), ir: r.temperatures.ir, glitch: r.temperatures.ir_glitch,
                         base: r.fp.a[0], emission: r.fp.a[1], len: r.fp.b.len(),
                         nm510: r.spectra.dark.nm510, nir: r.spectra.lit.NIR,
                         now: now(), time: info.time };
           }"#,
    )]);
    assert_eq!(h.state("m")["r"], serde_json::json!({}));
    assert_eq!(h.status("m").state, ScriptState::Idle, "the script does not wait");
    h.adv(1.0); // 0.25 s between the OD readings
    assert!(h.errors("m").is_empty(), "{:?}", h.errors("m"));
    let r = h.state("m")["r"].clone();
    let v = |k: &str| r[k].clone();
    assert_eq!(v("od"), serde_json::json!(6500.0));
    assert_eq!(v("n"), serde_json::json!(2));
    assert_eq!(v("ir"), serde_json::json!(26.0));
    assert_eq!(v("glitch"), serde_json::json!(false));
    assert_eq!(v("base"), serde_json::json!(6500.0));
    assert_eq!(v("emission"), serde_json::json!(6500.0));
    assert_eq!(v("len"), serde_json::json!(1));
    assert_eq!(v("nm510"), serde_json::json!(6500));
    assert_eq!(v("nir"), serde_json::json!(6500));
    for k in ["now", "time"] {
        assert!((v(k).as_f64().unwrap() - 0.25).abs() < 1e-6, "{k} {:?}", v(k));
    }
    // The legacy order: OD, FP (by name), then the spectra.
    let lights: Vec<Vec<(Output, f64)>> = h
        .reactor
        .calls()
        .into_iter()
        .filter_map(|c| match c {
            Call::Spectrum(r) => Some(r.illumination.iter().map(|l| (l.output, l.level)).collect()),
            _ => None,
        })
        .collect();
    let out = |s: &str| s.parse::<Output>().unwrap();
    assert_eq!(
        lights,
        [
            vec![(Output::Laser650, 0.5)],
            vec![(Output::Laser650, 0.5)],
            vec![(out("LEDD"), 0.1)],
            vec![(out("LEDB"), 0.3)],
            vec![],
            vec![(out("LEDC"), 0.2)],
        ]
    );
}

#[test]
fn a_failed_part_leaves_the_others() {
    let h = harness();
    h.reactor.fail_next("measure_spectrum", timeout());
    h.run(&[(
        "m",
        r#"on(every(60.0), "run"); state.error = ""; state.od = true; state.ir = 0.0; state.base = 0.0;
           fn run(info) {
               measure(#{ od: 1, temperatures: true, fp: #{ a: #{ led: "LEDD", bands: ["CLEAR"], gain: 1 } } }, "done");
           }
           fn done(info, result) {
               state.error = info.error;
               state.od = result.od != ();
               state.ir = result.temperatures.ir;
               state.base = result.fp.a[0];
           }"#,
    )]);
    let s = h.state("m");
    assert!(h.errors("m").is_empty(), "{:?}", h.errors("m"));
    assert!(s["error"].as_str().unwrap().starts_with("od: "), "{s:?}");
    assert_eq!((s["od"].clone(), s["ir"].clone(), s["base"].clone()), (false.into(), 26.0.into(), 1000.0.into()));
}

#[test]
fn a_panic_is_an_error_of_the_measurement() {
    let h = harness();
    h.reactor.set_spectrum_fn(|_| panic!("driver bug"));
    h.run(&[("m", ONE)]);
    assert!(h.errors("m").is_empty(), "{:?}", h.errors("m"));
    let l = log(&h);
    assert_eq!(l.len(), 1);
    assert!(l[0][3].as_str().unwrap().contains("driver bug"), "{l:?}");
}

/// A measurement is an effect of the run: it starts after the run's writes
/// have reached the HAL, and not at all if the run fails.
#[test]
fn it_starts_after_the_runs_writes_and_only_if_the_run_succeeds() {
    let h = harness();
    h.run(&[(
        "m",
        r#"own(["stir"]); on(every(60.0), "run"); declare_variable("fail", #{ direction: "input", defaultvalue: false });
           fn run(info) {
               measure(#{ od: 1 }, "done");
               hw.stir.level = 0.5;                  // (the order in the handler does not matter)
               if m.fail { throw "boom"; }
           }
           fn done(info, result) {}"#,
    )]);
    let calls = h.reactor.take_calls();
    let set = calls.iter().position(|c| {
        matches!(c, Call::SetOutputs { levels, .. } if levels.contains(&(Output::Stir, 0.5)))
    });
    let measured = calls.iter().position(|c| matches!(c, Call::Spectrum(_)));
    assert!(set.is_some() && measured.is_some() && set < measured, "{calls:?}");
    h.set_api("m.fail", true);
    h.adv(60.0);
    assert_eq!(h.errors("m").len(), 1);
    let calls = h.reactor.take_calls();
    assert!(!calls.iter().any(|c| matches!(c, Call::Spectrum(_))), "{calls:?}");
}

/// The script's other handlers run while it measures.
#[test]
fn other_handlers_run_meanwhile() {
    let h = harness();
    h.run(&[(
        "m",
        r#"on(every(1.0), "tick"); on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(0.5), "run"); } state.log = [];
           fn tick(info) { state.log.push("tick"); }
           fn run(info) { measure(#{ od: 9 }, "done"); state.log.push("run"); }
           fn done(info, result) { state.log.push("done"); }"#,
    )]);
    h.adv(2.9);
    assert_eq!(
        h.state("m")["log"],
        serde_json::json!(["tick", "run", "tick", "tick", "done"])
    );
}

/// A new request for the same handler replaces the one in flight; one for
/// another handler does not.
#[test]
fn a_new_request_replaces_the_one_for_the_same_handler() {
    let h = harness();
    h.run(&[(
        "m",
        r#"on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(0.0), "first"); on(after(0.5), "second"); } state.log = [];
           fn first(info) { measure(#{ od: 5 }, "a"); measure(#{ od: 4 }, "b"); }
           fn second(info) { measure(#{ od: 3 }, "a"); }
           fn a(info, result) { state.log.push(["a", now(), result.od.len()]); }
           fn b(info, result) { state.log.push(["b", now(), result.od.len()]); }"#,
    )]);
    h.adv(10.0);
    assert!(h.errors("m").is_empty(), "{:?}", h.errors("m"));
    assert_eq!(h.state("m")["log"], serde_json::json!([["b", 0.75, 4], ["a", 1.0, 3]]));
}

/// A result that waits in the queue is removed by a new request, too.
#[test]
fn a_new_request_replaces_a_result_not_yet_handled() {
    let h = harness();
    h.run(&[(
        "m",
        r#"on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(0.0), "first"); on(after(0.1), "second"); } state.log = [];
           fn first(info) { measure(#{ od: 5 }, "done"); }
           fn second(info) { test_block(5.0); measure(#{ od: 2 }, "done"); }
           fn done(info, result) { state.log.push(result.od.len()); }"#,
    )]);
    h.adv(10.0);
    assert_eq!(h.state("m")["log"], serde_json::json!([2]));
}

#[test]
fn a_deactivation_drops_the_result() {
    let h = harness();
    h.run(&[("m", ONE)]);
    h.adv(0.5);
    h.host.deactivate("m", "user").unwrap();
    h.activate("m"); // the old measurement would end at 1.0, the new one ends at 1.5
    h.adv(5.0);
    let l = log(&h);
    assert_eq!(l, [serde_json::json!([1.5, 1.5, 5, null])]);
    assert!(h.errors("m").is_empty());
}

#[test]
fn a_run_that_deactivates_the_script_measures_nothing() {
    let h = harness();
    h.run(&[(
        "m",
        r#"on(every(60.0), "run"); fn run(info) { measure(#{ od: 1 }, "done"); deactivate(); } fn done(info, result) {}"#,
    )]);
    h.adv(1.0);
    assert!(!h.active("m"));
    assert!(!h.reactor.calls().iter().any(|c| matches!(c, Call::Spectrum(_))));
}

/// During a pause (device fault, HAL restart) the result, here a HAL error,
/// waits for the resume.
#[test]
fn a_result_waits_for_the_end_of_a_pause() {
    let h = harness();
    h.run(&[("m", ONE)]);
    h.adv(0.1);
    h.reactor.fail_next("measure_spectrum", timeout());
    h.host.pause();
    h.adv(50.0);
    assert!(log(&h).is_empty());
    h.host.resume();
    h.settle();
    let l = log(&h);
    assert_eq!(l.len(), 1);
    assert!((l[0][0].as_f64().unwrap() - 50.1).abs() < 1e-6, "{l:?}");
    assert!((l[0][1].as_f64().unwrap() - 0.25).abs() < 1e-6, "{l:?}");
    assert!(l[0][3].as_str().unwrap().starts_with("od: "), "{l:?}");
    h.adv(100.0);
    assert_eq!(log(&h).len(), 2);
}

/// Neither a measurement in flight nor a result not yet handled survives a
/// restart of the process; the script's timer recovers.
#[test]
fn a_restart_loses_the_result() {
    let h = harness();
    h.run(&[("m", ONE)]);
    h.host.pause();
    h.adv(5.0); // the result waits
    let snap = h.host.snapshot();
    assert_eq!(snap.timers["m"].len(), 1, "{:?}", snap.timers);
    drop(h);
    let h = harness();
    h.load(&[("m", ONE)]).unwrap();
    h.host.start(StartOptions { t_exp: 5.0, restore: Some(snap), paused: false }).unwrap();
    h.adv(90.0);
    assert!(log(&h).is_empty());
    h.adv(10.0); // the timer, at 100 s
    assert_eq!(log(&h).len(), 1);
}

#[test]
fn requests_are_checked() {
    for (call, want) in [
        (r#"measure(#{ od: 1 }, "nope")"#, "no function nope(info, result)"),
        (r#"measure(#{ od: 1 }, "two")"#, "no function two(info, result)"),
        (r#"measure(#{}, "done")"#, "nothing to measure"),
        (r#"measure(#{ fp: #{} }, "done")"#, "nothing to measure"),
        (r#"measure(#{ od: 0 }, "done")"#, "od = 0 not in 1..=16"),
        (r#"measure(#{ od: 17 }, "done")"#, "od = 17 not in 1..=16"),
        (r#"measure(#{ od: true }, "done")"#, "od must be an integer"),
        (r#"measure(#{ temperatures: 1 }, "done")"#, "temperatures must be a bool"),
        (r#"measure(#{ oD: 1 }, "done")"#, "unknown key 'oD'"),
        (r#"measure(#{ fp: 1 }, "done")"#, "fp must be a map"),
        (r#"measure(#{ fp: #{ a: #{ bands: ["CLEAR"], gain: 1 } } }, "done")"#, "fp.a: 'led' is required"),
        (r#"measure(#{ fp: #{ a: #{ led: "LEDZ", bands: ["CLEAR"], gain: 1 } } }, "done")"#, "'LEDZ' is not an LED"),
        (r#"measure(#{ fp: #{ a: #{ led: "HEAT", bands: ["CLEAR"], gain: 1 } } }, "done")"#, "'HEAT' is not an LED"),
        (r#"measure(#{ fp: #{ a: #{ led: "LEDA", bands: ["blue"], gain: 1 } } }, "done")"#, "unknown band 'blue'"),
        (r#"measure(#{ fp: #{ a: #{ led: "LEDA", bands: [], gain: 1 } } }, "done")"#, "no bands"),
        (r#"measure(#{ fp: #{ a: #{ led: "LEDA", bands: ["CLEAR"], gain: 11 } } }, "done")"#, "gain = 11"),
        (r#"measure(#{ fp: #{ a: #{ led: "LEDA", bands: ["CLEAR"], gain: 1, level: 2 } } }, "done")"#, "level must be"),
        (r#"measure(#{ spectra: #{ a: #{ bands: ["CLEAR"], gain: 1 } } }, "done")"#, "spectra.a: 'steps' is required"),
        (r#"measure(#{ spectra: #{ a: #{ bands: ["CLEAR"], gain: 1, steps: 300 } } }, "done")"#, "steps = 300"),
    ] {
        let h = harness();
        let src = format!(r#"on(every(60.0), "run"); fn run(info) {{ {call}; }} fn done(info, result) {{}} fn two(a) {{}}"#);
        h.run(&[("m", &src)]);
        let e = h.errors("m");
        assert!(e.first().is_some_and(|m| m.contains(want)), "{call}: want {want:?}, got {e:?}");
    }
}
