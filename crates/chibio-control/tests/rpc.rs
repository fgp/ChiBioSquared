//! The reactor process wiring over real RPC, in real time: a simulated HAL
//! (`HalCore<SimBackend>`, watchdog off) served on the command queue
//! (`chibio_hal::ops::HalServer`), the coordinator using it through the
//! command queue's `HalClient`, and `ReactorControl` served
//! through `Served` and called with `ReactorClient`, and the datalogger
//! served on the command queue (`chibio-datalogger`) with the coordinator
//! sending to it through `ReactorDatalogger` — as `chibio-reactor` does it.
//! Includes calls that reach the HAL from the RPC thread (measurements),
//! which must not run inside the tokio context, and the round trip of the
//! data: records and checkpoints in, the run loaded back with `open`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::control::{
    MeasureRequest, MeasureResult, ReactorControl, RunConfig, RunState, ScriptSpec,
};
use chibio_api::data::RecordBody;
use chibio_api::hal::{Controller, HalConfig, WatchdogConfig};
use chibio_api::ids::Slot;
use chibio_api::time::ClockTrust;
use chibio_api::vars::{Value, VarName};
use chibio_clock::{Clock, SystemClock};
use chibio_control::coordinator::datalink::DataloggerLink;
use chibio_control::coordinator::trust::FixedTrust;
use chibio_cq::services::datalogger::{ReactorDatalogger, socket_path};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_store_read::{DbReader, ListenRequest, StreamItem};
use chibio_control::coordinator::{Coordinator, CoordinatorConfig, Served};
use chibio_control::storage::{ExperimentStore, Io, Layout};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_cq::services::hal::{self as hal_wire, HalClient};
use chibio_rpc::client::ReactorClient;
use chibio_rpc::runtime::RpcRuntime;
use chibio_sim::SimBuilder;

const PROBE: &str = r#"
export("n", #{ default: 0, record: true });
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

#[test]
fn reactor_control_over_rpc_with_a_simulated_hal() {
    let dir = tempfile::tempdir().unwrap();
    let sock_dir = dir.path().join("sock");
    let data_dir = dir.path().join("data");
    // The library the experiment's copy is made from.
    let library = dir.path().join("library");
    std::fs::create_dir(&library).unwrap();
    std::fs::write(library.join("probe.rhai"), PROBE).unwrap();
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
    let rt = RpcRuntime::new().unwrap();
    let hal_sock = hal_wire::socket_path(&sock_dir);
    let hal_srv = hal_wire::serve(
        hal_wire::server_builder().listener(&hal_sock),
        Arc::new(chibio_hal::ops::HalServer::new(hal.clone())),
    )
    .unwrap();

    let exps = ExperimentStore::new(Layout::new(&data_dir), Io::new(), clock.clone());
    let e = exps
        .create_experiment(
            "rpc",
            clock.wall(),
            ClockTrust::Synced,
            BTreeMap::new(),
            &[&library],
            &chibio_control::library::undescribed,
        )
        .unwrap();
    exps.set_current(&e.folder, clock.wall()).unwrap();

    // The datalogger, with the experiment open (the supervisor's part).
    let ds = Datalogger::new(clock.clone(), DataloggerConfig::new(&data_dir));
    ds.open_experiment(&e.folder).unwrap();
    let ds_srv = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(&sock_dir), ds.clone()).unwrap();
    let link = || -> Arc<dyn DataloggerLink> { Arc::new(ReactorDatalogger::new(socket_path(&sock_dir), "reactor")) };

    let hal_client: Arc<dyn Controller> = Arc::new(HalClient::new(&hal_sock, "reactor"));
    let mut ccfg = CoordinatorConfig::new(id.clone(), &data_dir);
    ccfg.poll_interval = Duration::from_millis(100);
    let c = Coordinator::new(
        ccfg,
        clock.clone(),
        hal_client,
        FixedTrust::new(ClockTrust::Synced),
        link(),
    )
    .unwrap();
    assert_eq!(c.join_current().unwrap().unwrap().folder, e.folder);
    let rsock = chibio_rpc::reactor_socket(&sock_dir, &id);
    let srv = chibio_rpc::server::serve_reactor(
        &rt.handle(),
        chibio_rpc::sock::bind(&rsock).unwrap(),
        Arc::new(Served(c.clone())),
    )
    .unwrap();
    let client = ReactorClient::with_runtime(&rsock, rt.handle());

    wait_for("idle", || {
        matches!(client.status().unwrap().run_state, RunState::Idle { .. })
    });
    client
        .join(RunConfig {
            scripts: vec![ScriptSpec { name: "probe".into(), path: "probe.rhai".into() }],
        })
        .unwrap();
    assert_eq!(client.status().unwrap().run_state, RunState::Joined);
    client.activate_script("probe").unwrap();
    wait_for("three runs", || {
        c.store().get_f64("probe.n").unwrap_or(0.0) >= 3.0
    });

    // HAL-reaching calls from the RPC handler thread.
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

    // The records reached the datalogger (not committed yet: it holds them).
    c.sync_data().unwrap();
    let st = client.status().unwrap();
    let held = |ds: &Datalogger| {
        let (_, items) = ds.snapshot(&ListenRequest { devices: None, after: BTreeMap::new(), state: true });
        let mut recs = Vec::new();
        let mut state = false;
        for i in items {
            match i {
                StreamItem::Records { records, .. } => recs.extend(records),
                StreamItem::State(s) => state |= s.status.is_some(),
                _ => {}
            }
        }
        (recs, state)
    };
    let (recs, _) = held(&ds);
    assert!(recs.len() >= 5, "{recs:?}");
    assert_eq!(recs.last().unwrap().seq, st.last_flushed_seq);
    assert!(recs.windows(2).all(|w| w[1].seq == w[0].seq + 1));
    // The state publisher's state arrived too.
    wait_for("the published state", || held(&ds).1);

    // A clean shutdown commits everything with the final checkpoint.
    srv.shutdown();
    c.shutdown();
    drop(c);
    let db = DbReader::open(&ds.config().db_path(&e.folder)).unwrap();
    let committed = db.records(&id, 0, None).unwrap();
    let last = committed.last().unwrap().seq;
    assert!(last >= st.last_flushed_seq);
    let cp = db.checkpoint(&id).unwrap().unwrap();
    assert_eq!(cp.data.run.last_flushed_seq, last);

    // A new process resumes the run, loaded with `open`.
    let mut ccfg = CoordinatorConfig::new(id.clone(), &data_dir);
    ccfg.poll_interval = Duration::from_millis(100);
    let c = Coordinator::new(
        ccfg,
        clock.clone(),
        Arc::new(HalClient::new(&hal_sock, "reactor")),
        FixedTrust::new(ClockTrust::Synced),
        link(),
    )
    .unwrap();
    c.join_current().unwrap();
    wait_for("the resume", || c.status().unwrap().run_state == RunState::Joined);
    c.sync_data().unwrap();
    let (recs, _) = held(&ds);
    let resume = recs
        .iter()
        .find(|r| matches!(&r.body, RecordBody::Event { event, .. } if event == "resume"))
        .expect("a resume event");
    assert_eq!(resume.seq, last + 1, "the sequence continues after the loaded run");
    c.leave_experiment().unwrap();
    assert!(c.status().unwrap().experiment.is_none());
    c.shutdown();
    ds_srv.shutdown();
    hal_srv.shutdown();
}
