//! `validate_config` and the checks of `join` (docs/controlscripts.md,
//! "describe, needs and the script library"). The library itself:
//! `crate::library`.

use super::*;
use chibio_api::control::{ControlError, ScriptSource};

fn lib_coordinator(rig: &Rig) -> Arc<Coordinator> {
    let mut cfg = rig.config();
    cfg.script_dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts"));
    let c = Coordinator::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.trust.clone(), rig.link()).unwrap();
    c.join_current().unwrap();
    rig.settle();
    c
}

fn cfg(names: &[&str]) -> RunConfig {
    RunConfig {
        scripts: names
            .iter()
            .map(|n| ScriptSpec { name: n.to_string(), source: ScriptSource::Library { path: format!("std/{n}.rhai") } })
            .collect(),
    }
}

fn messages(v: &[chibio_api::control::ConfigIssue]) -> Vec<String> {
    v.iter().map(|i| i.message.clone()).collect()
}

#[test]
fn validate_config_reports_errors_and_warnings() {
    let rig = Rig::new();
    let c = lib_coordinator(&rig);
    // The standard set is fine and quiet.
    let std = ["thermostat", "chemostat", "od", "turbidostat"];
    let ok = c.validate_config(cfg(&std)).unwrap();
    assert!(ok.errors.is_empty() && ok.warnings.is_empty(), "{ok:?}");

    // Missing requirements.
    let r = c.validate_config(cfg(&["thermostat", "od"])).unwrap();
    assert_eq!(r.errors.len(), 1, "{r:?}");
    assert_eq!(r.errors[0].script.as_deref(), Some("od"));
    assert!(r.errors[0].message.contains("needs the script `chemostat`"), "{r:?}");

    // Resource conflicts are warnings.
    let r = c.validate_config(cfg(&["thermostat", "chemostat", "legacy_control"])).unwrap();
    assert!(r.errors.is_empty());
    let w = messages(&r.warnings);
    assert!(w.iter().any(|m| m.contains("thermostat and legacy_control both control heater")), "{w:?}");
    assert!(w.iter().any(|m| m.contains("chemostat and legacy_control both control")), "{w:?}");

    // Everything at once: every problem is reported, not just the first.
    let bad = RunConfig {
        scripts: vec![
            ScriptSpec { name: "od".into(), source: ScriptSource::Library { path: "std/od.rhai".into() } },
            ScriptSpec { name: "gone".into(), source: ScriptSource::Library { path: "std/nope.rhai".into() } },
            ScriptSpec { name: "syn".into(), source: ScriptSource::Inline { code: "let x = ;".into() } },
            ScriptSpec { name: "od".into(), source: ScriptSource::Library { path: "std/od.rhai".into() } },
            ScriptSpec { name: "up".into(), source: ScriptSource::Library { path: "../x.rhai".into() } },
        ],
    };
    let r = c.validate_config(bad).unwrap();
    let scripts: Vec<_> = r.errors.iter().map(|e| e.script.clone().unwrap_or_default()).collect();
    assert_eq!(scripts, ["gone", "syn", "od", "up", "od", "od"], "{r:?}");
    let empty = c.validate_config(RunConfig { scripts: vec![] }).unwrap();
    assert_eq!(messages(&empty.errors), ["no scripts selected: choose at least one"]);
}

#[test]
fn join_runs_the_same_checks() {
    let rig = Rig::new();
    let c = lib_coordinator(&rig);
    // Errors refuse the join (and nothing is left behind) ...
    match c.join(cfg(&["thermostat", "turbidostat"])) {
        Err(ControlError::InvalidArgument { message }) => {
            assert!(message.contains("needs the script `chemostat`"), "{message}")
        }
        r => panic!("{r:?}"),
    }
    assert!(!c.status().unwrap().joined);
    match c.join(RunConfig { scripts: vec![] }) {
        Err(ControlError::InvalidArgument { .. }) => {}
        r => panic!("{r:?}"),
    }
    // ... a script that does not load is still a `Script` error ...
    match c.join(inline(&[("syn", "let x = ;")])) {
        Err(ControlError::Script { script, .. }) => assert_eq!(script, "syn"),
        r => panic!("{r:?}"),
    }
    // ... warnings do not stop it.
    assert!(!c.validate_config(cfg(&["thermostat", "legacy_control"])).unwrap().warnings.is_empty());
    c.join(cfg(&["thermostat", "legacy_control"])).unwrap();
    assert!(c.status().unwrap().joined);
    // The dry run works once joined, too, and changes nothing.
    assert!(c.validate_config(cfg(&["turbidostat"])).unwrap().errors.len() == 2);
    assert_eq!(c.status().unwrap().scripts.len(), 2);
}
