//! The generated services (WP2): every fixture through the body codec,
//! every method of the HAL, reactor and supervisor over a real socket
//! against fakes, domain errors and the error mapping, the `switch(...)`
//! kinds, the per-lease sequence number, and re-expanding a table.

mod svc;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::clock::EpochMs;
use chibio_api::control::*;
use chibio_api::fault::FaultId;
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::vars::Value;
use chibio_cq::service::{CallOptions, CqCallError};
use chibio_cq::services::hal::{self, HalClient, SyncHal};
use chibio_cq::services::reactor::{self, ReactorClient, SyncReactor};
use chibio_cq::services::supervisor::{self, Library, SupervisorClient, SyncSupervisor};
use chibio_cq::{MethodKind, MethodSpec, Request, Responder, Server, Service, StreamSink, codec};
use serde::Serialize;
use serde::de::DeserializeOwned;
use svc::*;

// ---------------------------------------------------------------------
// Harness

struct Dir(tempfile::TempDir);

impl Dir {
    fn new() -> Dir {
        Dir(tempfile::tempdir().unwrap())
    }
    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }
}

fn start_hal(dir: &Dir, fake: &FakeHal) -> Server {
    let ops = SyncHal::new(Arc::new(fake.clone()), Arc::new(fake.clone()));
    hal::serve(hal::server_builder().listener(dir.path("hal.sock")), Arc::new(ops)).unwrap()
}

fn hal_client(dir: &Dir) -> HalClient {
    HalClient::new(dir.path("hal.sock"), "test")
}

/// Records what reaches the HAL's output methods (command, kind as the
/// dispatcher decided it, lease, seq), then hands the request on to the
/// generated dispatch.
struct Recording<S> {
    inner: S,
    seen: Mutex<Vec<(u16, MethodKind, u64, u64)>>,
}

fn decode_lease_seq(req: &Request) -> Option<(u64, u64)> {
    fn ls<T: DeserializeOwned>(body: &[u8], f: impl Fn(&T) -> (u64, u64)) -> Option<(u64, u64)> {
        codec::decode::<T>(body).ok().map(|r| f(&r))
    }
    let b = &req.body;
    match req.command {
        hal::set_outputs::ID => ls(b, |r: &hal::set_outputs::Request| (r.lease.0, r.seq)),
        hal::run_pump::ID => ls(b, |r: &hal::run_pump::Request| (r.lease.0, r.seq)),
        hal::pulse::ID => ls(b, |r: &hal::pulse::Request| (r.lease.0, r.seq)),
        hal::stop_pumps::ID => ls(b, |r: &hal::stop_pumps::Request| (r.lease.0, r.seq)),
        _ => None,
    }
}

impl<S: Service> Service for Recording<S> {
    fn spec(&self, command: u16, body: &[u8]) -> Option<MethodSpec> {
        self.inner.spec(command, body)
    }
    fn handle(&self, req: Request, responder: Responder) {
        if let Some((lease, seq)) = decode_lease_seq(&req) {
            self.seen.lock().unwrap().push((req.command, req.kind, lease, seq));
        }
        self.inner.handle(req, responder)
    }
    fn handle_oneway(&self, req: Request) {
        self.inner.handle_oneway(req)
    }
    fn listen(&self, req: Request, sink: StreamSink) {
        self.inner.listen(req, sink)
    }
}

fn start_recording_hal(dir: &Dir, fake: &FakeHal) -> (Server, Arc<Recording<hal::Dispatch<SyncHal>>>) {
    let ops = Arc::new(SyncHal::new(Arc::new(fake.clone()), Arc::new(fake.clone())));
    let rec = Arc::new(Recording { inner: hal::Dispatch::new(ops), seen: Mutex::new(vec![]) });
    let srv = hal::server_builder().listener(dir.path("hal.sock")).start(rec.clone()).unwrap();
    (srv, rec)
}

// ---------------------------------------------------------------------
// The body codec

fn rt<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
    let b = codec::encode(v).unwrap();
    let back: T = codec::decode(&b).unwrap_or_else(|e| panic!("{e}: {v:?}"));
    assert_eq!(&back, v);
}

fn bits<T: Serialize + DeserializeOwned>(v: &T) -> T {
    codec::decode(&codec::encode(v).unwrap()).unwrap()
}

#[test]
fn every_fixture_round_trips_through_messagepack() {
    for v in device_list() {
        rt(&v);
    }
    rt(&device_list());
    rt(&slot_statuses());
    rt(&scan_result());
    rt(&hal_health());
    rt(&action_events());
    rt(&lease_grant());
    rt(&temperatures());
    rt(&spectrum_request());
    rt(&spectrum());
    rt(&var_snapshot());
    rt(&run_config());
    rt(&library_script());
    rt(&config_check());
    rt(&experiment_ref());
    rt(&script_statuses());
    for s in status_variants() {
        rt(&s);
    }
    rt(&ping_info());
    rt(&history());
    rt(&variable_updates());
    rt(&record_page());
    for r in measure_requests() {
        rt(&r);
        rt(&measure_result_for(&r));
    }
    rt(&script_state_map());
    rt(&time_status());
    rt(&experiment_info(true));
    rt(&Some(experiment_info(false)));
    rt(&reactor_entries());
    rt(&system_health());
    rt(&fault_spec());
    rt(&active_fault());
    rt(&sim_snapshot(&m0()));
    rt(&experiment_state());
    rt(&heater_locks());
    rt(&faults());
    rt(&LibraryEntry { path: "std/thermostat.rhai".into(), name: "thermostat".into(), mtime: EpochMs(1_796_743_800_123) });
    let l = library_script();
    rt(&ScriptInfo {
        title: l.title,
        description: l.description,
        standard: l.standard,
        needs: l.needs,
        owns: l.owns,
        exports: l.exports,
        error: Some("bad".into()),
    });
    rt(&());
    rt(&Duration::from_nanos(1_500_000_001));
    rt(&u64::MAX);
    // Domain errors travel as bodies too.
    for e in [
        HalError::LeaseExpired { lease: LeaseId(u64::MAX) },
        HalError::HeaterLocked { reason: heater_locks()[0].reason.clone() },
        HalError::Faulted { device_id: m0(), reason: faults()[0].clone() },
        HalError::Bus { message: "EIO".into() },
    ] {
        rt(&e);
    }
    for e in [
        ControlError::NoExperiment,
        ControlError::ResourceBusy { resource: "heater".into(), owner: "script:thermostat".into() },
        ControlError::Hal { error: HalError::Absent { device_id: m2() } },
        ControlError::OutOfRange { name: "a.b".into(), value: 0.1 + 0.2, min: Some(0.0), max: None, unit: Some("s".into()) },
    ] {
        rt(&e);
    }
}

#[test]
fn floats_are_exact_and_non_finite_values_survive() {
    let finite = [0.1 + 0.2, 5e-324, f64::MIN_POSITIVE / 3.0, f64::MIN_POSITIVE, -0.0, f64::MAX, -f64::MIN_POSITIVE, 1e300];
    let odd = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -f64::NAN];
    for x in finite.into_iter().chain(odd) {
        // As a variable value, a temperature and a simulator's OD.
        let Value::Float(y) = bits(&Value::Float(x)) else { panic!("not a float") };
        assert_eq!(y.to_bits(), x.to_bits(), "{x:e}");
        let t = Temperatures { internal: Some(x), external: None, ir: Some(-x), ir_glitch: false };
        let back = bits(&t);
        assert_eq!(back.internal.unwrap().to_bits(), x.to_bits());
        assert_eq!(back.ir.unwrap().to_bits(), (-x).to_bits());
        let mut s = sim_snapshot(&m0());
        s.od = x;
        assert_eq!(bits(&s).od.to_bits(), x.to_bits());
        // And as an argument.
        let req = hal::pulse::Request {
            device: m0(),
            lease: LeaseId(1),
            output: Output::Uv,
            level: x,
            duration: Duration::ZERO,
            tag: None,
            seq: 3,
        };
        assert_eq!(bits(&req).level.to_bits(), x.to_bits());
    }
    // f32 subnormals too (spectrum counts are integers; f32 isn't used by
    // the types, but the codec must not narrow f64 to f32).
    assert_eq!(bits(&(f32::MIN_POSITIVE / 2.0)).to_bits(), (f32::MIN_POSITIVE / 2.0).to_bits());
    let v: f64 = bits(&0.1f64);
    assert_eq!(v.to_bits(), 0.1f64.to_bits());
}

#[test]
fn requests_round_trip_with_their_sequence_number() {
    let r = hal::set_outputs::Request {
        device: m0(),
        lease: LeaseId(9),
        levels: vec![OutputLevel::new(Output::Heat, 0.1 + 0.2)],
        ttl: Some(Duration::from_millis(1500)),
        seq: u64::MAX,
    };
    let back = bits(&r);
    assert_eq!((back.lease, back.seq, back.levels, back.ttl), (r.lease, r.seq, r.levels, r.ttl));
    let r = reactor::set_variable::Request { name: vn("thermostat.target"), value: Value::String("sträng".into()) };
    assert_eq!(bits(&r).value, r.value);
}

// ---------------------------------------------------------------------
// Every method over a real socket

#[test]
fn hal_every_method() {
    let dir = Dir::new();
    let fake = FakeHal::new();
    let _srv = start_hal(&dir, &fake);
    let client = hal_client(&dir);
    let id = m0();

    assert_eq!(client.devices().unwrap(), device_list());
    assert_eq!(client.scan().unwrap(), scan_result());
    assert_eq!(Controller::health(&client).unwrap(), hal_health());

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

    assert_eq!(client.force_release(&id, Some("m0/")).unwrap(), 3);
    assert_eq!(client.force_release(&id, None).unwrap(), 3);
    client.all_off(&id).unwrap();
    client.all_off_everywhere().unwrap();
    assert_eq!(client.reset_fault(&m2()).unwrap(), full_info(&m2()));
    client.reset_heater_lock(&id).unwrap();
    let st = client.reprobe_slot(Slot::M5).unwrap();
    assert_eq!(st, SlotStatus { slot: Slot::M5, content: SlotContent::Jammed { device_id: Some(m2()), retry_in_s: u64::MAX } });
    client.sim_set_od(&id, 0.1 + 0.2).unwrap();
    assert_eq!(client.fault_inject(fault_spec()).unwrap(), FaultId(7));
    assert_eq!(client.fault_clear(Some(FaultId(7))).unwrap(), 2);
    assert_eq!(client.fault_clear(None).unwrap(), 2);
    assert_eq!(client.fault_list().unwrap(), vec![active_fault()]);
    assert_eq!(client.sim_snapshot(&id).unwrap(), sim_snapshot(&id));

    let id = id.to_string();
    let expect = vec![
        "devices".to_string(),
        "scan".into(),
        "health".into(),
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
        format!("sim_set_od {id} 0.30000000000000004"),
        format!("fault_inject {:?}", fault_spec()),
        "fault_clear Some(FaultId(7))".into(),
        "fault_clear None".into(),
        "fault_list".into(),
        format!("sim_snapshot {id}"),
    ];
    assert_eq!(fake.beh.calls(), expect);
}

#[test]
fn wait_events_long_poll_and_its_deadline() {
    let dir = Dir::new();
    let fake = FakeHal::new();
    let _srv = start_hal(&dir, &fake);
    // A deadline override shorter than max_wait replaces the margin only:
    // the poll still runs out its time.
    let r = hal_client(&dir).with_deadline(Duration::from_millis(500)).device(&m0());
    let t = Instant::now();
    let ev = r.wait_events(5, Duration::from_millis(1200)).unwrap();
    assert!(t.elapsed() >= Duration::from_millis(1200));
    assert!(ev.events.is_empty() && !ev.truncated);
    assert_eq!(r.info().unwrap(), full_info(&m0()));
    // The generated deadline function says the same.
    let req = hal::wait_events::Request { device: m0(), after_seq: 5, max_wait: Duration::from_secs(20) };
    assert_eq!(hal::wait_events::deadline(&req, None), Duration::from_secs(30));
    assert_eq!(hal::wait_events::deadline(&req, Some(Duration::from_secs(1))), Duration::from_secs(21));
}

#[test]
fn reactor_every_method() {
    let dir = Dir::new();
    let fake = FakeReactorControl::new();
    let path = dir.path("reactor-m0.sock");
    let _srv = reactor::serve(reactor::server_builder().listener(&path), Arc::new(SyncReactor::new(Arc::new(fake.clone()))))
        .unwrap();
    let client = ReactorClient::new(&path, "test");

    assert_eq!(client.ping().unwrap(), ping_info());
    for expected in status_variants() {
        assert_eq!(client.status().unwrap(), expected);
    }
    assert_eq!(client.variables().unwrap(), var_snapshot());
    for v in [Value::Float(0.1 + 0.2), Value::Float(3.0), Value::Int(-7), Value::Bool(true), Value::String("sträng \"q\"".into())] {
        assert_eq!(client.set_variable(&vn("thermostat.target"), v.clone()).unwrap(), v);
    }
    let sess = ManualSession::new("sess-1").unwrap();
    assert_eq!(client.manual_set(&sess, &vn("hw.heater.duty"), Value::Float(0.2)).unwrap(), Value::Float(0.2));
    assert_eq!(client.manual_keepalive(&sess).unwrap(), vec!["heater".to_string()]);
    client.release_manual(&sess, "heater").unwrap();
    assert_eq!(client.script_state("thermostat").unwrap(), script_state_map());
    assert_eq!(client.validate_config(run_config()).unwrap(), config_check());
    client.join(run_config()).unwrap();
    client.activate_script("thermostat").unwrap();
    client.deactivate_script("thermostat").unwrap();
    client.deactivate_all().unwrap();
    for req in measure_requests() {
        assert_eq!(client.measure(req.clone()).unwrap(), measure_result_for(&req));
    }
    client.join_experiment(experiment_ref()).unwrap();
    client.leave_experiment().unwrap();

    // Off the queue until they leave the trait (WP5).
    let internal = |r: ControlResult<()>| matches!(r, Err(ControlError::Internal { message }) if message.contains("not on the command queue"));
    assert!(internal(client.library().map(|_| ())));
    assert!(internal(client.history(HistoryQuery::default()).map(|_| ())));
    assert!(internal(client.variable_updates(0, vec![], 10).map(|_| ())));
    assert!(internal(client.records(RecordQuery::default()).map(|_| ())));

    let calls = fake.beh.calls();
    let mut expect = vec!["ping".to_string()];
    expect.extend(std::iter::repeat_n("status".to_string(), status_variants().len()));
    expect.push("variables".into());
    expect.push("set_variable thermostat.target Float(0.30000000000000004)".into());
    assert_eq!(calls[..expect.len()], expect[..]);
    assert!(calls.contains(&"set_variable thermostat.target String(\"sträng \\\"q\\\"\")".to_string()));
    assert!(calls.contains(&"manual_set sess-1 hw.heater.duty Float(0.2)".to_string()));
    assert!(calls.contains(&"release_manual sess-1 heater".to_string()));
    assert!(calls.contains(&format!("join {:?}", run_config())));
    assert!(calls.contains(&"deactivate_all".to_string()));
    assert!(calls.contains(&format!("join_experiment {:?}", experiment_ref())));
    assert_eq!(calls.last().unwrap(), "leave_experiment");
    assert!(!calls.iter().any(|c| c.starts_with("history") || c.starts_with("library") || c.starts_with("records")));
}

struct FakeLibrary;

impl Library for FakeLibrary {
    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        Ok(vec![LibraryEntry { path: "std/thermostat.rhai".into(), name: "thermostat".into(), mtime: EpochMs(5) }])
    }
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        if path != "std/thermostat.rhai" {
            return Err(ControlError::NotFound { what: path.into() });
        }
        Ok(ScriptInfo {
            title: "Thermostat".into(),
            description: String::new(),
            standard: true,
            needs: vec![],
            owns: vec!["heater".into()],
            exports: library_script().exports,
            error: None,
        })
    }
}

#[test]
fn supervisor_every_method() {
    let dir = Dir::new();
    let fake = FakeSupervisor::new();
    let path = dir.path("control.sock");
    let ops = SyncSupervisor::new(Arc::new(fake.clone())).with_library(Arc::new(FakeLibrary));
    let _srv = supervisor::serve(supervisor::server_builder().listener(&path), Arc::new(ops)).unwrap();
    let client = SupervisorClient::new(&path, "test");
    let id = m0();

    assert_eq!(client.list_reactors().unwrap(), reactor_entries());
    assert_eq!(client.rescan().unwrap(), scan_result());
    assert_eq!(client.health().unwrap(), system_health());
    client.restart_reactor(&id).unwrap();
    assert_eq!(client.time_status().unwrap(), time_status());
    assert_eq!(client.confirm_time(EpochMs(1_796_743_800_000)).unwrap(), time_status());
    client.set_reactor_name(&id, Some("Reactor 1".into())).unwrap();
    client.set_reactor_name(&id, None).unwrap();
    let ce = CreateExperiment { name: "test run".into(), confirm_time: Some(EpochMs(5)), default_config: Some(RunConfig::standard()) };
    assert_eq!(client.create_experiment(ce.clone()).unwrap(), experiment_info(true));
    assert_eq!(client.current_experiment().unwrap(), Some(experiment_info(true)));
    assert_eq!(client.list_experiments().unwrap(), vec![experiment_info(true), experiment_info(false)]);
    assert_eq!(client.end_experiment().unwrap(), experiment_info(false));
    let n = client.set_experiment_notes(None, "a note".into()).unwrap();
    assert!(n.current && n.file.notes == "a note");
    let er = ExportRequest { experiment: Some("exp".into()), devices: Some(vec![m0(), m2()]) };
    assert_eq!(client.export_csv(er.clone()).unwrap(), ExportResult { files: vec!["a.csv".into(), "b.csv".into()], rows: 1_000_000_000_000 });
    client.delete_experiment("old".into()).unwrap();
    assert_eq!(client.experiment_state(Some("exp".into())).unwrap(), experiment_state());
    client.reset_fault(&id).unwrap();
    client.reset_heater_lock(&id).unwrap();
    let r = client.experiment_history(None, &id, HistoryQuery::default());
    assert!(matches!(r, Err(ControlError::Internal { .. })), "{r:?}");

    // Not on ControlService yet: through the generated client.
    let c = client.client();
    assert_eq!(c.library(None).unwrap(), FakeLibrary.library().unwrap());
    assert_eq!(c.script_info("std/thermostat.rhai".into(), None).unwrap().owns, vec!["heater".to_string()]);
    let e = c.script_info("nope".into(), None).unwrap_err();
    assert!(matches!(e, CqCallError::Domain(ControlError::NotFound { .. })), "{e:?}");

    let calls = fake.beh.calls();
    assert!(calls.contains(&format!("restart_reactor {id}")));
    assert!(calls.contains(&format!("create_experiment {ce:?}")));
    assert!(calls.contains(&format!("export_csv {er:?}")));
    assert!(calls.contains(&"set_experiment_notes None \"a note\"".to_string()));
    assert_eq!(calls.len(), 18);
}

#[test]
fn supervisor_without_a_library_answers_internal() {
    let dir = Dir::new();
    let path = dir.path("control.sock");
    let ops = SyncSupervisor::new(Arc::new(FakeSupervisor::new()));
    let _srv = supervisor::serve(supervisor::server_builder().listener(&path), Arc::new(ops)).unwrap();
    let e = supervisor::Client::new(&path, "test").library(None).unwrap_err().into_domain();
    assert!(matches!(e, ControlError::Internal { .. }), "{e:?}");
}

// ---------------------------------------------------------------------
// Errors

#[test]
fn domain_errors_arrive_unchanged() {
    let dir = Dir::new();
    let fake = FakeHal::new();
    let _srv = start_hal(&dir, &fake);
    let client = hal_client(&dir);
    for e in [
        HalError::LeaseExpired { lease: LeaseId(3) },
        HalError::HeaterLocked { reason: heater_locks()[1].reason.clone() },
        HalError::Faulted { device_id: m0(), reason: faults()[4].clone() },
        HalError::InvalidArgument { message: "level NaN".into() },
    ] {
        fake.beh.set_error(Some(e.clone()));
        assert_eq!(client.device(&m0()).set_outputs(LeaseId(3), &[], None).unwrap_err(), e);
        assert_eq!(client.devices().unwrap_err(), e);
    }

    let dir = Dir::new();
    let fake = FakeReactorControl::new();
    let path = dir.path("r.sock");
    let _srv = reactor::serve(reactor::server_builder().listener(&path), Arc::new(SyncReactor::new(Arc::new(fake.clone()))))
        .unwrap();
    let client = ReactorClient::new(&path, "test");
    for e in [
        ControlError::NoExperiment,
        ControlError::Hal { error: HalError::Absent { device_id: m2() } },
        ControlError::OutOfRange { name: "a.b".into(), value: f64::INFINITY, min: None, max: Some(1.0), unit: None },
    ] {
        fake.beh.set_error(Some(e.clone()));
        assert_eq!(client.measure(measure_requests()[0].clone()).unwrap_err(), e);
    }
}

#[test]
fn transport_failures_map_onto_the_domain_errors() {
    let dir = Dir::new();
    // No server: Unavailable.
    let e = hal_client(&dir).devices().unwrap_err();
    assert!(matches!(e, HalError::Unavailable { .. }), "{e:?}");

    let fake = FakeHal::new();
    let _srv = start_hal(&dir, &fake);
    let client = hal_client(&dir);

    // No reply by the deadline: Timeout (per-method override, as the
    // reactor process sets info and health to 3 s).
    fake.beh.set_delay(Duration::from_millis(500));
    let fast_info = client.with_options(CallOptions::default().with_method("info", Duration::from_millis(100)));
    let e = fast_info.device(&m0()).info().unwrap_err();
    assert!(matches!(e, HalError::Timeout { .. }), "{e:?}");
    // Other methods keep their default.
    assert_eq!(fast_info.devices().unwrap(), device_list());
    fake.beh.set_delay(Duration::ZERO);

    // A `mutate` request whose deadline passed is refused (expired), not
    // run: Timeout.
    fake.beh.clear();
    let gone = client.with_deadline(Duration::ZERO);
    let e = gone.device(&m0()).renew(LeaseId(1), Duration::from_secs(1)).unwrap_err();
    assert!(matches!(&e, HalError::Timeout { message } if message.contains("Expired")), "{e:?}");
    // A `safety` request never expires.
    gone.device(&m0()).release(LeaseId(1)).unwrap();
    gone.all_off(&m0()).unwrap();
    assert_eq!(fake.beh.calls(), vec![format!("release {} LeaseId(1)", m0()), format!("all_off {}", m0())]);

    // A handler that panics: its responder refuses `dropped`: Unavailable.
    fake.beh.panic.store(true, Ordering::SeqCst);
    let e = client.devices().unwrap_err();
    assert!(matches!(e, HalError::Unavailable { .. }), "{e:?}");

    // A wrong service at the socket (hello mismatch): Internal.
    let wrong = ReactorClient::new(dir.path("hal.sock"), "test");
    let e = wrong.ping().unwrap_err();
    assert!(matches!(e, ControlError::Internal { .. }), "{e:?}");

    // An unknown command: Internal.
    let raw = chibio_cq::CqClient::new(dir.path("hal.sock"), client.client().hello().clone());
    let error = raw.call(999, &[], chibio_cq::MonoNs::after(Duration::from_secs(5))).unwrap_err();
    let e = CqCallError::<HalError>::Transport { method: "x", error }.into_domain();
    assert!(matches!(e, HalError::Internal { .. }), "{e:?}");

    // A body of the wrong shape: refused protocol_error: Internal.
    let error = raw.call(hal::info::ID, &codec::encode(&42u32).unwrap(), chibio_cq::MonoNs::after(Duration::from_secs(5))).unwrap_err();
    let e = CqCallError::<HalError>::Transport { method: "info", error }.into_domain();
    assert!(matches!(e, HalError::Internal { .. }), "{e:?}");
}

// ---------------------------------------------------------------------
// switch(...) kinds and the sequence number

#[test]
fn switch_kinds_follow_the_arguments() {
    let so = |levels: Vec<OutputLevel>| hal::set_outputs::Request { device: m0(), lease: LeaseId(1), levels, ttl: None, seq: 1 };
    assert_eq!(hal::set_outputs::kind(&so(vec![])), MethodKind::Safety);
    assert_eq!(hal::set_outputs::kind(&so(vec![OutputLevel::new(Output::Heat, 0.0), OutputLevel::new(Output::Stir, 0.0)])), MethodKind::Safety);
    assert_eq!(hal::set_outputs::kind(&so(vec![OutputLevel::new(Output::Heat, 0.0), OutputLevel::new(Output::Stir, 0.5)])), MethodKind::Mutate);
    let rp = |ms| hal::run_pump::Request {
        device: m0(),
        lease: LeaseId(1),
        pump: PumpId::P1,
        direction: Direction::Forward,
        duration: Duration::from_millis(ms),
        tag: None,
        seq: 1,
    };
    assert_eq!(hal::run_pump::kind(&rp(0)), MethodKind::Safety);
    assert_eq!(hal::run_pump::kind(&rp(1)), MethodKind::Mutate);
    // The dispatcher's view (from the body) agrees; garbage counts as mutate.
    assert_eq!(hal::run_pump::kind_of_body(&codec::encode(&rp(0)).unwrap()), MethodKind::Safety);
    assert_eq!(hal::run_pump::kind_of_body(&[0xc1]), MethodKind::Mutate);
    assert_eq!(hal::pulse::CLASS, chibio_cq::Class::Deferred);
    assert_eq!(reactor::measure::CLASS, chibio_cq::Class::Lane("measure"));
}

#[test]
fn a_switch_off_is_applied_after_its_deadline_a_switch_on_is_not() {
    let dir = Dir::new();
    let fake = FakeHal::new();
    let (_srv, rec) = start_recording_hal(&dir, &fake);
    let r = hal_client(&dir).with_deadline(Duration::ZERO).device(&m0());

    r.set_outputs(LeaseId(1), &[OutputLevel::new(Output::Heat, 0.0)], None).unwrap();
    let e = r.set_outputs(LeaseId(1), &[OutputLevel::new(Output::Heat, 0.2)], None).unwrap_err();
    assert!(matches!(e, HalError::Timeout { .. }), "{e:?}");
    r.run_pump(LeaseId(1), PumpId::P1, Direction::Forward, Duration::ZERO, None).unwrap();
    let e = r.run_pump(LeaseId(1), PumpId::P1, Direction::Forward, Duration::from_secs(1), None).unwrap_err();
    assert!(matches!(e, HalError::Timeout { .. }), "{e:?}");
    r.stop_pumps(LeaseId(1)).unwrap();
    let e = r.pulse(LeaseId(1), Output::Uv, 1.0, Duration::from_secs(1), None).unwrap_err();
    assert!(matches!(e, HalError::Timeout { .. }), "{e:?}");

    // Only the switch-offs ran.
    let calls = fake.beh.calls();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls[0].starts_with("set_outputs") && calls[1].starts_with("run_pump") && calls[2].starts_with("stop_pumps"));
    // The dispatcher classified them by their arguments and refused the
    // expired switch-ons before dispatching them; every request took the
    // next number of its lease, the refused ones included.
    let seen: Vec<(MethodKind, u64)> = rec.seen.lock().unwrap().iter().map(|&(_, k, _, s)| (k, s)).collect();
    assert_eq!(seen, vec![(MethodKind::Safety, 1), (MethodKind::Safety, 3), (MethodKind::Safety, 5)]);
}

#[test]
fn the_sequence_number_increases_per_lease_across_threads_and_clones() {
    let dir = Dir::new();
    let fake = FakeHal::new();
    let (_srv, rec) = start_recording_hal(&dir, &fake);
    let client = hal_client(&dir);
    const THREADS: u64 = 8;
    const CALLS: u64 = 40;
    let handles: Vec<_> = (0..THREADS)
        .map(|t| {
            let c = client.clone();
            std::thread::spawn(move || {
                // Each thread through its own clone and handle; even
                // threads on lease 1, odd ones on lease 2.
                let r = c.device(&m0());
                let lease = LeaseId(1 + t % 2);
                for i in 0..CALLS {
                    match i % 4 {
                        0 => r.set_outputs(lease, &[OutputLevel::new(Output::Stir, 0.5)], None).unwrap(),
                        1 => r.run_pump(lease, PumpId::P1, Direction::Forward, Duration::from_millis(10), None).unwrap(),
                        2 => r.pulse(lease, Output::Uv, 0.5, Duration::from_millis(10), None).unwrap(),
                        _ => r.stop_pumps(lease).unwrap(),
                    }
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    let seen = rec.seen.lock().unwrap().clone();
    let mut per_lease: BTreeMap<u64, Vec<u64>> = BTreeMap::new();
    for (_, _, lease, seq) in &seen {
        per_lease.entry(*lease).or_default().push(*seq);
    }
    let n = THREADS / 2 * CALLS;
    for lease in [1, 2] {
        let mut s = per_lease[&lease].clone();
        s.sort_unstable();
        assert_eq!(s, (1..=n).collect::<Vec<_>>(), "lease {lease}");
    }
    assert_eq!(client.client().seq_counters().current(1), Some(n));

    // A confirmed release ends the numbering of its lease.
    client.device(&m0()).release(LeaseId(1)).unwrap();
    assert_eq!(client.client().seq_counters().current(1), None);
    client.device(&m0()).stop_pumps(LeaseId(1)).unwrap();
    assert_eq!(rec.seen.lock().unwrap().last().unwrap().3, 1);
    // A separate client has counters of its own (one client per process).
    let other = hal_client(&dir);
    other.device(&m0()).stop_pumps(LeaseId(2)).unwrap();
    assert_eq!(rec.seen.lock().unwrap().last().unwrap().3, 1);
}

// ---------------------------------------------------------------------
// Re-expanding the tables

/// A second expansion of the same tables: only ids, names and the
/// deadline expression, as another crate (chibio-rpc) would expand them.
macro_rules! names {
    (
        service $svc:ident { $($header:tt)* }
        $( $(#[$m:meta])* $id:literal $name:ident ( $($args:tt)* ) -> $out:ty [ $($attrs:tt)* ]; )*
    ) => {
        pub const SERVICE: &str = stringify!($svc);
        pub const NAMES: &[(u16, &str)] = &[$(($id, stringify!($name))),*];
    };
}

// A path to a local macro needs a `use` (as chibio-rpc would do).
pub(crate) use names;

mod hal_names {
    chibio_cq::hal_methods!(names);
}
mod reactor_names {
    chibio_cq::reactor_methods!(crate::names);
}
mod supervisor_names {
    chibio_cq::supervisor_methods!(names);
}

/// A callback with a parameter of its own (the tokens after the callback).
macro_rules! count {
    ($label:literal service $svc:ident { $($header:tt)* } $($rows:tt)*) => {
        pub const LABEL: &str = $label;
        pub fn rows() -> usize {
            [$(stringify!($rows)),*].iter().filter(|t| **t == ";").count()
        }
    };
}

mod hal_count {
    chibio_cq::hal_methods!(count, "hal rows");
}

#[test]
fn tables_expand_again_in_another_crate() {
    let from = |m: &[chibio_cq::service::MethodInfo]| m.iter().map(|m| (m.id, m.name)).collect::<Vec<_>>();
    assert_eq!(hal_names::NAMES, &from(hal::METHODS)[..]);
    assert_eq!(reactor_names::NAMES, &from(reactor::METHODS)[..]);
    assert_eq!(supervisor_names::NAMES, &from(supervisor::METHODS)[..]);
    assert_eq!((hal_names::SERVICE, reactor_names::SERVICE, supervisor_names::SERVICE), ("hal", "reactor", "supervisor"));
    assert_eq!(hal_count::LABEL, "hal rows");
    assert_eq!(hal_count::rows(), hal::METHODS.len());

    // Spot checks against docs/rpc-methods.md.
    assert_eq!(hal_names::NAMES.len(), 25);
    assert!(hal_names::NAMES.contains(&(14, "set_outputs")) && hal_names::NAMES.contains(&(44, "sim_snapshot")));
    assert_eq!(reactor_names::NAMES.len(), 16);
    assert!(reactor_names::NAMES.contains(&(30, "measure")));
    assert_eq!(supervisor_names::NAMES.len(), 19);
    assert!(supervisor_names::NAMES.contains(&(31, "script_info")));
    assert_eq!(hal::lanes(), Vec::<&str>::new());
    assert_eq!(reactor::lanes(), vec!["api", "lifecycle", "measure"]);
    assert_eq!(supervisor::lanes(), vec!["api", "experiment"]);
    assert_eq!(hal::scan::DEADLINE, Duration::from_secs(60));
    assert_eq!(reactor::deactivate_all::DEADLINE, Duration::from_secs(120));
    assert_eq!(supervisor::export_csv::DEADLINE, Duration::from_secs(120));
}

// ---------------------------------------------------------------------
// A service of this crate: Deferred replies, refusals, one-way messages
// and subscriptions through the generated layer.

pub mod demo_types {
    pub use chibio_cq::service::deadlines::*;
    pub use std::time::Duration;
    /// The demo's domain error.
    pub type DemoError = String;
}

mod demo {
    chibio_cq::service! {
        service demo { name: "demo", error: DemoError, types: [crate::demo_types] }
        /// Answered from a worker thread.
        1 later(x: u32) -> u32 [Deferred(worker), mutate, DEFAULT];
        /// Refused as stale.
        2 stale(lease: u64) -> () [Inline, mutate, DEFAULT, seq(lease)];
        /// Drops its reply.
        3 drop_it() -> () [Inline, always, DEFAULT];
        /// One-way.
        4 note(text: String) -> () [OneWay, always, DEFAULT];
        /// A subscription: `count` items.
        5 numbers(count: u32) -> u32 [Listen, read, DEFAULT];
        /// On a lane.
        6 lane(x: u32) -> u32 [Lane(slow), always, DEFAULT];
    }
}

struct DemoImpl {
    notes: Mutex<Vec<String>>,
    lane_thread: Mutex<Option<String>>,
    workers: AtomicUsize,
}

impl demo::Ops for DemoImpl {
    fn later(&self, call: chibio_cq::service::Call<demo::later::Request>, reply: chibio_cq::service::Reply<u32, String>) {
        self.workers.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            if call.args.x == 0 {
                reply.err("zero".into());
            } else {
                reply.ok(call.args.x * 2);
            }
        });
    }
    fn stale(&self, _call: chibio_cq::service::Call<demo::stale::Request>, reply: chibio_cq::service::Reply<(), String>) {
        reply.refuse(chibio_cq::RefuseReason::Stale);
    }
    fn drop_it(&self, _call: chibio_cq::service::Call<demo::drop_it::Request>, reply: chibio_cq::service::Reply<(), String>) {
        drop(reply);
    }
    fn note(&self, call: chibio_cq::service::Call<demo::note::Request>) {
        self.notes.lock().unwrap().push(call.args.text);
    }
    fn numbers(&self, call: chibio_cq::service::Call<demo::numbers::Request>, sink: chibio_cq::service::Sink<u32>) {
        std::thread::spawn(move || {
            for i in 0..call.args.count {
                sink.push(&i).unwrap();
            }
        });
    }
    fn lane(&self, call: chibio_cq::service::Call<demo::lane::Request>, reply: chibio_cq::service::Reply<u32, String>) {
        *self.lane_thread.lock().unwrap() = std::thread::current().name().map(str::to_string);
        reply.ok(call.args.x + 1);
    }
}

#[test]
fn a_service_generated_in_another_crate() {
    let dir = Dir::new();
    let path = dir.path("demo.sock");
    let imp = Arc::new(DemoImpl { notes: Mutex::new(vec![]), lane_thread: Mutex::new(None), workers: AtomicUsize::new(0) });
    let srv = demo::serve(demo::server_builder().listener(&path), imp.clone()).unwrap();
    let c = demo::Client::new(&path, "test");

    assert_eq!(c.later(21, None).unwrap(), 42);
    assert!(matches!(c.later(0, None), Err(CqCallError::Domain(e)) if e == "zero"));
    let e = c.stale(1, None).unwrap_err().into_domain_as_hal();
    assert!(matches!(e, HalError::Timeout { .. }), "{e:?}");
    let e = c.drop_it(None).unwrap_err().into_domain_as_hal();
    assert!(matches!(e, HalError::Unavailable { .. }), "{e:?}");
    assert_eq!(c.lane(1, None).unwrap(), 2);
    assert_eq!(imp.lane_thread.lock().unwrap().as_deref(), Some("cq-lane-slow"));

    c.note("hello".into()).unwrap();
    let mut l = c.numbers(3).unwrap();
    let mut got = vec![];
    while got.len() < 3 {
        if let Some(n) = l.next(Duration::from_secs(5)).unwrap() {
            got.push(n);
        }
    }
    assert_eq!(got, vec![0, 1, 2]);
    // The one-way note was sent before the listen; a later call on the
    // same connection is answered after it.
    c.later(1, None).unwrap();
    assert_eq!(*imp.notes.lock().unwrap(), vec!["hello".to_string()]);
    assert_eq!(demo::lanes(), vec!["slow"]);
    srv.shutdown();
}

/// The demo's domain error is a `String`; map its transport failures the
/// HAL's way to check the refusals.
trait AsHal {
    fn into_domain_as_hal(self) -> HalError;
}

impl AsHal for CqCallError<String> {
    fn into_domain_as_hal(self) -> HalError {
        match self {
            CqCallError::Transport { method, error } => CqCallError::<HalError>::Transport { method, error }.into_domain(),
            other => panic!("not a transport failure: {other:?}"),
        }
    }
}
