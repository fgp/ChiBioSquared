//! Conditions (docs/controlscripts.md, "Conditions"): `declare_condition`,
//! `hold`, `release`, `on(released(..))`.

use super::*;

/// Emits `o.go` at 1 s and then every minute; logs the releases.
const OWNER: &str = r#"
declare_condition("go");
declare_event("again");
on(lifecycle(started), "kickoff"); fn kickoff(info) { on(after(1.0), "handle_go"); }
on(event("o.again"), "handle_go");
on(released("go"), "handle_released");
state.log = [];
fn handle_go(info) { emit("go", 7); emit_after(60.0, "again"); }
fn handle_released(info) { state.log.push(now()); }
"#;

/// Holds `o.go` for 10 s and lets go after `$S`.
fn holder(secs: f64) -> String {
    format!(
        r#"on(event("o.go"), "handle_go");
           state.n = 0;
           fn handle_go(info, x) {{
               state.n += x;
               hold("o.go", 10.0);
               on(after({secs:?}), "handle_end");
           }}
           fn handle_end(info) {{ release("o.go"); }}"#
    )
}

fn warnings(h: &H, script: &str) -> usize {
    h.rec
        .events(chibio_api::data::events::SCRIPT_LOG)
        .iter()
        .filter(|(s, d)| s == script && d["message"].as_str().unwrap_or("").contains("has expired"))
        .count()
}

fn log(h: &H) -> Vec<f64> {
    h.state("o")["log"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect()
}

fn run(scripts: &[(&str, &str)]) -> H {
    let h = harness();
    h.run(scripts);
    h
}

#[test]
fn released_at_once_when_nobody_holds() {
    let listen = r#"on(event("o.go"), "fire"); state.n = 0; fn fire(info) { state.n += 1; }"#;
    for scripts in [vec![("o", OWNER)], vec![("o", OWNER), ("l", listen)]] {
        let h = run(&scripts);
        h.adv(130.0);
        assert_eq!(log(&h), [1.0, 61.0, 121.0]);
        assert!(h.errors("o").is_empty(), "{:?}", h.errors("o"));
    }
}

/// `released` waits for handlers that are still running: they may yet hold.
#[test]
fn released_waits_for_the_handlers_of_the_event() {
    let slow = r#"on(event("o.go"), "fire"); fn fire(info) { test_block(3.0); hold("o.go", 9.0); on(after(8.0), "end"); }
                  fn end(info) { release("o.go"); }"#;
    let limits = Limits { max_run: Duration::from_secs(100), ..Limits::default() };
    let h = harness_with(limits);
    h.run(&[("o", OWNER), ("s", slow)]);
    h.adv(8.5);
    assert!(log(&h).is_empty(), "{:?}", log(&h));
    h.adv(5.0);
    // (The release counts from the start of the run that held: 1 + 8.)
    assert_eq!(log(&h), [9.0]);
}

#[test]
fn released_when_the_last_holder_lets_go() {
    let (a, b) = (holder(3.0), holder(6.5));
    let h = run(&[("o", OWNER), ("a", &a), ("b", &b)]);
    h.adv(7.0);
    assert!(log(&h).is_empty());
    h.adv(1.0);
    assert_eq!(log(&h), [7.5]);
    h.adv(60.0);
    assert_eq!(log(&h), [7.5, 67.5]);
    assert_eq!(h.state("a")["n"], 14);
    assert_eq!(warnings(&h, "a") + warnings(&h, "b"), 0);
}

#[test]
fn a_hold_expires() {
    // `a` lets go only after its deadline.
    let a = holder(30.0);
    let h = run(&[("o", OWNER), ("a", &a)]);
    h.adv(50.0);
    assert_eq!(log(&h), [11.0]);
    assert_eq!(warnings(&h, "a"), 1);
    assert!(h.errors("a").is_empty());
}

#[test]
fn a_hold_can_be_extended() {
    let a = r#"on(event("o.go"), "fire");
               fn fire(info)   { hold("o.go", 5.0); on(after(4.0), "more"); on(after(20.0), "late"); }
               fn more(info) { hold("o.go", 10.0); }
               fn late(info) { hold("o.go", 10.0); }"#;
    let h = run(&[("o", OWNER), ("a", a)]);
    h.adv(50.0);
    assert_eq!(log(&h), [15.0]); // 1 + 4 + 10
    // An expired hold cannot be extended.
    assert!(h.errors("a")[0].contains("only possible in a handler of that condition"), "{:?}", h.errors("a"));
}

#[test]
fn a_failed_run_neither_holds_nor_releases() {
    let a = r#"on(event("o.go"), "fire"); fn fire(info) { hold("o.go", 10.0); throw "x"; }"#;
    let h = run(&[("o", OWNER), ("a", a)]);
    h.adv(5.0);
    assert_eq!(log(&h), [1.0]);

    let a = r#"on(event("o.go"), "fire"); fn fire(info) { hold("o.go", 10.0); on(after(1.0), "end"); }
               fn end(info) { release("o.go"); throw "x"; }"#;
    let h = run(&[("o", OWNER), ("a", a)]);
    h.adv(20.0);
    assert_eq!(log(&h), [11.0]);
}

#[test]
fn a_deactivated_holder_lets_go() {
    let a = holder(9.0);
    let h = run(&[("o", OWNER), ("a", &a)]);
    h.adv(4.0);
    h.host.deactivate("a", "user").unwrap();
    h.settle();
    assert_eq!(log(&h), [4.0]);
}

/// A hold of a condition that its owner's deactivation ended does not hold
/// the next one.
#[test]
fn a_reactivated_owner_starts_afresh() {
    let a = r#"on(event("o.go"), "fire"); state.n = 0;
               fn fire(info) { state.n += 1; if state.n == 1 { hold("o.go", 100.0); } }"#;
    let h = run(&[("o", OWNER), ("a", a)]);
    h.adv(2.0);
    h.host.deactivate("o", "user").unwrap();
    h.adv(1.0);
    h.activate("o");
    h.adv(2.0);
    assert_eq!(log(&h), [4.0]);
}

#[test]
fn emitting_a_held_condition_is_an_error() {
    let a = r#"on(event("o.go"), "fire"); state.n = 0;
               fn fire(info) { state.n += 1; if state.n == 1 { hold("o.go", 70.0); } }"#;
    let o = OWNER.replace("emit(\"go\", 7); emit_after(60.0, \"again\");", "emit(\"go\");")
        + "on(every(30.0), \"handle_go\");";
    let h = run(&[("a", a), ("o", &o)]);
    h.adv(62.0); // emitted at 0 (held to 70); 1, 30 and 60 fail
    assert_eq!(h.errors("o").len(), 3, "{:?}", h.errors("o"));
    assert!(h.errors("o")[0].contains("condition o.go has not been released yet"));
    h.adv(40.0);
    assert_eq!(log(&h), [70.0, 90.0]);
}

#[test]
fn a_condition_can_be_emitted_with_a_delay() {
    let o = r#"declare_condition("go"); on(lifecycle(started), "kickoff"); fn kickoff(info) { on(after(1.0), "start"); } on(released("go"), "end"); state.log = [];
               fn start(info) { emit_after(5.0, "go", 1); }
               fn end(info) { state.log.push(now()); }"#;
    let h = run(&[("o", o)]);
    h.adv(20.0);
    assert_eq!(log(&h), [6.0]);
    let a = holder(2.0);
    let h = run(&[("o", o), ("a", &a)]);
    h.adv(20.0);
    assert_eq!(log(&h), [8.0]);
}

/// A hold runs out during a pause as well; what it released is handled after.
#[test]
fn a_hold_expires_during_a_pause() {
    let a = holder(30.0);
    let h = run(&[("o", OWNER), ("a", &a)]);
    h.adv(5.0);
    h.host.pause();
    h.adv(15.0);
    assert!(log(&h).is_empty());
    h.host.resume();
    h.settle();
    assert_eq!(log(&h), [20.0]);
}

/// After a restart the holds are gone, and so is the pending condition
/// (it lives in memory like the events): no release handler runs.
#[test]
fn a_restart_loses_holds_and_conditions() {
    let a = holder(9.0);
    // (Its sequence starts once per switch-on, not again at the resume.)
    let owner = OWNER.replace("lifecycle(started)", "lifecycle(enabled)");
    let h = run(&[("o", &owner), ("a", &a)]);
    h.adv(4.0);
    let snap = h.host.snapshot();
    drop(h);
    let h = harness();
    h.load(&[("o", &owner), ("a", &a)]).unwrap();
    h.host.start(StartOptions { t_exp: 5.0, restore: Some(snap), paused: false }).unwrap();
    activate_all(&h.host);
    h.adv(100.0);
    assert!(log(&h).is_empty());
    assert!(h.errors("o").is_empty() && h.errors("a").is_empty());
}

#[test]
fn misuse_is_refused() {
    let h = harness();
    for (src, want) in [
        (r#"declare_condition("x");"#, "on(released(\"x\"), ..) is missing"),
        (r#"on(released("x"), "h"); fn h(info) {}"#, "no such declare_condition"),
        (r#"declare_condition("x"); declare_condition("x");"#, "declared twice"),
        (r#"declare_condition("failed");"#, "not a valid event name"),
        (r#"declare_condition("x"); on(released("t.x"), "h"); fn h(info) {}"#, "short name"),
        (r#"on(expired("x"), "h"); fn h(info) {}"#, "full name"),
    ] {
        let e = h.load(&[("t", src)]).unwrap_err().to_string();
        assert!(e.contains(want), "{src}: {e}");
    }
    let owner = r#"declare_condition("x"); declare_event("plain"); own(["pump1"]); on(released("x"), "h"); on(lifecycle(started), "kickoff"); fn kickoff(info) { on(after(1.0), "h"); } on(event("t.plain"), "p");
                   fn h(info) { CALL } fn p(info) { hold("t.plain", 1.0); }"#;
    for (call, want) in [
        (r#"hold("t.x", 1.0)"#, "only possible in a handler"),
        (r#"hold("t.x", 0)"#, "seconds must be"),
        (r#"emit("plain")"#, "only possible in a handler"), // in `p`
        (r#"declare_condition("y")"#, "top level"),
        (r#"pump_run("pump1", 1.0, #{ done: "x" })"#, "is a condition"),
        (r#"is_held("y")"#, "no such declare_condition"),
        (r#"emit("x"); emit("x")"#, "has not been released"),
    ] {
        let h = run(&[("t", &owner.replace("CALL", call))]);
        h.adv(2.0);
        let e = h.errors("t");
        assert!(e.first().is_some_and(|m| m.contains(want)), "{call}: {e:?}");
    }
}

/// `clear_events`: a tick that is due drops the script's older one-shots, events and
/// measurements; `is_held` tells it that a condition is not released yet.
#[test]
fn a_clearing_tick_drops_what_is_older() {
    const O: &str = r#"
        declare_condition("go");
        declare_event("plain");
        on(every(60.0), "tick", #{ clear_events: true });
        on(every(45.0), "other");
        on(released("go"), "done");
        state.log = []; state.old = 0; state.other = 0;
        fn tick(info)     { if is_held("go") { return; } on(after(5.0), "settled"); on(after(70.0), "old"); emit_after(20.0, "plain"); }
        fn settled(info)  { emit("go"); }
        fn done(info)     { state.log.push(now()); }
        fn old(info)      { state.old += 1; }
        fn other(info)    { state.other += 1; }"#;
    let a = r#"on(event("o.go"), "fire"); on(event("o.plain"), "plain"); state.n = 0; state.plain = 0;
               fn fire(info) { state.n += 1; if state.n == 1 { hold("o.go", 70.0); } }
               fn plain(info) { state.plain += 1; }"#;
    // The first hold lasts until after the next tick, which is skipped.
    let h = run(&[("a", a), ("o", O)]);
    h.adv(130.0);
    assert_eq!(log(&h), [75.0, 125.0]);
    assert_eq!(h.state("o")["old"], 0);
    // A pause in which the one-shot, then the tick, become due.
    let before = h.state("a")["n"].clone();
    h.adv(52.0); // 182: ticked at 180
    h.host.pause();
    h.adv(120.0);
    h.host.resume();
    h.settle(); // 302
    assert_eq!((h.state("a")["n"].clone(), log(&h).len()), (before, 2));
    h.adv(10.0);
    assert_eq!(log(&h)[2..], [307.0]);
    // The tick is not due yet: the one-shot runs late.
    h.adv(50.0); // 362: ticked at 360
    h.host.pause();
    h.adv(20.0);
    h.host.resume();
    h.settle();
    assert_eq!(log(&h)[3..], [382.0]);
    // The other timer, and events for other scripts, are not affected.
    assert!(h.state("o")["other"].as_i64().unwrap() >= 6);
    assert!(h.state("a")["plain"].as_i64().unwrap() >= 4);
    assert!(h.errors("o").is_empty() && h.errors("a").is_empty(), "{:?}", h.errors("o"));
    // After a restart the timer still clears.
    let snap = h.host.snapshot();
    drop(h);
    let h = harness();
    h.load(&[("a", a), ("o", O)]).unwrap();
    h.host.start(StartOptions { t_exp: 600.0, restore: Some(snap), paused: false }).unwrap();
    h.adv(2.0);
    assert_eq!(h.state("o")["old"], 0);
    h.adv(5.0);
    assert_eq!(log(&h)[4..], [605.0]);
}

#[test]
fn the_options_of_every_are_checked() {
    for (o, why) in [("#{ clear: true }", "unknown option"), ("#{ clear_events: 1 }", "must be a bool"), ("1", "must be a map")] {
        let e = harness().load(&[("t", &format!("on(every(60.0), \"h\", {o}); fn h(info) {{}}"))]).unwrap_err();
        assert!(e.to_string().contains(why), "{e}");
    }
}

/// `on(expired(..))` runs when the script's hold expires, and only then; it replaces the
/// warning.
#[test]
fn a_holder_is_told_that_its_hold_has_expired() {
    let a = |secs: f64| format!(
        r#"on(event("o.go"), "fire"); on(expired("o.go"), "late"); state.n = 0; state.late = [];
           fn fire(info) {{ state.n += 1; hold("o.go", 10.0); on(after({secs:?}), "end"); }}
           fn late(info) {{ state.late.push(info.time); state.late.push(now()); }}
           fn end(info) {{ release("o.go"); }}"#);
    // (Another script's hold expires too: each is told of its own only.)
    let b = r#"on(event("o.go"), "fire"); on(expired("o.go"), "late"); state.late = [];
               fn fire(info) { hold("o.go", 5.0); }
               fn late(info) { state.late.push(now()); }"#;
    let h = run(&[("o", OWNER), ("a", &a(20.0)), ("b", b)]);
    h.adv(50.0);
    assert_eq!(h.state("a")["late"], serde_json::json!([11.0, 11.0]));
    assert_eq!(h.state("b")["late"], serde_json::json!([6.0]));
    assert_eq!((log(&h), warnings(&h, "a")), (vec![11.0], 0));
    // It waits for the end of a pause.
    h.adv(15.0); // 65: held again since 61
    h.host.pause();
    h.adv(15.0);
    h.host.resume();
    h.settle();
    assert_eq!(h.state("a")["late"], serde_json::json!([11.0, 11.0, 71.0, 80.0]));
    // Released in time: not called.
    let h = run(&[("o", OWNER), ("a", &a(5.0))]);
    h.adv(50.0);
    assert_eq!((h.state("a")["n"].clone(), h.state("a")["late"].clone()), (1.into(), serde_json::json!([])));
    assert_eq!(log(&h), [6.0]);
}
