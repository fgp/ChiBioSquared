//! Pins the Rhai behaviours the runtime relies on (rhai is pinned to 1.27). If one of these fails after a Rhai upgrade, the
//! device-variable / `state` design needs revisiting.

use super::*;

#[test]
fn shared_resolver_values_are_writable() {
    // The resolver returns a *shared* handle; a write through the indexer
    // must reach the store (a plain value would be "constant").
    let h = harness();
    h.run(&[("w", r#"own(["stir"]); on(every(5.0), "run"); fn run(info) { hw.stir.level = 0.5; hw.stir.level += 0.25; }"#)]);
    assert_eq!(h.f("hw.stir.level"), 0.75);
    assert!(h.errors("w").is_empty());
}

#[test]
fn resolver_works_inside_helper_functions() {
    let h = harness();
    h.run(&[(
        "w",
        r#"own(["stir"]); on(every(5.0), "run"); state.v = 0.0;
           fn inner() { hw.stir.level = 0.25; state.v = hw.temp.ir + hw.stir.level; }
           fn outer() { inner(); }
           fn run(info) { outer(); }"#,
    )]);
    assert_eq!(h.state("w")["v"], 26.25);
}

#[test]
fn state_mutations_write_back_through_the_indexer() {
    let h = harness();
    h.run(&[(
        "w",
        r#"on(every(5.0), "run"); state.c = 0; state.l = []; state.m = #{ x: 1, y: [1] };
           fn bump() { state.c += 1; state.m.y.push(2); }
           fn run(info) { state.c += 1; state.l.push("a"); state.m.x = 3; bump(); }"#,
    )]);
    assert_eq!(
        serde_json::Value::Object(h.state("w")),
        serde_json::json!({"c": 2, "l": ["a"], "m": {"x": 3, "y": [1, 2]}})
    );
}

#[test]
fn locals_shadow_namespaces() {
    let h = harness();
    h.run(&[(
        "w",
        r#"on(every(5.0), "run"); state.v = 0.0;
           fn f(hw) { hw.stir.level }
           fn run(info) { let hw = #{ heater: #{ duty: 7.0 } }; state.v = hw.heater.duty + f(#{ stir: #{ level: 1.0 } }); }"#,
    )]);
    assert_eq!(h.state("w")["v"], 8.0);
}

#[test]
fn constants_global_and_direct() {
    let h = harness();
    h.run(&[(
        "w",
        r#"const K = 2; const L = [1, 2];
           on(every(5.0), "run"); state.v = 0;
           fn helper() { K + global::K + L.len() }
           fn run(info) { state.v = K + global::K + helper(); }"#,
    )]);
    assert_eq!(h.state("w")["v"], 10);
}

#[test]
fn no_file_access_or_eval() {
    let h = harness();
    assert!(h.load(&[("w", r#"import "x" as y;"#)]).is_err());
    assert!(h.load(&[("w", r#"eval("1");"#)]).is_err());
    assert!(h.load(&[("w", r#"fn f(info) { timestamp() }"#)]).is_ok());
    h.run(&[("w", r#"on(every(5.0), "run"); fn run(info) { timestamp(); }"#)]);
    assert!(h.errors("w")[0].contains("timestamp"), "{:?}", h.errors("w"));
}

/// `hw` groups the device's variables; `hw["<group>"]` works for computed
/// names, and scripts may have the names of groups.
#[test]
fn device_variables_are_in_hw() {
    let h = harness();
    h.load(&[
        (
            "stir",
            r#"own(["stir", "led_a", "led_b"]); on(every(5.0), "run"); declare_variable("level", #{ defaultvalue: 3.0 });
               state.v = 0.0;
               fn run(info) {
                   for x in ["a", "b"] { hw["led_" + x].level = 0.1; }
                   hw.stir.level = 0.25; hw.stir.level += 0.25;
                   stir.level = 4.0;
                   state.v = hw.stir.level + stir.level;
               }"#,
        ),
        ("bad2", r#"on(every(5.0), "f"); fn f(info) { hw.nope.x = 1.0; }"#),
        ("bad3", r#"on(every(5.0), "f"); fn f(info) { hw.heater = hw.temp; }"#),
    ])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    for s in ["stir", "bad2", "bad3"] {
        h.activate(s);
    }
    h.settle();
    assert_eq!(h.state("stir")["v"], 4.5, "{:?}", h.errors("stir"));
    assert_eq!((h.f("hw.led_a.level"), h.f("hw.led_b.level"), h.f("hw.stir.level")), (0.1, 0.1, 0.5));
    assert_eq!(h.f("stir.level"), 4.0);
    assert!(h.errors("bad2")[0].contains("hw.nope"), "{:?}", h.errors("bad2"));
    assert!(!h.errors("bad3").is_empty());
}
