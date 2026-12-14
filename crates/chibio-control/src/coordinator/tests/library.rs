//! The script library and `validate_config` (docs/controlscripts.md, "describe, needs and the script
//! library"), and the variable metadata of the standard scripts.

use super::*;
use chibio_api::control::{ControlError, ScriptSource};
use chibio_api::vars::{Value, VarType};

fn lib_coordinator(rig: &Rig) -> Arc<Coordinator> {
    let mut cfg = rig.config();
    cfg.script_dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts"));
    let c = Coordinator::new(cfg, rig.clock.clone(), rig.hal.clone(), rig.trust.clone()).unwrap();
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
fn the_library_lists_every_script_with_its_declarations() {
    let rig = Rig::new();
    let c = lib_coordinator(&rig);
    let lib = c.library().unwrap();
    let names: Vec<&str> = lib.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        names,
        ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence", "legacy_control"],
        "standard set first, then by path"
    );
    assert!(lib.iter().all(|s| s.error.is_none()), "{lib:#?}");
    let std: Vec<&str> = lib.iter().filter(|s| s.standard).map(|s| s.name.as_str()).collect();
    assert_eq!(std, ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence"]);
    let get = |n: &str| lib.iter().find(|s| s.name == n).unwrap();
    assert_eq!(get("od").path, "std/od.rhai");
    assert_eq!(get("od").needs, ["chemostat", "thermostat"]);
    assert_eq!(get("turbidostat").needs, ["chemostat", "od"]);
    assert_eq!(get("thermostat").owns, ["heater"]);
    assert_eq!(get("chemostat").owns, ["stir", "pump1", "pump2"]);
    assert!(get("chemostat").title == "Chemostat" && !get("chemostat").description.is_empty());

    // Every declared variable carries the presentation the UI needs.
    for s in &lib {
        for m in &s.exports {
            assert!(m.label.is_some() && m.group.is_some(), "{}: label/group missing", m.name);
        }
    }
    let var = |s: &str, v: &str| {
        let n = format!("{s}.{v}");
        get(s).exports.iter().find(|m| m.name.as_str() == n).unwrap().clone()
    };
    let led = var("legacy_control", "light_led");
    assert_eq!(led.ty, VarType::String);
    assert!(led.choices.contains(&Value::from("LEDD")));
    assert!(var("od", "window").advanced);
    assert!(!var("od", "true_od").advanced);
    assert_eq!(var("thermostat", "target").unit.as_deref(), Some("°C"));
    assert!(var("chemostat", "pump1_rate").writable);
    // Every string setting of the standard scripts with a fixed vocabulary has choices.
    for s in &lib {
        for m in s.exports.iter().filter(|m| m.writable && m.ty == VarType::String) {
            assert!(!m.choices.is_empty(), "{} has no choices", m.name);
        }
    }
}

#[test]
fn a_broken_library_file_is_listed_with_its_error() {
    let rig = Rig::new();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/ok.rhai"), "own([\"stir\"]);\n").unwrap();
    std::fs::write(dir.path().join("bad.rhai"), "let x = ;").unwrap();
    std::fs::write(dir.path().join("Bad Name.rhai"), "").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
    let mut conf = rig.config();
    conf.script_dir = dir.path().to_path_buf();
    let c = Coordinator::new(conf, rig.clock.clone(), rig.hal.clone(), rig.trust.clone()).unwrap();
    let lib = c.library().unwrap();
    let by: Vec<(&str, &str, bool)> =
        lib.iter().map(|s| (s.name.as_str(), s.path.as_str(), s.error.is_some())).collect();
    assert_eq!(by, [("Bad Name", "Bad Name.rhai", true), ("bad", "bad.rhai", true), ("ok", "sub/ok.rhai", false)]);
    assert_eq!(lib[2].owns, ["stir"]);
    assert_eq!(lib[2].title, "ok");
}

#[test]
fn the_system_library_comes_first_and_cannot_be_shadowed() {
    let rig = Rig::new();
    let sys = tempfile::tempdir().unwrap();
    let user = tempfile::tempdir().unwrap();
    std::fs::create_dir(sys.path().join("std")).unwrap();
    std::fs::write(sys.path().join("std/a.rhai"), "own([\"stir\"]);\n").unwrap();
    std::fs::create_dir(user.path().join("std")).unwrap();
    std::fs::write(user.path().join("std/a.rhai"), "own([\"heater\"]);\n").unwrap();
    std::fs::create_dir(user.path().join("mine")).unwrap();
    std::fs::write(user.path().join("mine/b.rhai"), "own([\"heater\"]);\n").unwrap();
    let mut conf = rig.config();
    conf.script_dir = user.path().to_path_buf();
    conf.system_script_dir = Some(sys.path().to_path_buf());
    let c = Coordinator::new(conf, rig.clock.clone(), rig.hal.clone(), rig.trust.clone()).unwrap();
    let lib = c.library().unwrap();
    let by: Vec<(&str, &str, bool)> =
        lib.iter().map(|s| (s.name.as_str(), s.path.as_str(), s.error.is_some())).collect();
    assert_eq!(by, [("b", "mine/b.rhai", false), ("a", "std/a.rhai", false), ("a", "std/a.rhai", true)]);
    assert_eq!(lib[1].owns, ["stir"]);
    assert!(lib[2].error.as_deref().unwrap().contains("system script library"), "{:?}", lib[2]);
    // Both roots resolve; the system file wins.
    let config = RunConfig {
        scripts: vec![
            ScriptSpec { name: "a".into(), source: ScriptSource::Library { path: "std/a.rhai".into() } },
            ScriptSpec { name: "b".into(), source: ScriptSource::Library { path: "mine/b.rhai".into() } },
        ],
    };
    let r = c.validate_config(config).unwrap();
    assert!(r.errors.is_empty() && r.warnings.is_empty(), "{r:?}");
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
    // A subscription to an event that its script does not declare (a typo);
    // scripts that are not in the set may be subscribed to.
    let r = c
        .validate_config(inline(&[
            ("a", r#"declare_event("done"); declare_condition("held"); on(released("held"), "h"); fn h(info) {}"#),
            (
                "b",
                r#"on(event("a.done"), "h"); on(event("a.held"), "h"); on(event("a.failed"), "h");
                   on(event("a.dnoe"), "h"); on(expired("a.done"), "h"); on(event("absent.x"), "h");
                   fn h(info) {}"#,
            ),
        ]))
        .unwrap();
    let m = messages(&r.errors);
    assert_eq!(m.len(), 2, "{m:?}");
    assert!(m[0].contains(r#"on(event("a.dnoe"), "h"): a does not declare `dnoe`"#), "{m:?}");
    assert!(m[1].contains(r#"on(expired("a.done"), "h"): a does not declare `done` (declare_condition)"#), "{m:?}");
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
