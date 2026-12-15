//! Transport behaviour: error mapping, deadlines, server death, reconnect,
//! concurrency, panics, socket binding.

mod common;

use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use chibio_api::control::*;
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::safety::HeaterLockReason;
use chibio_api::vars::{VarType, Value};
use chibio_rpc::client::{AsyncReactorClient, AsyncSupervisorClient, ClientOptions, HalClient};
use chibio_rpc::deadlines;
use common::*;

fn all_hal_errors() -> Vec<HalError> {
    vec![
        HalError::Absent { device_id: m0() },
        HalError::Faulted { device_id: m2(), reason: faults().remove(0) },
        HalError::LeaseConflict { resource: Resource::Pump(PumpId::P1), holder: "m0/x".into() },
        HalError::LeaseExpired { lease: LeaseId(3) },
        HalError::NotLeased { lease: LeaseId(4), resource: Resource::Output(Output::Led(Led::C)) },
        HalError::InvalidArgument { message: "level NaN".into() },
        HalError::HeaterLocked { reason: HeaterLockReason::OverTemperature { ir_c: 36.5, cutoff_c: 36.0 } },
        HalError::Bus { message: "EIO".into() },
        HalError::Unavailable { message: "domain-level unavailable".into() },
        HalError::Timeout { message: "domain-level timeout".into() },
        HalError::Internal { message: "bug".into() },
    ]
}

fn all_control_errors() -> Vec<ControlError> {
    let mut v = vec![
        ControlError::NotFound { what: "script x".into() },
        ControlError::InvalidArgument { message: "bad".into() },
        ControlError::UnknownVariable { name: "a.b".into() },
        ControlError::ReadOnly { name: "hw.temp.ir".into(), reason: "sensor".into() },
        ControlError::ResourceBusy { resource: "heater".into(), owner: "script:thermostat".into() },
        ControlError::OutOfRange { name: "thermostat.target".into(), value: 99.5, min: Some(0.0), max: None, unit: Some("C".into()) },
        ControlError::TypeMismatch { name: "x.y".into(), expected: VarType::Float, got: VarType::String },
        ControlError::InvalidState { message: "running".into() },
        ControlError::NoExperiment,
        ControlError::ExperimentActive { folder: "f".into() },
        ControlError::ClockUnconfirmed,
        ControlError::Script { script: "s".into(), message: "boom".into() },
        ControlError::Unavailable { message: "u".into() },
        ControlError::Timeout { message: "t".into() },
        ControlError::Io { message: "disk".into() },
        ControlError::Internal { message: "i".into() },
    ];
    v.extend(all_hal_errors().into_iter().map(|error| ControlError::Hal { error }));
    v
}

#[test]
fn domain_errors_are_preserved_exactly() {
    let h = Harness::new();
    let (hal, rc, sup) = (FakeHal::new(), FakeReactorControl::new(), FakeSupervisor::new());
    let _s1 = h.start_hal(&hal);
    let _s2 = h.start_reactor(&rc);
    let _s3 = h.start_supervisor(&sup);
    let hc = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let rcl = AsyncReactorClient::new(h.reactor_path());
    let sc = AsyncSupervisorClient::new(h.control_path());

    for e in all_hal_errors() {
        hal.beh.set_error(Some(e.clone()));
        assert_eq!(hc.reactor(&m0()).info().unwrap_err(), e);
        assert_eq!(hc.devices().unwrap_err(), e);
        assert_eq!(hc.all_off(&m0()).unwrap_err(), e);
    }
    for e in all_control_errors() {
        rc.beh.set_error(Some(e.clone()));
        sup.beh.set_error(Some(e.clone()));
        assert_eq!(h.rt.handle().block_on(rcl.ping()).unwrap_err(), e);
        assert_eq!(h.rt.handle().block_on(rcl.deactivate_all()).unwrap_err(), e);
        assert_eq!(h.rt.handle().block_on(sc.time_status()).unwrap_err(), e);
        assert_eq!(h.rt.handle().block_on(sc.end_experiment()).unwrap_err(), e);
    }
    // the connection is still healthy afterwards
    hal.beh.set_error(None);
    assert_eq!(hc.reactor(&m0()).info().unwrap(), full_info(&m0()));
}

#[test]
fn default_deadlines_and_overrides() {
    let mut o = ClientOptions::default();
    assert_eq!(o.deadline_for("info", deadlines::DEFAULT), Duration::from_secs(30));
    assert_eq!(o.deadline_for("scan", deadlines::SCAN), Duration::from_secs(60));
    o.deadline = Some(Duration::from_secs(9));
    assert_eq!(o.deadline_for("info", deadlines::DEFAULT), Duration::from_secs(9));
    o.method_deadlines.insert("info".into(), Duration::from_millis(5));
    assert_eq!(o.deadline_for("info", deadlines::DEFAULT), Duration::from_millis(5));
    assert_eq!(o.deadline_for("devices", deadlines::DEFAULT), Duration::from_secs(9));
}

#[test]
fn deadline_expiry_is_timeout_and_actuator_work_completes() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let fast = client.with_deadline(Duration::from_millis(150));
    hal.beh.set_delay(Duration::from_secs(3));

    // a read
    let t = Instant::now();
    let err = fast.reactor(&m0()).info().unwrap_err();
    assert!(matches!(err, HalError::Timeout { .. }), "{err:?}");
    assert!(t.elapsed() < Duration::from_millis(2500), "{:?}", t.elapsed());

    // an actuator call: the client times out, the HAL operation still completes
    let t = Instant::now();
    let err = fast.reactor(&m0()).set_outputs(LeaseId(1), &[OutputLevel::new(Output::Stir, 0.5)], None).unwrap_err();
    assert!(matches!(err, HalError::Timeout { .. }), "{err:?}");
    assert!(t.elapsed() < Duration::from_millis(2500));
    let start = Instant::now();
    while hal.beh.finished.load(Ordering::SeqCst) < 2 && start.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hal.beh.finished.load(Ordering::SeqCst), 2, "work was abandoned");

    // the same connection is usable afterwards
    hal.beh.set_delay(Duration::ZERO);
    assert!(client.reactor(&m0()).info().is_ok());
}

#[test]
fn per_method_override() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let mut opts = ClientOptions::default();
    opts.method_deadlines.insert("health".into(), Duration::from_millis(100));
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle()).with_options(opts);
    hal.beh.set_delay(Duration::from_millis(400));
    assert!(matches!(client.health(None).unwrap_err(), HalError::Timeout { .. }));
    // other methods keep their default (2 s)
    assert!(client.devices().is_ok());
}

#[test]
fn nothing_listening_is_unavailable() {
    let h = Harness::new();
    let t = Instant::now();
    let hc = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let e = hc.health(None).unwrap_err();
    assert!(matches!(e, HalError::Unavailable { .. }), "{e:?}");
    let rcl = AsyncReactorClient::new(h.reactor_path());
    assert!(matches!(h.rt.handle().block_on(rcl.ping()).unwrap_err(), ControlError::Unavailable { .. }));
    // a stale socket file (nobody accepting) as well
    let stale = sock_stale(&h.control_path());
    let sc = AsyncSupervisorClient::new(stale);
    assert!(matches!(h.rt.handle().block_on(sc.time_status()).unwrap_err(), ControlError::Unavailable { .. }));
    assert!(t.elapsed() < Duration::from_secs(5));
}

/// Leaves a socket file with no listener behind.
fn sock_stale(path: &std::path::Path) -> std::path::PathBuf {
    drop(std::os::unix::net::UnixListener::bind(path).unwrap());
    assert!(path.exists());
    path.to_path_buf()
}

#[test]
fn server_dies_mid_call() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    assert!(client.health(None).is_ok());
    hal.beh.set_delay(Duration::from_secs(5));

    let c2 = client.clone();
    let t = Instant::now();
    let caller = std::thread::spawn(move || c2.reactor(&m0()).read_temperatures());
    while hal.beh.entered.load(Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    srv.shutdown();
    let err = caller.join().unwrap().unwrap_err();
    assert!(matches!(err, HalError::Unavailable { .. }), "{err:?}");
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    assert!(!h.hal_path().exists(), "socket file should be removed on shutdown");
}

#[test]
fn reconnects_after_server_restart_without_retrying() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    assert!(client.health(None).is_ok());

    // 1. server gone: Unavailable
    srv.shutdown();
    assert!(matches!(client.health(None).unwrap_err(), HalError::Unavailable { .. }));
    // 2. restarted (a new instance): the next call reconnects transparently
    let hal2 = FakeHal::new();
    let srv2 = h.start_hal(&hal2);
    assert!(client.health(None).is_ok());
    assert_eq!(hal2.beh.calls(), vec!["health None"]);

    // 3. restart while the client is idle: the first call after it succeeds
    srv2.shutdown();
    let hal3 = FakeHal::new();
    let _srv3 = h.start_hal(&hal3);
    std::thread::sleep(Duration::from_millis(100));
    assert!(client.health(None).is_ok());

    // 4. a call interrupted by the restart is NOT repeated on the new server
    hal3.beh.set_delay(Duration::from_millis(500));
    let c2 = client.clone();
    let caller = std::thread::spawn(move || c2.reactor(&m0()).release(LeaseId(1)));
    while hal3.beh.entered.load(Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(5));
    }
    _srv3.shutdown();
    let hal4 = FakeHal::new();
    let _srv4 = h.start_hal(&hal4);
    assert!(matches!(caller.join().unwrap().unwrap_err(), HalError::Unavailable { .. }));
    assert!(hal4.beh.calls().is_empty(), "the interrupted call must not be retried: {:?}", hal4.beh.calls());
}

#[test]
fn reactor_and_supervisor_clients_reconnect_too() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let srv = h.start_reactor(&rc);
    let client = AsyncReactorClient::new(h.reactor_path());
    assert!(h.rt.handle().block_on(client.ping()).is_ok());
    srv.shutdown();
    assert!(matches!(h.rt.handle().block_on(client.ping()).unwrap_err(), ControlError::Unavailable { .. }));
    let _srv = h.start_reactor(&FakeReactorControl::new());
    assert!(h.rt.handle().block_on(client.ping()).is_ok());

    let sup = FakeSupervisor::new();
    let srv = h.start_supervisor(&sup);
    let client = AsyncSupervisorClient::new(h.control_path());
    assert!(h.rt.handle().block_on(client.time_status()).is_ok());
    srv.shutdown();
    assert!(matches!(h.rt.handle().block_on(client.time_status()).unwrap_err(), ControlError::Unavailable { .. }));
    let _srv = h.start_supervisor(&FakeSupervisor::new());
    assert!(h.rt.handle().block_on(client.time_status()).is_ok());
}

#[test]
fn handler_panic_is_reported_and_server_survives() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _srv = h.start_reactor(&rc);
    let client = AsyncReactorClient::new(h.reactor_path());
    assert!(h.rt.handle().block_on(client.ping()).is_ok());
    rc.beh.panic.store(true, Ordering::SeqCst);
    // The command queue answers a panicked handler with `refused: dropped`.
    match h.rt.handle().block_on(client.status()).unwrap_err() {
        ControlError::Unavailable { message } => assert!(message.contains("Dropped"), "{message}"),
        e => panic!("{e:?}"),
    }
    assert!(h.rt.handle().block_on(client.ping()).is_ok());

    let hal = FakeHal::new();
    let _s = h.start_hal(&hal);
    let hc = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    hal.beh.panic.store(true, Ordering::SeqCst);
    assert!(matches!(hc.scan().unwrap_err(), HalError::Internal { .. }));
    assert!(hc.scan().is_ok());
}

/// Many calls in flight on one multiplexed connection, from concurrent
/// tasks: each gets its own answer.
#[test]
fn many_calls_in_flight_on_one_reactor_connection() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _srv = h.start_reactor(&rc);
    let client = AsyncReactorClient::new(h.reactor_path());
    h.rt.handle().block_on(async {
        let mut tasks = Vec::new();
        for i in 0..50i64 {
            let c = client.clone();
            tasks.push(tokio::spawn(async move { c.set_variable(vn("a.b"), Value::Int(i)).await }));
        }
        for (i, t) in tasks.into_iter().enumerate() {
            assert_eq!(t.await.unwrap().unwrap(), Value::Int(i as i64));
        }
    });
}

#[test]
fn concurrent_clients_and_shared_client() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let shared = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let n = 12;
    let barrier = Arc::new(Barrier::new(n));
    let mut threads = vec![];
    for i in 0..n {
        let (path, rt, shared, barrier) = (h.hal_path(), h.rt.handle(), shared.clone(), barrier.clone());
        threads.push(std::thread::spawn(move || {
            // half of the threads share one connection, half have their own
            let c = if i % 2 == 0 { shared } else { HalClient::with_runtime(path, rt) };
            let id = dev(format!("dev-{i}"));
            barrier.wait();
            for _ in 0..40 {
                let info = c.reactor(&id).info().unwrap();
                assert_eq!(info.device_id, id, "responses must not be mixed up");
                assert_eq!(c.devices().unwrap().len(), device_summaries().len());
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(hal.beh.entered.load(Ordering::SeqCst), n * 80);
}

#[test]
fn calls_are_served_in_parallel() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    assert!(client.health(None).is_ok());
    hal.beh.set_delay(Duration::from_millis(200));
    let t = Instant::now();
    let threads: Vec<_> = (0..16)
        .map(|_| {
            let c = client.clone();
            std::thread::spawn(move || c.health(None).unwrap())
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    // 16 x 200 ms in parallel, not in sequence
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
}

#[test]
fn requests_beyond_the_in_flight_limit_are_rejected_as_busy() {
    // tarpc rejects (does not queue) requests above the per-connection limit
    // of 32; the client reports `Unavailable` and the request never ran.
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    assert!(client.health(None).is_ok());
    hal.beh.set_delay(Duration::from_millis(300));
    let before = hal.beh.entered.load(Ordering::SeqCst);
    let threads: Vec<_> = (0..70)
        .map(|_| {
            let c = client.with_deadline(Duration::from_secs(10));
            std::thread::spawn(move || c.health(None))
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let ok = results.iter().filter(|r| r.is_ok()).count();
    assert!(ok >= 32, "ok = {ok}");
    for e in results.iter().filter_map(|r| r.as_ref().err()) {
        assert!(matches!(e, HalError::Unavailable { message } if message.contains("busy")), "{e:?}");
    }
    assert_eq!(hal.beh.entered.load(Ordering::SeqCst) - before, ok);
    // and the connection is fine afterwards
    hal.beh.set_delay(Duration::ZERO);
    assert!(client.health(None).is_ok());
}

/// The blocking facades work from any thread: inside a current-thread
/// `block_on`, on a worker of the very runtime the facade uses (which a
/// naive implementation would deadlock if all workers did it), and on that
/// runtime's blocking pool (where RPC handlers run).
#[test]
fn blocking_facade_works_inside_tokio_contexts() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());

    let ct = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let c = client.clone();
    assert!(ct.block_on(async move { c.health(None) }).is_ok());

    // On the facade's own runtime: occupy every worker with blocking calls.
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let c = client.clone();
        tasks.push(h.rt.handle().spawn(async move { c.health(None).map(|_| ()) }));
    }
    for t in tasks {
        assert!(h.rt.handle().block_on(t).unwrap().is_ok());
    }

    let c = client.clone();
    let r = h.rt.handle().block_on(async move { tokio::task::spawn_blocking(move || c.health(None)).await.unwrap() });
    assert!(r.is_ok());

    // And still from a plain thread afterwards (same connection).
    assert!(client.health(None).is_ok());
}

#[test]
fn value_variants_keep_their_type() {
    // Value is serialised untagged: make sure 3.0 stays a float and 3 an int
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _srv = h.start_reactor(&rc);
    let client = AsyncReactorClient::new(h.reactor_path());
    assert_eq!(h.rt.handle().block_on(client.set_variable(vn("a.b"), Value::Float(3.0))).unwrap(), Value::Float(3.0));
    assert_eq!(h.rt.handle().block_on(client.set_variable(vn("a.b"), Value::Int(3))).unwrap(), Value::Int(3));
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

#[test]
fn bind_creates_directory_and_restricts_permissions() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("sub/dir/hal.sock");
    let _l = chibio_rpc::sock::bind(&path).unwrap();
    let dir_mode = std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777;
    let sock_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);
}

#[test]
fn bind_removes_stale_socket_but_refuses_live_one_and_regular_files() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("x.sock");
    // stale: a socket file without a listener
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let live = chibio_rpc::sock::bind(&path).expect("stale socket should be replaced");
    // live: second instance is refused
    let err = chibio_rpc::sock::bind(&path).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
    drop(live);
    // regular file: never removed
    let file = tmp.path().join("regular");
    std::fs::write(&file, b"data").unwrap();
    let err = chibio_rpc::sock::bind(&file).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&file).unwrap(), b"data");
}

#[test]
fn socket_dir_resolution() {
    use std::path::Path;
    assert_eq!(chibio_rpc::socket_dir(Some(Path::new("/x"))), Path::new("/x"));
    // (the environment variable is not touched here: tests run in parallel)
    let d = chibio_rpc::socket_dir(None);
    assert!(d == Path::new(chibio_rpc::DEV_SOCKET_DIR) || std::env::var_os(chibio_rpc::SOCKET_DIR_ENV).is_some());
}

// ---------------------------------------------------------------------------
// Requests that nobody waits for any more
// ---------------------------------------------------------------------------

/// A HAL server on a runtime whose blocking pool has a single thread, so a
/// request can be made to queue behind another.
fn start_hal_one_blocking_thread(h: &Harness, hal: &FakeHal) -> (tokio::runtime::Runtime, chibio_rpc::server::ServerHandle) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let l = chibio_rpc::sock::bind(&h.hal_path()).unwrap();
    let srv = chibio_rpc::server::serve_hal(rt.handle(), l, Arc::new(hal.clone()), Arc::new(hal.clone())).unwrap();
    (rt, srv)
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

#[test]
fn mutating_request_queued_past_its_deadline_never_runs() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let (rt, srv) = start_hal_one_blocking_thread(&h, &hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    // Occupies the only blocking thread for a while.
    hal.beh.set_delay(Duration::from_millis(800));
    let c2 = client.clone();
    let busy = std::thread::spawn(move || c2.reactor(&m0()).info());
    assert!(wait_for(Duration::from_secs(3), || hal.beh.entered.load(Ordering::SeqCst) == 1));
    hal.beh.set_delay(Duration::ZERO);

    // Queued behind it, with a deadline that passes long before it can start.
    let fast = client.with_deadline(Duration::from_millis(200));
    let err = fast.reactor(&m0()).run_pump(LeaseId(1), PumpId::P1, Direction::Forward, Duration::from_secs(1), None).unwrap_err();
    assert!(matches!(err, HalError::Timeout { .. }), "{err:?}");
    assert!(busy.join().unwrap().is_ok());
    // The queued closure got its turn; it must not have run the pump.
    assert!(wait_for(Duration::from_secs(3), || hal.beh.finished.load(Ordering::SeqCst) >= 1));
    std::thread::sleep(Duration::from_millis(300));
    let calls = hal.beh.calls();
    assert!(!calls.iter().any(|c| c.starts_with("run_pump")), "a stale pump request ran: {calls:?}");
    // The connection and the server still work.
    assert!(client.reactor(&m0()).info().is_ok());
    srv.shutdown();
    drop(rt);
}

#[test]
fn safety_requests_do_not_wait_for_the_blocking_pool() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let (rt, srv) = start_hal_one_blocking_thread(&h, &hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    hal.beh.set_delay(Duration::from_millis(1500));
    let c2 = client.clone();
    let busy = std::thread::spawn(move || c2.reactor(&m0()).info());
    assert!(wait_for(Duration::from_secs(3), || hal.beh.entered.load(Ordering::SeqCst) == 1));

    // The pool is exhausted; an all-off and a pump stop must still start.
    let c3 = client.with_deadline(Duration::from_secs(5));
    let a = std::thread::spawn(move || c3.all_off(&m0()));
    let c4 = client.with_deadline(Duration::from_secs(5));
    let b = std::thread::spawn(move || c4.reactor(&m0()).stop_pumps(LeaseId(1)));
    assert!(
        wait_for(Duration::from_millis(1000), || hal.beh.entered.load(Ordering::SeqCst) == 3),
        "safety requests are stuck behind the blocking pool: {:?}",
        hal.beh.calls()
    );
    assert_eq!(hal.beh.finished.load(Ordering::SeqCst), 0, "the pool thread should still be busy");
    hal.beh.set_delay(Duration::ZERO);
    assert!(a.join().unwrap().is_ok());
    assert!(b.join().unwrap().is_ok());
    assert!(busy.join().unwrap().is_ok());
    srv.shutdown();
    drop(rt);
}

#[test]
fn off_writes_queued_past_their_deadline_still_run() {
    // Heater off (`set_outputs` with all levels 0) and a
    // pump stop (`run_pump` with duration 0) are safety operations.
    let h = Harness::new();
    let hal = FakeHal::new();
    let (rt, srv) = start_hal_one_blocking_thread(&h, &hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    hal.beh.set_delay(Duration::from_millis(800));
    let c2 = client.clone();
    let busy = std::thread::spawn(move || c2.reactor(&m0()).info());
    assert!(wait_for(Duration::from_secs(3), || hal.beh.entered.load(Ordering::SeqCst) == 1));
    hal.beh.set_delay(Duration::ZERO);

    let fast = client.with_deadline(Duration::from_millis(200));
    let off = [OutputLevel { output: chibio_api::ids::Output::Heat, level: 0.0 }];
    let _ = fast.reactor(&m0()).set_outputs(LeaseId(1), &off, None);
    let _ = fast.reactor(&m0()).run_pump(LeaseId(1), PumpId::P1, Direction::Forward, Duration::ZERO, None);
    assert!(busy.join().unwrap().is_ok());
    assert!(
        wait_for(Duration::from_secs(3), || {
            let calls = hal.beh.calls();
            calls.iter().any(|c| c.starts_with("set_outputs")) && calls.iter().any(|c| c.starts_with("run_pump"))
        }),
        "an off-write was dropped: {:?}",
        hal.beh.calls()
    );
    srv.shutdown();
    drop(rt);
}
