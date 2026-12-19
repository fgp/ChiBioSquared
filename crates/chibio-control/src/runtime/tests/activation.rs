//! Per-script activation (docs/design.md, "Lifecycle of experiments and scripts"): the activation check,
//! self-deactivation, `persist` / `state` / `persist: false` memory.

use super::*;
use chibio_api::control::ControlError;

const CHECKED: &str = r#"
declare_variable("ok", #{ direction: "input", defaultvalue: false });
own(["stir"]);
on(lifecycle("check"), "check");
on(every(10.0), "tick");
fn check(info) { if !chk.ok { throw "not ready: set ok"; } }
fn tick(info) { hw.stir.level = 0.3; }
"#;

#[test]
fn the_activation_check_refuses_and_changes_nothing() {
    let h = harness();
    h.load(&[("chk", CHECKED)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    match h.host.activate("chk") {
        Err(ControlError::Script { script, message }) => {
            assert_eq!(script, "chk");
            assert!(message.contains("not ready: set ok"), "{message}");
        }
        e => panic!("{e:?}"),
    }
    assert_eq!(h.status("chk").state, ScriptState::Inactive);
    assert_eq!(h.store.owner_of("stir"), Some(Owner::None));
    assert!(h.rec.events("script_activated").is_empty());
    // Options are writable while the script is inactive.
    h.set_api("chk.ok", true);
    h.activate("chk");
    assert_eq!(h.store.owner_of("stir"), Some(Owner::Script("chk".into())));
    assert_eq!(h.f("hw.stir.level"), 0.3);
    assert_eq!(h.rec.events("script_activated").len(), 1);
}

/// The check is read-only: hardware, writes, `emit`, `state` and `persist`
/// are refused (the activation fails with the error, nothing changes).
#[test]
fn the_activation_check_is_read_only() {
    for (what, body) in [
        ("a raw write", "hw.stir.level = 0.5;"),
        ("an export write", "c.x = 1.0;"),
        ("a state write", "state.n = 1;"),
        ("a persist write", "persist.m = 1;"),
        ("emit", "emit(\"hello\");"),
        ("a measurement", "measure(#{ od: 1 }, \"tick\");"),
    ] {
        let src = format!(
            r#"declare_variable("x", #{{ defaultvalue: 0.0 }}); own(["stir"]); state.n = 0; persist.m = 0;
               on(lifecycle("check"), "check"); on(every(10.0), "tick");
               fn check(info) {{ {body} }} fn tick(info) {{ }}"#
        );
        let h = harness();
        h.load(&[("c", &src)]).unwrap();
        h.host.start(StartOptions::default()).unwrap();
        let e = h.host.activate("c").unwrap_err();
        assert!(matches!(e, ControlError::Script { .. }), "{what}: {e:?}");
        assert_eq!(h.status("c").state, ScriptState::Inactive, "{what}");
        assert_eq!(h.store.owner_of("stir"), Some(Owner::None), "{what}");
        assert_eq!(h.f("hw.stir.level"), 0.0, "{what}");
        assert_eq!(h.f("c.x"), 0.0, "{what}");
    }
    // Reading is fine (variables, now()).
    let h = harness();
    h.load(&[(
        "c",
        r#"on(lifecycle("check"), "check"); on(every(10.0), "tick");
           fn check(info) { let t = now(); let o = hw.temp.ir; }
           fn tick(info) { }"#,
    )])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("c");
    assert_eq!(h.status("c").state, ScriptState::Idle);
}

/// A resume restores the active set without running the check again.
#[test]
fn resume_does_not_run_the_activation_check() {
    let src = r#"on(lifecycle("check"), "check"); on(every(10.0), "tick");
        persist.n = 0;
        fn check(info) { if now() > 50.0 { throw "too late"; } }
        fn tick(info) { persist.n += 1; }"#;
    let h = harness();
    h.load(&[("c", src)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("c");
    h.adv(25.0);
    let snap = h.host.snapshot();
    assert_eq!(snap.active, vec!["c".to_string()]);
    drop(h);

    let h = harness();
    h.load(&[("c", src)]).unwrap();
    h.host
        .start(StartOptions { t_exp: 100.0, restore: Some(snap), paused: false })
        .unwrap();
    h.settle();
    // Active again although the check would refuse now …
    assert_eq!(h.host.active_scripts(), vec!["c".to_string()]);
    assert!(h.state("c")["n"].as_i64().unwrap() >= 4);
    // … while a fresh activation is refused.
    h.host.deactivate("c", "user").unwrap();
    assert!(matches!(h.host.activate("c"), Err(ControlError::Script { .. })));
}

#[test]
fn self_deactivation_commits_the_run_first() {
    let h = harness();
    h.run(&[(
        "s",
        r#"own(["stir"]); on(every(10.0), "tick"); persist.n = 0;
           fn tick(info) { persist.n += 1; hw.stir.level = 0.4; if persist.n >= 2 { deactivate(); } }"#,
    )]);
    h.adv(25.0);
    assert_eq!(h.state("s")["n"], 2, "the last run's state is committed");
    assert_eq!(h.status("s").state, ScriptState::Inactive);
    assert_eq!(h.store.owner_of("stir"), Some(Owner::None));
    assert_eq!(h.f("hw.stir.level"), 0.0, "outputs go safe");
    assert!(h.errors("s").is_empty());
    let off = h.rec.events("script_deactivated");
    assert_eq!(off.len(), 1);
    assert_eq!(off[0].1["by"], "self");
    // Nothing runs any more.
    h.adv(60.0);
    assert_eq!(h.state("s")["n"], 2);
}

const MEMORY: &str = r#"
declare_variable("shown", #{ defaultvalue: 0, persist: false });
declare_variable("kept", #{ defaultvalue: 0 });
persist.p = 0;
state.s = 0;
on(every(10.0), "tick");
fn tick(info) {
    persist.p += 1; state.s += 1;
    m.shown = state.s; m.kept = persist.p;
}
"#;

#[test]
fn deactivation_keeps_persist_and_resets_state_and_non_persistent_exports() {
    let h = harness();
    h.run(&[("m", MEMORY)]);
    h.adv(25.0);
    let st = h.state("m");
    assert_eq!((st["p"].as_i64(), st["s"].as_i64()), (Some(3), Some(3)));
    assert_eq!((h.f("m.shown"), h.f("m.kept")), (3.0, 3.0));
    // Both are checkpointed.
    assert!(h.host.snapshot().values.contains_key(&"m.shown".parse().unwrap()));
    assert!(h.host.snapshot().values.contains_key(&"m.kept".parse().unwrap()));

    h.host.deactivate("m", "user").unwrap();
    let st = h.state("m");
    assert_eq!((st["p"].as_i64(), st["s"].as_i64()), (Some(3), Some(0)));
    assert_eq!((h.f("m.shown"), h.f("m.kept")), (0.0, 3.0));

    h.activate("m");
    let st = h.state("m");
    assert_eq!((st["p"].as_i64(), st["s"].as_i64()), (Some(4), Some(1)));
    assert_eq!(h.f("m.shown"), 1.0);

    // A failed run is not a deactivation: nothing is reset, the run's own
    // changes are discarded and the script stays active.
    let h = harness();
    h.run(&[(
        "f",
        r#"state.s = 0; persist.p = 0; on(every(10.0), "tick");
           fn tick(info) { persist.p += 1; state.s += 1; if persist.p >= 2 { throw "boom"; } }"#,
    )]);
    h.adv(70.0);
    assert!(h.failed("f"));
    assert!(h.active("f"));
    let st = h.state("f");
    assert_eq!((st["p"].as_i64(), st["s"].as_i64()), (Some(1), Some(1)));
}

#[test]
fn resume_restores_both_maps() {
    let h = harness();
    h.run(&[("m", MEMORY)]);
    h.adv(25.0);
    let snap = h.host.snapshot();
    assert_eq!(snap.states["m"]["p"], 3);
    assert_eq!(snap.states["m"]["s"], 3);
    drop(h);

    let h = harness();
    h.load(&[("m", MEMORY)]).unwrap();
    h.host
        .start(StartOptions { t_exp: 25.0, restore: Some(snap), paused: false })
        .unwrap();
    h.settle();
    // The variables are back before the next run, also the one with `persist: false`.
    assert_eq!((h.f("m.shown"), h.f("m.kept")), (3.0, 3.0));
    h.adv(6.0); // the next run is due at 30
    let st = h.state("m");
    // The run executed on top of the restored values.
    assert_eq!((st["p"].as_i64(), st["s"].as_i64()), (Some(4), Some(4)));
    assert_eq!(h.f("m.shown"), 4.0);
}

#[test]
fn resume_leaves_the_outputs_of_an_inactive_script_at_their_defaults() {
    let h = harness();
    h.run(&[("m", MEMORY)]);
    h.adv(25.0);
    let snap = h.host.snapshot();
    drop(h);

    // Switched off while the resume was pending: the saved values are those
    // of the running script.
    let snap = RestoreData { active: Vec::new(), ..snap };
    let h = harness();
    h.load(&[("m", MEMORY)]).unwrap();
    h.host
        .start(StartOptions { t_exp: 25.0, restore: Some(snap), paused: false })
        .unwrap();
    h.settle();
    assert!(!h.active("m"));
    assert_eq!((h.f("m.shown"), h.f("m.kept")), (0.0, 3.0));
}

#[test]
fn a_name_belongs_to_one_map() {
    let h = harness();
    let e = h.load(&[("x", "state.a = 0; persist.a = 0;")]).unwrap_err();
    assert!(format!("{e:?}").contains("already declared"), "{e:?}");
    // And one map does not see the other's fields.
    h.load(&[(
        "y",
        r#"state.a = 0; persist.b = 0; on(every(10.0), "t"); fn t(info) { state.b = 1; }"#,
    )])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("y");
    assert!(h.errors("y")[0].contains("state.b is not declared"), "{:?}", h.errors("y"));
}

const SRC: &str = r#"
declare_event("ticked");
declare_event("later");
on(every(60.0), "handle_tick");
fn handle_tick(info) { emit("ticked"); emit_after(5.0, "later"); }
"#;
const SUB: &str = r#"
on(event("src.ticked"), "handle_ticked");
on(event("src.later"), "handle_later");
persist.log = [];
fn handle_ticked(info) { persist.log.push("ticked"); }
fn handle_later(info)  { persist.log.push("later"); }
"#;

#[test]
fn events_for_inactive_scripts_are_dropped() {
    let h = harness();
    h.load(&[("src", SRC), ("sub", SUB)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    // Only `src` is active: its events go nowhere.
    h.activate("src");
    h.adv(1.0);
    assert!(h.state("sub")["log"].as_array().unwrap().is_empty());
    // `sub` on: it sees the next tick (t = 60) …
    h.activate("sub");
    h.adv(60.0);
    assert_eq!(h.state("sub")["log"], serde_json::json!(["ticked"]));
    // … and not the queued `later` of a tick after it was switched off.
    h.host.deactivate("sub", "user").unwrap();
    h.adv(70.0);
    h.activate("sub");
    h.adv(10.0);
    assert_eq!(h.state("sub")["log"], serde_json::json!(["ticked"]), "no stale event");
}

// ---- re-activation after a deactivation (a stale stop must not leak) -------

/// Has an activation check (a runtime call, which fails on a stale stop flag),
/// a long measurement, and `persist` bookkeeping.
const MEASURER: &str = r#"
own(["stir"]);
persist.done = 0;
on(lifecycle("check"), "check");
on(every(10.0), "run");
fn check(info) { if hw.stir.level > 5.0 { throw "never"; } }
fn run(info) { measure(#{ od: 16 }, "measured"); }
fn measured(info, result) { persist.done += 1; hw.stir.level = 0.4; }
"#;

fn done(h: &H) -> i64 {
    h.state("s")["done"].as_i64().unwrap()
}

#[test]
fn activation_after_a_deactivation_in_the_middle_of_a_measurement() {
    let h = harness();
    h.load(&[("s", MEASURER)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("s");
    h.adv(1.0); // inside the measurement
    h.host.deactivate("s", "user").unwrap();
    h.adv(6.0);
    // The old measurement is not delivered, and the script can be switched on
    // again at once.
    assert_eq!(done(&h), 0);
    assert_eq!(h.store.owner_of("stir"), Some(Owner::None));
    h.activate("s");
    h.adv(35.0);
    assert!(h.errors("s").is_empty(), "{:?}", h.errors("s"));
    assert_eq!(h.f("hw.stir.level"), 0.4);
    assert!(done(&h) >= 1, "the new run completed with its effects");
}

#[test]
fn repeated_on_off_cycles_mid_run() {
    let h = harness();
    h.load(&[("s", MEASURER)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    for i in 0..5 {
        h.activate("s");
        h.adv(1.0 + 0.2 * i as f64);
        h.host.deactivate("s", "user").unwrap();
        h.adv(6.0);
    }
    h.activate("s");
    h.adv(45.0);
    assert!(h.errors("s").is_empty(), "{:?}", h.errors("s"));
    assert!(!h.failed("s"));
    assert!(done(&h) >= 1);
    assert_eq!(h.rec.events("script_activated").len(), 6);
}

#[test]
fn deactivate_all_mid_run_then_activate_everything() {
    let h = harness();
    h.load(&[
        ("s", MEASURER),
        ("t", r#"on(every(10.0), "tick"); persist.n = 0; fn tick(info) { persist.n += 1; }"#),
    ])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    activate_all(&h.host);
    h.settle();
    h.adv(1.0);
    h.host.deactivate_all("user");
    h.adv(6.0);
    assert!(h.host.active_scripts().is_empty());
    activate_all(&h.host);
    h.settle();
    h.adv(45.0);
    assert!(h.errors("s").is_empty() && h.errors("t").is_empty());
    assert_eq!(h.host.active_scripts().len(), 2);
    assert!(done(&h) >= 1);
    assert!(h.state("t")["n"].as_i64().unwrap() >= 3);
}

/// A stop from the old activation reaches neither the activation check nor
/// the new handlers or timers (here also with a one-shot pending at the stop).
#[test]
fn a_stale_stop_does_not_leak_into_the_next_activation() {
    let h = harness();
    let one_shot = r#"
own(["stir"]);
persist.late = 0;
on(lifecycle("check"), "check");
on(every(20.0), "kick");
fn check(info) { let x = hw.stir.level; }
fn kick(info) { on(after(5.0), "later"); }
fn later(info) { persist.late = 1; hw.stir.level = 0.2; }
"#;
    h.load(&[("o", one_shot)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.activate("o");
    h.adv(2.0); // the one-shot is pending
    h.host.deactivate("o", "user").unwrap();
    h.settle();
    h.activate("o");
    h.adv(30.0);
    assert!(h.errors("o").is_empty(), "{:?}", h.errors("o"));
    assert_eq!(h.state("o")["late"], 1);
    assert_eq!(h.f("hw.stir.level"), 0.2);
}

// ---- lifecycle events (docs/controlscripts.md, "Lifecycle events") -------

const LIFECYCLE: &str = r#"
own(["stir"]);
declare_variable("fail", #{ direction: "input", defaultvalue: false });
persist.log = [];
on(lifecycle("check"), "check");
on(lifecycle("enabled"), "enabled");
on(lifecycle("started"), "started");
on(every(10.0), "tick");
on(event("other.ping"), "ping");
fn check(info) { if hw.stir.level > 5.0 { throw "never"; } }
fn enabled(info) { persist.log.push("enabled"); hw.stir.level = 0.2; if l.fail { throw "enabled failed"; } }
fn started(info) { persist.log.push("started"); }
fn tick(info) { persist.log.push("tick"); }
fn ping(info) { persist.log.push("ping"); }
"#;
const OTHER: &str = r#"declare_event("ping"); on(lifecycle("enabled"), "kickoff"); fn kickoff(info) { emit("ping"); }"#;

fn log(h: &H) -> Vec<String> {
    h.state("l")["log"].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_string()).collect()
}

/// A switch-on runs check, enabled, started in that order, before any timer
/// or event of the script; `activate` returns after `enabled` (which runs
/// also while the runtime is paused, as at a first start).
#[test]
fn a_switch_on_runs_check_enabled_started_before_anything_else() {
    let h = harness();
    h.load(&[("l", LIFECYCLE), ("other", OTHER)]).unwrap();
    h.host.start(StartOptions { paused: true, ..Default::default() }).unwrap();
    h.host.activate("l").unwrap();
    // `enabled` ran (and was committed) when `activate` returned.
    assert_eq!(log(&h), ["enabled"]);
    assert_eq!(h.f("hw.stir.level"), 0.2);
    assert!(h.host.script_keys(Some("l")).0[0].active);
    // An event that arrives before `started` ran waits behind it.
    h.host.activate("other").unwrap();
    h.settle();
    assert_eq!(log(&h), ["enabled"], "paused");
    h.host.resume();
    h.settle();
    let l = log(&h);
    assert_eq!(l[..2], ["enabled", "started"]);
    let mut rest = l[2..].to_vec();
    rest.sort();
    assert_eq!(rest, ["ping", "tick"]);
    h.adv(10.0);
    assert_eq!(log(&h).last().unwrap(), "tick");
    assert_eq!(h.rec.events("script_activated").len(), 2);
}

/// An error in `enabled` refuses the switch-on: its effects are discarded,
/// the resources released, the script is off and the keyed view never
/// called it active.
#[test]
fn an_error_in_enabled_refuses_the_switch_on() {
    let h = harness();
    h.load(&[("l", LIFECYCLE)]).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.set_api("l.fail", true);
    match h.host.activate("l") {
        Err(ControlError::Script { script, message }) => {
            assert_eq!(script, "l");
            assert!(message.contains("enabled failed"), "{message}");
        }
        e => panic!("{e:?}"),
    }
    h.settle();
    assert_eq!(h.status("l").state, ScriptState::Inactive);
    assert_eq!(h.store.owner_of("stir"), Some(Owner::None));
    assert_eq!(h.f("hw.stir.level"), 0.0);
    assert!(log(&h).is_empty(), "the run's effects are discarded");
    assert!(h.rec.events("script_activated").is_empty());
    assert!(h.host.snapshot().active.is_empty());
    assert!(!h.host.script_keys(Some("l")).0[0].active);
    h.adv(20.0);
    assert!(log(&h).is_empty(), "nothing runs");
    // Fixed: it can be switched on.
    h.set_api("l.fail", false);
    h.activate("l");
    assert_eq!(log(&h), ["enabled", "started", "tick"]);
}

/// A resume runs only `started` (no check, no `enabled`), before the
/// timers; a `started` that falls into a pause runs when the pause ends.
#[test]
fn a_resume_runs_only_started_and_waits_for_the_pause_to_end() {
    let h = harness();
    h.run(&[("l", LIFECYCLE)]);
    h.adv(25.0);
    assert_eq!(log(&h), ["enabled", "started", "tick", "tick", "tick"]);
    h.host.stop();
    let snap = h.host.snapshot();
    assert_eq!(snap.active, vec!["l".to_string()]);
    drop(h);

    let h = harness();
    h.load(&[("l", LIFECYCLE)]).unwrap();
    h.host.start(StartOptions { t_exp: 35.0, restore: Some(snap), paused: true }).unwrap();
    h.settle();
    h.adv(5.0);
    assert_eq!(log(&h).len(), 5, "nothing runs while paused");
    h.host.resume();
    h.settle();
    // `started` first, then the timer that became due (once).
    assert_eq!(log(&h)[5..], ["started", "tick"]);
    assert!(h.rec.events("script_activated").is_empty());
}

/// The lifecycle declarations: at most one handler per kind, at the top
/// level only; `check` is read-only; a top-level `after` is an error.
#[test]
fn lifecycle_declarations_are_checked() {
    for (src, want) in [
        (r#"on(lifecycle("started"), "a"); on(lifecycle("started"), "a"); fn a(info) {}"#, "declared twice"),
        (r#"on(after(1.0), "a"); fn a(info) {}"#, "not allowed at the top level"),
        (r#"on(lifecycle(nothing), "a"); fn a(info) {}"#, "nothing"),
    ] {
        let e = harness().load(&[("t", src)]).unwrap_err();
        assert!(e.to_string().contains(want), "{src}: {e}");
    }
    let h = harness();
    h.run(&[("t", r#"on(lifecycle("started"), "a"); fn a(info) { on(lifecycle("enabled"), "a"); }"#)]);
    assert!(h.errors("t")[0].contains("only allowed at the top level"), "{:?}", h.errors("t"));
}
