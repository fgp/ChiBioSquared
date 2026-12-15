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
    rig.ds.commit_now().unwrap();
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

/// A library with one script, `lab/v.rhai`.
fn small_library() -> tempfile::TempDir {
    let lib = tempfile::tempdir().unwrap();
    std::fs::create_dir(lib.path().join("lab")).unwrap();
    std::fs::write(lib.path().join("lab/v.rhai"), "export(\"x\", #{ default: 1 });\n").unwrap();
    lib
}

#[test]
fn a_resume_runs_the_experiment_copy_not_the_library() {
    let lib = small_library();
    let rig = Rig::with_library(lib.path());
    let c = rig.coordinator();
    c.join(RunConfig { scripts: vec![spec("v", "lab/v.rhai")] }).unwrap();
    c.activate_script("v").unwrap();
    rig.run_for(90.0);
    rig.crash(c);
    // The library changes (here: a script that no longer loads) and gains a
    // script: neither reaches the experiment.
    std::fs::write(lib.path().join("lab/v.rhai"), "let x = ;").unwrap();
    std::fs::write(lib.path().join("lab/w.rhai"), "own([]);").unwrap();

    let c = rig.coordinator();
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    let st = c.status().unwrap();
    assert_eq!(st.run_config.unwrap().scripts, [spec("v", "lab/v.rhai")]);
    assert_eq!(c.store().get("v.x").unwrap(), Value::Int(1));
    assert!(!rig.exps.layout().scripts_dir(&rig.exp.folder).join("lab/w.rhai").exists());
}

#[test]
fn a_resume_refuses_an_altered_copy() {
    let lib = small_library();
    let rig = Rig::with_library(lib.path());
    let c = rig.coordinator();
    c.join(RunConfig { scripts: vec![spec("v", "lab/v.rhai")] }).unwrap();
    rig.run_for(90.0);
    rig.crash(c);
    let copy = rig.exps.layout().scripts_dir(&rig.exp.folder).join("lab/v.rhai");
    std::fs::write(&copy, "export(\"x\", #{ default: 2 });\n").unwrap();

    let c = rig.coordinator();
    rig.run_for(10.0);
    let st = c.status().unwrap();
    assert!(
        matches!(&st.run_state, RunState::Idle { error: Some(e) } if e.contains("not the file copied")),
        "{st:?}"
    );
    assert!(st.alerts.iter().any(|a| a.contains("not the file copied")), "{:?}", st.alerts);
    assert!(matches!(c.activate_script("v"), Err(ControlError::InvalidState { .. })));
    assert!(c.store().get("v.x").is_err(), "nothing of the altered script was loaded");
}

/// A link to the datalogger that keeps every message as the command queue
/// encodes it (MessagePack), in both directions.
struct Recording {
    inner: LocalDatalogger,
    bytes: std::sync::Mutex<Vec<(String, Vec<u8>)>>,
}

impl Recording {
    fn keep<T: serde::Serialize>(&self, what: &str, v: &T) {
        let b = chibio_cq::codec::encode(v).unwrap();
        self.bytes.lock().unwrap().push((what.to_string(), b));
    }
}

impl DataloggerLink for Recording {
    fn append(&self, batch: &chibio_store_read::AppendBatch) -> Result<(), chibio_cq::services::datalogger::SendFailure> {
        self.keep("append", batch);
        self.inner.append(batch)
    }
    fn publish(&self, state: &chibio_store_read::StatePublish) -> Result<(), chibio_cq::services::datalogger::SendFailure> {
        self.keep("publish", state);
        self.inner.publish(state)
    }
    fn open(&self, device: &DeviceId, folder: &str) -> chibio_api::control::ControlResult<chibio_store_read::Loaded> {
        let r = self.inner.open(device, folder);
        if let Ok(l) = &r {
            self.keep("open (reply)", l);
        }
        r
    }
    fn commit(&self, commit: chibio_store_read::ForcedCommit) -> chibio_api::control::ControlResult<chibio_store_read::CommitReport> {
        self.keep("commit", &commit);
        self.inner.commit(commit)
    }
    fn barrier(&self) -> chibio_api::control::ControlResult<()> {
        self.inner.barrier()
    }
    fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }
}

/// Scripts never travel over the command queue (user, 2026-12-15): the
/// join request, the forced commit with the run configuration, `open`'s
/// answer at a resume and everything else a real run sends carry names,
/// paths and hashes only.
#[test]
fn no_command_queue_message_carries_script_text() {
    const MARKER: &str = "source_text_marker_7c1e";
    let lib = tempfile::tempdir().unwrap();
    std::fs::create_dir(lib.path().join("lab")).unwrap();
    let source = format!("// {MARKER}\nexport(\"x\", #{{ default: 1, record: true }});\non(every(60.0), \"tick\");\nfn tick(info) {{ v.x += 1; }}\n");
    std::fs::write(lib.path().join("lab/v.rhai"), &source).unwrap();
    let rig = Rig::with_library(lib.path());
    let link = Arc::new(Recording { inner: LocalDatalogger(rig.ds.clone()), bytes: Default::default() });
    let make = || {
        let c = Coordinator::new(rig.config(), rig.clock.clone(), rig.hal.clone(), rig.trust.clone(), link.clone()).unwrap();
        c.join_current().unwrap();
        rig.settle();
        c
    };
    let c = make();
    let join = RunConfig { scripts: vec![spec("v", "lab/v.rhai")] };
    link.keep("join (request)", &join);
    c.join(join).unwrap();
    c.activate_script("v").unwrap();
    rig.run_for(150.0);
    link.keep("status", &c.status().unwrap());
    rig.crash(c);
    let c = make();
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    rig.run_for(90.0);
    c.sync_data().unwrap();
    link.keep("status", &c.status().unwrap());
    rig.shutdown(c);

    let bytes = link.bytes.lock().unwrap();
    let kinds: std::collections::BTreeSet<&str> = bytes.iter().map(|(k, _)| k.as_str()).collect();
    // (`publish` runs on real time and may not have sent yet in this short
    // virtual run: checked if sent. It carries the status, encoded here.)
    for k in ["join (request)", "commit", "open (reply)", "append", "status"] {
        assert!(kinds.contains(k), "no {k} recorded: {kinds:?}");
    }
    // The run configuration did travel: by path and hash.
    let sha = crate::storage::sha256_hex(source.as_bytes());
    let has = |b: &[u8], s: &str| b.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(bytes.iter().any(|(k, b)| k == "commit" && has(b, &sha) && has(b, "lab/v.rhai")));
    assert!(bytes.iter().any(|(k, b)| k == "open (reply)" && has(b, &sha)));
    for (k, b) in bytes.iter() {
        assert!(!has(b, MARKER), "{k} carries the script's text");
    }
}
