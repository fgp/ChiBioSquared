//! `chibio-manager --offline describe_scripts`: what it prints for a
//! library is what an experiment's creation records of a copy of it in the
//! table `scripts`.

use std::fs;
use std::path::Path;

use chibio_api::time::ClockTrust;
use chibio_clock::{EpochMs, VirtualClock};
use chibio_manager::storage::{ExperimentStore, Io, Layout, NewExperiment};
use chibio_script::library::ScriptLibrary;

const T0: EpochMs = EpochMs(1_796_743_800_000);

/// (path, sha256, info, error), by path.
type Row = (String, String, Option<String>, Option<String>);

fn library(root: &Path) {
    fs::create_dir_all(root.join("std/extra")).unwrap();
    fs::write(
        root.join("std/probe.rhai"),
        "describe(#{ title: \"Probe\", description: \"°C and \\\"quotes\\\"\" });\n\
         declare_variable(\"level\", #{ direction: \"input\", defaultvalue: 0.5, min: 0.0, max: 2.0, unit: \"°C\" });\n",
    )
    .unwrap();
    // Refers to the other script's namespace.
    fs::write(root.join("std/extra/reader.rhai"), "fn read() { probe.level }\n").unwrap();
    fs::write(root.join("std/broken.rhai"), "this is not rhai (\n").unwrap();
    // Not scripts: skipped by both.
    fs::write(root.join("std/README"), "x").unwrap();
    fs::write(root.join("std/.hidden.rhai"), "x").unwrap();
}

#[test]
fn describe_scripts_prints_what_create_records() {
    let t = tempfile::tempdir().unwrap();
    let lib_dir = t.path().join("lib");
    library(&lib_dir);

    // The creation, with the describer the manager uses.
    let store = ExperimentStore::new(Layout::new(t.path().join("data")), Io::new(), VirtualClock::new(T0));
    let lib = ScriptLibrary::new(&lib_dir);
    let e = store
        .create_experiment(&NewExperiment::named("describe", T0, ClockTrust::Synced), &[&lib_dir], &|r, p| {
            lib.describe(r, p)
        })
        .unwrap();
    let conn = rusqlite::Connection::open(store.db_path(&e.folder)).unwrap();
    let created: Vec<Row> = conn
        .prepare("SELECT path, sha256, info, error FROM scripts ORDER BY path")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(created.len(), 3, "{created:?}");
    assert!(created.iter().any(|r| r.0 == "std/broken.rhai" && r.2.is_none() && r.3.is_some()), "{created:?}");
    assert!(created.iter().any(|r| r.0 == "std/probe.rhai" && r.2.as_deref().is_some_and(|i| i.contains("Probe"))));

    // The offline command, on the library itself (no data root needed).
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-manager"))
        .arg("--socket-dir")
        .arg(t.path().join("s"))
        .arg("--data-root")
        .arg(t.path().join("nowhere"))
        .arg("--offline")
        .arg("describe_scripts")
        .arg(serde_json::json!({ "root": lib_dir }).to_string())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let printed: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    let printed: Vec<Row> = printed
        .iter()
        .map(|v| {
            let s = |k: &str| v[k].as_str().map(str::to_string);
            (s("path").unwrap(), s("sha256").unwrap(), s("info"), s("error"))
        })
        .collect();
    assert_eq!(printed, created);
}

#[test]
fn describe_scripts_needs_a_directory() {
    let t = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-manager"))
        .arg("--socket-dir")
        .arg(t.path())
        .arg("--offline")
        .arg("describe_scripts")
        .arg(serde_json::json!({ "root": t.path().join("missing") }).to_string())
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no such directory"), "{out:?}");
}
