//! Manual-control sessions (docs/design.md, "Manual control"): ownership between
//! sessions and scripts, expiry, release, restart.

use super::*;
use chibio_api::control::ControlError;
use chibio_api::ids::{ManualSession, Output};
use chibio_api::vars::{Owner, VarName};

const HEAT: &str = r#"
own(["pump1"]);
on(every(30.0), "c");
fn c(info) { hw.pump1.dir = 1; }
"#;

fn name(s: &str) -> VarName {
    VarName::new(s).unwrap()
}

fn session(s: &str) -> ManualSession {
    ManualSession::new(s).unwrap()
}

fn stir_level(rig: &Rig) -> f64 {
    rig.sim.output_level(Slot::M0, Output::Stir).unwrap()
}

#[test]
fn an_unrenewed_session_expires_and_the_output_goes_safe() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let a = session("page-a");
    c.join(rig.scripts(&[("heat", HEAT)])).unwrap();
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.5)).unwrap();
    rig.run_for(5.0);
    assert!(stir_level(&rig) > 0.0);
    assert_eq!(c.manual_keepalive(&a).unwrap(), vec!["stir".to_string()]);
    // Renewed at t+5: alive at t+13, still driving the stirrer.
    rig.run_for(8.0);
    assert!(stir_level(&rig) > 0.0);
    assert_eq!(c.store().owner_of("stir"), Some(Owner::Manual(a.clone())));
    // Not renewed for the TTL (10 s) plus the maintenance and adapter margin.
    rig.run_for(10.0 + 5.0);
    assert_eq!(c.store().owner_of("stir"), Some(Owner::None));
    assert_eq!(stir_level(&rig), 0.0, "the stirrer is off");
    assert!(c.manual_keepalive(&a).unwrap().is_empty());
    let recs = all_records(&rig, &c);
    let rel = events(&recs, "manual_released");
    assert_eq!(rel.len(), 1, "{rel:?}");
    assert_eq!(event_data(rel[0])["session"], "page-a");
    assert_eq!(event_data(rel[0])["resources"], serde_json::json!(["stir"]));
    assert_eq!(event_data(rel[0])["by"], "expired");
}

#[test]
fn sessions_do_not_take_over_from_each_other() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let (a, b) = (session("a"), session("b"));
    c.join(rig.scripts(&[("heat", HEAT)])).unwrap();
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.5)).unwrap();
    match c.manual_set(&b, &name("hw.stir.level"), Value::Float(0.2)) {
        Err(ControlError::ResourceBusy { resource, owner }) => {
            assert_eq!(resource, "stir");
            assert_eq!(owner, "manual:a");
        }
        r => panic!("{r:?}"),
    }
    // The other session's resource is not released by a stranger.
    c.release_manual(&b, "stir").unwrap();
    assert_eq!(c.store().owner_of("stir"), Some(Owner::Manual(a.clone())));
    assert_eq!(c.store().get_f64("hw.stir.level"), Some(0.5));
    // The holder can still write; after its release the other takes over.
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.4)).unwrap();
    c.release_manual(&a, "stir").unwrap();
    assert_eq!(c.store().owner_of("stir"), Some(Owner::None));
    assert_eq!(c.store().get_f64("hw.stir.level"), Some(0.0));
    c.manual_set(&b, &name("hw.stir.level"), Value::Float(0.2)).unwrap();
    assert_eq!(c.store().owner_of("stir"), Some(Owner::Manual(b.clone())));
    // led_v takes led_b and led_i with it: all or nothing.
    c.manual_set(&a, &name("hw.led_b.level"), Value::Float(0.1)).unwrap();
    assert!(matches!(
        c.manual_set(&b, &name("hw.led_v.level"), Value::Float(0.1)),
        Err(ControlError::ResourceBusy { owner, .. }) if owner == "manual:a"
    ));
    assert_eq!(c.store().owner_of("led_v"), Some(Owner::None));
    // The release is recorded, by "user".
    let recs = all_records(&rig, &c);
    let rel = events(&recs, "manual_released");
    assert_eq!(rel.len(), 1);
    assert_eq!(event_data(rel[0])["by"], "user");
    assert_eq!(event_data(rel[0])["session"], "a");
    assert_eq!(event_data(rel[0])["resources"], serde_json::json!(["stir"]));
}

#[test]
fn scripts_and_sessions() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let a = session("a");
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.3)).unwrap();
    c.manual_set(&a, &name("hw.led_a.level"), Value::Float(0.3)).unwrap();
    rig.start(&c, &[("heat", HEAT)]);
    // A script-owned resource: ResourceBusy naming the script.
    match c.manual_set(&a, &name("hw.pump1.dir"), Value::Int(1)) {
        Err(ControlError::ResourceBusy { resource, owner }) => {
            assert_eq!(resource, "pump1");
            assert_eq!(owner, "script:heat");
        }
        r => panic!("{r:?}"),
    }
    // `release_manual` does not touch a script's resource.
    c.release_manual(&a, "pump1").unwrap();
    assert_eq!(c.store().owner_of("pump1"), Some(Owner::Script("heat".into())));
    // Sessions keep what they hold; keepalive lists exactly that.
    let mut held = c.manual_keepalive(&a).unwrap();
    held.sort();
    assert_eq!(held, vec!["led_a".to_string(), "stir".to_string()]);
}

#[test]
fn a_script_taking_a_resource_over_ends_the_sessions_claim() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let a = session("a");
    c.join(rig.scripts(&[("heat", HEAT)])).unwrap();
    c.manual_set(&a, &name("hw.pump1.dir"), Value::Int(0)).unwrap();
    assert_eq!(c.store().owner_of("pump1"), Some(Owner::Manual(a.clone())));
    c.activate_script("heat").unwrap();
    assert_eq!(c.store().owner_of("pump1"), Some(Owner::Script("heat".into())));
    assert!(c.manual_keepalive(&a).unwrap().is_empty());
    // Its expiry later does not release the script's resource.
    rig.run_for(15.0);
    assert_eq!(c.store().owner_of("pump1"), Some(Owner::Script("heat".into())));
}

#[test]
fn raw_variables_are_rejected_by_set_variable_and_others_by_manual_set() {
    let rig = Rig::new();
    let c = rig.coordinator();
    match c.set_variable(&name("hw.stir.level"), Value::Float(0.5)) {
        Err(ControlError::ReadOnly { name, reason }) => {
            assert_eq!(name, "hw.stir.level");
            assert!(reason.contains("manual_set"), "{reason}");
        }
        r => panic!("{r:?}"),
    }
    assert!(matches!(
        c.set_variable(&name("hw.led_v.scale"), Value::Float(0.3)),
        Err(ControlError::ReadOnly { .. })
    ));
    assert_eq!(c.store().owner_of("stir"), Some(Owner::None));
    // Not raw: manual_set points back to set_variable.
    match c.manual_set(&session("a"), &name("hw.temp.internal"), Value::Float(1.0)) {
        Err(ControlError::InvalidArgument { message }) => assert!(message.contains("set_variable")),
        r => panic!("{r:?}"),
    }
    assert!(matches!(
        c.manual_set(&session("a"), &name("hw.temp.ir"), Value::Float(1.0)),
        Err(ControlError::InvalidArgument { .. })
    ));
    // Range checks apply as before.
    assert!(matches!(
        c.manual_set(&session("a"), &name("hw.uv.level"), Value::Float(3.0)),
        Err(ControlError::OutOfRange { .. })
    ));
}

#[test]
fn a_restart_ends_the_sessions() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let a = session("a");
    c.join(rig.scripts(&[("heat", HEAT)])).unwrap();
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.5)).unwrap();
    rig.run_for(3.0);
    rig.shutdown(c);
    let c = rig.coordinator();
    assert_eq!(c.store().owner_of("stir"), Some(Owner::None));
    assert!(c.manual_keepalive(&a).unwrap().is_empty());
    // Nothing is restored, and the id can be used again.
    c.manual_set(&a, &name("hw.stir.level"), Value::Float(0.2)).unwrap();
    assert_eq!(c.manual_keepalive(&a).unwrap(), vec!["stir".to_string()]);
}

#[test]
fn the_heater_cannot_be_controlled_manually() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let a = session("a");
    assert!(matches!(
        c.manual_set(&a, &name("hw.heater.duty"), Value::Float(0.0)),
        Err(ControlError::InvalidArgument { .. })
    ));
    assert_eq!(c.store().owner_of("heater"), Some(Owner::None));
}
