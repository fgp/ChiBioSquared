//! Restore: state, timers, gaps, kill mid-handler; pending items are lost.

use super::*;

const CYCLE: &str = r#"
declare_variable("od", #{ defaultvalue: 0.0, record: true });
own(["stir"]);
on(every(60.0), "cycle");
state.cycles = 0;
state.hist = [];
fn cycle(info) {
    state.hist.push([info.dt, info.missed, info.first]);
    hw.stir.level = 0.0;
    test_block(5.0);
    state.cycles += 1;
    cycle.od = state.cycles * 0.1;
    hw.stir.level = 0.5;
}
"#;

/// Simulates a process restart: a new harness (new store, clock, host),
/// resumed from a snapshot taken in the old one.
fn resume(snap: RestoreData, t_exp: f64, src: &str) -> H {
    let h = harness();
    h.load(&[("cycle", src)]).unwrap();
    h.host
        .start(StartOptions {
            t_exp,
            restore: Some(snap),
            paused: false,
        })
        .unwrap();
    h.settle();
    h
}

#[test]
fn kill_mid_handler_discards_uncommitted_state() {
    let h = harness();
    h.run(&[("cycle", CYCLE)]);
    h.adv(62.0); // second run is sleeping (started at 60)
    assert_eq!(h.state("cycle")["cycles"], 1);
    let snap = h.host.snapshot(); // what the last checkpoint holds
    assert_eq!(snap.states["cycle"]["cycles"], 1);
    assert_eq!(snap.timers["cycle"][0].next_due_exp_s, 120.0);
    assert_eq!(snap.values[&"cycle.od".parse().unwrap()], Value::Float(0.1));
    drop(h); // "crash"

    // Resume 100 s later: t_exp = 62 + 100.
    let h = resume(snap, 162.0, CYCLE);
    // Due at 120 → runs now once (missed 0: only 120 was due), dt = 162-60.
    h.adv(5.0);
    let s = h.state("cycle");
    assert_eq!(s["cycles"], 2);
    assert_eq!(s["hist"][1], serde_json::json!([102.0, 0, false]));
    assert_eq!(h.get("cycle.od"), Value::Float(0.2));
    assert_eq!(h.status("cycle").timers[0].next_due_exp_s, 180.0);
}

#[test]
fn long_gap_counts_missed() {
    let h = harness();
    h.run(&[("cycle", CYCLE)]);
    h.adv(10.0);
    let snap = h.host.snapshot();
    drop(h);
    let h = resume(snap, 10.0 + 600.0, CYCLE);
    h.adv(5.0);
    // Due at 60; now 610 → 120..600 missed (10); dt = 610.
    assert_eq!(h.state("cycle")["hist"][1], serde_json::json!([610.0, 9, false]));
}

#[test]
fn restore_drops_undeclared_fields_and_keeps_new_defaults() {
    let h = harness();
    h.run(&[("cycle", CYCLE)]);
    h.adv(10.0);
    let snap = h.host.snapshot();
    drop(h);
    let changed = CYCLE
        .replace("state.hist = [];", "state.extra = 7;")
        .replace("state.hist.push([info.dt, info.missed, info.first]);", "");
    let h = resume(snap, 10.0, &changed);
    let s = h.state("cycle");
    assert_eq!(s["cycles"], 1);
    assert_eq!(s["extra"], 7);
    assert!(!s.contains_key("hist"));
    let d = h.rec.events(chibio_api::data::events::STATE_FIELD_DROPPED);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].1["field"], "hist");
}

#[test]
fn stop_and_start_continue_state_and_timers() {
    let h = harness();
    h.run(&[("cycle", CYCLE)]);
    h.adv(70.0);
    h.host.stop();
    let snap = h.host.snapshot();
    h.adv(100.0); // stopped time passes
    h.host
        .start(StartOptions {
            t_exp: 170.0,
            restore: Some(snap),
            paused: false,
        })
        .unwrap();
    h.settle();
    h.adv(5.0);
    let s = h.state("cycle");
    assert_eq!(s["cycles"], 3);
    // Due 120, ran at 170: missed 0, dt = 110 (covers the stopped time).
    assert_eq!(s["hist"][2], serde_json::json!([110.0, 0, false]));
    assert_eq!(h.store.owner_of("stir"), Some(Owner::Script("cycle".into())));
}

/// After a restart a pending one-shot and a queued event are gone; the
/// `every` timers keep their schedule (design.md 6.3).
#[test]
fn pending_items_are_lost_and_every_timers_keep_their_schedule() {
    let src = r#"declare_event("e");
                 on(every(60.0), "tick"); on(lifecycle("enabled"), "a"); on(event("cycle.e"), "ev");
                 state.t = []; state.b = 0; state.ev = 0;
                 fn tick(info) { state.t.push(now()); }
                 fn a(info) { on(after(100.0), "b"); emit_after(100.0, "e"); }
                 fn b(info) { state.b += 1; }
                 fn ev(info) { state.ev += 1; }"#;
    let h = harness();
    h.run(&[("cycle", src)]);
    h.adv(10.0);
    assert_eq!(h.status("cycle").timers.len(), 3, "{:?}", h.status("cycle").timers);
    let snap = h.host.snapshot();
    assert_eq!(snap.timers["cycle"].len(), 1, "only the every timer: {:?}", snap.timers);
    assert_eq!(snap.timers["cycle"][0].next_due_exp_s, 60.0);
    drop(h);
    let h = resume(snap, 10.0, src);
    h.adv(200.0);
    let s = h.state("cycle");
    assert_eq!((s["b"].clone(), s["ev"].clone()), (serde_json::json!(0), serde_json::json!(0)));
    assert_eq!(s["t"], serde_json::json!([0.0, 60.0, 120.0, 180.0]));
}

#[test]
fn options_set_while_inactive_are_seen_by_the_first_run() {
    let h = harness();
    h.load(&[(
        "t",
        r#"declare_variable("target", #{ defaultvalue: 30.0, direction: "bidirectional" }); on(every(10.0), "run");
           state.seen = 0.0; fn run(info) { state.seen = t.target; }"#,
    )])
    .unwrap();
    h.host.start(StartOptions::default()).unwrap();
    h.store.write("t.target", Value::Float(33.0), Writer::Api).unwrap();
    h.activate("t");
    assert_eq!(h.state("t")["seen"], 33.0);
}
