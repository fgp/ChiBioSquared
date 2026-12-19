//! Limits, deadlines, failures, stop, containment.

use super::*;
use crate::adapters::testutil::Call;
use chibio_api::hal::HalError;
use chibio_api::ids::PumpId;
use std::sync::Mutex;

const STEADY: &str = r#"own(["stir"]); on(every(10.0), "run"); state.n = 0;
fn run(info) { state.n += 1; hw.stir.level = 0.5; }"#;

/// The script is still active, still owns `ns` and is healthy; its last run
/// failed with a message containing `want`.
fn assert_last_run_failed_but_active(h: &H, script: &str, ns: &str, want: &str) {
    let st = h.status(script);
    assert!(matches!(st.state, ScriptState::Idle | ScriptState::InHandler { .. }), "{:?}", st.state);
    let e = st.last_error.clone().unwrap_or_else(|| panic!("{script}: no last error"));
    assert!(e.message.contains(want), "{e:?}");
    assert!(h.healthy(script), "{st:?} {:?}", h.wedged.lock().unwrap());
    assert_eq!(h.store.owner_of(ns), Some(Owner::Script(script.into())));
}

#[test]
fn runaway_script_keeps_running_others_carry_on() {
    let h = harness();
    h.run(&[
        ("bad", r#"own(["heater"]); on(every(10.0), "run"); fn run(info) { hw.heater.duty = 0.5; loop {} }"#),
        ("good", STEADY),
    ]);
    assert!(h.errors("bad")[0].contains("too many operations"), "{:?}", h.errors("bad"));
    h.adv(55.0);
    // Six runs, all failed: no permanent failure, no release, no reset.
    assert_eq!(h.errors("bad").len(), 6);
    assert_last_run_failed_but_active(&h, "bad", "heater", "too many operations");
    assert_eq!(h.f("hw.heater.duty"), 0.0); // the failed runs' writes were discarded
    assert!(!h.status("bad").timers.is_empty());
    assert_eq!(h.state("good")["n"], 6);
    assert!(h.healthy("good"));
    assert!(h.rec.events("script_deactivated").is_empty());
}

#[test]
fn a_run_that_takes_too_long_fails_and_runs_again() {
    let h = harness();
    h.run(&[
        ("slow", r#"own(["heater"]); on(every(30.0), "run"); state.x = 0;
                    fn run(info) { hw.heater.duty = 0.2; state.x = 1; test_block(15.0); }"#),
        ("good", STEADY),
    ]);
    h.adv(16.0);
    assert_last_run_failed_but_active(&h, "slow", "heater", "ran longer than 10 s");
    assert_eq!(h.state("slow")["x"], 0); // rolled back
    assert_eq!(h.f("hw.heater.duty"), 0.0);
    // Invoked again at its next timer.
    h.adv(30.0);
    assert_eq!(h.errors("slow").len(), 2, "{:?}", h.errors("slow"));
    assert_eq!(h.state("good")["n"], 5);
    assert!(h.wedged.lock().unwrap().is_empty());
}

/// The time limit also ends a run that only computes.
#[test]
fn a_run_that_computes_too_long_fails() {
    let limits = Limits { max_run: Duration::ZERO, ..Limits::default() };
    let h = harness_with(limits);
    h.run(&[("w", r#"on(every(10.0), "run"); fn run(info) { loop {} }"#)]);
    assert!(h.errors("w")[0].contains("ran longer than 0 s"), "{:?}", h.errors("w"));
}


#[test]
fn try_catch_cannot_swallow_termination() {
    let h = harness();
    h.run(&[(
        "t",
        r#"on(every(10.0), "run"); state.caught = 0;
           fn run(info) { try { test_block(15.0); } catch { state.caught += 1; } state.caught += 10; }"#,
    )]);
    h.adv(16.0);
    assert!(h.failed("t"));
    assert!(h.active("t"));
    assert_eq!(h.state("t")["caught"], 0);
}

#[test]
fn failing_script_stays_active_and_recovers_with_its_next_good_run() {
    let h = harness();
    h.run(&[
        ("f", r#"own(["pump1"]); declare_variable("fail", #{ direction: "input", defaultvalue: true }); on(every(10.0), "run");
                 fn run(info) { hw.pump1.dir = 1; if f.fail { throw "boom"; } }"#),
        ("good", STEADY),
    ]);
    h.adv(50.0);
    assert_eq!(h.errors("f").len(), 6);
    assert_last_run_failed_but_active(&h, "f", "pump1", "boom");
    let err = h.status("f").last_error.unwrap();
    assert_eq!(err.handler.as_deref(), Some("run"));
    assert_eq!(err.line, Some(2));
    assert!(!h.status("f").timers.is_empty(), "a failing script keeps its timers");
    assert_eq!(h.status("f").last_run.map(|r| r.ok), Some(false));
    assert!(h.rec.events("script_deactivated").is_empty());
    // The active set is unchanged by failures, so a restart re-activates it.
    let snap = h.host.snapshot();
    assert!(snap.active.contains(&"f".to_string()));
    h.host.stop();
    h.host
        .start(StartOptions { t_exp: h.host.t_exp(), restore: Some(snap), paused: false })
        .unwrap();
    h.settle();
    assert!(h.active("f"));
    assert_eq!(h.store.owner_of("pump1"), Some(Owner::Script("f".into())));
    // The next successful run clears the diagnostic.
    h.set_api("f.fail", false);
    h.adv(10.0);
    assert!(!h.failed("f"), "{:?}", h.status("f").last_error);
    assert_eq!(h.f("hw.pump1.dir"), 1.0);
}


#[test]
fn stop_interrupts_a_run_and_discards_uncommitted_state() {
    let h = harness();
    h.run(&[(
        "s",
        r#"own(["heater"]); on(every(100.0), "run"); state.n = 0;
           fn run(info) { state.n += 1; hw.heater.duty = 0.3; if state.n > 0 { test_block(50.0); } }"#,
    )]);
    h.adv(10.0);
    assert_eq!(h.state("s")["n"], 0); // still in the handler
    h.host.stop();
    assert_eq!(h.status("s").state, ScriptState::Loaded);
    assert_eq!(h.state("s")["n"], 0);
    assert_eq!(h.store.owner_of("heater"), Some(Owner::None));
    assert_eq!(h.f("hw.heater.duty"), 0.0);
    assert!(h.errors("s").is_empty()); // a stop is not a failure
    assert_eq!(h.now(), 10.0);
}

#[test]
fn state_size_limit_fails_the_run() {
    let limits = Limits {
        max_state_bytes: 100,
        ..Limits::default()
    };
    let h = harness_with(limits);
    h.run(&[(
        "s",
        r#"on(every(10.0), "run"); state.l = [];
           fn run(info) { for i in 0..50 { state.l.push(i); } }"#,
    )]);
    assert!(h.errors("s")[0].contains("more than the limit of 100"));
    assert_eq!(h.state("s")["l"], serde_json::json!([]));
}

#[test]
fn call_depth_and_collection_limits() {
    let h = harness();
    h.run(&[
        ("d", r#"on(every(10.0), "run"); fn r(n) { r(n + 1) } fn run(info) { r(0); }"#),
        ("c", r#"on(every(10.0), "run"); fn run(info) { let a = []; for i in 0..20000 { a.push(i); } }"#),
    ]);
    assert!(!h.errors("d").is_empty());
    assert!(!h.errors("c").is_empty());
}

/// A native call that does not return for 3 s of real time, with a stall limit
/// of 1.5 s: the script is wedged (the process would restart: the hook), its
/// failure reported, its owner unhealthy (the outputs are no longer renewed).
/// When the call returns the script is still active and healthy again.
#[test]
fn wedged_native_call_is_reported_then_the_process_restarts() {
    use chibio_clock::SystemClock;
    let clock = SystemClock::shared();
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: "dev1".into(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: 1,
        },
    )
    .unwrap();
    let health = HealthRegistry::new();
    let wedged: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let w2 = wedged.clone();
    let host = ScriptHost::new(
        RuntimeEnv::new(store.clone(), clock, health.clone())
            .with_limits(Limits { stall: Duration::from_millis(1500), ..Limits::default() })
            .with_wedged(Arc::new(move |what| w2.lock().unwrap().push(what.to_string()))),
    );
    host.load(&[(
        "w".into(),
        r#"own(["heater"]); on(every(1000.0), "run"); fn run(info) { hw.heater.duty = 0.1; test_block(3.0); }"#.into(),
    )])
    .unwrap();
    host.start(StartOptions::default()).unwrap();
    host.activate("w").unwrap();
    let t0 = std::time::Instant::now();
    let owner = Owner::Script("w".into());
    while wedged.lock().unwrap().is_empty() {
        assert!(t0.elapsed() < Duration::from_secs(20), "not wedged in time");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(t0.elapsed() >= Duration::from_millis(1400));
    assert!(wedged.lock().unwrap()[0].contains("no progress"));
    assert!(!health.is_healthy(&owner));
    assert!(host.status()[0].last_error.clone().unwrap().message.contains("wedged"));
    assert_eq!(store.owner_of("heater"), Some(owner.clone()));
    // The call returns: the script lives on and is healthy again.
    while !health.is_healthy(&owner) {
        assert!(t0.elapsed() < Duration::from_millis(5000), "never healthy again");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(matches!(host.status()[0].state, ScriptState::Idle | ScriptState::InHandler { .. }));
    assert_eq!(store.owner_of("heater"), Some(owner));
    assert_eq!(wedged.lock().unwrap().len(), 1);
    host.stop();
}

#[test]
fn a_timed_action_that_fails_to_start_stops_the_later_ones_of_its_run() {
    let h = harness();
    // The HAL rejects the first pump run: the waste pump.
    h.reactor.fail_next("run_pump", HalError::invalid("rejected for the test"));
    h.run(&[(
        "c",
        r#"own(["pump1", "pump2"]); declare_event("waste"); declare_event("medium"); on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(1.0), "start_pumps"); } on(event("c.waste"), "waste"); on(event("c.medium"), "medium");
           state.waste = 0; state.medium = 0;
           fn start_pumps(info) { pump_run("pump2", 5.0, #{ done: "waste" }); pump_run("pump1", 1.0, #{ done: "medium" }); }
           fn waste(info) { state.waste += 1; }
           fn medium(info) { state.medium += 1; }"#,
    )]);
    h.adv(3.0);
    let pumps: Vec<PumpId> = h
        .reactor
        .calls()
        .into_iter()
        .filter_map(|c| if let Call::RunPump { pump, .. } = c { Some(pump) } else { None })
        .collect();
    assert_eq!(pumps, vec![PumpId::P2], "the medium pump must not be started");
    // Both `done` events, at once; the run itself did not fail.
    assert_eq!(h.state("c")["waste"], 1);
    assert_eq!(h.state("c")["medium"], 1);
    assert!(h.errors("c").is_empty(), "{:?}", h.errors("c"));
    let logs: Vec<String> = h.script_logs(tracing::Level::WARN).into_iter().map(|(_, m)| m).collect();
    assert!(logs.iter().any(|m| m.contains("pump_run on pump2") && m.contains("rejected for the test")), "{logs:?}");
    assert!(logs.iter().any(|m| m.contains("pump_run on pump1: not started, because pump2 failed to start")), "{logs:?}");
}

/// Finding F-SLOW (testkit `b7_slow_bus_1_5_s`): on a slow bus a run's
/// `pump_run` waits for the HAL longer than the stall limit (it queues behind
/// measurements). That is not a wedge: the HAL's deadlines bound the wait, and
/// the thread comes back (docs/controlscripts.md, "A wedged script"). The
/// script is neither reported wedged nor marked unhealthy, and the pump starts.
#[test]
fn a_run_waiting_for_the_hal_to_start_a_pump_is_not_wedged() {
    let h = harness();
    h.reactor.set_pump_delay(Duration::from_secs(45));
    h.run(&[(
        "c",
        r#"own(["pump2"]); declare_event("waste"); on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(1.0), "start"); } on(event("c.waste"), "waste");
           state.waste = 0;
           fn start(info) { pump_run("pump2", 5.0, #{ done: "waste" }); }
           fn waste(info) { state.waste += 1; }"#,
    )]);
    for _ in 0..12 {
        h.adv(5.0);
        assert!(h.healthy("c"), "unhealthy at t={}", h.now());
    }
    assert!(h.wedged.lock().unwrap().is_empty(), "{:?}", h.wedged.lock().unwrap());
    assert!(h.errors("c").is_empty(), "{:?}", h.errors("c"));
    assert!(h.reactor.calls().iter().any(|c| matches!(c, Call::RunPump { pump: PumpId::P2, .. })));
    // A script that computes for longer than the stall limit is still wedged
    // (`script_thread_stalled_outside_a_handler_is_wedged`): only the wait for
    // the HAL is exempt.
}

/// Records the kind of every event (`EventKind`), besides passing it on.
struct Kinds {
    inner: Arc<MemoryRecorder>,
    seen: Mutex<Vec<(String, crate::runtime::EventKind)>>,
}

impl Recorder for Kinds {
    fn event(&self, kind: crate::runtime::EventKind, source: &str, event: &str, data: serde_json::Value) {
        self.seen.lock().unwrap().push((event.to_string(), kind));
        self.inner.event(kind, source, event, data)
    }
    fn alert(&self, msg: String) {
        self.inner.alert(msg)
    }
    fn run_finished(&self, script: &str, run: &chibio_api::control::HandlerRun) {
        self.inner.run_finished(script, run)
    }
}

/// Logs and failures go to the log only (failures also to the status and
/// the alerts); the only event a handler run makes is `script_deactivated`
/// (by: self), transactional.
#[test]
fn logs_and_failures_make_no_records_only_deactivate_is_transactional() {
    use crate::runtime::EventKind::{Immediate, Transactional};
    let kinds: Arc<Mutex<Option<Arc<Kinds>>>> = Arc::new(Mutex::new(None));
    let k2 = kinds.clone();
    let h = harness_rec(Limits::default(), move |inner, _| {
        let k = Arc::new(Kinds { inner, seen: Mutex::new(Vec::new()) });
        *k2.lock().unwrap() = Some(k.clone());
        k
    });
    h.run(&[
        // A log, then the run fails: the log line is still logged.
        ("f", r#"on(every(10.0), "run"); fn run(info) { log_warn("before the failure"); throw "boom"; }"#),
        // A successful run that switches its script off.
        ("d", r#"on(every(10.0), "run"); fn run(info) { log_error("going off"); deactivate(); }"#),
    ]);
    h.settle();
    h.adv(10.0);
    h.settle();
    let seen = kinds.lock().unwrap().as_ref().unwrap().seen.lock().unwrap().clone();
    use chibio_api::data::events;
    let others: Vec<_> = seen
        .iter()
        .filter(|(e, k)| !(e == events::SCRIPT_ACTIVATED && *k == Immediate) && e != events::SCRIPT_DEACTIVATED)
        .collect();
    assert!(others.is_empty(), "{seen:?}");
    let off: Vec<_> = seen.iter().filter(|(e, _)| e == events::SCRIPT_DEACTIVATED).collect();
    assert_eq!(off, [&(events::SCRIPT_DEACTIVATED.to_string(), Transactional)], "{seen:?}");
    // The log has the lines and the failure, with its fields.
    assert!(h.script_logs(tracing::Level::WARN).contains(&("f".into(), "before the failure".into())));
    assert!(h.script_logs(tracing::Level::ERROR).contains(&("d".into(), "going off".into())));
    let fail = h.logs.all().into_iter().find(|r| r.target == crate::runtime::FAILURE_TARGET).expect("the failure is logged");
    assert_eq!(fail.level, tracing::Level::WARN);
    assert_eq!(fail.field("script"), Some("f"));
    assert_eq!(fail.field("handler"), Some("run"));
    assert!(fail.field("error").unwrap().contains("boom"), "{fail:?}");
    assert!(fail.field("line").is_some() && fail.field("column").is_some(), "{fail:?}");
    // The alert, raised directly.
    let alerts = h.rec.alerts();
    assert!(alerts.iter().any(|a| a.starts_with("script f error:") && a.contains("boom")), "{alerts:?}");
    assert!(h.failed("f"));
}
