//! The standard variables of a reactor (docs/controlscripts.md, "Raw variables" and "Sensors, calibration, device information"):
//! raw actuator variables, their configuration, sensors, calibration, device
//! info, as metadata: the reactor declares them in its store; an
//! [`Inspector`](crate::inspect::Inspector) gives a script's top level their defaults.
//!
//! Ranges honour the HAL's safety envelope (`SafetyConfig`): `hw.heater.duty`
//! is capped at `max_heater_duty`, `hw.stir.level` at `max_stir`.

use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value, VarKind, VarMeta, VarName, VarType};

/// Default `hw.led_v.scale` (legacy `ScaleFactor`).
pub const DEFAULT_LEDV_SCALE: f64 = 0.4;
/// Static device facts for the `hw.<name>` variables (updated later from
/// the HAL's info).
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceFacts {
    pub id: String,
    pub slot: String,
    pub led_version: i64,
    pub boot_epoch: i64,
}

fn meta(name: &str, kind: VarKind, ty: VarType, default: Value) -> VarMeta {
    VarMeta {
        name: VarName::new(name).expect("valid standard name"),
        kind,
        ty,
        unit: None,
        min: None,
        max: None,
        default,
        writable: false,
        record: false,
        persist: false,
        role: None,
        owner: if matches!(kind, VarKind::Raw | VarKind::RawConfig) {
            Owner::None
        } else {
            Owner::Runtime
        },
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

fn raw(name: &str, min: f64, max: f64, default: f64, record: bool, desc: &str) -> VarMeta {
    VarMeta {
        min: Some(min),
        max: Some(max),
        writable: true,
        record,
        persist: true,
        description: Some(desc.into()),
        ..meta(name, VarKind::Raw, VarType::Float, Value::Float(default))
    }
}

fn config(name: &str, unit: &str, min: f64, max: f64, default: f64, desc: &str) -> VarMeta {
    VarMeta {
        unit: Some(unit.into()),
        min: Some(min),
        max: Some(max),
        writable: true,
        persist: true,
        description: Some(desc.into()),
        ..meta(
            name,
            VarKind::RawConfig,
            VarType::Float,
            Value::Float(default),
        )
    }
}

fn sensor(name: &str, unit: &str, desc: &str) -> VarMeta {
    VarMeta {
        unit: Some(unit.into()),
        record: false,
        description: Some(desc.into()),
        ..meta(name, VarKind::Sensor, VarType::Float, Value::Float(0.0))
    }
}

/// All standard variables, for the given safety config.
pub fn standard_vars(safety: &SafetyConfig, dev: &DeviceFacts) -> Vec<VarMeta> {
    let mut v = vec![
        VarMeta {
            label: Some("Heater duty".into()),
            plot: Some("Heater".into()),
            ..raw(
                "hw.heater.duty",
                0.0,
                safety.max_heater_duty,
                0.0,
                true,
                "heater duty (applied with a TTL, renewed while the owner is healthy)",
            )
        },
        raw(
            "hw.stir.level",
            0.0,
            safety.max_stir,
            0.0,
            true,
            "stirrer level (the HAL spins up; use 0.5)",
        ),
        raw(
            "hw.uv.level",
            0.0,
            1.0,
            0.0,
            false,
            "UV level (applied with a TTL)",
        ),
        raw("hw.laser.level", 0.0, 1.0, 0.0, false, "650 nm laser level"),
    ];
    for l in 'a'..='i' {
        v.push(raw(
            &format!("hw.led_{l}.level"),
            0.0,
            1.0,
            0.0,
            false,
            &format!("LED{} level", l.to_ascii_uppercase()),
        ));
    }
    v.push(raw(
        "hw.led_v.level",
        0.0,
        1.0,
        0.0,
        false,
        "virtual white LED (mixes LEDB and LEDI)",
    ));
    v.push(config(
        "hw.led_v.scale",
        "",
        0.0,
        1.0,
        DEFAULT_LEDV_SCALE,
        "blue share of the virtual white LED (legacy ScaleFactor)",
    ));
    for n in 1..=4 {
        v.push(VarMeta {
            ty: VarType::Int,
            default: Value::Int(0),
            ..raw(
                &format!("hw.pump{n}.dir"),
                -1.0,
                1.0,
                0.0,
                false,
                "pump: 1 runs it forward, -1 in reverse, until 0 stops it",
            )
        });
    }
    for (n, label, d) in [
        ("internal", "Internal", "reactor board thermometer"),
        ("external", "External", "air / media reference thermometer"),
        ("ir", "Culture (IR)", "culture (IR) thermometer"),
    ] {
        // Recorded at the source: every sample (after each handler run) carries them.
        v.push(VarMeta {
            record: true,
            label: Some(label.into()),
            plot: Some("Temperature".into()),
            range: None,
            overview: n == "ir",
            ..sensor(&format!("hw.temp.{n}"), "°C", d)
        });
    }
    v.push(VarMeta {
        description: Some("device ID".into()),
        ..meta(
            "hw.id",
            VarKind::Info,
            VarType::String,
            Value::String(dev.id.clone()),
        )
    });
    v.push(meta(
        "hw.slot",
        VarKind::Info,
        VarType::String,
        Value::String(dev.slot.clone()),
    ));
    v.push(VarMeta {
        min: Some(0.0),
        max: Some(2.0),
        ..meta(
            "hw.led_version",
            VarKind::Info,
            VarType::Int,
            Value::Int(dev.led_version),
        )
    });
    v.push(meta(
        "hw.boot_epoch",
        VarKind::Info,
        VarType::Int,
        Value::Int(dev.boot_epoch),
    ));
    v
}
