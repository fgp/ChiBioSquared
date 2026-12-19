//! Load phase, device variables, `state`, events.

use crate::adapters::testutil::sess;
use super::*;

const COUNTER: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
declare_variable("target", #{ defaultvalue: 30.0, min: 0.0, max: 50.0, direction: "bidirectional",
                    role: "temperature_setpoint" });
declare_variable("mode", #{ direction: "input", defaultvalue: "on" });
own(["heater"]);
on(every(10.0), "tick");
state.count = 0;
state.seen = [];
state.last_dt = 0.0;
const STEP = 1;

fn tick(info) {
    state.count += global::STEP;
    state.seen.push(now());
    state.last_dt = info.dt;
    counter.n = state.count;
    hw.heater.duty = clamp((counter.target - hw.temp.ir) * 0.1, 0.0, 1.0);
}
"#;

#[test]
fn every_runs_at_start_and_periodically_with_ev_fields() {
    let h = harness();
    h.run(&[("counter", COUNTER)]);
    assert_eq!(h.get("counter.n"), Value::Int(1));
    h.adv(25.0);
    assert_eq!(h.get("counter.n"), Value::Int(3));
    let s = h.state("counter");
    assert_eq!(s["seen"], serde_json::json!([0.0, 10.0, 20.0]));
    assert_eq!(s["last_dt"], 10.0);
    // hw.temp.ir = 26 (mock), target capped at 35 by the test configuration → 30.
    assert!((h.f("hw.heater.duty") - 0.4).abs() < 1e-9);
    assert_eq!(
        h.store.owner_of("heater"),
        Some(Owner::Script("counter".into()))
    );
    assert!(h.healthy("counter"));
    let st = h.status("counter");
    assert_eq!(st.owns, vec!["heater".to_string()]);
    assert_eq!(st.timers[0].next_due_exp_s, 30.0);
    assert!(st.last_run.unwrap().ok);
}

#[test]
fn api_writes_are_seen_at_the_next_read() {
    let h = harness();
    h.run(&[("counter", COUNTER)]);
    h.set_api("counter.target", 28.0);
    h.adv(10.0);
    assert!((h.f("hw.heater.duty") - 0.2).abs() < 1e-9);
    // Over its maximum: rejected for the API.
    assert!(h.store.write("counter.target", Value::Float(60.0), Writer::Api).is_err());
    // Options are written by the API only.
    h.set_api("counter.mode", "off");
    assert_eq!(h.get("counter.mode"), Value::String("off".into()));
}

#[test]
fn helpers_see_state_and_device_variables_and_locals_shadow() {
    let h = harness();
    h.run(&[(
        "s",
        r#"
        own(["stir"]);
        on(every(5.0), "run");
        state.x = 0.0;
        fn helper(k) { state.x += k; hw.stir.level = 0.5; hw.temp.ir }
        fn shadow() { let hw = #{ temp: #{ ir: 99.0 } }; hw.temp.ir }
        fn run(info) {
            let t = helper(2.0);
            state.ir = 0.0; // undeclared: error after the first statement
        }
        fn go2(info) {}
        "#,
    )]);
    // The run failed on the undeclared field → rolled back.
    assert_eq!(h.state("s")["x"], 0.0);
    let e = h.errors("s");
    assert_eq!(e.len(), 1);
    assert!(
        e[0].contains("state.ir is not declared (declared: x)"),
        "{e:?}"
    );
    // Device writes are transactional too: the stir write (made in a
    // helper) of the failed run is discarded.
    assert_eq!(h.f("hw.stir.level"), 0.0);

    let h = harness();
    h.run(&[(
        "s",
        r#"
        on(every(5.0), "run");
        state.a = 0.0;
        state.b = 0.0;
        fn helper() { state.a = hw.temp.ir; }
        fn shadow() { let hw = #{ temp: #{ ir: 99.0 } }; hw.temp.ir }
        fn run(info) { helper(); state.b = shadow(); }
        "#,
    )]);
    assert_eq!(h.state("s")["a"], 26.0);
    assert_eq!(h.state("s")["b"], 99.0);
}

#[test]
fn write_checks_become_script_errors() {
    let h = harness();
    h.set_api("hw.stir.level", 0.5); // manual takes stir
    let cases = [
        ("hw.heater.duty = 3;", "'hw.heater.duty' = 3: must be between 0 and 1"),
        ("hw.temp.irr", "unknown variable 'hw.temp.irr'"),
        (
            "hw.stir.level = 0.2;",
            "'hw.stir.level' is not owned by this script (owner: manual:t1)",
        ),
        ("w.mode = \"x\";", "'w.mode' is an input and read-only for scripts"),
        ("hw.temp.ir = 3.0;", "'hw.temp.ir' is a sensor"),
        ("hw.heater.duty = \"a\";", "hw.heater.duty must be a number, not text"),
        ("hw.heater.duty = 1; hw.heater.duty = 0.0/0.0;", "non-finite"),
        ("state.n = \"s\";", "state.n is an int; cannot assign a string"),
        ("state.n = 1.5;", "state.n is an int"),
        ("state.f = Fn(\"w\");", "not plain data"),
    ];
    let src: String = cases
        .iter()
        .enumerate()
        .map(|(i, (code, _))| format!("fn h{i}(info) {{ {code} }}\n"))
        .collect();
    let go: String = (0..cases.len()).map(|i| format!("on(after({i}.0), \"h{i}\"); ")).collect();
    let src = format!(
        "own([\"heater\"]);\ndeclare_variable(\"mode\", #{{ direction: \"input\", defaultvalue: \"a\" }});\nstate.n = 0;\nstate.f = 0;\n\
         on(lifecycle(\"started\"), \"kickoff\");\nfn kickoff(info) {{ {go} }}\n{src}"
    );
    let h2 = harness();
    h2.set_api("hw.stir.level", 0.5);
    h2.run(&[("w", &src)]);
    h2.adv(cases.len() as f64);
    let errs = h2.errors("w");
    assert_eq!(errs.len(), cases.len(), "{errs:#?}");
    for ((_, want), got) in cases.iter().zip(&errs) {
        assert!(got.contains(want), "want {want:?}, got {got:?}");
    }
    assert!(h2.active("w"));
    drop(h);
}

#[test]
fn ints_are_accepted_for_floats() {
    let h = harness();
    h.run(&[(
        "w",
        r#"own(["heater"]); on(every(5.0), "run"); state.f = 0.0;
           fn run(info) { hw.heater.duty = 1; state.f = 2; }"#,
    )]);
    assert_eq!(h.get("hw.heater.duty"), Value::Float(1.0));
    assert_eq!(h.state("w")["f"], 2.0);
}

#[test]
fn state_mutation_in_place_and_commit() {
    let h = harness();
    h.run(&[(
        "m",
        r#"on(every(5.0), "run");
           state.list = [];
           state.m = #{ x: 1 };
           state.c = 0;
           fn run(info) {
               state.list.push(state.c);
               state.m.x = 3;
               state.c += 1;
               if now() == 5.0 { throw "fail second"; }
           }"#,
    )]);
    h.adv(5.0); // second run throws → rolled back
    h.adv(5.0);
    let s = h.state("m");
    assert_eq!(s["list"], serde_json::json!([0, 1]));
    assert_eq!(s["m"], serde_json::json!({"x": 3}));
    assert_eq!(s["c"], 2);
    assert_eq!(h.errors("m"), vec!["fail second (line 9, column 34)".to_string()]);
    assert!(h.active("m"));
}

#[test]
fn top_level_rules() {
    let h = harness();
    let bad = [
        ("let x = 1;", "top-level `let` is not allowed (x)"),
        ("sleep(1.0);", "sleep() is not available"),
        ("measure(#{ od: 4 }, \"x\");", "measure() is not available at the top level"),
        ("hw.heater.duty = 0.5;", "writing 'hw.heater.duty' is not allowed at the top level"),
        ("on(every(1.0), \"nope\");", "handler 'nope' named in on(..) does not exist"),
        ("fn two(a, b, c, d, e, f) {} on(every(1.0), \"two\");", "handler 'two' must take the parameter info"),
        ("on(every(0.5), \"x\"); fn x(info) {}", "every(p): p must be a number ≥ 1"),
        ("own([\"temp\"]);", "'temp' is not a raw resource namespace"),
        ("own([\"led_v\"]);", "owning 'led_v' requires owning 'led_b'"),
        ("declare_variable(\"a\", #{ min: 0.0 });", "'defaultvalue' is required"),
        ("declare_variable(\"a\", #{ defaultvalue: 1, colour: 2 });", "unknown key 'colour'"),
        ("declare_variable(\"a\", #{ defaultvalue: 1 }); declare_variable(\"a\", #{ direction: \"input\", defaultvalue: 2 });", "declared twice"),
        ("state.f = Fn(\"x\");", "not plain data"),
        ("fn f( {", "syntax error"),
    ];
    for (src, want) in bad {
        let e = h.load(&[("t", src)]).unwrap_err().to_string();
        assert!(e.contains(want), "{src}: want {want:?}, got {e:?}");
    }
    // Reserved / invalid names.
    assert!(h.load(&[("hw", "")]).is_err());
    assert!(h.load(&[("Bad", "")]).is_err());
    // Allowed: const, fn, log, reading device variables.
    h.load(&[("t", "const A = [1, 2]; log(hw.temp.ir); fn f(info) {}")])
        .unwrap();
}

#[test]
fn ownership_conflicts_are_rejected_at_activation() {
    let h = harness();
    // Declaring the same resource twice is fine: only one of them may be
    // active at a time.
    h.load(&[("a", "own([\"heater\"]);"), ("b", "own([\"stir\", \"heater\"]);")])
        .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("a");
    let e = h.host.activate("b").unwrap_err();
    assert_eq!(
        e,
        chibio_api::control::ControlError::ResourceBusy {
            resource: "heater".into(),
            owner: "script:a".into()
        }
    );
    // Nothing of `b` was taken.
    assert_eq!(h.store.owner_of("stir"), Some(Owner::None));
    assert_eq!(h.status("b").state, ScriptState::Inactive);
    h.host.deactivate("a", "user").unwrap();
    h.activate("b");
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("b".into())));
    assert!(h.load(&[("a", ""), ("a", "")]).is_err());
}

#[test]
fn a_variable_has_one_owner() {
    let h = harness();
    let a = "declare_variable(\"x\", #{ defaultvalue: 0.0, direction: \"bidirectional\" }); declare_variable(\"y\", #{ defaultvalue: 0.0 });";
    let own = |v: &str| format!("own([\"{v}\"]);");
    for (v, want) in [
        ("a.y", "not bidirectional"),
        ("a.z", "unknown variable"),
        ("c.x", "unknown variable"),
        ("b.x", "another script"),
        ("hw.stir.level", "another script"),
    ] {
        let e = h.load(&[("a", a), ("b", &own(v))]).unwrap_err().to_string();
        assert!(e.contains(want), "{v}: want {want:?}, got {e:?}");
    }
    h.load(&[("a", a), ("b", &own("a.x")), ("c", &own("a.x"))]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("b");
    assert_eq!(
        h.host.activate("c").unwrap_err(),
        chibio_api::control::ControlError::ResourceBusy { resource: "a.x".into(), owner: "script:b".into() }
    );
    h.host.deactivate("b", "user").unwrap();
    h.activate("c");
}

#[test]
fn manual_yields_at_start() {
    let h = harness();
    h.set_api("hw.heater.duty", 0.3);
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Manual(sess())));
    h.run(&[("a", "own([\"heater\"]);")]);
    assert_eq!(h.store.owner_of("heater"), Some(Owner::Script("a".into())));
    assert_eq!(h.f("hw.heater.duty"), 0.0);
}

/// Limits that let a run block for a while (`test_block`).
fn slow_runs() -> Limits {
    Limits { max_run: Duration::from_secs(100), stall: Duration::from_secs(100), ..Limits::default() }
}

#[test]
fn missed_runs_execute_once_while_busy() {
    let h = harness_with(slow_runs());
    h.run(&[(
        "m",
        r#"on(every(10.0), "fast");
           on(every(100.0), "slow");
           state.log = [];
           fn fast(info) { state.log.push([now(), info.scheduled, info.missed, info.first]); }
           fn slow(info) { test_block(35.0); }"#,
    )]);
    h.adv(45.0);
    let log = h.state("m")["log"].clone();
    // fast at 0; slow sleeps 0..35; fast due at 10 runs at 35 with 20, 30
    // missed; next due 40.
    assert_eq!(
        log,
        serde_json::json!([[0.0, 0.0, 0, true], [35.0, 10.0, 2, false], [40.0, 40.0, 0, false]])
    );
}

#[test]
fn a_long_run_blocks_only_its_own_script() {
    let h = harness_with(slow_runs());
    h.run(&[
        ("a", r#"on(every(100.0), "run"); state.done = false;
                 fn run(info) { test_block(50.0); state.done = true; }"#),
        ("b", r#"on(every(10.0), "run"); state.n = 0; fn run(info) { state.n += 1; }"#),
    ]);
    h.adv(45.0);
    assert_eq!(h.state("b")["n"], 5);
    assert_eq!(h.state("a")["done"], false);
    assert!(matches!(
        h.status("a").state,
        ScriptState::InHandler { .. }
    ));
    h.adv(10.0);
    assert_eq!(h.state("a")["done"], true);
}

#[test]
fn after_one_shots_chained() {
    let h = harness();
    h.run(&[(
        "c",
        r#"on(lifecycle("started"), "kickoff");
           fn kickoff(info) { on(after(5.0), "step1"); }
           state.t = [];
           fn step1(info) { state.t.push(now()); on(after(3.0), "step2"); }
           fn step2(info) { state.t.push(now()); if state.t.len() < 4 { on(after(1.0), "step2"); } }"#,
    )]);
    h.adv(20.0);
    assert_eq!(h.state("c")["t"], serde_json::json!([5.0, 8.0, 9.0, 10.0]));
    assert!(h.status("c").timers.is_empty());
    // on(every) inside a handler is an error.
    let h = harness();
    h.run(&[("c", r#"on(lifecycle("started"), "x"); fn x(info) { on(every(5.0), "x"); }"#)]);
    assert!(h.errors("c")[0].contains("only allowed at the top level"));
    // A one-shot at the top level is an error (it would be re-armed or lost
    // at a restart).
    let e = harness().load(&[("c", r#"on(after(5.0), "x"); fn x(info) {}"#)]).unwrap_err();
    assert!(e.to_string().contains("not allowed at the top level"), "{e}");
}

#[test]
fn log_and_no_record_or_wall_clock() {
    let h = harness();
    h.run(&[(
        "r",
        r#"on(every(60.0), "run");
           fn run(info) {
               log_warn("hello");
               print("printed");
           }"#,
    )]);
    assert!(h.errors("r").is_empty(), "{:?}", h.errors("r"));
    // `record(map)`, `wall_now()` and `clock_confirmed()` are gone.
    for call in ["record(#{ a: 1 })", "wall_now()", "clock_confirmed()"] {
        let h2 = harness();
        h2.run(&[("x", &format!(r#"on(every(60.0), "run"); fn run(info) {{ let v = {call}; }}"#))]);
        assert_eq!(h2.errors("x").len(), 1, "{call}");
    }
    let logs = h.script_logs(tracing::Level::WARN);
    assert_eq!(logs, vec![("r".to_string(), "hello".to_string())]);
    assert_eq!(h.rec.runs("r").len(), 1);
}


#[test]
fn now_is_experiment_time() {
    let h = harness();
    h.load(&[("t", r#"on(every(10.0), "run"); state.n = []; fn run(info) { state.n.push(now()); }"#)])
        .unwrap();
    h.host
        .start(StartOptions {
            t_exp: 100.0,
            ..Default::default()
        })
        .unwrap();
    super::activate_all(&h.host);
    h.settle();
    h.adv(10.0);
    h.adv(10.0);
    assert_eq!(h.state("t")["n"], serde_json::json!([100.0, 110.0, 120.0]));
    assert!((h.host.t_exp() - 120.0).abs() < 1e-6);
}

#[test]
fn pause_and_resume() {
    let h = harness();
    h.run(&[("p", r#"on(every(10.0), "run"); state.m = []; fn run(info) { state.m.push(info.missed); }"#)]);
    h.host.pause();
    h.adv(35.0);
    assert_eq!(h.state("p")["m"], serde_json::json!([0]));
    h.host.resume();
    h.settle();
    assert_eq!(h.state("p")["m"], serde_json::json!([0, 2]));
}

/// A run's writes, one-shots and records apply together when it returns
/// (docs/controlscripts.md, "A run's effects apply when it returns"): not before, and not at all if it fails.
#[test]
fn run_effects_apply_at_return() {
    let h = harness();
    h.run(&[(
        "t",
        r#"own(["stir", "heater"]);
           on(every(100.0), "run");
           state.seen = 0.0;
           fn run(info) {
               hw.stir.level = 0.3;
               hw.heater.duty = 0.1;
               state.seen = hw.stir.level;      // reads its own write
               test_block(8.0);
               if info.first { return; }
               hw.stir.level = 0.9;
               throw "fail";
           }"#,
    )]);
    h.adv(5.0);
    // In the run: nothing applied yet.
    assert_eq!(h.f("hw.stir.level"), 0.0);
    assert_eq!(h.f("hw.heater.duty"), 0.0);
    h.adv(6.0);
    assert_eq!(h.f("hw.stir.level"), 0.3);
    assert_eq!(h.f("hw.heater.duty"), 0.1);
    assert_eq!(h.state("t")["seen"], 0.3);
    // The second run fails: none of its writes apply.
    h.adv(100.0);
    assert_eq!(h.errors("t").len(), 1);
    assert_eq!(h.f("hw.stir.level"), 0.3);
}

#[test]
fn sleep_is_not_available() {
    let h = harness();
    h.run(&[(
        "s",
        r#"on(every(100.0), "run"); fn run(info) { sleep(1.0); }"#,
    )]);
    h.adv(1.0);
    assert!(h.errors("s")[0].contains("sleep() is not available"), "{:?}", h.errors("s"));
}

/// Presentation metadata and choices in `declare_variable` / `option`, and
/// `describe` / `needs`.
#[test]
fn declarations_carry_presentation_metadata() {
    let h = harness();
    let infos = h
        .load(&[(
            "w",
            r##"
describe(#{ title: "W", description: "does w", standard: true });
needs(["other"]);
needs(["other", "third"]);
own(["stir"]);
declare_variable("mode", #{ direction: "input", defaultvalue: "a", choices: ["a", "b"], label: "Mode", group: "Main" });
declare_variable("gain", #{ direction: "input", defaultvalue: 3, choices: [1, 3, 5], advanced: true });
declare_variable("x", #{ direction: "input", defaultvalue: 0.5, min: 0.0, max: 1.0, step: 0.05, precision: 2, unit: "OD", plot: "OD", range: [0, 1.5], overview: true });
declare_variable("n", #{ defaultvalue: 0, label: "Count", group: "Status", advanced: true });
"##,
        )])
        .unwrap();
    let d = &infos[0].decl;
    assert_eq!((d.title.as_deref(), d.description.as_deref(), d.standard), (Some("W"), Some("does w"), true));
    assert_eq!(d.needs, ["other", "third"]);
    let v = |n: &str| d.vars.iter().find(|m| m.name.as_str() == format!("w.{n}")).unwrap();
    assert_eq!(v("mode").choices, [Value::from("a"), Value::from("b")]);
    assert_eq!(
        (v("mode").label.as_deref(), v("mode").group.as_deref(), v("mode").advanced),
        (Some("Mode"), Some("Main"), false)
    );
    assert_eq!(v("gain").choices, [Value::Int(1), Value::Int(3), Value::Int(5)]);
    assert!(v("gain").advanced && v("gain").label.is_none());
    assert_eq!((v("x").step, v("x").precision), (Some(0.05), Some(2)));
    assert!(v("n").advanced);
    assert_eq!((v("x").plot.as_deref(), v("x").overview), (Some("OD"), true));
    assert_eq!((v("n").plot.as_deref(), v("n").overview), (None, false));
    assert_eq!((v("x").range, v("n").range), (Some([0.0, 1.5]), None));
    h.host.start(StartOptions::default()).unwrap();
    // The store enforces the choices.
    let w = |n: &str, v: Value| h.store.write(n, v, Writer::Api);
    assert!(w("w.mode", Value::from("c")).is_err());
    assert!(w("w.mode", Value::from("b")).is_ok());
    assert!(w("w.gain", Value::Int(4)).is_err());
    assert!(w("w.gain", Value::Int(5)).is_ok());
}

/// `direction` decides who sets a variable.
#[test]
fn the_direction_of_a_variable_decides_who_sets_it() {
    let h = harness();
    h.run(&[(
        "a",
        r#"declare_variable("inp", #{ direction: "input", defaultvalue: 1.0 });
           declare_variable("outp", #{ defaultvalue: 1.0 });
           declare_variable("both", #{ type: "variable", direction: "bidirectional", defaultvalue: 1.0 });"#,
    )]);
    let ok = |n: &str, w: Writer| h.store.write(n, Value::Float(2.0), w).is_ok();
    for (name, user, owner, other) in
        [("a.inp", true, false, false), ("a.outp", false, true, false), ("a.both", true, true, true)]
    {
        assert_eq!(h.store.meta(name).unwrap().writable, user, "{name}");
        assert_eq!(ok(name, Writer::Api), user, "{name}: the user");
        assert_eq!(ok(name, Writer::Script("a")), owner, "{name}: its script");
        assert_eq!(ok(name, Writer::Script("b")), other, "{name}: another script");
    }
}

#[test]
fn bad_presentation_metadata_is_a_load_error() {
    let h = harness();
    for (decl, want) in [
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", choices: [] });"#, "must not be empty"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", choices: ["y"] });"#, "invalid default"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", choices: [1] });"#, "variable's type"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: true, choices: [true] });"#, "variable's type"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", choices: "x" });"#, "must be an array"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", step: 1.0 });"#, "only allowed for numbers"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: 1.0, step: 0.0 });"#, "must be positive"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: 1.0, precision: 12 });"#, "0..9"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", plot: "OD" });"#, "only allowed for numbers"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: "x", range: [0, 1] });"#, "only allowed for numbers"),
        (r#"declare_variable("a", #{ defaultvalue: 1.0, range: [1, 0] });"#, "'range' must be"),
        (r#"declare_variable("a", #{ defaultvalue: 1.0, range: [0] });"#, "'range' must be"),
        (r#"declare_variable("a", #{ defaultvalue: 1.0, range: 1 });"#, "'range' must be"),
        (r#"declare_variable("a", #{ type: "button" });"#, "'type' must be"),
        (r#"declare_variable("a", #{ type: "event", defaultvalue: 1.0 });"#, "does not go with an event"),
        (r#"declare_variable("a", #{ defaultvalue: 1.0, direction: "in" });"#, "'direction' must be"),
        (r#"declare_variable("a", #{ type: "event", direction: "input" });"#, "does not go with an event"),
        (r#"declare_variable("stopped", #{ type: "event" });"#, "reserved"),
        (r#"declare_variable("a", #{ type: "event" }); declare_condition("a"); on(released("a"), "h"); fn h(i) {}"#, "declared event already"),
        (r#"declare_condition("a"); declare_variable("a", #{ type: "event" }); on(released("a"), "h"); fn h(i) {}"#, "declared event already"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: 1.0, overview: 1 });"#, "must be a bool"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: 1.0, label: 3 });"#, "must be a string"),
        (r#"declare_variable("a", #{ direction: "input", defaultvalue: 1.0, advanced: 1 });"#, "must be a bool"),
        (r#"needs(["w"]);"#, "cannot need itself"),
        (r#"needs(["Bad"]);"#, "not a script name"),
        (r#"describe(#{ colour: "x" });"#, "unknown key"),
        (r#"describe(#{ title: 1 });"#, "must be a string"),
    ] {
        let mut err = h.load(&[("w", decl)]).err().map(|e| e.to_string()).unwrap_or_default();
        if err.is_empty() {
            // A default that is not a choice fails when the variables are declared.
            err = h.host.start(StartOptions::default()).err().map(|e| e.to_string()).unwrap_or_default();
            h.host.stop();
        }
        assert!(err.contains(want), "{decl}: want {want:?}, got {err:?}");
    }
}
