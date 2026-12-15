//! The manager's own behaviour: its script calls, the presence record and
//! `ping`, the interim `reactors` / `health`, the in-flight limit and the
//! urgent lane, and a request that expires while the manager is stopped.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::hal::DeviceState;
use chibio_api::ids::*;
use chibio_api::vars::Value;
use chibio_api::Slot;
use chibio_cq::services::manager as manager_wire;
use chibio_manager::forward::{MAX_IN_FLIGHT_PER_TARGET, Target};
use common::*;

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(t0.elapsed() < timeout, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// The repository's standard scripts as the harness's library.
fn std_library(h: &Harness) {
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std");
    copy_dir(&repo, &h.data.path().join("scripts/std"));
}

#[test]
fn script_calls_against_the_library_and_an_experiment() {
    let h = Harness::new();
    std_library(&h);
    let sup = FakeSupervisor::new();
    let _s = h.start_supervisor(&sup);
    let _m = h.start_manager();
    let c = h.control();

    let sys = c.sysconfig().unwrap();
    assert_eq!(sys.data_root, h.data.path().display().to_string());
    assert_eq!(sys.library_root, h.data.path().join("scripts").display().to_string());
    assert_eq!(sys.library.first().map(|e| e.path.as_str()), Some("std/thermostat.rhai"));

    let scripts = c.scripts().unwrap();
    assert_eq!(scripts.len(), sys.library.len());
    let thermostat = scripts.iter().find(|s| s.path == "std/thermostat.rhai").unwrap();
    assert_eq!(thermostat.name, "thermostat");
    assert!(thermostat.info.error.is_none(), "{:?}", thermostat.info.error);

    // Against the library.
    let ok = c.validate_config(None, RunConfig::standard()).unwrap();
    assert!(ok.errors.is_empty(), "{:?}", ok.errors);
    let none = c.validate_config(None, RunConfig { scripts: vec![] }).unwrap();
    assert!(!none.errors.is_empty());
    let od_alone = RunConfig {
        scripts: RunConfig::standard().scripts.into_iter().filter(|s| s.name == "turbidostat").collect(),
    };
    assert!(!c.validate_config(None, od_alone).unwrap().errors.is_empty(), "turbidostat needs od");

    // An experiment, created as the supervisor creates one.
    let lib = chibio_script::library::ScriptLibrary::new(h.data.path().join("scripts"));
    let store = chibio_control::storage::ExperimentStore::new(
        chibio_control::storage::Layout::new(h.data.path()),
        chibio_control::storage::Io::new(),
        chibio_clock::SystemClock::shared(),
    );
    let file = store
        .create_experiment(
            "manager test",
            chibio_api::EpochMs(1_796_743_800_000),
            chibio_api::time::ClockTrust::Synced,
            BTreeMap::new(),
            lib.roots(),
            &|root, path| lib.describe(root, path),
        )
        .unwrap();
    let path = chibio_control::storage::Layout::new(h.data.path()).experiment_dir(&file.folder);
    *sup.exp.lock().unwrap() = Some(ExperimentInfo {
        db_path: store.db_path(&file.folder).display().to_string(),
        path: path.display().to_string(),
        current: true,
        file: file.clone(),
    });

    let cfg = c.experiment_config(None).unwrap();
    assert_eq!(cfg.folder, path.display().to_string());
    assert_eq!(cfg.scripts_dir, path.join("scripts").display().to_string());
    assert_eq!(cfg.scripts.len(), sys.library.len());
    assert_eq!(c.experiment_config(Some(file.folder.clone())).unwrap(), cfg);
    assert!(matches!(c.experiment_config(Some("nope".into())), Err(ControlError::NotFound { .. })));

    let files = c.experiment_scripts(None, false).unwrap();
    assert_eq!(files.len(), cfg.scripts.len());
    assert!(files.iter().all(|f| f.source.is_none() && f.info.error.is_none()));
    let with = c.experiment_scripts(Some(file.folder.clone()), true).unwrap();
    let t = with.iter().find(|f| f.path == "std/thermostat.rhai").unwrap();
    assert_eq!(t.source.as_deref(), Some(std::fs::read_to_string(path.join("scripts/std/thermostat.rhai")).unwrap().as_str()));

    let ok = c.validate_config(Some(file.folder.clone()), RunConfig::standard()).unwrap();
    assert!(ok.errors.is_empty(), "{:?}", ok.errors);
    // An altered copy: refused, and shown with the warning line.
    std::fs::write(path.join("scripts/std/zigzag.rhai"), "// changed\n").unwrap();
    let bad = c.validate_config(Some(file.folder.clone()), RunConfig::standard()).unwrap();
    assert!(bad.errors.iter().any(|e| e.message.contains("not the file copied")), "{:?}", bad.errors);
    let z = c.experiment_scripts(None, true).unwrap().into_iter().find(|f| f.path == "std/zigzag.rhai").unwrap();
    assert!(z.source.unwrap().starts_with("// WARNING: SHA-256"));
}

#[test]
fn presence_notices_and_ping() {
    let h = Harness::new();
    let m = h.start_manager();
    let c = manager_wire::Client::new(manager_wire::socket_path(h.dir.path()), "test");
    let p = c.ping(None).unwrap();
    assert_eq!(p.pid, std::process::id());
    assert_eq!(p.device_id, None);
    h.notify(&m0(), Presence::Present);
    h.notify(&m2(), Presence::Present);
    h.notify(&m2(), Presence::Gone);
    wait_for("the notices", Duration::from_secs(5), || m.presence().snapshot().len() == 2);
    let s = m.presence().snapshot();
    assert_eq!(s[&m0()], Presence::Present);
    assert_eq!(s[&m2()], Presence::Gone);
}

#[test]
fn interim_reactors_and_health() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let rc = FakeReactorControl::new();
    let sup = FakeSupervisor::new();
    let _a = h.start_hal(&hal);
    let _b = h.start_reactor(&rc);
    let _c = h.start_supervisor(&sup);
    let m = h.start_manager();
    let gone = dev("gone-1");
    h.notify(&m0(), Presence::Present);
    h.notify(&gone, Presence::Gone);
    wait_for("the notices", Duration::from_secs(5), || m.presence().snapshot().len() == 2);

    let list = h.control().reactors().unwrap();
    let by: BTreeMap<_, _> = list.iter().map(|e| (e.device_id.clone(), e)).collect();
    assert_eq!(by.len(), 4, "{list:?}");
    let e = by[&m0()];
    assert_eq!(e.process, ProcessState::Running { pid: ping_info().pid });
    assert_eq!((e.slot, e.hal_state, e.name.as_deref()), (Some(Slot::M0), DeviceState::Ready, Some("Reactor 1")));
    assert_eq!(e.socket, chibio_cq::services::reactor::ext_socket_path(h.dir.path(), &m0()).display().to_string());
    assert_eq!(by[&m2()].process, ProcessState::Stopped);
    assert_eq!(by[&m2()].hal_state, DeviceState::Faulted);
    assert_eq!((by[&gone].process.clone(), by[&gone].slot), (ProcessState::Stopped, None));

    let health = h.control().health().unwrap();
    assert_eq!(health.hal_info, Some(hal_info()));
    // (The fake's health always has a next page: every page is fetched.)
    let hh = health.hal.unwrap();
    assert_eq!((hh.bus, hh.slots.len()), (hal_health().bus, hal_health().slots.len() * (Slot::ALL.len() + 1)));
    assert_eq!(health.hal_process, ProcessState::Running { pid: 0 });
    assert_eq!(health.time, time_status());
    assert_eq!(health.experiment, Some(experiment_info(true)));
    assert_eq!(health.reactors.len(), 4);

    // The HAL down: the summary says so, the rest still answers.
    drop(_a);
    let health = h.control().health().unwrap();
    assert_eq!((health.hal_info, health.hal_process), (None, ProcessState::Stopped));
}

#[test]
fn in_flight_limit_and_the_urgent_lane() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _r = h.start_reactor(&rc);
    let m = h.start_manager();
    let client = h.reactors();
    assert_eq!(client.ping(m0()).unwrap(), ping_info());
    rc.beh.set_delay(Duration::from_millis(100));

    // 40 ordinary calls (a lane of the reactor: one at a time, 100 ms
    // each), on 4 connections (at most 32 in flight on one).
    let conns: Vec<_> = (0..4).map(|_| h.reactors()).collect();
    let calls: Vec<_> = (0..40)
        .map(|i| {
            let c = conns[i % 4].clone();
            std::thread::spawn(move || c.status(m0()))
        })
        .collect();
    let target = Target::Reactor(m0());
    wait_for("30 in flight", Duration::from_secs(5), || m.forwarder().in_flight(&target) == MAX_IN_FLIGHT_PER_TARGET);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(m.forwarder().in_flight(&target), MAX_IN_FLIGHT_PER_TARGET, "never more than the limit");

    // A session renewal takes the urgent lane: it does not wait for the 40.
    let t = Instant::now();
    assert_eq!(client.manual_keepalive(m0(), ManualSession::new("s").unwrap()).unwrap(), vec!["heater".to_string()]);
    assert!(t.elapsed() < Duration::from_secs(1), "urgent call took {:?}", t.elapsed());

    // An ordinary call that cannot get a slot before its deadline times out.
    let short = client.with_deadline(Duration::from_millis(300));
    let r = short.variables(m0());
    assert!(matches!(r, Err(ControlError::Timeout { .. })), "{r:?}");

    for c in calls {
        c.join().unwrap().unwrap();
    }
    assert_eq!(m.forwarder().in_flight(&target), 0);
    assert!(!rc.beh.calls().contains(&"variables".to_string()), "the expired call never reached the reactor");
}

/// The manager stopped (`SIGSTOP`) with a `manual_set` in its socket: the
/// request expires there and never reaches the reactor once the manager
/// runs again.
#[test]
fn a_request_expires_in_a_stopped_manager() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _r = h.start_reactor(&rc);
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-manager"))
        .arg("--socket-dir")
        .arg(h.dir.path())
        .arg("--data-root")
        .arg(h.data.path())
        .args(["--log-level", "warn"])
        .spawn()
        .unwrap();
    let pid = child.id() as i32;
    // Killed and reaped if the test fails half-way.
    struct Reap(std::process::Child);
    impl Drop for Reap {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = Reap(child);
    let client = h.reactors();
    wait_for("the manager", Duration::from_secs(10), || client.ping(m0()).is_ok());

    // SAFETY: signals to the child we started.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let sess = ManualSession::new("s").unwrap();
    let c = client.with_deadline(Duration::from_millis(500));
    let s2 = sess.clone();
    let call = std::thread::spawn(move || c.manual_set(m0(), s2, vn("hw.heater.duty"), Value::Float(0.2)));
    std::thread::sleep(Duration::from_millis(1500));
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert!(matches!(call.join().unwrap(), Err(ControlError::Timeout { .. })));
    std::thread::sleep(Duration::from_millis(500));
    assert!(!rc.beh.calls().iter().any(|c| c.starts_with("manual_set")), "{:?}", rc.beh.calls());

    // The manager serves again.
    assert_eq!(client.manual_set(m0(), sess, vn("hw.heater.duty"), Value::Float(0.3)).unwrap(), Value::Float(0.3));
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let status = child.0.wait().unwrap();
    assert!(status.success(), "{status:?}");
}
