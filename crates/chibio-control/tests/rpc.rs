//! The reactor process wiring over real RPC, in real time: a simulated HAL
//! (`HalCore<SimBackend>`, watchdog off) served on the command queue
//! (`chibio_hal::ops::HalServer`), the reactor using it through the
//! command queue's `HalClient`, the reactor's table served on the command
//! queue through `Served` (`reactor::serve`) and called with the cq
//! `ReactorClient` on the external socket, and the datalogger
//! served on the command queue (`chibio-datalogger`) with the reactor's
//! threads streaming to it — as `chibio-reactor` does it. Includes calls
//! that reach the HAL from a lane's thread (measurements), and the data:
//! state, events and history in the database after `flush` and after a
//! clean shutdown.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::control::{
    ExperimentRef, JoinRequest, LifecyclePhase, MeasureRequest, MeasureResult, ReactorControl, RunRequest,
    ScriptRow,
};
use chibio_api::data::RecordBody;
use chibio_api::hal::{Controller, HalConfig, WatchdogConfig};
use chibio_api::ids::Slot;
use chibio_api::time::ClockTrust;
use chibio_api::vars::{Value, VarName};
use chibio_clock::{Clock, SystemClock};
use chibio_cq::services::datalogger::{DataloggerClient, ext_socket_path, socket_path};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_api::stream::PlainValue;
use chibio_store_read::DbReader;
use chibio_control::reactor::{Reactor, ReactorConfig};
use chibio_manager::storage::{ExperimentStore, Io, Layout};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_cq::services::hal::{self as hal_wire, HalClient};
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};
use chibio_sim::SimBuilder;

const PROBE: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe.n = state.n; }
"#;

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = Instant::now();
    while !f() {
        assert!(
            t0.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The reactor's wiring of this file's tests (see the module doc).
struct Rig {
    _dir: tempfile::TempDir,
    sock_dir: std::path::PathBuf,
    sim: chibio_sim::SimBackend,
    hal_srv: chibio_cq::Server,
    exps: ExperimentStore,
    e: chibio_api::data::ExperimentFile,
    ds: Arc<Datalogger>,
    ds_srv: chibio_cq::Server,
    c: Arc<Reactor>,
    srv: chibio_cq::Server,
    client: ReactorClient,
    id: chibio_api::ids::DeviceId,
}

/// The wiring, with `files` (`(name, source)`) in the script library.
fn rig(files: &[(&str, &str)]) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let sock_dir = dir.path().join("sock");
    let data_dir = dir.path().join("data");
    // The library the experiment's copy is made from.
    let library = dir.path().join("library");
    std::fs::create_dir(&library).unwrap();
    for (name, src) in files {
        std::fs::write(library.join(name), src).unwrap();
    }
    let clock: Arc<dyn Clock> = SystemClock::shared();
    let sim = SimBuilder::new(clock.clone()).seed(3).first_n(1).build();
    sim.set_temp(Slot::M0, 25.0);
    let cfg = HalConfig {
        watchdog: WatchdogConfig {
            enabled: false,
            ..Default::default()
        },
        ..Default::default()
    };
    let hal = Arc::new(
        HalCore::start(
            Arc::new(sim.clone()),
            clock.clone(),
            cfg,
            HalCoreOptions::default(),
        )
        .unwrap(),
    );
    let id = hal.devices().unwrap()[0].device_id.clone();
    let hal_sock = hal_wire::socket_path(&sock_dir);
    let hal_srv = hal_wire::serve(
        hal_wire::server_builder().listener(&hal_sock),
        Arc::new(chibio_hal::ops::HalServer::new(hal.clone())),
    )
    .unwrap();

    let exps = ExperimentStore::new(Layout::new(&data_dir), Io::new(), clock.clone());
    let e = exps
        .create_experiment(
            &chibio_manager::storage::NewExperiment::named("rpc", clock.wall(), ClockTrust::Synced),
            &[&library],
            &chibio_script::library::undescribed,
        )
        .unwrap();
    exps.set_current(&e.folder, clock.wall()).unwrap();

    // The datalogger, with the experiment open (the supervisor's part).
    let ds = Datalogger::new(clock.clone(), DataloggerConfig::new(&data_dir));
    ds.open_experiment(&e.folder).unwrap();
    ds.spawn_committer().unwrap();
    let ds_srv = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(&sock_dir), ds.clone()).unwrap();

    let hal_client: Arc<dyn Controller> = Arc::new(HalClient::new(&hal_sock, "reactor"));
    let mut ccfg = ReactorConfig::new(id.clone());
    ccfg.poll_interval = Duration::from_millis(100);
    let c = Reactor::new(ccfg, clock.clone(), hal_client, socket_path(&sock_dir)).unwrap();
    let srv = chibio_control::reactor::serve(&sock_dir, &id, c.clone()).unwrap();
    assert!(reactor_wire::socket_path(&sock_dir, &id).exists());
    let client = ReactorClient::new(reactor_wire::ext_socket_path(&sock_dir, &id), "test");

    Rig { _dir: dir, sock_dir, sim, hal_srv, exps, e, ds, ds_srv, c, srv, client, id }
}

#[test]
fn reactor_control_over_rpc_with_a_simulated_hal() {
    let Rig { _dir, sock_dir, sim, hal_srv, exps, e, ds, ds_srv, c, srv, client, id } = rig(&[("probe.rhai", PROBE)]);
    assert_eq!(client.lifecycle_state().unwrap().phase, LifecyclePhase::Idle);
    let generation = 0x5eed_u64 << 40;
    let experiment = ExperimentRef {
        folder: e.folder.clone(),
        path: exps.layout().experiment_dir(&e.folder).to_string_lossy().into_owned(),
        name: e.name.clone(),
    };
    let sha256 = chibio_store_read::sha256_hex(PROBE.as_bytes());
    // The manager's part: the device is recorded (docs/datasink.md 5.2).
    DataloggerClient::new(ext_socket_path(&sock_dir), "test").record(&id).unwrap();
    client
        .join(JoinRequest {
            experiment,
            generation,
            scripts: vec![ScriptRow { name: "probe".into(), path: "probe.rhai".into(), sha256 }],
            time_offset_s: 0.0,
            segment: 0,
        })
        .unwrap();
    assert_eq!(client.lifecycle_state().unwrap().phase, LifecyclePhase::Loaded);
    client.run(RunRequest { experiment: e.folder.clone(), generation, chunks: 0 }).unwrap();
    assert_eq!(client.lifecycle_state().unwrap().phase, LifecyclePhase::Running);
    client.activate_script("probe").unwrap();
    wait_for("three runs", || {
        c.store().get_f64("probe.n").unwrap_or(0.0) >= 3.0
    });

    // HAL-reaching calls from the `measure` lane.
    let t = client.measure(MeasureRequest::Temperatures).unwrap();
    assert!(matches!(t, MeasureResult::Temperatures { temperatures } if temperatures.ir.is_some()));
    let od = client.measure(MeasureRequest::Od { n: 1 }).unwrap();
    assert!(matches!(od, MeasureResult::Od { raw } if raw.is_finite()));
    let session = chibio_api::ids::ManualSession::new("rpc-test").unwrap();
    client
        .manual_set(&session, &VarName::new("hw.stir.level").unwrap(), Value::Float(0.5))
        .unwrap();
    wait_for("stirring", || {
        sim.output_level(Slot::M0, chibio_api::ids::Output::Stir)
            .unwrap_or(0.0)
            > 0.0
    });

    client.deactivate_all().unwrap();

    // Everything sent so far is committed after `flush`: the state, the
    // events, a history row per change of `probe.n`.
    let flush = || DataloggerClient::new(ext_socket_path(&sock_dir), "test").flush(false).unwrap();
    flush();
    let db_path = ds.config().db_path(&e.folder);
    let state = |db: &DbReader| -> BTreeMap<String, PlainValue> {
        db.state(&id).unwrap().into_iter().filter_map(|e| Some((e.key, e.value?))).collect()
    };
    let db = DbReader::open(&db_path).unwrap();
    let st = state(&db);
    let n = st["var/probe.n"].as_scalar().unwrap().as_f64().unwrap();
    assert!(n >= 3.0, "{st:?}");
    let recs = db.records(&id, 0, None).unwrap();
    let event = |name: &str| recs.iter().filter(|r| matches!(&r.body, RecordBody::Event { event, .. } if event == name)).count();
    assert_eq!(event("joined"), 1);
    assert_eq!(event("script_deactivated"), 1);
    let rows = recs.iter().filter(|r| matches!(&r.body, RecordBody::Sample { values } if values.contains_key("probe.n"))).count();
    assert!(rows >= 3, "{recs:?}");
    assert!(recs.windows(2).all(|w| w[1].seq > w[0].seq));

    // A clean shutdown commits the last state.
    srv.shutdown();
    c.shutdown();
    drop(c);
    flush();
    assert_eq!(state(&DbReader::open(&db_path).unwrap())["var/probe.n"].as_scalar().unwrap().as_f64().unwrap(), n);
    ds_srv.shutdown();
    ds.shutdown_committer();
    hal_srv.shutdown();
}

/// The thread of this process named `name` (`/proc/self/task/*/comm`).
fn thread_named(name: &str) -> i32 {
    let found = std::fs::read_dir("/proc/self/task").unwrap().flatten().find_map(|e| {
        let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
        (comm.trim_end() == name).then(|| e.file_name().to_string_lossy().parse().ok())?
    });
    found.unwrap_or_else(|| panic!("no thread named {name}"))
}

/// On the device (root), with the reactor's real-time setting
/// (`rt::Budget::THROTTLE`): the `lifecycle` lane runs at normal priority,
/// the other lanes real time; a join of the largest library script
/// (`std/legacy_control.rhai`, compiled and loaded twice per join) through
/// the lane doesn't run into the 1 s real-time limit. Run with
/// `rpc-<hash> --ignored --test-threads=1 --nocapture`.
#[test]
#[ignore = "needs real-time priority (root): run on the device"]
fn a_join_of_the_largest_library_script_runs_at_normal_priority() {
    use chibio_cq::rt;
    const SRC: &str = include_str!("../../../scripts/std/legacy_control.rhai");
    rt::init(rt::Mode::On);
    rt::install_budget(rt::Budget::THROTTLE).unwrap();
    let Rig { _dir, sock_dir: _, sim: _, hal_srv, exps, e, ds, ds_srv, c, srv, client, id: _ } =
        rig(&[("legacy_control.rhai", SRC)]);
    let lifecycle = rt::current_policy(thread_named("cq-lane-lifecyc")).unwrap();
    let api = rt::current_policy(thread_named("cq-lane-api")).unwrap();
    let experiment = ExperimentRef {
        folder: e.folder.clone(),
        path: exps.layout().experiment_dir(&e.folder).to_string_lossy().into_owned(),
        name: e.name.clone(),
    };
    let sha256 = chibio_store_read::sha256_hex(SRC.as_bytes());
    let t0 = Instant::now();
    let r = client.join(JoinRequest {
        experiment,
        generation: 0x5eed_u64 << 40,
        scripts: vec![ScriptRow { name: "legacy_control".into(), path: "legacy_control.rhai".into(), sha256 }],
        time_offset_s: 0.0,
        segment: 0,
    });
    let took = t0.elapsed();
    let phase = client.lifecycle_state().unwrap().phase;
    rt::init(rt::Mode::Off);
    eprintln!("lifecycle lane {lifecycle:?}, api lane {api:?}; join of legacy_control.rhai: {took:?}, {r:?}, {phase:?}");
    assert_eq!(lifecycle.0, libc::SCHED_OTHER);
    assert_eq!(api, (libc::SCHED_FIFO, 30), "needs real-time priority (root)");
    r.unwrap();
    assert_eq!(phase, LifecyclePhase::Loaded);
    srv.shutdown();
    c.shutdown();
    drop(c);
    ds_srv.shutdown();
    ds.shutdown_committer();
    hal_srv.shutdown();
}
