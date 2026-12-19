//! `ReactorControl`: manual control, measurements, and that API calls never
//! wait for a script.

use crate::adapters::testutil::sess;
use std::sync::mpsc;

use super::*;
use chibio_api::control::{ControlError, MeasureRequest, MeasureResult};
use chibio_api::vars::{Owner, VarName};

const HEAT: &str = r#"
own(["heater"]);
on(every(30.0), "c");
fn c(info) { hw.heater.duty = 0.1; }
"#;

const STIRRER: &str = r#"
own(["stir"]);
on(every(60.0), "c");
fn c(info) { hw.stir.level = 0.5; }
"#;

const SLEEPER: &str = r#"
declare_variable("knob", #{ defaultvalue: 1.0, min: 0.0, max: 10.0, direction: "bidirectional", record: true });
on(every(120.0), "s");
fn s(info) { sleeper.knob; test_block(100.0); }
"#;

const MEASURER: &str = r#"
declare_variable("od", #{ defaultvalue: 0.0, record: true });
on(every(120.0), "m");
fn m(info) { measure(#{ od: 16 }, "measured"); }
fn measured(info, result) { measurer.od = result.od[0]; }
"#;

fn name(s: &str) -> VarName {
    VarName::new(s).unwrap()
}

#[test]
fn manual_control_and_conflicts() {
    let rig = Rig::new();
    let c = rig.coordinator();
    // Before any run: manual control is always possible.
    assert_eq!(
        c.manual_set(&sess(), &name("hw.stir.level"), Value::Float(0.5))
            .unwrap(),
        Value::Float(0.5)
    );
    assert_eq!(c.store().owner_of("stir"), Some(Owner::Manual(sess())));
    rig.run_for(5.0);
    assert!(
        rig.sim
            .output_level(Slot::M0, chibio_api::ids::Output::Stir)
            .unwrap()
            > 0.0
    );
    c.release_manual(&sess(), "stir").unwrap();
    assert_eq!(c.store().owner_of("stir"), Some(Owner::None));
    assert!(matches!(
        c.release_manual(&sess(), "nonsense"),
        Err(ControlError::InvalidArgument { .. })
    ));

    // Manual holds stir; the join ends the session, the run's script takes it.
    c.manual_set(&sess(), &name("hw.stir.level"), Value::Float(0.5))
        .unwrap();
    rig.start(&c, &[("heat", HEAT), ("stirrer", STIRRER)]);
    assert!(c.manual_keepalive(&sess()).unwrap().is_empty());
    assert_eq!(
        c.store().owner_of("stir"),
        Some(Owner::Script("stirrer".into()))
    );
    // A script-owned resource: ResourceBusy naming the owner.
    match c.manual_set(&sess(), &name("hw.stir.level"), Value::Float(0.2)) {
        Err(ControlError::ResourceBusy { resource, owner }) => {
            assert_eq!(resource, "stir");
            assert_eq!(owner, "script:stirrer");
        }
        r => panic!("{r:?}"),
    }
    // Actuator variables go through manual_set only; ranges are checked.
    assert!(matches!(
        c.set_value("var/hw.temp.ir", PlainValue::Float(1.0)),
        Err(ControlError::InvalidArgument { .. })
    ));
    assert!(matches!(
        c.manual_set(&sess(), &name("hw.uv.level"), Value::Float(3.0)),
        Err(ControlError::OutOfRange { .. })
    ));
    // A free resource is taken by manual during the run.
    c.manual_set(&sess(), &name("hw.led_a.level"), Value::Float(0.2))
        .unwrap();
    rig.run_for(65.0);
    let recs = all_records(&rig, &c);
    let own = events(&recs, "ownership_changed");
    // (The join's end of the session happened before the run: an idle
    // reactor's events are not written.)
    assert!(own.iter().any(|r| event_data(r)["resource"] == "stir"
        && event_data(r)["to"] == "script:stirrer"));
    assert!(
        own.iter()
            .any(|r| event_data(r)["resource"] == "led_a" && event_data(r)["to"] == "manual:t1")
    );
    let vs = events(&recs, "variable_set");
    assert!(vs.iter().any(|r| event_data(r)["name"] == "hw.led_a.level"));
    // Manual sessions are not checkpointed: a restart ends them.
    rig.shutdown(c);
    let c = rig.coordinator();
    rig.resume(&c);
    assert!(running(&c));
    assert_eq!(c.store().owner_of("led_a"), Some(Owner::None));
    assert_eq!(c.store().get_f64("hw.led_a.level"), Some(0.0));
    assert_eq!(
        c.store().owner_of("heater"),
        Some(Owner::Script("heat".into()))
    );
}

/// Runs `f` on another thread and fails if it does not return within 10 s
/// of real time (virtual time is frozen meanwhile).
fn quick<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| panic!("{what} blocked"))
}

#[test]
fn api_calls_do_not_block_while_scripts_sleep_or_measure() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("sleeper", SLEEPER), ("measurer", MEASURER)]);
    rig.run_for(1.0);
    // One script is inside a (hanging) handler now, the other between the
    // readings of a measurement.
    let in_handler = |c: &Arc<Coordinator>| {
        let st = c.status().unwrap();
        let s = st.scripts.iter().find(|s| s.name == "sleeper").unwrap();
        matches!(s.state, chibio_api::control::ScriptState::InHandler { .. })
    };
    assert!(in_handler(&c));
    let c2 = c.clone();
    quick("status", move || c2.status().unwrap());
    let c2 = c.clone();
    quick("ping", move || c2.ping().unwrap());
    let c2 = c.clone();
    quick("variables", move || c2.variables().unwrap());
    let c2 = c.clone();
    let v = quick("set_value", move || c2.set_value("var/sleeper.knob", PlainValue::Float(2.5)).unwrap());
    assert_eq!(v, PlainValue::Float(2.5));
    let c2 = c.clone();
    quick("script_state", move || c2.script_state("sleeper").unwrap());
    let c2 = c.clone();
    let t = quick("measure temperatures", move || {
        c2.measure(MeasureRequest::Temperatures).unwrap()
    });
    assert!(matches!(t, MeasureResult::Temperatures { temperatures } if temperatures.ir.is_some()));
    let c2 = c.clone();
    let od = quick("measure od", move || {
        c2.measure(MeasureRequest::Od { n: 1 }).unwrap()
    });
    assert!(matches!(od, MeasureResult::Od { raw } if raw.is_finite()));
    assert!(in_handler(&c));
    // Stopping interrupts the sleep at once (time runs for the measurement).
    rig.stop(&c);
}

#[test]
fn status_reports_the_run() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let st = c.status().unwrap();
    assert_eq!(st.device_id, rig.id);
    assert_eq!(st.slot, Some(Slot::M0));
    assert_eq!(st.run_state, RunState::Idle);
    assert!(st.t_exp.is_none());
    rig.start(&c, &[("probe", PROBE)]);
    // (Experiment time is the experiment's: it began at its creation.)
    let t0 = c.status().unwrap().t_exp.unwrap();
    rig.run_for(61.0);
    let st = c.status().unwrap();
    assert_eq!(st.run_state, RunState::Running);
    assert_eq!(st.scripts.len(), 1);
    assert!((st.t_exp.unwrap() - t0 - 61.0).abs() < 0.5);
    assert_eq!(st.segment, Some(0));
    assert!(c.ping().unwrap().uptime_s >= 61.0);
    assert_eq!(c.script_state("probe").unwrap()["n"], 2);
    let l = c.lifecycle_state().unwrap();
    assert_eq!(l.phase, LifecyclePhase::Running);
    assert_eq!(l.experiment.as_deref(), Some(rig.exp.folder.as_str()));
    // The status keys carry no phase, experiment or join flag.
    c.send_view();
    let st = db_state(&rig);
    assert!(st.keys().filter(|k| k.starts_with("status/")).all(|k| !k.contains("run_state") && !k.contains("experiment") && !k.contains("joined")), "{st:?}");
}
