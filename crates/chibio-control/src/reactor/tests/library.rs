//! The checks of `join` (docs/controlscripts.md, "describe, needs and the
//! script library"), and the experiment's copy of the library they read:
//! hashes checked at the join. `validate_config` is the manager's; the
//! library itself: `chibio_script::library`.

use super::*;
use chibio_api::control::ControlError;

/// The standard scripts `names` of the experiment's copy, with their hashes.
fn rows(rig: &Rig, names: &[&str]) -> Vec<ScriptRow> {
    let specs: Vec<(String, String)> = names.iter().map(|n| (n.to_string(), format!("std/{n}.rhai"))).collect();
    let specs: Vec<(&str, &str)> = specs.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    rig.library_rows(&specs)
}

fn join(rig: &Rig, c: &Reactor, scripts: Vec<ScriptRow>) -> chibio_api::control::ControlResult<()> {
    c.join(rig.join_request(scripts))
}

#[test]
fn join_runs_the_checks_of_the_set() {
    let rig = Rig::new();
    let c = rig.reactor();
    // Errors refuse the join (and nothing is left behind) ...
    match join(&rig, &c, rows(&rig, &["thermostat", "turbidostat"])) {
        Err(ControlError::InvalidArgument { message }) => {
            assert!(message.contains("needs the script `chemostat`"), "{message}")
        }
        r => panic!("{r:?}"),
    }
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Idle);
    match join(&rig, &c, Vec::new()) {
        Err(ControlError::InvalidArgument { .. }) => {}
        r => panic!("{r:?}"),
    }
    // ... a script that does not load is still a `Script` error ...
    match join(&rig, &c, rig.scripts(&[("syn", "let x = ;")])) {
        Err(ControlError::Script { script, .. }) => assert_eq!(script, "syn"),
        r => panic!("{r:?}"),
    }
    // ... warnings do not stop it.
    join(&rig, &c, rows(&rig, &["thermostat", "legacy_control"])).unwrap();
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Loaded);
    assert_eq!(c.status().unwrap().scripts.len(), 2);
}

/// The first error of a refused join, as (script, message).
fn refused(rig: &Rig, c: &Reactor, scripts: Vec<ScriptRow>) -> (String, String) {
    match join(rig, c, scripts) {
        Err(ControlError::Script { script, message }) => (script, message),
        r => panic!("{r:?}"),
    }
}

#[test]
fn join_reads_the_experiment_copy_and_refuses_an_altered_or_missing_file() {
    let rig = Rig::new();
    let c = rig.reactor();
    let copy = rig.exps.layout().scripts_dir(&rig.exp.folder);
    let good = rows(&rig, &["thermostat", "chemostat", "od"]);
    std::fs::write(copy.join("std/od.rhai"), "// altered").unwrap();
    std::fs::remove_file(copy.join("std/chemostat.rhai")).unwrap();

    let (script, message) = refused(&rig, &c, vec![good[0].clone(), good[2].clone()]);
    assert_eq!(script, "od");
    assert!(message.contains("not the file copied when the experiment was created"), "{message}");
    let (script, message) = refused(&rig, &c, vec![good[1].clone()]);
    assert_eq!(script, "chemostat");
    assert!(message.contains("reading"), "{message}");
    assert_eq!(c.lifecycle_state().unwrap().phase, LifecyclePhase::Idle);

    // Files whose hash matches join; `joined` records their hashes.
    rig.join_and_run(&c, vec![good[0].clone()], &[]);
    let thermostat = std::fs::read(copy.join("std/thermostat.rhai")).unwrap();
    let recs = all_records(&rig, &c);
    let joined = events(&recs, "joined");
    assert_eq!(event_data(joined[0])["scripts"]["thermostat"], chibio_store_read::sha256_hex(&thermostat).as_str());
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
    let source = format!("// {MARKER}\ndeclare_variable(\"x\", #{{ defaultvalue: 1, record: true }});\non(every(60.0), \"tick\");\nfn tick(info) {{ v.x += 1; }}\n");
    std::fs::write(lib.path().join("lab/v.rhai"), &source).unwrap();
    let rig = Rig::with_library(lib.path());
    let c = rig.reactor();
    let join = rig.join_request(rig.library_rows(&[("v", "lab/v.rhai")]));
    let generation = join.generation;
    let mut bytes = vec![("join (request)".to_string(), chibio_cq::codec::encode(&join).unwrap())];
    c.join(join).unwrap();
    c.run(RunRequest { experiment: rig.exp.folder.clone(), generation, chunks: 0, experiment_id: rig.exp_id }).unwrap();
    rig.settle();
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
    // The run configuration did travel: by path and hash in the join, by
    // hash in `joined`.
    let sha = chibio_store_read::sha256_hex(source.as_bytes());
    let has = |b: &[u8], s: &str| b.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(bytes.iter().any(|(k, b)| k == "join (request)" && has(b, &sha) && has(b, "lab/v.rhai")));
    assert!(bytes.iter().any(|(k, b)| k == "stream" && has(b, &sha)));
    for (k, b) in bytes.iter() {
        assert!(!has(b, MARKER), "{k} carries the script's text");
    }
}
