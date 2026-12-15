//! `validate_config` and the checks of `join` (docs/controlscripts.md,
//! "describe, needs and the script library"), and the experiment's copy of
//! the library they read: hashes checked at the join and at a resume. The
//! library itself: `chibio_script::library`.

use super::*;
use chibio_api::control::ControlError;

/// The rigs' experiments are created from the repository's library, so its
/// scripts are in the copy.
fn lib_coordinator(rig: &Rig) -> Arc<Coordinator> {
    rig.coordinator()
}

fn cfg(names: &[&str]) -> RunConfig {
    RunConfig {
        scripts: names.iter().map(|n| ScriptSpec { name: n.to_string(), path: format!("std/{n}.rhai") }).collect(),
    }
}

fn spec(name: &str, path: &str) -> ScriptSpec {
    ScriptSpec { name: name.into(), path: path.into() }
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
    let syn = rig.scripts(&[("syn", "let x = ;")]).scripts.remove(0);
    let bad = RunConfig {
        scripts: vec![
            spec("od", "std/od.rhai"),
            spec("gone", "std/nope.rhai"),
            syn,
            spec("od", "std/od.rhai"),
            spec("up", "../x.rhai"),
        ],
    };
    let r = c.validate_config(bad).unwrap();
    let scripts: Vec<_> = r.errors.iter().map(|e| e.script.clone().unwrap_or_default()).collect();
    assert_eq!(scripts, ["gone", "syn", "od", "up", "od", "od"], "{r:?}");
    // A subscription to an event that its script does not declare (a typo);
    // scripts that are not in the set may be subscribed to.
    let r = c
        .validate_config(rig.scripts(&[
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
    match c.join(rig.scripts(&[("syn", "let x = ;")])) {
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

/// The first error of a refused join, as (script, message).
fn refused(c: &Coordinator, config: RunConfig) -> (String, String) {
    match c.join(config) {
        Err(ControlError::Script { script, message }) => (script, message),
        r => panic!("{r:?}"),
    }
}

#[test]
fn join_reads_the_experiment_copy_and_refuses_an_altered_or_missing_file() {
    let rig = Rig::new();
    let c = lib_coordinator(&rig);
    let copy = rig.exps.layout().scripts_dir(&rig.exp.folder);
    std::fs::write(copy.join("std/od.rhai"), "// altered").unwrap();
    std::fs::remove_file(copy.join("std/chemostat.rhai")).unwrap();
    // Added to the folder after the creation: not in the database.
    std::fs::write(copy.join("std/extra.rhai"), "own([]);").unwrap();

    let r = c.validate_config(cfg(&["thermostat", "chemostat", "od", "extra"])).unwrap();
    let scripts: Vec<_> = r.errors.iter().map(|e| e.script.clone().unwrap_or_default()).collect();
    assert_eq!(scripts, ["chemostat", "od", "extra"], "{r:?}");

    let (script, message) = refused(&c, cfg(&["thermostat", "od"]));
    assert_eq!(script, "od");
    assert!(message.contains("not the file copied when the experiment was created"), "{message}");
    let (script, message) = refused(&c, cfg(&["chemostat"]));
    assert_eq!(script, "chemostat");
    assert!(message.contains("reading"), "{message}");
    let (script, message) = refused(&c, cfg(&["extra"]));
    assert_eq!(script, "extra");
    assert!(message.contains("not a script of this experiment's copy"), "{message}");
    assert!(!c.status().unwrap().joined);

    // Files whose hash matches join, and the run configuration records
    // their paths and hashes.
    c.join(cfg(&["thermostat"])).unwrap();
    rig.flush();
    let rc = crate::storage::db::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
        .unwrap()
        .run_config(&rig.id)
        .unwrap()
        .unwrap();
    let thermostat = std::fs::read(copy.join("std/thermostat.rhai")).unwrap();
    assert_eq!(rc.scripts.len(), 1);
    assert_eq!(rc.scripts[0].path, "std/thermostat.rhai");
    assert_eq!(rc.scripts[0].sha256, crate::storage::sha256_hex(&thermostat));
}

/// Scripts never travel over the command queue (user, 2026-12-15): the
/// join request and everything a real run streams carry names, paths and
/// hashes only.
#[test]
fn no_command_queue_message_carries_script_text() {
    use chibio_api::stream::{ListenRequest, StreamItem};
    use chibio_cq::services::datalogger::{DataloggerListen, ext_socket_path};
    const MARKER: &str = "source_text_marker_7c1e";
    let lib = tempfile::tempdir().unwrap();
    std::fs::create_dir(lib.path().join("lab")).unwrap();
    let source = format!("// {MARKER}\nexport(\"x\", #{{ default: 1, record: true }});\non(every(60.0), \"tick\");\nfn tick(info) {{ v.x += 1; }}\n");
    std::fs::write(lib.path().join("lab/v.rhai"), &source).unwrap();
    let rig = Rig::with_library(lib.path());
    let c = rig.coordinator();
    let join = RunConfig { scripts: vec![spec("v", "lab/v.rhai")] };
    let mut bytes = vec![("join (request)".to_string(), chibio_cq::codec::encode(&join).unwrap())];
    c.join(join).unwrap();
    c.activate_script("v").unwrap();
    rig.run_for(150.0);
    bytes.push(("status".into(), chibio_cq::codec::encode(&c.status().unwrap()).unwrap()));
    rig.flush();
    // What the datalogger got and relays: the stream's snapshot and items.
    let mut l = DataloggerListen::connect(ext_socket_path(&rig.sock_dir), "test", ListenRequest::default()).unwrap();
    while let Some(item) = l.next(std::time::Duration::from_millis(200)).unwrap() {
        if matches!(item, StreamItem::Values { .. } | StreamItem::Events { .. }) {
            bytes.push(("stream".into(), chibio_cq::codec::encode(&item).unwrap()));
        }
    }
    rig.shutdown(c);
    // The run configuration did travel: by path and hash.
    let sha = crate::storage::sha256_hex(source.as_bytes());
    let has = |b: &[u8], s: &str| b.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(bytes.iter().any(|(k, b)| k == "stream" && has(b, &sha) && has(b, "lab/v.rhai")));
    for (k, b) in bytes.iter() {
        assert!(!has(b, MARKER), "{k} carries the script's text");
    }
}
