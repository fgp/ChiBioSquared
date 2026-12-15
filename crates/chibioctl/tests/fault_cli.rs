//! `chibioctl fault ...` and `sim snapshot` end to end: the `chibioctl`
//! binary against an in-process HAL on the simulator, through an
//! in-process manager.

use std::path::Path;
use std::process::{Command, Output};

use chibio_api::fault::{FaultId, FaultKind, FaultTarget};
use chibio_api::hal::{Controller, HalAdmin};
use chibio_api::ids::Slot;
use chibio_hal::server::{self, SimOptions};
use chibio_cq::services::hal::HalClient;

fn ctl(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_chibioctl")).arg("--socket-dir").arg(dir).args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> String {
    let o = ctl(dir, args);
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

#[test]
fn inject_list_snapshot_clear() {
    let dir = tempfile::tempdir().unwrap();
    let hal = server::start_sim(Default::default(), &SimOptions::default(), dir.path()).unwrap();
    let client = HalClient::new(hal.socket().to_path_buf(), "test");
    // Wait for the scan so that M0 has a device.
    while client.devices().map(|d| d.iter().all(|d| d.slot != Slot::M0)).unwrap_or(true) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let d = dir.path();
    let _manager = chibio_manager::server::Manager::start(chibio_manager::server::ManagerConfig {
        socket_dir: d.to_path_buf(),
        local: chibio_manager::local::LocalConfig {
            data_root: d.join("data"),
            script_dir: d.join("scripts"),
            system_script_dir: None,
        },
        workers: 1,
    })
    .unwrap();

    // Compact form.
    let id = ok(d, &["fault", "inject", "M0", "sensor", "ir", "fixed", "-40"]);
    assert_eq!(id.trim(), "fault#1");
    // JSON spec, JSON output.
    let id2: FaultId = serde_json::from_str(&ok(
        d,
        &["--json", "fault", "inject", "--json-spec", r#"{"target":{"kind":"slot","slot":"M2"},"fault":{"kind":"jam"}}"#],
    ))
    .unwrap();
    assert_eq!(id2, FaultId(2));

    let list = client.fault_list().unwrap();
    assert_eq!(list.len(), 2);
    assert!(list[0].spec.schedule.is_always());
    assert_eq!(list[1].spec.target, FaultTarget::Slot { slot: Slot::M2 });
    assert_eq!(list[1].spec.fault, FaultKind::Jam);
    let text = ok(d, &["fault", "list"]);
    assert!(text.contains("fault#1") && text.contains("fault#2"), "{text}");
    let json: serde_json::Value = serde_json::from_str(&ok(d, &["--json", "fault", "list"])).unwrap();
    assert_eq!(json.as_array().unwrap().len(), 2);

    // Ground truth.
    let snap: serde_json::Value = serde_json::from_str(&ok(d, &["--json", "sim", "snapshot", "M0"])).unwrap();
    assert_eq!(snap["slot"], "M0");
    assert!(snap["powered"].as_bool().unwrap());
    assert!(ok(d, &["sim", "snapshot", "M0"]).contains("OD"));

    // Clear one, an unknown one (0), then all.
    assert!(ok(d, &["fault", "clear", "1"]).starts_with("1 "));
    assert!(ok(d, &["fault", "clear", "99"]).starts_with("0 "));
    assert!(ok(d, &["fault", "clear"]).starts_with("1 "));
    assert!(client.fault_list().unwrap().is_empty());

    // Bad input is refused before it reaches the HAL (no fault installed).
    let o = ctl(d, &["fault", "inject", "bus", "unpowered"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("invalid fault"));
    assert!(client.fault_list().unwrap().is_empty());
}
