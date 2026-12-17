//! The manager's own behaviour: its script calls, the presence record and
//! `ping`, the in-flight limit and the
//! urgent lane, and a request that expires while the manager is stopped.

mod common;

use std::path::Path;
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::ids::*;
use chibio_api::stream::PlainValue;
use chibio_api::vars::Value;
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

/// Whether every thread of `pid` is stopped (state `T` in its stat).
fn all_threads_stopped(pid: i32) -> bool {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else { return false };
    tasks.flatten().all(|t| {
        let stat = std::fs::read_to_string(t.path().join("stat")).unwrap_or_default();
        // The state follows the command name, which is in parentheses.
        stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()) == Some("T")
    })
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

    // An experiment in place, current (as the lifecycle makes one).
    let lib = chibio_script::library::ScriptLibrary::new(h.data.path().join("scripts"));
    let store = chibio_control::storage::ExperimentStore::new(
        chibio_control::storage::Layout::new(h.data.path()),
        chibio_control::storage::Io::new(),
        chibio_clock::SystemClock::shared(),
    );
    let file = store
        .create_experiment(
            &chibio_control::storage::NewExperiment::named(
                "manager test",
                chibio_api::EpochMs(1_796_743_800_000),
                chibio_api::time::ClockTrust::Synced,
            ),
            lib.roots(),
            &|root, path| lib.describe(root, path),
        )
        .unwrap();
    store.set_current(&file.folder, chibio_api::EpochMs(1_796_743_800_000)).unwrap();
    let path = chibio_control::storage::Layout::new(h.data.path()).experiment_dir(&file.folder);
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
    // One connection, as the supervisor sends them: notices on separate
    // connections are not ordered against each other.
    for (d, p) in [(m0(), Presence::Present), (m2(), Presence::Present), (m2(), Presence::Gone)] {
        c.reactor_presence(PresenceNotice { device: d, presence: p }).unwrap();
    }
    wait_for("the notices", Duration::from_secs(5), || {
        let s = m.presence().snapshot();
        s.get(&m0()) == Some(&Presence::Present) && s.get(&m2()) == Some(&Presence::Gone)
    });
    let s = m.presence().snapshot();
    assert_eq!(s[&m0()], Presence::Present);
    assert_eq!(s[&m2()], Presence::Gone);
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
            std::thread::spawn(move || c.set_value(m0(), "var/x".into(), PlainValue::Int(1)))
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

    // An ordinary `mutate` call that cannot get a slot before its deadline
    // times out, and is never sent.
    let short = client.with_deadline(Duration::from_millis(300));
    let r = short.manual_set(m0(), ManualSession::new("expired").unwrap(), vn("hw.heater.duty"), Value::Float(0.2));
    assert!(matches!(r, Err(ControlError::Timeout { .. })), "{r:?}");

    for c in calls {
        c.join().unwrap().unwrap();
    }
    assert_eq!(m.forwarder().in_flight(&target), 0);
    assert!(!rc.beh.calls().iter().any(|c| c.starts_with("manual_set")), "the expired call never reached the reactor");
}

/// The manager stopped (`SIGSTOP`) with a `manual_set` in its socket: the
/// request expires there and never reaches the reactor once the manager
/// runs again. Switch-offs and `always` calls are forwarded late instead.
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
    // `kill` returns before the process stops: the group stop happens when
    // the woken thread next runs, and until then the other threads keep
    // serving (under load they forwarded the request below).
    wait_for("the manager stopped", Duration::from_secs(10), || all_threads_stopped(pid));
    let sess = ManualSession::new("s").unwrap();
    let c = client.with_deadline(Duration::from_millis(500));
    let s2 = sess.clone();
    let call = std::thread::spawn(move || c.manual_set(m0(), s2, vn("hw.heater.duty"), Value::Float(0.2)));
    std::thread::sleep(Duration::from_millis(1500));
    unsafe { libc::kill(pid, libc::SIGCONT) };
    let r = call.join().unwrap();
    assert!(matches!(r, Err(ControlError::Timeout { .. })), "{r:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!rc.beh.calls().iter().any(|c| c.starts_with("manual_set")), "{:?}", rc.beh.calls());

    // The manager serves again.
    assert_eq!(client.manual_set(m0(), sess.clone(), vn("hw.heater.duty"), Value::Float(0.3)).unwrap(), Value::Float(0.3));

    // A switch-off (`release_manual`, urgent lane) and an `always` call
    // (`set_value`, ordinary lane) that expire in the stopped manager are
    // forwarded all the same once it runs again: they are never dropped.
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    wait_for("the manager stopped", Duration::from_secs(10), || all_threads_stopped(pid));
    let late: Vec<_> = [0, 1]
        .into_iter()
        .map(|i| {
            let c = client.with_deadline(Duration::from_millis(300));
            let s = sess.clone();
            std::thread::spawn(move || {
                if i == 0 {
                    c.release_manual(m0(), s, "heater".into()).map(|_| ())
                } else {
                    c.set_value(m0(), "var/late".into(), PlainValue::Int(1)).map(|_| ())
                }
            })
        })
        .collect();
    // Past the callers' own give-up time (deadline + tarpc's grace): they
    // have cancelled their requests by now.
    std::thread::sleep(Duration::from_millis(1500));
    unsafe { libc::kill(pid, libc::SIGCONT) };
    for t in late {
        let r = t.join().unwrap();
        assert!(matches!(r, Err(ControlError::Timeout { .. })), "the caller gave up: {r:?}");
    }
    wait_for("the late calls at the reactor", Duration::from_secs(5), || {
        let calls = rc.beh.calls();
        calls.iter().any(|c| c == "release_manual s heater") && calls.iter().any(|c| c.contains("var/late"))
    });
    unsafe { libc::kill(pid, libc::SIGTERM) };
    let status = child.0.wait().unwrap();
    assert!(status.success(), "{status:?}");
}
