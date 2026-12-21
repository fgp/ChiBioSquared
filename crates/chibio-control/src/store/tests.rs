use crate::adapters::testutil::sess;
use std::sync::atomic::{AtomicUsize, Ordering};

use chibio_api::control::ControlError;
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value, VarKind, VarMeta, VarName, VarRole, VarType};

use super::*;
use crate::adapters::vars::{DeviceFacts, declare_standard};

fn facts() -> DeviceFacts {
    DeviceFacts {
        id: "dev1".into(),
        slot: "M0".into(),
        led_version: 1,
        boot_epoch: 1,
    }
}

fn std_store() -> Arc<Store> {
    let s = Store::new();
    declare_standard(&s, &SafetyConfig::default(), &facts()).unwrap();
    s
}

fn script(s: &str) -> Owner {
    Owner::Script(s.into())
}

fn var_meta(name: &str, ty: VarType, default: Value, owner: &str) -> VarMeta {
    VarMeta {
        name: VarName::new(name).unwrap(),
        kind: VarKind::Bidirectional,
        ty,
        unit: None,
        min: None,
        max: None,
        default,
        writable: true,
        record: false,
        persist: false,
        role: None,
        owner: script(owner),
        controlled_by: None,
        description: None,
        label: None,
        group: None,
        advanced: false,
        choices: Vec::new(),
        step: None,
        precision: None,
        plot: None,
        range: None,
        overview: false,
    }
}

fn target(max: Option<f64>) -> VarMeta {
    VarMeta {
        min: Some(-10.0),
        max,
        role: Some(VarRole::TemperatureSetpoint),
        unit: Some("°C".into()),
        ..var_meta(
            "thermostat.target",
            VarType::Float,
            Value::Float(30.0),
            "thermostat",
        )
    }
}

#[test]
fn type_coercion_and_range() {
    let s = std_store();
    // int -> float
    assert_eq!(
        s.write("hw.heater.duty", Value::Int(1), Writer::Runtime)
            .unwrap(),
        Value::Float(1.0)
    );
    assert!(matches!(
        s.write("hw.heater.duty", Value::Int(3), Writer::Runtime),
        Err(ControlError::OutOfRange { .. })
    ));
    assert!(matches!(
        s.write("hw.heater.duty", Value::Float(-0.1), Writer::Runtime),
        Err(ControlError::OutOfRange { .. })
    ));
    assert!(matches!(
        s.write("hw.heater.duty", Value::Float(f64::NAN), Writer::Runtime),
        Err(ControlError::InvalidArgument { .. })
    ));
    assert!(matches!(
        s.write("hw.heater.duty", Value::Float(f64::INFINITY), Writer::Runtime),
        Err(ControlError::InvalidArgument { .. })
    ));
    assert!(matches!(
        s.write("hw.heater.duty", Value::Bool(true), Writer::Runtime),
        Err(ControlError::TypeMismatch {
            expected: VarType::Float,
            got: VarType::Bool,
            ..
        })
    ));
    assert!(matches!(
        s.write("hw.temp.irr", Value::Float(1.0), Writer::Runtime),
        Err(ControlError::UnknownVariable { .. })
    ));
    assert!(matches!(
        s.write("nonsense", Value::Float(1.0), Writer::Runtime),
        Err(ControlError::UnknownVariable { .. })
    ));
    // float -> int only when integral
    s.declare(var_meta("cycle.n", VarType::Int, Value::Int(0), "cycle"))
        .unwrap();
    assert_eq!(
        s.write("cycle.n", Value::Float(3.0), Writer::Script("cycle"))
            .unwrap(),
        Value::Int(3)
    );
    assert!(matches!(
        s.write("cycle.n", Value::Float(3.5), Writer::Script("cycle")),
        Err(ControlError::TypeMismatch { .. })
    ));
    // The failed writes changed nothing.
    assert_eq!(s.get("hw.heater.duty").unwrap(), Value::Float(1.0));
}

#[test]
fn writer_permissions() {
    let s = std_store();
    s.declare(var_meta(
        "cycle.x",
        VarType::Float,
        Value::Float(0.0),
        "cycle",
    ))
    .unwrap();
    s.declare(VarMeta {
        kind: VarKind::Input,
        ..var_meta("cycle.opt", VarType::Float, Value::Float(1.0), "cycle")
    })
    .unwrap();
    s.declare(VarMeta {
        kind: VarKind::Output,
        writable: false,
        ..var_meta("cycle.hidden", VarType::Float, Value::Float(1.0), "cycle")
    })
    .unwrap();
    s.write("cycle.x", Value::Float(2.0), Writer::Script("other")).unwrap();
    // Scripts: own outputs, and bidirectional variables of others; inputs and sensors are read-only.
    s.write("cycle.x", Value::Float(2.0), Writer::Script("cycle"))
        .unwrap();
    assert!(matches!(
        s.write("cycle.hidden", Value::Float(2.0), Writer::Script("other")),
        Err(ControlError::ReadOnly { .. })
    ));
    assert!(matches!(
        s.write("cycle.opt", Value::Float(2.0), Writer::Script("cycle")),
        Err(ControlError::ReadOnly { .. })
    ));
    assert!(matches!(
        s.write("hw.temp.ir", Value::Float(2.0), Writer::Script("cycle")),
        Err(ControlError::ReadOnly { .. })
    ));
    // API: inputs and bidirectional variables; not sensors / info / outputs.
    s.write("cycle.x", Value::Float(3.0), Writer::Api).unwrap();
    s.write("cycle.opt", Value::Float(3.0), Writer::Api)
        .unwrap();
    assert!(matches!(
        s.write("cycle.hidden", Value::Float(3.0), Writer::Api),
        Err(ControlError::ReadOnly { .. })
    ));
    assert!(matches!(
        s.write("hw.temp.ir", Value::Float(3.0), Writer::Api),
        Err(ControlError::ReadOnly { .. })
    ));
    assert!(matches!(
        s.write("hw.id", Value::from("x"), Writer::Api),
        Err(ControlError::ReadOnly { .. })
    ));
    // Runtime may write sensors.
    s.write("hw.temp.ir", Value::Float(31.0), Writer::Runtime)
        .unwrap();
}

#[test]
fn ownership_rules() {
    let s = std_store();
    // A script cannot write an unowned raw variable.
    let e = s
        .write(
            "hw.heater.duty",
            Value::Float(0.5),
            Writer::Script("thermostat"),
        )
        .unwrap_err();
    assert!(e.to_string().contains("not owned by this script"), "{e}");
    // Claim -> write.
    s.claim(&["heater", "led_b", "led_i", "led_v", "pump1"], &script("thermostat"))
        .unwrap();
    assert_eq!(s.owner_of("heater"), Some(script("thermostat")));
    s.write(
        "hw.heater.duty",
        Value::Float(0.5),
        Writer::Script("thermostat"),
    )
    .unwrap();
    // Exclusive.
    let e = s.claim(&["heater"], &script("cycle")).unwrap_err();
    assert!(matches!(e, ControlError::Script { .. }), "{e}");
    assert!(e.to_string().contains("script:thermostat"));
    // API write to a script-owned resource: busy.
    assert!(matches!(
        s.write("hw.heater.duty", Value::Float(0.1), Writer::Manual(&sess())),
        Err(ControlError::ResourceBusy { ref resource, .. }) if resource == "heater"
    ));
    // The other script's claim is all-or-nothing.
    assert!(s.claim(&["stir", "heater"], &script("cycle")).is_err());
    assert_eq!(s.owner_of("stir"), Some(Owner::None));
    // Release resets raw values, keeps config.
    s.write(
        "hw.led_v.scale",
        Value::Float(0.7),
        Writer::Script("thermostat"),
    )
    .unwrap();
    s.write(
        "hw.pump1.dir",
        Value::Int(1),
        Writer::Script("thermostat"),
    )
    .unwrap();
    let mut released = s.release_all(&script("thermostat"));
    released.sort();
    assert_eq!(released, ["heater", "led_b", "led_i", "led_v", "pump1"]);
    assert_eq!(s.get("hw.heater.duty").unwrap(), Value::Float(0.0));
    assert_eq!(s.get("hw.pump1.dir").unwrap(), Value::Int(0));
    assert_eq!(s.get("hw.led_v.scale").unwrap(), Value::Float(0.7));
    assert_eq!(s.owner_of("heater"), Some(Owner::None));
    // Not a raw namespace.
    assert!(s.claim(&["temp"], &script("x")).is_err());
}

#[test]
fn manual_takes_and_yields() {
    let s = std_store();
    s.write("hw.heater.duty", Value::Float(0.2), Writer::Manual(&sess()))
        .unwrap();
    assert_eq!(s.owner_of("heater"), Some(Owner::Manual(sess())));
    // Failed validation must not claim.
    assert!(
        s.write("hw.stir.level", Value::Float(7.0), Writer::Manual(&sess()))
            .is_err()
    );
    assert_eq!(s.owner_of("stir"), Some(Owner::None));
    // A script takes over from manual; the value resets to 0.
    s.claim(&["heater"], &script("thermostat")).unwrap();
    assert_eq!(s.owner_of("heater"), Some(script("thermostat")));
    assert_eq!(s.get("hw.heater.duty").unwrap(), Value::Float(0.0));
    // Manual release.
    s.write("hw.stir.level", Value::Float(0.5), Writer::Manual(&sess()))
        .unwrap();
    assert!(s.release("stir", &Owner::Manual(sess())));
    assert!(!s.release("stir", &Owner::Manual(sess())));
    assert_eq!(s.get("hw.stir.level").unwrap(), Value::Float(0.0));
}

#[test]
fn led_v_requires_blue_and_lime() {
    let s = std_store();
    assert!(s.claim(&["led_v"], &script("a")).is_err());
    assert!(s.claim(&["led_v", "led_b"], &script("a")).is_err());
    s.claim(&["led_v", "led_b", "led_i"], &script("a")).unwrap();
    assert!(matches!(
        s.write("hw.led_v.level", Value::Float(0.3), Writer::Manual(&sess())),
        Err(ControlError::ResourceBusy { .. })
    ));
    // Manual writing led_v takes the companions along.
    let s2 = std_store();
    s2.write("hw.led_v.level", Value::Float(0.3), Writer::Manual(&sess()))
        .unwrap();
    for ns in ["led_v", "led_b", "led_i"] {
        assert_eq!(s2.owner_of(ns), Some(Owner::Manual(sess())), "{ns}");
    }
    // ... unless a script holds one of them (and then nothing is taken).
    let s3 = std_store();
    s3.claim(&["led_i"], &script("a")).unwrap();
    assert!(matches!(
        s3.write("hw.led_v.level", Value::Float(0.3), Writer::Manual(&sess())),
        Err(ControlError::ResourceBusy { .. })
    ));
    assert_eq!(s3.owner_of("led_v"), Some(Owner::None));
    assert_eq!(s3.owner_of("led_b"), Some(Owner::None));
}

#[test]
fn setpoint_cap_is_enforced_regardless_of_declaration() {
    let s = std_store();
    s.declare(target(Some(80.0))).unwrap();
    let m = s.meta("thermostat.target").unwrap();
    assert_eq!((m.min, m.max), (Some(0.0), Some(65.0)));
    // Writes above the cap fail from script and API alike.
    for w in [Writer::Script("thermostat"), Writer::Api] {
        assert!(matches!(
            s.write("thermostat.target", Value::Float(75.0), w),
            Err(ControlError::OutOfRange { max: Some(m), .. }) if m == 65.0
        ));
        s.write("thermostat.target", Value::Float(37.0), w).unwrap();
        assert!(matches!(
            s.write("thermostat.target", Value::Float(-1.0), w),
            Err(ControlError::OutOfRange { .. })
        ));
    }
    // Undeclared max is capped too; a declared lower max is kept.
    s.declare(VarMeta {
        name: VarName::new("thermostat.t2").unwrap(),
        max: None,
        ..target(None)
    })
    .unwrap();
    assert_eq!(s.meta("thermostat.t2").unwrap().max, Some(65.0));
    s.declare(VarMeta {
        name: VarName::new("thermostat.t3").unwrap(),
        ..target(Some(20.0))
    })
    .unwrap();
    assert_eq!(s.meta("thermostat.t3").unwrap().max, Some(20.0));
    // A declared default above the cap is clamped.
    s.declare(VarMeta {
        name: VarName::new("thermostat.t4").unwrap(),
        default: Value::Float(75.0),
        ..target(Some(80.0))
    })
    .unwrap();
    assert_eq!(s.get("thermostat.t4").unwrap(), Value::Float(65.0));
    // Setpoints must be floats.
    assert!(
        s.declare(VarMeta {
            ty: VarType::Int,
            default: Value::Int(1),
            name: VarName::new("thermostat.t5").unwrap(),
            ..target(None)
        })
        .is_err()
    );
}

#[test]
fn declare_validation() {
    let s = std_store();
    assert!(
        s.declare(var_meta(
            "hw.heater.duty",
            VarType::Float,
            Value::Float(0.0),
            "x"
        ))
        .is_err(),
        "duplicate"
    );
    assert!(
        s.declare(var_meta("a.b", VarType::Float, Value::from("s"), "a"))
            .is_err(),
        "bad default type"
    );
    assert!(
        s.declare(VarMeta {
            min: Some(2.0),
            max: Some(1.0),
            ..var_meta("a.c", VarType::Float, Value::Float(1.5), "a")
        })
        .is_err()
    );
    assert!(
        s.declare(VarMeta {
            max: Some(1.0),
            ..var_meta("a.d", VarType::Float, Value::Float(5.0), "a")
        })
        .is_err(),
        "default out of range"
    );
    // Atomic: nothing declared when one fails.
    assert!(
        s.declare_many(vec![
            var_meta("a.e", VarType::Float, Value::Float(0.0), "a"),
            var_meta("a.e", VarType::Float, Value::Float(0.0), "a")
        ])
        .is_err()
    );
    assert!(!s.contains("a.e"));
    s.declare(var_meta("a.f", VarType::Float, Value::Int(2), "a"))
        .unwrap();
    assert_eq!(s.get("a.f").unwrap(), Value::Float(2.0));
    assert!(s.remove_namespace("hw").is_err());
    s.remove_namespace("a").unwrap();
    assert!(!s.contains("a.f"));
}

#[test]
fn snapshots_are_consistent_and_versioned() {
    let s = std_store();
    let v0 = s.snapshot();
    s.write("hw.heater.duty", Value::Float(0.5), Writer::Manual(&sess()))
        .unwrap();
    let v1 = s.snapshot();
    assert!(v1.version > v0.version);
    assert_eq!(
        v0.get("hw.heater.duty"),
        Some(&Value::Float(0.0)),
        "old snapshot unchanged"
    );
    assert_eq!(v1.get("hw.heater.duty"), Some(&Value::Float(0.5)));
    let names: Vec<_> = v1.vars.iter().map(|e| e.meta.name.to_string()).collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted);
    let e = v1
        .vars
        .iter()
        .find(|e| e.meta.name.as_str() == "hw.heater.duty")
        .unwrap();
    assert_eq!(e.meta.owner, Owner::Manual(sess()));
    assert!(s.get_entry("hw.heater.duty").unwrap().1);
    assert!(!s.get_entry("hw.stir.level").unwrap().1);
    assert_eq!(s.get_many(&["hw.heater.duty", "hw.stir.level"]).unwrap().len(), 2);
    assert!(s.get_many(&["hw.heater.duty", "nope.x"]).is_err());
}

#[test]
fn concurrent_readers_and_writers() {
    let s = std_store();
    s.declare(var_meta("t.a", VarType::Int, Value::Int(0), "t"))
        .unwrap();
    s.declare(var_meta("t.b", VarType::Int, Value::Int(0), "t"))
        .unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (s, stop) = (s.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut n = 0;
                while !stop.load(Ordering::Relaxed) {
                    let snap = s.snapshot();
                    assert!(snap.vars.len() > 10);
                    let _ = s.get_many(&["t.a", "t.b"]).unwrap();
                    n += 1;
                }
                n
            })
        })
        .collect();
    let w = {
        let s = s.clone();
        std::thread::spawn(move || {
            for i in 0..2000 {
                s.write("t.a", Value::Int(i), Writer::Script("t")).unwrap();
                s.write("hw.heater.duty", Value::Float((i % 2) as f64), Writer::Manual(&sess()))
                    .ok();
            }
        })
    };
    w.join().unwrap();
    stop.store(true, Ordering::Relaxed);
    for r in readers {
        assert!(r.join().unwrap() > 0);
    }
    assert_eq!(s.get("t.a").unwrap(), Value::Int(1999));
}

#[test]
fn change_hooks() {
    let s = std_store();
    let values = Arc::new(AtomicUsize::new(0));
    let owners = Arc::new(AtomicUsize::new(0));
    let (v, o) = (values.clone(), owners.clone());
    let s2 = s.clone();
    s.subscribe(Arc::new(move |e: &StoreEvent| {
        match e {
            StoreEvent::Value { .. } => v.fetch_add(1, Ordering::SeqCst),
            StoreEvent::Owner { .. } => o.fetch_add(1, Ordering::SeqCst),
            StoreEvent::Layout | StoreEvent::Meta { .. } => 0,
        };
        // Hooks run outside the lock, so they may read the store.
        let _ = s2.snapshot();
    }));
    s.write("hw.heater.duty", Value::Float(0.5), Writer::Manual(&sess()))
        .unwrap(); // owner + value
    assert_eq!(
        (values.load(Ordering::SeqCst), owners.load(Ordering::SeqCst)),
        (1, 1)
    );
    assert!(
        s.write("hw.heater.duty", Value::Float(5.0), Writer::Manual(&sess()))
            .is_err()
    ); // rejected: no event
    assert_eq!(values.load(Ordering::SeqCst), 1);
    s.release("heater", &Owner::Manual(sess())); // value reset + owner
    assert_eq!(
        (values.load(Ordering::SeqCst), owners.load(Ordering::SeqCst)),
        (2, 2)
    );
}

#[test]
fn a_script_can_own_a_variable_of_another_one() {
    let s = std_store();
    s.declare(var_meta("chemostat.rate", VarType::Float, Value::Float(0.0), "chemostat")).unwrap();
    let write = |x: f64, w: Writer<'_>| s.write("chemostat.rate", Value::Float(x), w);
    write(1.0, Writer::Api).unwrap();
    write(2.0, Writer::Script("turbidostat")).unwrap(); // free: anybody may write it
    s.claim(&["chemostat.rate"], &script("turbidostat")).unwrap();
    assert_eq!(s.get("chemostat.rate").unwrap(), Value::Float(2.0)); // the claim changes nothing
    assert_eq!(s.script_owner_of("chemostat.rate").as_deref(), Some("turbidostat"));
    assert!(s.claim(&["stir", "chemostat.rate"], &script("other")).is_err());
    assert_eq!(s.owner_of("stir"), Some(Owner::None)); // all or nothing

    // Its owner and the script that declares it.
    write(3.0, Writer::Script("turbidostat")).unwrap();
    write(4.0, Writer::Script("chemostat")).unwrap();
    assert!(matches!(write(5.0, Writer::Script("other")), Err(ControlError::ReadOnly { .. })));
    assert!(matches!(write(5.0, Writer::Api), Err(ControlError::ResourceBusy { owner, .. }) if owner == "script:turbidostat"));

    assert_eq!(s.release_all(&script("turbidostat")), ["chemostat.rate"]);
    assert_eq!(s.get("chemostat.rate").unwrap(), Value::Float(2.0)); // from before the claim
    assert_eq!(s.script_owner_of("chemostat.rate"), None);
    // A handler that is still ending does not write it.
    assert!(write(6.0, Writer::Script("turbidostat")).is_err());
    write(7.0, Writer::Api).unwrap();
    write(8.0, Writer::Script("other")).unwrap();
}

#[test]
fn persist_and_restore() {
    let s = std_store();
    s.write("hw.led_v.scale", Value::Float(0.7), Writer::Manual(&sess()))
        .unwrap();
    s.write("hw.stir.level", Value::Float(0.5), Writer::Manual(&sess()))
        .unwrap();
    let (p, _) = s.persisted_values();
    assert_eq!(p[&VarName::new("hw.led_v.scale").unwrap()], Value::Float(0.7));
    assert!(!p.contains_key(&VarName::new("hw.temp.ir").unwrap()));
    let t = std_store();
    let mut p2 = p.clone();
    p2.insert(VarName::new("gone.var").unwrap(), Value::Int(1));
    p2.insert(VarName::new("hw.pump3.dir").unwrap(), Value::from("bad"));
    let skipped = t.restore(&p2);
    assert_eq!(skipped.len(), 2);
    assert_eq!(t.get("hw.led_v.scale").unwrap(), Value::Float(0.7));
    assert_eq!(t.get("hw.stir.level").unwrap(), Value::Float(0.5));
}

/// Choices are enforced on every write; errors read as sentences (docs/controlscripts.md, "Checked writes").
#[test]
fn choices_and_readable_messages() {
    let s = std_store();
    s.declare(VarMeta {
        choices: vec![Value::from("a"), Value::from("b")],
        ..var_meta("cycle.mode", VarType::String, Value::from("a"), "cycle")
    })
    .unwrap();
    assert_eq!(s.write("cycle.mode", Value::from("b"), Writer::Api).unwrap(), Value::from("b"));
    match s.write("cycle.mode", Value::from("c"), Writer::Api) {
        Err(ControlError::InvalidArgument { message }) => {
            assert_eq!(message, "cycle.mode must be one of: a, b")
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(s.get("cycle.mode").unwrap(), Value::from("b"));
    // The default must be a choice; choices only for strings and ints, of the variable's type.
    assert!(
        s.declare(VarMeta {
            choices: vec![Value::from("a")],
            ..var_meta("cycle.m2", VarType::String, Value::from("z"), "cycle")
        })
        .is_err()
    );
    assert!(
        s.declare(VarMeta {
            choices: vec![Value::Bool(true)],
            ..var_meta("cycle.m3", VarType::Bool, Value::Bool(true), "cycle")
        })
        .is_err()
    );
    assert!(
        s.declare(VarMeta {
            choices: vec![Value::Int(1)],
            ..var_meta("cycle.m4", VarType::String, Value::from("a"), "cycle")
        })
        .is_err()
    );

    // Range messages use the unit where known.
    s.declare(VarMeta {
        unit: Some("s".into()),
        min: Some(6.0),
        max: Some(3600.0),
        ..var_meta("cycle.interval_s", VarType::Float, Value::Float(30.0), "cycle")
    })
    .unwrap();
    let e = s.write("cycle.interval_s", Value::Float(2.0), Writer::Api).unwrap_err();
    assert_eq!(e.to_string(), "cycle.interval_s must be between 6 and 3600 s");
    s.declare(VarMeta {
        min: Some(0.0),
        ..var_meta("cycle.floor", VarType::Float, Value::Float(1.0), "cycle")
    })
    .unwrap();
    let e = s.write("cycle.floor", Value::Float(-1.0), Writer::Api).unwrap_err();
    assert_eq!(e.to_string(), "cycle.floor must be at least 0");
    let e = s.write("hw.heater.duty", Value::Float(3.0), Writer::Runtime).unwrap_err();
    assert_eq!(e.to_string(), "hw.heater.duty must be between 0 and 1");
    let e = s.write("hw.heater.duty", Value::Bool(true), Writer::Runtime).unwrap_err();
    assert_eq!(e.to_string(), "hw.heater.duty must be a number, not true or false");
}
