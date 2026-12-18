//! `chibioctl defaults ...` end to end: the `chibioctl` binary against an
//! in-process manager with the standard scripts as its library.

use std::path::Path;
use std::process::{Command, Output};

fn ctl(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_chibioctl")).arg("--socket-dir").arg(dir).args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let o = ctl(dir, args);
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
    }
}

#[test]
fn list_get_set_unset() {
    let dir = tempfile::Builder::new().prefix("cbctl").tempdir_in("/tmp").unwrap();
    let d = dir.path();
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std"), &d.join("scripts/std"));
    let _manager = chibio_manager::server::Manager::start(chibio_manager::server::ManagerConfig {
        socket_dir: d.to_path_buf(),
        local: chibio_manager::local::LocalConfig::new(d.join("data"), d.join("scripts"), None),
        workers: 1,
    })
    .unwrap();

    assert!(ok(d, &["defaults"]).contains("no system defaults"));
    let all = ok(d, &["defaults", "list", "--all"]);
    assert!(all.contains("chemostat.flow") && all.contains("Flow rate when pumping"), "{all}");
    assert!(!all.contains("od.value"), "an output is no setting: {all}");

    assert_eq!(ok(d, &["defaults", "set", "chemostat.flow", "3.5"]).trim(), "chemostat.flow = 3.5");
    assert_eq!(ok(d, &["defaults", "set", "chemostat.stir_idle", "0"]).trim(), "chemostat.stir_idle = 0");
    assert_eq!(ok(d, &["defaults", "get", "chemostat.flow"]).trim(), "chemostat.flow = 3.5");
    let list = ok(d, &["defaults"]);
    assert_eq!(list.lines().count(), 2, "{list}");
    let json: serde_json::Value = serde_json::from_str(&ok(d, &["--json", "defaults", "list"])).unwrap();
    assert_eq!(json[0]["name"], "chemostat.stir_idle");
    assert_eq!(json[0]["value"], 0.0, "stored as a float");
    assert_eq!(json[1]["script_default"], 4.0);

    // Refused: out of range, an output, no such script, a bad name.
    for args in [
        ["defaults", "set", "chemostat.flow", "99"],
        ["defaults", "set", "od.value", "1"],
        ["defaults", "set", "nowhere.x", "1"],
        ["defaults", "set", "bad name", "1"],
    ] {
        let o = ctl(d, &args);
        assert!(!o.status.success(), "{args:?} was accepted");
    }
    assert_eq!(ok(d, &["defaults", "get", "chemostat.flow"]).trim(), "chemostat.flow = 3.5");

    assert_eq!(ok(d, &["defaults", "unset", "chemostat.flow"]).trim(), "chemostat.flow: no system default");
    assert_eq!(ok(d, &["defaults", "get", "chemostat.flow"]).trim(), "chemostat.flow = (no system default)");
    let stored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(d.join("data/state/defaults.json")).unwrap()).unwrap();
    assert_eq!(stored, serde_json::json!({"chemostat.stir_idle": 0.0}));
}
