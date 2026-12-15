//! Round-trip of every service method and every DTO through the real
//! transport: the HAL over tarpc (Unix socket, JSON codec) via the blocking
//! facades; the reactor and the supervisor over the command queue via the
//! async `CqMux` clients.

mod common;

use std::time::Duration;

use chibio_api::clock::EpochMs;
use chibio_api::control::*;
use chibio_api::fault::FaultId;
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::vars::Value;
use chibio_rpc::client::{AsyncReactorClient, AsyncSupervisorClient, HalClient};
use common::*;

#[test]
fn hal_every_method() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let id = m0();

    // Controller
    assert_eq!(client.devices().unwrap(), device_summaries());
    assert_eq!(client.scan().unwrap(), device_summaries());
    assert_eq!(client.hal_info().unwrap(), hal_info());
    assert_eq!(client.health(None).unwrap(), hal_health());

    // Reactor, through the handle returned by Controller::reactor
    let r = client.reactor(&id);
    assert_eq!(r.device_id(), &id);
    assert_eq!(r.info().unwrap(), full_info(&id));
    let res = [Resource::Output(Output::Heat), Resource::Pump(PumpId::P4), Resource::Output(Output::Led(Led::I))];
    assert_eq!(r.acquire("m0/thermostat", &res, Duration::from_millis(30_250)).unwrap(), lease_grant());
    assert_eq!(r.renew(LeaseId(5), Duration::from_secs(20)).unwrap(), lease_grant());
    r.release(LeaseId(5)).unwrap();
    let levels = [OutputLevel::new(Output::Stir, 0.5), OutputLevel::new(Output::Heat, 0.1 + 0.2)];
    r.set_outputs(LeaseId(6), &levels, Some(Duration::from_millis(1500))).unwrap();
    r.set_outputs(LeaseId(6), &[], None).unwrap();
    r.run_pump(LeaseId(7), PumpId::P2, Direction::Reverse, Duration::from_millis(2500), None).unwrap();
    r.run_pump(LeaseId(7), PumpId::P2, Direction::Forward, Duration::from_secs(1), Some(u64::MAX)).unwrap();
    r.pulse(LeaseId(7), Output::Led(Led::D), 0.1, Duration::from_secs(12), Some(9)).unwrap();
    r.pulse(LeaseId(7), Output::Uv, 1.0, Duration::from_millis(500), None).unwrap();
    assert_eq!(r.wait_events(0, Duration::from_secs(5)).unwrap(), action_events());
    r.stop_pumps(LeaseId(7)).unwrap();
    assert_eq!(r.read_temperatures().unwrap(), temperatures());
    assert_eq!(r.measure_spectrum(&spectrum_request()).unwrap(), spectrum());

    // HalAdmin
    assert_eq!(client.force_release(&id, Some("m0/")).unwrap(), 3);
    assert_eq!(client.force_release(&id, None).unwrap(), 3);
    client.all_off(&id).unwrap();
    client.all_off_everywhere().unwrap();
    assert_eq!(client.reset_fault(&m2()).unwrap(), full_info(&m2()));
    client.reset_heater_lock(&id).unwrap();
    let st = client.reprobe_slot(Slot::M5).unwrap();
    assert_eq!(st, SlotStatus { slot: Slot::M5, content: SlotContent::Jammed { device_id: Some(m2()), retry_in_s: u64::MAX } });

    // Simulator-only admin calls
    assert_eq!(client.fault_inject(fault_spec()).unwrap(), FaultId(7));
    assert_eq!(client.fault_clear(Some(FaultId(7))).unwrap(), 2);
    assert_eq!(client.fault_clear(None).unwrap(), 2);
    assert_eq!(client.fault_list().unwrap(), vec![active_fault()]);
    assert_eq!(client.sim_snapshot(&id).unwrap(), sim_snapshot(&id));

    let id = id.to_string();
    let expect = vec![
        "devices".to_string(),
        "scan".into(),
        "hal_info".into(),
        "health None".into(),
        format!("info {id}"),
        format!("acquire {id} m0/thermostat {res:?} 30.25s"),
        format!("renew {id} LeaseId(5) 20s"),
        format!("release {id} LeaseId(5)"),
        format!("set_outputs {id} LeaseId(6) {levels:?} Some(1.5s)"),
        format!("set_outputs {id} LeaseId(6) [] None"),
        format!("run_pump {id} LeaseId(7) P2 Reverse 2.5s None"),
        format!("run_pump {id} LeaseId(7) P2 Forward 1s Some({})", u64::MAX),
        format!("pulse {id} LeaseId(7) Led(D) 0.1 12s Some(9)"),
        format!("pulse {id} LeaseId(7) Uv 1.0 500ms None"),
        format!("wait_events {id} 0 5s"),
        format!("stop_pumps {id} LeaseId(7)"),
        format!("read_temperatures {id}"),
        format!("measure_spectrum {id} {:?}", spectrum_request()),
        format!("force_release {id} Some(\"m0/\")"),
        format!("force_release {id} None"),
        format!("all_off {id}"),
        "all_off_everywhere".into(),
        format!("reset_fault {}", m2()),
        format!("reset_heater_lock {id}"),
        "reprobe_slot M5".into(),
        format!("fault_inject {:?}", fault_spec()),
        "fault_clear Some(FaultId(7))".into(),
        "fault_clear None".into(),
        "fault_list".into(),
        format!("sim_snapshot {id}"),
    ];
    assert_eq!(hal.beh.calls(), expect);
}

#[test]
fn wait_events_long_poll_returns_early_and_times_out_empty() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let r = client.reactor(&m0());

    // Events pending: returns long before max_wait.
    let t = std::time::Instant::now();
    let ev = r.wait_events(0, Duration::from_secs(30)).unwrap();
    assert!(t.elapsed() < Duration::from_secs(5), "returned after {:?}", t.elapsed());
    assert_eq!(ev, action_events());

    // Nothing pending: waits max_wait, returns empty.
    let t = std::time::Instant::now();
    let ev = r.wait_events(5, Duration::from_millis(400)).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(400));
    assert!(ev.events.is_empty() && !ev.truncated);
}

#[test]
fn wait_events_deadline_covers_max_wait() {
    // A deadline override shorter than max_wait must not time the poll out:
    // the call's deadline is max_wait plus the (overridable) margin.
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    let r = client.with_deadline(Duration::from_millis(500)).reactor(&m0());
    let ev = r.wait_events(5, Duration::from_millis(1500)).unwrap();
    assert!(ev.events.is_empty());
    // Other methods keep the short deadline.
    assert_eq!(r.info().unwrap(), full_info(&m0()));
}

#[test]
fn hal_routes_by_device_id() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = HalClient::with_runtime(h.hal_path(), h.rt.handle());
    assert_eq!(client.reactor(&m0()).info().unwrap().device_id, m0());
    assert_eq!(client.reactor(&m2()).info().unwrap().device_id, m2());
    assert_eq!(client.device(&m2()).read_temperatures().unwrap(), temperatures());
}

#[test]
fn reactor_control_every_method() {
    let h = Harness::new();
    let rc = FakeReactorControl::new();
    let _srv = h.start_reactor(&rc);
    let client = AsyncReactorClient::new(h.reactor_path());
    h.rt.handle().block_on(async {
        assert_eq!(client.ping().await.unwrap(), ping_info());
        // status rotates through every RunState variant
        for expected in status_variants() {
            assert_eq!(client.status().await.unwrap(), expected);
        }
        assert_eq!(client.variables().await.unwrap(), var_snapshot());
        for v in [Value::Float(0.1 + 0.2), Value::Float(3.0), Value::Int(-7), Value::Bool(true), Value::String("sträng \"q\"".into())] {
            assert_eq!(client.set_variable(vn("thermostat.target"), v.clone()).await.unwrap(), v);
        }
        let sess = ManualSession::new("sess-1").unwrap();
        assert_eq!(client.manual_set(sess.clone(), vn("hw.heater.duty"), Value::Float(0.2)).await.unwrap(), Value::Float(0.2));
        assert_eq!(client.manual_keepalive(sess.clone()).await.unwrap(), vec!["heater".to_string()]);
        client.release_manual(sess, "heater".into()).await.unwrap();
        assert_eq!(client.script_state("thermostat".into()).await.unwrap(), script_state_map());
        assert_eq!(client.validate_config(run_config()).await.unwrap(), config_check());
        client.join(run_config()).await.unwrap();
        client.activate_script("thermostat".into()).await.unwrap();
        client.deactivate_script("thermostat".into()).await.unwrap();
        client.deactivate_all().await.unwrap();
        for req in measure_requests() {
            assert_eq!(client.measure(req.clone()).await.unwrap(), measure_result_for(&req));
        }
        client.join_experiment(experiment_ref()).await.unwrap();
        client.leave_experiment().await.unwrap();
    });

    let calls = rc.beh.calls();
    assert_eq!(calls[0], "ping");
    assert!(calls.contains(&"set_variable thermostat.target String(\"sträng \\\"q\\\"\")".to_string()));
    assert!(calls.contains(&format!("join {:?}", run_config())));
    assert!(calls.contains(&"activate_script thermostat".to_string()));
    assert!(calls.contains(&"deactivate_script thermostat".to_string()));
    assert!(calls.contains(&format!("join_experiment {:?}", experiment_ref())));
    assert_eq!(calls.last().unwrap(), "leave_experiment");
}

#[test]
fn supervisor_every_method() {
    let h = Harness::new();
    let sup = FakeSupervisor::new();
    let _srv = h.start_supervisor(&sup);
    let client = AsyncSupervisorClient::new(h.control_path());
    let id = m0();
    let ce = CreateExperiment { name: "test run".into(), confirm_time: Some(EpochMs(5)), default_config: Some(RunConfig::standard()) };
    let er = ExportRequest { experiment: Some("exp".into()), devices: Some(vec![m0(), m2()]) };
    let er2 = ExportRequest { experiment: None, devices: None };
    h.rt.handle().block_on(async {
        assert_eq!(client.rescan().await.unwrap(), device_summaries());
        client.presence_ping().await.unwrap();
        client.restart_reactor(id.clone()).await.unwrap();
        assert_eq!(client.time_status().await.unwrap(), time_status());
        assert_eq!(client.confirm_time(EpochMs(1_796_743_800_000)).await.unwrap(), time_status());
        client.set_reactor_name(id.clone(), Some("Reactor 1".into())).await.unwrap();
        client.set_reactor_name(id.clone(), None).await.unwrap();
        assert_eq!(client.create_experiment(ce.clone()).await.unwrap(), experiment_info(true));
        assert_eq!(client.current_experiment().await.unwrap(), Some(experiment_info(true)));
        assert_eq!(client.list_experiments().await.unwrap(), vec![experiment_info(true), experiment_info(false)]);
        assert_eq!(client.end_experiment().await.unwrap(), experiment_info(false));
        let n = client.set_experiment_notes(None, "a note".into()).await.unwrap();
        assert_eq!(n.file.notes, "a note");
        assert!(n.current);
        let n = client.set_experiment_notes(Some("old".into()), "b".into()).await.unwrap();
        assert!(!n.current);
        let out = client.export_csv(er.clone()).await.unwrap();
        assert_eq!(out, ExportResult { files: vec!["a.csv".into(), "b.csv".into()], rows: 1_000_000_000_000 });
        client.export_csv(er2.clone()).await.unwrap();
        assert_eq!(client.library().await.unwrap(), library_entries());
        assert_eq!(client.script_info("std/thermostat.rhai".into()).await.unwrap(), script_info());
        assert!(matches!(client.script_info("nope".into()).await, Err(ControlError::NotFound { .. })));
        client.delete_experiment("old".into()).await.unwrap();
        assert_eq!(client.experiment_state(Some("exp".into())).await.unwrap(), experiment_state());
        client.reset_fault(id.clone()).await.unwrap();
        client.reset_heater_lock(id.clone()).await.unwrap();
    });

    let calls = sup.beh.calls();
    assert!(calls.contains(&format!("restart_reactor {id}")));
    assert!(calls.contains(&"confirm_time EpochMs(1796743800000)".to_string()));
    assert!(calls.contains(&format!("set_reactor_name {id} Some(\"Reactor 1\")")));
    assert!(calls.contains(&format!("create_experiment {ce:?}")));
    assert!(calls.contains(&format!("export_csv {er:?}")));
    assert!(calls.contains(&format!("export_csv {er2:?}")));
    assert!(calls.contains(&"set_experiment_notes None \"a note\"".to_string()));
    // One-way, handled in order before the next call on the connection.
    assert_eq!(calls[1], "presence_ping");
    assert_eq!(calls.len(), 22);
}

#[test]
fn async_clients_work_too() {
    let h = Harness::new();
    let hal = FakeHal::new();
    let _srv = h.start_hal(&hal);
    let client = chibio_rpc::client::AsyncHalClient::new(h.hal_path());
    let id = m0();
    let (a, b) = h.rt.handle().block_on(async { (client.info(id.clone()).await, client.devices().await) });
    assert_eq!(a.unwrap(), full_info(&id));
    assert_eq!(b.unwrap(), device_summaries());
}

/// Every DTO enum variant survives JSON on its own (guards against serde
/// attribute combinations that do not round-trip, independent of the fakes).
#[test]
fn dto_json_roundtrip() {
    fn rt<T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
        let s = serde_json::to_string(v).unwrap();
        let back: T = serde_json::from_str(&s).unwrap_or_else(|e| panic!("{e}: {s}"));
        assert_eq!(&back, v, "{s}");
    }
    for v in device_list() {
        rt(&v);
    }
    rt(&device_summaries());
    rt(&hal_info());
    rt(&hal_health());
    rt(&spectrum());
    rt(&spectrum_request());
    rt(&var_snapshot());
    rt(&run_config());
    for s in status_variants() {
        rt(&s);
    }
    rt(&record_page());
    rt(&history());
    for r in measure_requests() {
        rt(&measure_result_for(&r));
        rt(&r);
    }
    for e in reactor_entries() {
        rt(&e);
    }
    rt(&system_health());
    rt(&experiment_info(true));
    rt(&time_status());
    rt(&Some(experiment_info(false)));
    // the Duration *arguments* use serde's default form
    assert_eq!(serde_json::to_string(&Duration::from_millis(1500)).unwrap(), r#"{"secs":1,"nanos":500000000}"#);
}

#[test]
fn fault_dtos_json_shape() {
    use chibio_api::fault::{FaultKind, FaultSpec, FaultTarget, Schedule};
    // Minimal JSON: the schedule defaults to "always".
    let spec: FaultSpec = serde_json::from_str(r#"{"target":{"kind":"slot","slot":"M3"},"fault":{"kind":"jam"}}"#).unwrap();
    assert_eq!(spec, FaultSpec::new(FaultTarget::Slot { slot: Slot::M3 }, FaultKind::Jam));
    assert!(spec.schedule.is_always() && spec.validate().is_ok());
    let spec: FaultSpec = serde_json::from_str(
        r#"{"target":{"kind":"bus"},"fault":{"kind":"fail","failure":"nack","only":"set_output"},"schedule":{"probability":0.5,"duration":2.5}}"#,
    )
    .unwrap();
    assert_eq!(spec.schedule, Schedule { probability: 0.5, duration: Some(Duration::from_millis(2500)), ..Schedule::always() });
    // Full spec round-trips through JSON.
    let s = fault_spec();
    assert_eq!(serde_json::from_str::<FaultSpec>(&serde_json::to_string(&s).unwrap()).unwrap(), s);
}

#[test]
fn fault_spec_validation() {
    use chibio_api::fault::{FaultKind, FaultSpec, FaultTarget, Schedule};
    let bus = FaultTarget::Bus;
    assert!(FaultSpec::new(bus.clone(), FaultKind::BusUnusable).validate().is_ok());
    assert!(FaultSpec::new(FaultTarget::Slot { slot: Slot::M0 }, FaultKind::BusUnusable).validate().is_err());
    assert!(FaultSpec::new(bus.clone(), FaultKind::Unpowered).validate().is_err());
    assert!(FaultSpec::new(bus.clone(), FaultKind::Jam).validate().is_ok());
    assert!(FaultSpec::new(bus.clone(), FaultKind::Jam).with_schedule(Schedule::with_probability(1.5)).validate().is_err());
    assert!(FaultSpec::new(bus, FaultKind::Jam).with_schedule(Schedule::next(0)).validate().is_err());
}
