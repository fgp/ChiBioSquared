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
export("knob", #{ default: 1.0, min: 0.0, max: 10.0, direction: "bidirectional", record: true });
on(every(120.0), "s");
fn s(info) { sleeper.knob; test_block(100.0); }
"#;

const MEASURER: &str = r#"
export("od", #{ default: 0.0, record: true });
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

    // Manual holds stir; the run's script takes it (manual yields).
    c.manual_set(&sess(), &name("hw.stir.level"), Value::Float(0.5))
        .unwrap();
    rig.start(&c, &[("heat", HEAT), ("stirrer", STIRRER)]);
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
    // Sensors are read-only, ranges are checked.
    assert!(matches!(
        c.set_variable(&name("hw.temp.ir"), Value::Float(1.0)),
        Err(ControlError::ReadOnly { .. })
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
    assert!(own.iter().any(|r| event_data(r)["resource"] == "stir"
        && event_data(r)["from"] == "manual:t1"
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
    let v = quick("set_variable", move || {
        c2.set_variable(&name("sleeper.knob"), Value::Float(2.5))
            .unwrap()
    });
    assert_eq!(v, Value::Float(2.5));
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
    let recs = all_records(&rig, &c);
    let manual = samples(&recs, "manual");
    assert_eq!(
        manual.len(),
        2,
        "temperatures and od recorded as manual samples"
    );
}

#[test]
fn status_reports_the_run() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let st = c.status().unwrap();
    assert_eq!(st.device_id, rig.id);
    assert_eq!(st.slot, Some(Slot::M0));
    assert!(st.experiment.is_some());
    assert!(!st.joined);
    assert!(st.t_exp.is_none());
    rig.exps
        .set_reactor_name(&rig.exp.folder, &rig.id, Some("R7"))
        .unwrap();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(61.0);
    let st = c.status().unwrap();
    assert_eq!(st.run_state, RunState::Joined);
    assert!(st.joined);
    assert_eq!(st.scripts.len(), 1);
    assert!((st.t_exp.unwrap() - 61.0).abs() < 0.5);
    assert_eq!(st.segment, Some(0));
    assert!(st.last_checkpoint.is_some());
    assert!(c.ping().unwrap().uptime_s >= 61.0);
    assert_eq!(c.script_state("probe").unwrap()["n"], 2);
    // The checkpoint went to the datalogger with the records before it.
    let cp = st.last_checkpoint.unwrap();
    assert!(cp.seq <= st.last_flushed_seq && st.last_flushed_seq <= c.inner.sink.last_seq());
    // Joining the same experiment again is a no-op; another is refused while running.
    c.join_experiment(rig.exp.clone()).unwrap();
    let mut other = rig.exp.clone();
    other.folder = "nope".into();
    assert!(c.join_experiment(other).is_err());
    // Names are refreshed on join (the supervisor re-joins after renames).
    assert_eq!(
        c.status().unwrap().name.as_deref(),
        Some("R7"),
        "names are re-read from the database"
    );
}
