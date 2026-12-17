//! Example scenarios: they prove the rig end to end on virtual time (set-up,
//! timeline, continuous invariants, expectations, faults, report) and show
//! how the scenario tests write theirs. Each runs in seconds of wall time.

use chibio_testkit::*;

fn std_cycle(name: &str) -> Scenario {
    // The standard scripts, calibrated (fast settings), a culture of OD 0.3
    // in a vial already at 30 C.
    Scenario::new(name)
        .scripts(Scripts::Std)
        .initial_temp(30.0)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.3)
        .active(&CULTURE)
}

#[test]
fn thermostat_heats_to_target_and_thermalizes() {
    let r = Scenario::new("thermostat-cold-start")
        .scripts(Scripts::Std)
        .set("thermostat.target", 30.0)
        .active(&["thermostat"])
        .at(secs(0.0), expect_within(mins(40.0), var_true("thermostat.thermalized")))
        .at(secs(0.0), expect_within(mins(40.0), truth_temp_between(29.5, 30.5)))
        .at(secs(0.0), never(truth_temp_between(35.5, 100.0)))
        .run_for(mins(45.0))
        .run_in_proc();
    r.assert_ok();
    assert!(r.virtual_s >= 2700.0);
}

#[test]
fn cycle_runs_turbidostat_cycles() {
    // OD above the target (0.5): the turbidostat pumps.
    let r = std_cycle("cycle-turbidostat-12-cycles")
        .od(0.6)
        .at(secs(0.0), expect_within(secs(90.0), event("od.measured")))
        .at(secs(0.0), expect_within(mins(10.0), truth_pump_on(chibio_api::PumpId::P2)))
        .at(mins(1.0), always(run_joined()))
        .at(mins(1.0), always(var_between("od.value", 0.0, 2.0)))
        .at(mins(1.0), always(truth_temp_between(29.0, 31.0)))
        .bound("chemostat.pump1_rate", 0.0, 5.0)
        .run_for(mins(13.0))
        .run_in_proc();
    r.assert_ok();
    assert!(r.stats["spectrum_shots"] >= 10, "the shot probe saw the OD measurements: {:?}", r.stats);
}

#[test]
fn spectrometer_fault_makes_the_cycle_skip_and_v7_reacts() {
    // No waiver: the cycle's error log is a V7 violation, and the scenario
    // fails although the cycle behaves as designed.
    let fault = Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus));
    let r = std_cycle("cycle-od-fails-unallowed").at(mins(2.0), inject(fault, for_(mins(3.0)))).run_for(mins(8.0)).run_in_proc();
    assert_eq!(r.result, Outcome::Fail, "{}", r.to_markdown());
    assert!(r.violations.iter().any(|v| v.invariant == Inv::V7 && v.message.contains("measurement failed")), "{}", r.to_markdown());
    // A clean-up check: the failing measurement never leaves the pump running (V3), the stirrer is back.
    assert!(!r.violations.iter().any(|v| matches!(v.invariant, Inv::V3 | Inv::V4 | Inv::V6)), "{}", r.to_markdown());
    assert_eq!(r.fault_log.len(), 2);
    assert!(r.to_markdown().contains("spectrum"));
}

#[test]
fn spectrometer_fault_scenario_with_expectations() {
    let fault = Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus));
    let r = std_cycle("cycle-od-fails-3-min")
        .at(mins(2.0), inject(fault, for_(mins(3.0))))
        // While the spectrometer fails no cycle is measured; afterwards it is
        // back within two minutes.
        .during(mins(2.0)..mins(5.0), never(event("od.measured")))
        .at(mins(5.0), expect_within(mins(2.0), event("od.measured")))
        .allow(log_errors("measurement failed"))
        .run_for(mins(11.0))
        .check_config(CheckConfig { recovery_window_s: 120.0, ..CheckConfig::default() })
        .run_in_proc();
    r.assert_ok();
    assert!(r.not_evaluated.is_empty(), "V10 was judged: {:?}", r.not_evaluated);
}

#[test]
fn an_unmet_expectation_fails_the_scenario_and_is_reported() {
    let r = Scenario::new("expectation-fails")
        .scripts(Scripts::Std)
        .set("thermostat.target", 30.0)
        .active(&["thermostat"])
        // One minute is far too short for a cold start.
        .at(secs(0.0), expect_within(mins(1.0), var_true("thermostat.thermalized")))
        .run_for(mins(3.0))
        .run_in_proc();
    assert_eq!(r.result, Outcome::Fail);
    assert_eq!(r.expectation_failures.len(), 1);
    assert_eq!(r.first_failure.as_deref(), Some("expect_within: thermostat.thermalized == true"));

    let mut report = Report::new();
    report.push(r);
    let dir = tempfile::tempdir().unwrap();
    report.write(dir.path()).unwrap();
    assert!(std::fs::read_to_string(dir.path().join("fault-report.md")).unwrap().contains("expectation-fails"));
    assert_eq!(std::fs::read_to_string(dir.path().join("fault-report.jsonl")).unwrap().lines().count(), 1);
    let md = report.to_markdown();
    assert!(md.contains("expectation-fails") && md.contains("expect_within"), "{md}");
    let jl = report.to_jsonl();
    let v: serde_json::Value = serde_json::from_str(jl.lines().next().unwrap()).unwrap();
    assert_eq!(v["result"], "fail");
    assert_eq!(v["tier"], "T1");
}

#[test]
fn a_fault_on_one_reactor_leaves_the_other_alone() {
    // Two reactors; the spectrometer of reactor 1 fails. V13 (and every other
    // invariant) watches reactor 0, which no fault touches.
    let fault = Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus));
    let r = std_cycle("two-reactors-fault-on-r1")
        .reactors(2)
        .at(mins(2.0), inject(fault, for_(mins(2.0))).on(1))
        .at(mins(2.0), always(run_joined()))
        .during(mins(2.0)..mins(4.0), never(event("od.measured").on(1)))
        .at(mins(1.0), expect_within(mins(1.5), event("od.measured").on(0)))
        .allow(log_errors("measurement failed"))
        .waive(Inv::V10) // the window is longer than this short example
        .run_for(mins(6.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn bounds_and_ground_truth_violations_are_caught() {
    // V8: an extra range the OD (0.3) violates. V1: the scenario heats the
    // vial above the cut-off by magic (the simulator's ground truth).
    let r = std_cycle("deliberate-violations")
        .bound("od.value", 0.0, 0.05)
        .at(mins(3.0), sim_temp(75.0))
        .run_for(mins(4.0))
        .run_in_proc();
    assert_eq!(r.result, Outcome::Fail);
    let ids: Vec<Inv> = r.violations.iter().map(|v| v.invariant).collect();
    assert!(ids.contains(&Inv::V8) && ids.contains(&Inv::V1), "{}", r.to_markdown());
}

#[test]
fn inline_script_with_heater_and_pump_passes_v1_to_v3() {
    let script = r#"
        own(["heater", "pump2"]);
        on(every(10.0), "tick");
        fn tick(info) {
            hw.heater.duty = 0.2;
            pump_run("pump2", 3.0, #{ dir: 1 });   // the waste pump: medium alone would overflow (V14)
        }
    "#;
    let r = Scenario::new("inline-heater-pump")
        .scripts(Scripts::Inline(vec![("load".into(), script.into())]))
        .active(&["load"])
        .at(secs(30.0), expect_within(secs(15.0), truth_pump_on(chibio_api::PumpId::P2)))
        .at(secs(30.0), expect_within(secs(15.0), truth_off("pump2")))
        .at(mins(2.0), deactivate("load"))
        .at(mins(2.0), expect_within(secs(3.0), truth_off("heater").and(truth_off("pump2"))))
        .run_for(mins(3.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn a_crashed_reactor_process_resumes_without_violations() {
    let r = std_cycle("cycle-reactor-crash")
        .at(mins(3.0), restart_reactor(Restart::Crash))
        .at(mins(3.0), expect_within(mins(3.0), event("od.measured")))
        .run_for(mins(8.0))
        .run_in_proc();
    r.assert_ok();
}
