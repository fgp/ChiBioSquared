//! Shared test support: fixtures covering every DTO and enum variant, fake
//! implementations of the service traits, and a server/client harness.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::clock::EpochMs;
use chibio_api::control::*;
use chibio_api::data::*;
use chibio_api::fault::{ActiveFault, FaultId, FaultKind, FaultPhase, FaultSpec, FaultTarget, SimOutput, SimPump, SimSnapshot};
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::safety::{HeaterLock, HeaterLockReason, SafetyConfig};
use chibio_api::time::{ClockTrust, TimeSource, TimeStatus};
use chibio_api::vars::*;
use chibio_cq::services::{hal as hal_wire, manager as manager_wire, reactor as reactor_wire, supervisor as supervisor_wire};
use chibio_manager::api::{ControlClient, HalClient, ReactorsClient};
use chibio_manager::local::LocalConfig;
use chibio_manager::server::{Manager, ManagerConfig};

pub fn dev(s: impl Into<String>) -> DeviceId {
    DeviceId::new(s).unwrap()
}
pub fn m0() -> DeviceId {
    dev("49163623021729157794")
}
pub fn m2() -> DeviceId {
    dev("12296622731729157794")
}
pub fn vn(s: &str) -> VarName {
    VarName::new(s).unwrap()
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

pub fn heater_locks() -> Vec<HeaterLock> {
    vec![
        HeaterLock {
            reason: HeaterLockReason::OverTemperature { ir_c: 36.4, cutoff_c: 36.0 },
            since: EpochMs(1_000),
        },
        HeaterLock { reason: HeaterLockReason::OverTemperature { ir_c: 52.25, cutoff_c: 52.0 }, since: EpochMs(2_000) },
    ]
}

pub fn faults() -> Vec<FaultReason> {
    vec![
        FaultReason::DuplicateId { slots: vec![Slot::M1, Slot::M5] },
        FaultReason::OperationFailures { consecutive: 5, last_error: "EIO".into() },
        FaultReason::InternalThermometer { detail: "stuck".into() },
        FaultReason::InitFailed { detail: "no ack".into() },
        FaultReason::BusJam { detail: "ETIMEDOUT".into() },
    ]
}

pub fn full_info(id: &DeviceId) -> ReactorInfo {
    ReactorInfo {
        device_id: id.clone(),
        slot: Some(Slot::M0),
        state: ReactorState::Ready,
        led_version: Some(LedVersion::V2),
        boot_epoch: 7,
        leases: vec![LeaseInfo {
            id: LeaseId(41),
            holder: format!("{id}/thermostat"),
            resources: vec![Resource::Output(Output::Heat), Resource::Pump(PumpId::P3)],
            expires_in: Duration::from_millis(29_500),
        }],
        outputs: vec![
            OutputState { output: Output::Stir, level: 0.5, ttl_remaining: Some(Duration::from_millis(1250)), spinning_up: true },
            OutputState { output: Output::Led(Led::A), level: 0.0, ttl_remaining: None, spinning_up: false },
        ],
        pumps: vec![PumpRun { pump: PumpId::P2, direction: Direction::Reverse, remaining: Duration::from_millis(2500) }],
        pulses: vec![PulseRun { output: Output::Led(Led::D), level: 0.1, remaining: Duration::from_millis(11_500) }],
        heater_lock: Some(heater_locks().remove(0)),
        consecutive_failures: 2,
        last_ok: Some(EpochMs(1_796_743_800_123)),
    }
}

pub fn bare_info(id: &DeviceId, state: ReactorState) -> ReactorInfo {
    ReactorInfo {
        device_id: id.clone(),
        slot: None,
        state,
        led_version: None,
        boot_epoch: 0,
        leases: vec![],
        outputs: vec![],
        pumps: vec![],
        pulses: vec![],
        heater_lock: None,
        consecutive_failures: 0,
        last_ok: None,
    }
}

/// Covers every `ReactorState`, `FaultReason` and `HeaterLockReason`.
pub fn device_list() -> Vec<ReactorInfo> {
    let mut v = vec![full_info(&m0()), bare_info(&dev("absent-1"), ReactorState::Absent)];
    for (i, f) in faults().into_iter().enumerate() {
        v.push(bare_info(&dev(format!("faulted-{i}")), ReactorState::Faulted { reason: f }));
    }
    for (i, l) in heater_locks().into_iter().enumerate() {
        let mut info = full_info(&dev(format!("locked-{i}")));
        info.heater_lock = Some(l);
        info.led_version = Some(LedVersion::V1);
        v.push(info);
    }
    v
}

pub fn slot_statuses() -> Vec<SlotStatus> {
    vec![
        SlotStatus { slot: Slot::M0, content: SlotContent::Device { device_id: m0() } },
        SlotStatus { slot: Slot::M1, content: SlotContent::Empty },
        SlotStatus { slot: Slot::M2, content: SlotContent::Unidentified { detail: "bad id".into() } },
        SlotStatus { slot: Slot::M3, content: SlotContent::Duplicate { device_id: m2() } },
        SlotStatus { slot: Slot::M4, content: SlotContent::Jammed { device_id: Some(m2()), retry_in_s: 30 } },
        SlotStatus { slot: Slot::M5, content: SlotContent::Jammed { device_id: None, retry_in_s: 5 } },
    ]
}

/// Covers every `DeviceState`.
pub fn device_summaries() -> Vec<DeviceSummary> {
    vec![
        DeviceSummary { device_id: m0(), slot: Slot::M0, state: DeviceState::Ready, led_version: Some(LedVersion::V2) },
        DeviceSummary { device_id: m2(), slot: Slot::M2, state: DeviceState::Faulted, led_version: None },
        DeviceSummary { device_id: dev("absent-1"), slot: Slot::M7, state: DeviceState::Absent, led_version: Some(LedVersion::V1) },
    ]
}

pub fn hal_health() -> HalHealth {
    HalHealth {
        healthy: false,
        bus: Some(BusHealth {
            state: BusState::Degraded,
            mux_resets: 3,
            transient_errors: 17,
            failed_bursts: 1,
            unusable_for: Some(Duration::from_millis(5500)),
            last_error: Some("ETIMEDOUT".into()),
        }),
        watchdog: Some(WatchdogStatus { enabled: true, kicking: true, kicks: 123_456, stopped_reason: None }),
        slots: slot_statuses()
            .into_iter()
            .enumerate()
            .map(|(i, s)| SlotHealth {
                slot: s.slot,
                content: s.content,
                stuck: (i == 0).then(|| StuckExecutor {
                    current_op: Some("measure_spectrum".into()),
                    busy_for: Duration::from_millis(1500),
                    queue_len: 2,
                }),
            })
            .collect(),
        next: Some(Slot::M6),
    }
}

pub fn hal_info() -> HalInfo {
    HalInfo {
        backend: BackendKind::Sim,
        version: "0.1.0".into(),
        started_at: EpochMs(1_796_700_000_000),
        safety: SafetyConfig::default(),
    }
}

pub fn action_events() -> ActionEvents {
    ActionEvents {
        // Above 2^53: must survive the JSON round trip exactly.
        instance_id: 0xFEED_FACE_CAFE_BEEF,
        events: vec![
            ActionCompletion {
                seq: 4,
                tag: u64::MAX - 1,
                action: TimedAction::Pump { pump: PumpId::P2, direction: Direction::Reverse },
                requested: Duration::from_millis(2500),
                ran: Duration::from_millis(2503),
                age: Duration::from_millis(12),
                reason: CompletionReason::Completed,
            },
            ActionCompletion {
                seq: 5,
                tag: 7,
                action: TimedAction::Pulse { output: Output::Led(Led::D), level: 0.1 + 0.2 },
                requested: Duration::from_secs(12),
                ran: Duration::from_millis(3001),
                age: Duration::ZERO,
                reason: CompletionReason::LeaseLost,
            },
        ],
        truncated: true,
    }
}

pub fn lease_grant() -> LeaseGrant {
    LeaseGrant { lease: LeaseId(99), duration: Duration::from_secs(30), boot_epoch: 4 }
}

pub fn temperatures() -> Temperatures {
    Temperatures { internal: Some(30.25), external: None, ir: Some(30.1 + 0.2), ir_glitch: true }
}

pub fn spectrum_request() -> SpectrumRequest {
    SpectrumRequest {
        bands: vec![Band::Nm410, Band::Nm583, Band::Clear, Band::Nir, Band::Dark],
        gain: 4,
        steps: 99,
        illumination: vec![OutputLevel::new(Output::Led(Led::B), 0.25), OutputLevel::new(Output::Laser650, 1.0)],
        exclusive_optics: true,
    }
}

pub fn spectrum() -> Spectrum {
    Spectrum {
        readings: vec![BandReading { band: Band::Nm410, counts: 65535 }, BandReading { band: Band::Dark, counts: 0 }],
        gain: 4,
        steps: 99,
        saturated: true,
        slot: Slot::M7,
        boot_epoch: 12,
    }
}

pub fn var_snapshot() -> VarSnapshot {
    let meta = |name: &str, kind, ty, default: Value, owner| VarMeta {
        name: vn(name),
        kind,
        ty,
        unit: Some("C".into()),
        min: Some(0.0),
        max: Some(35.0),
        default,
        writable: true,
        record: true,
        persist: false,
        role: Some(VarRole::TemperatureSetpoint),
        owner,
        controlled_by: None,
        description: Some("a variable".into()),
        label: Some("Target".into()),
        group: Some("Heating".into()),
        advanced: true,
        choices: Vec::new(),
        step: Some(0.5),
        precision: Some(1),
        plot: Some("Temperature".into()),
        overview: true,
    };
    VarSnapshot {
        version: 77,
        taken_at: EpochMs(1_796_743_800_999),
        vars: vec![
            VarEntry {
                meta: meta("thermostat.target", VarKind::Input, VarType::Float, Value::Float(30.0), Owner::Script("thermostat".into())),
                value: Value::Float(0.1 + 0.2),
                updated: Some(EpochMs(9)),
            },
            VarEntry {
                meta: VarMeta { unit: None, min: None, max: None, role: None, description: None, label: None, group: None, advanced: false, step: None, precision: None, plot: None, overview: false, choices: vec![Value::Int(0), Value::Int(1)], ..meta("cycle.count", VarKind::Output, VarType::Int, Value::Int(0), Owner::Runtime) },
                value: Value::Int(-5),
                updated: None,
            },
            VarEntry { meta: meta("hw.heater.on", VarKind::Raw, VarType::Bool, Value::Bool(false), Owner::Manual(ManualSession::new("s1").unwrap())), value: Value::Bool(true), updated: None },
            VarEntry { meta: meta("device.name", VarKind::Info, VarType::String, Value::String(String::new()), Owner::None), value: Value::String("röttgen \"x\"".into()), updated: None },
        ],
    }
}

pub fn run_config() -> RunConfig {
    RunConfig {
        scripts: vec![
            ScriptSpec { name: "thermostat".into(), path: "std/thermostat.rhai".into() },
            ScriptSpec { name: "mine".into(), path: "lab/mine.rhai".into() },
        ],
    }
}

pub fn script_info() -> ScriptInfo {
    let opt = VarMeta {
        name: vn("cycle.mode"),
        kind: VarKind::Input,
        ty: VarType::String,
        unit: None,
        min: None,
        max: None,
        default: Value::String("off".into()),
        writable: true,
        record: false,
        persist: true,
        role: None,
        owner: Owner::Script("cycle".into()),
        controlled_by: None,
        description: None,
        label: Some("Mode".into()),
        group: Some("Regulation".into()),
        advanced: false,
        choices: vec![Value::String("off".into()), Value::String("turbidostat".into())],
        step: None,
        precision: None,
        plot: None,
        overview: false,
    };
    ScriptInfo {
        title: "Cycle".into(),
        description: "The cycle".into(),
        standard: true,
        needs: vec!["od_calibration".into()],
        owns: vec!["stir".into(), "pump1".into()],
        exports: vec![opt.clone(), VarMeta { kind: VarKind::Output, name: vn("cycle.od"), choices: Vec::new(), ..opt }],
        error: None,
    }
}

pub fn library_entries() -> Vec<LibraryEntry> {
    vec![
        LibraryEntry { path: "std/thermostat.rhai".into(), name: "thermostat".into(), mtime: EpochMs(1_796_743_800_123) },
        LibraryEntry { path: "mine/cycle.rhai".into(), name: "cycle".into(), mtime: EpochMs(5) },
    ]
}

pub fn config_check() -> ConfigCheck {
    ConfigCheck {
        errors: vec![ConfigIssue { script: Some("cycle".into()), message: "needs od_calibration".into() }],
        warnings: vec![ConfigIssue { script: None, message: "c2 and c3 both control uv".into() }],
    }
}

pub fn experiment_ref() -> ExperimentRef {
    ExperimentRef { folder: "2026-12-08T15-30-00_test".into(), path: "/data/experiments/2026-12-08T15-30-00_test".into(), name: "test".into() }
}

pub fn script_statuses() -> Vec<ScriptStatus> {
    let base = |name: &str, state| ScriptStatus {
        name: name.into(),
        state,
        sha256: "ab".repeat(32),
        owns: vec!["heater".into()],
        exports: vec![vn("thermostat.error"), vn("thermostat.target")],
        timers: vec![
            TimerStatus { handler: "on_timer".into(), period_s: Some(2.5), next_due_exp_s: 10.0 },
            TimerStatus { handler: "once".into(), period_s: None, next_due_exp_s: 11.5 },
        ],
        last_run: Some(HandlerRun { handler: "on_timer".into(), started: EpochMs(3), duration_s: 0.012, ok: true }),
        last_error: None,
    };
    let mut failed = base("c", ScriptState::Idle);
    failed.last_run = None;
    failed.last_error = Some(ScriptErrorInfo { message: "boom".into(), handler: Some("on_timer".into()), line: Some(3), column: Some(14), at: EpochMs(8) });
    vec![
        base("a", ScriptState::Loaded),
        base("b", ScriptState::Idle),
        base("d", ScriptState::InHandler { handler: "on_start".into(), since: EpochMs(4) }),
        failed,
    ]
}

/// One `ReactorStatus` per `RunState` variant.
pub fn status_variants() -> Vec<ReactorStatus> {
    let states = vec![
        RunState::WaitingForReactor { resume_pending: true },
        RunState::Idle { error: Some("no HAL".into()) },
        RunState::Idle { error: None },
        RunState::Joined,
        RunState::Paused { reason: "HAL down".into() },
    ];
    states
        .into_iter()
        .enumerate()
        .map(|(i, run_state)| ReactorStatus {
            device_id: m0(),
            name: if i % 2 == 0 { Some("Reactor 1".into()) } else { None },
            slot: Some(Slot::M0),
            hal_state: Some(if i == 0 { ReactorState::Faulted { reason: faults().remove(4) } } else { ReactorState::Ready }),
            led_version: Some(LedVersion::V1),
            boot_epoch: 3,
            heater_lock: if i == 1 { Some(heater_locks().remove(1)) } else { None },
            run_state,
            experiment: Some(experiment_ref()),
            joined: true,
            run_config: Some(run_config()),
            scripts: script_statuses(),
            t_exp: Some(12.5),
            segment: Some(2),
            t_tentative: true,
            last_checkpoint: Some(CheckpointInfo { seq: 10, at: EpochMs(11) }),
            last_flushed_seq: 123_456_789_012,
            alerts: vec!["clock unconfirmed".into()],
        })
        .collect()
}

pub fn ping_info() -> PingInfo {
    PingInfo { device_id: Some(m0()), pid: 4242, version: "0.1.0".into(), uptime_s: 12.5 }
}

pub fn history() -> HistoryRange {
    HistoryRange {
        from_t_exp: 0.0,
        to_t_exp: 10.0,
        bucket_s: 5.0,
        series: vec![RangeSeries {
            name: "hw.temp.ir".into(),
            points: vec![RangePoint { t_exp: 1.5, min: 30.5, max: 0.1 + 0.2, mean: 20.0, n: 3, tentative: true, unresolved: false }],
        }],
        last_seq: 77,
    }
}

pub fn variable_updates() -> VariableUpdates {
    VariableUpdates {
        updates: vec![VariableUpdate { seq: 5, t_exp: 2.5, t_tentative: false, name: "cycle.od".into(), value: Value::Float(0.1 + 0.2) }],
        last_seq: 5,
        truncated: false,
    }
}

/// Covers every `RecordBody` variant.
pub fn record_page() -> RecordPage {
    let mut values = BTreeMap::new();
    values.insert("hw.temp.ir".to_string(), Value::Float(30.5));
    values.insert("cycle.count".to_string(), Value::Int(3));
    values.insert("hw.stir.on".to_string(), Value::Bool(false));
    values.insert("device.label".to_string(), Value::String("x".into()));
    let rec = |seq, body| Record { seq, body, source: "thermostat".into(), slot: Some(Slot::M2), t_wall: EpochMs(100 + seq as i64), t_exp: seq as f64 / 2.0, t_tentative: seq % 2 == 1, segment: 1 };
    RecordPage {
        records: vec![
            rec(11, RecordBody::Sample { values }),
            rec(12, RecordBody::Event { event: "script_error".into(), data: serde_json::json!({"line": 3, "nested": {"a": [1, 2.5, null, "x"]}}) }),
            rec(13, RecordBody::ClockConfirmed { gap_s: 3600.5, true_resume_wall: EpochMs(1_796_743_800_000) }),
            rec(14, RecordBody::ClockUnresolved {}),
        ],
        last_seq: 14,
    }
}

pub fn measure_requests() -> Vec<MeasureRequest> {
    vec![
        MeasureRequest::Temperatures,
        MeasureRequest::Spectrum { request: spectrum_request() },
        MeasureRequest::Od { n: 5 },
        MeasureRequest::Fp { led: Output::Led(Led::H), bands: vec![Band::Nm510, Band::Nm550], gain: 8 },
    ]
}

pub fn measure_result_for(req: &MeasureRequest) -> MeasureResult {
    match req {
        MeasureRequest::Temperatures => MeasureResult::Temperatures { temperatures: temperatures() },
        MeasureRequest::Spectrum { .. } => MeasureResult::Spectrum { spectrum: spectrum() },
        MeasureRequest::Od { .. } => MeasureResult::Od { raw: 1234.5 },
        MeasureRequest::Fp { .. } => MeasureResult::Fp { counts: vec![10.0, 2.5, 3.25] },
    }
}

pub fn script_state_map() -> serde_json::Map<String, serde_json::Value> {
    match serde_json::json!({"count": 3, "ratio": 0.5, "name": "x", "list": [1, 2, {"a": null}], "flag": true}) {
        serde_json::Value::Object(m) => m,
        _ => unreachable!(),
    }
}

pub fn time_status() -> TimeStatus {
    TimeStatus {
        trust: ClockTrust::UserConfirmed,
        now: EpochMs(1_796_743_800_000),
        unconfirmed_since: Some(EpochMs(1)),
        newest_commit_wall: Some(EpochMs(2)),
        ntp_synchronized: false,
        last_confirmation: Some((EpochMs(3), TimeSource::User)),
    }
}

pub fn experiment_info(current: bool) -> ExperimentInfo {
    let mut names = BTreeMap::new();
    names.insert(m0(), "Reactor 1".to_string());
    ExperimentInfo {
        file: ExperimentFile {
            name: "test".into(),
            folder: "2026-12-08T15-30-00_test".into(),
            created: EpochMs(1_796_743_800_000),
            created_clock: ClockTrust::Synced,
            devices: vec![m0(), m2()],
            reactor_names: names,
            ended: if current { None } else { Some(EpochMs(1_796_747_400_000)) },
            notes: "notes".into(),
            default_config: Some(RunConfig::standard()),
        },
        path: "/data/experiments/2026-12-08T15-30-00_test".into(),
        db_path: "/data/experiments/2026-12-08T15-30-00_test/experiment.sqlite".into(),
        current,
    }
}

/// Covers every `ProcessState` and `RunState` variant.
pub fn reactor_entries() -> Vec<ReactorEntry> {
    let procs = vec![
        ProcessState::Starting,
        ProcessState::Running { pid: 31337 },
        ProcessState::Restarting { attempt: 3, next_in_s: 4.5, last_exit: "signal 11".into() },
        ProcessState::Stopped,
    ];
    procs
        .into_iter()
        .zip(status_variants())
        .enumerate()
        .map(|(i, (process, st))| ReactorEntry {
            device_id: dev(format!("entry-{i}")),
            slot: if i == 0 { None } else { Some(Slot::M3) },
            name: Some("n".into()),
            hal_state: if i == 1 { DeviceState::Absent } else { DeviceState::Ready },
            process,
            socket: format!("/tmp/chibio/reactor-entry-{i}.sock"),
            run_state: if i == 3 { None } else { Some(st.run_state) },
        })
        .collect()
}

pub fn system_health() -> SystemHealth {
    SystemHealth {
        hal_process: ProcessState::Running { pid: 100 },
        hal: Some(hal_health()),
        hal_info: Some(hal_info()),
        reactors: reactor_entries(),
        time: time_status(),
        experiment: Some(experiment_info(true)),
        supervisor_uptime_s: 99.5,
        version: "0.1.0".into(),
    }
}

// ---------------------------------------------------------------------------
// Fake behaviour (shared by the three fakes)
// ---------------------------------------------------------------------------

pub struct Beh<E> {
    pub calls: Mutex<Vec<String>>,
    pub delay: Mutex<Duration>,
    pub error: Mutex<Option<E>>,
    pub panic: AtomicBool,
    pub entered: AtomicUsize,
    pub finished: AtomicUsize,
}

impl<E: Clone> Beh<E> {
    pub fn new() -> Self {
        Beh {
            calls: Mutex::new(vec![]),
            delay: Mutex::new(Duration::ZERO),
            error: Mutex::new(None),
            panic: AtomicBool::new(false),
            entered: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
        }
    }

    /// Records the call, then panics / sleeps / fails as configured.
    pub fn enter(&self, what: String) -> Result<(), E> {
        self.calls.lock().unwrap().push(what);
        self.entered.fetch_add(1, Ordering::SeqCst);
        if self.panic.swap(false, Ordering::SeqCst) {
            panic!("fake handler panic");
        }
        let d = *self.delay.lock().unwrap();
        if !d.is_zero() {
            std::thread::sleep(d);
        }
        self.finished.fetch_add(1, Ordering::SeqCst);
        match self.error.lock().unwrap().clone() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    pub fn clear(&self) {
        self.calls.lock().unwrap().clear();
    }
    pub fn set_delay(&self, d: Duration) {
        *self.delay.lock().unwrap() = d;
    }
    pub fn set_error(&self, e: Option<E>) {
        *self.error.lock().unwrap() = e;
    }
}

// ---------------------------------------------------------------------------
// Fake HAL
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct FakeHal {
    pub beh: Arc<Beh<HalError>>,
}

impl FakeHal {
    pub fn new() -> Self {
        FakeHal { beh: Arc::new(Beh::new()) }
    }
}

pub struct FakeReactor {
    beh: Arc<Beh<HalError>>,
    id: DeviceId,
}

impl Controller for FakeHal {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        self.beh.enter("devices".into())?;
        Ok(device_summaries())
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(FakeReactor { beh: self.beh.clone(), id: id.clone() })
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        self.beh.enter("scan".into())?;
        Ok(device_summaries())
    }
    fn health(&self, from: Option<Slot>) -> HalResult<HalHealth> {
        self.beh.enter(format!("health {from:?}"))?;
        Ok(hal_health())
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        self.beh.enter("hal_info".into())?;
        Ok(hal_info())
    }
}

impl Reactor for FakeReactor {
    fn device_id(&self) -> &DeviceId {
        &self.id
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        self.beh.enter(format!("info {}", self.id))?;
        Ok(full_info(&self.id))
    }
    fn acquire(&self, holder: &str, resources: &[Resource], duration: Duration) -> HalResult<LeaseGrant> {
        self.beh.enter(format!("acquire {} {holder} {resources:?} {duration:?}", self.id))?;
        Ok(lease_grant())
    }
    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        self.beh.enter(format!("renew {} {lease:?} {duration:?}", self.id))?;
        Ok(lease_grant())
    }
    fn release(&self, lease: LeaseId) -> HalResult<()> {
        self.beh.enter(format!("release {} {lease:?}", self.id))
    }
    fn set_outputs(&self, lease: LeaseId, levels: &[OutputLevel], ttl: Option<Duration>) -> HalResult<()> {
        self.beh.enter(format!("set_outputs {} {lease:?} {levels:?} {ttl:?}", self.id))
    }
    fn run_pump(&self, lease: LeaseId, pump: PumpId, direction: Direction, duration: Duration, tag: Option<ActionTag>) -> HalResult<()> {
        self.beh.enter(format!("run_pump {} {lease:?} {pump:?} {direction:?} {duration:?} {tag:?}", self.id))
    }
    fn pulse(&self, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> HalResult<()> {
        self.beh.enter(format!("pulse {} {lease:?} {output:?} {level:?} {duration:?} {tag:?}", self.id))
    }
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        self.beh.enter(format!("wait_events {} {after_seq} {max_wait:?}", self.id))?;
        if after_seq == 0 {
            // Events are pending: a long poll that returns at once.
            return Ok(action_events());
        }
        // Nothing happens: the poll runs out its time.
        std::thread::sleep(max_wait);
        Ok(ActionEvents { instance_id: 0xFEED_FACE_CAFE_BEEF, events: vec![], truncated: false })
    }
    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        self.beh.enter(format!("stop_pumps {} {lease:?}", self.id))
    }
    fn read_temperatures(&self) -> HalResult<Temperatures> {
        self.beh.enter(format!("read_temperatures {}", self.id))?;
        Ok(temperatures())
    }
    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        self.beh.enter(format!("measure_spectrum {} {req:?}", self.id))?;
        Ok(spectrum())
    }
}

impl HalAdmin for FakeHal {
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32> {
        self.beh.enter(format!("force_release {device} {holder_prefix:?}"))?;
        Ok(3)
    }
    fn all_off(&self, device: &DeviceId) -> HalResult<()> {
        self.beh.enter(format!("all_off {device}"))
    }
    fn all_off_everywhere(&self) -> HalResult<()> {
        self.beh.enter("all_off_everywhere".into())
    }
    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo> {
        self.beh.enter(format!("reset_fault {device}"))?;
        Ok(full_info(device))
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()> {
        self.beh.enter(format!("reset_heater_lock {device}"))
    }
    fn sim_set_od(&self, device: &DeviceId, od: f64) -> HalResult<()> {
        self.beh.enter(format!("sim_set_od {device} {od}"))
    }
    fn fault_inject(&self, spec: FaultSpec) -> HalResult<FaultId> {
        self.beh.enter(format!("fault_inject {spec:?}"))?;
        Ok(FaultId(7))
    }
    fn fault_clear(&self, id: Option<FaultId>) -> HalResult<u32> {
        self.beh.enter(format!("fault_clear {id:?}"))?;
        Ok(2)
    }
    fn fault_list(&self) -> HalResult<Vec<ActiveFault>> {
        self.beh.enter("fault_list".into())?;
        Ok(vec![active_fault()])
    }
    fn sim_snapshot(&self, device: &DeviceId) -> HalResult<SimSnapshot> {
        self.beh.enter(format!("sim_snapshot {device}"))?;
        Ok(sim_snapshot(device))
    }
    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus> {
        self.beh.enter(format!("reprobe_slot {slot}"))?;
        Ok(SlotStatus { slot, content: SlotContent::Jammed { device_id: Some(m2()), retry_in_s: u64::MAX } })
    }
}

// ---------------------------------------------------------------------------
// Fake reactor control
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct FakeReactorControl {
    pub beh: Arc<Beh<ControlError>>,
    pub status_counter: Arc<AtomicUsize>,
    /// Extra work done inside `ping` (e.g. a nested blocking RPC).
    #[allow(clippy::type_complexity)]
    pub on_ping: Arc<Mutex<Option<Box<dyn Fn() -> ControlResult<()> + Send + Sync>>>>,
}

impl FakeReactorControl {
    pub fn new() -> Self {
        FakeReactorControl {
            beh: Arc::new(Beh::new()),
            status_counter: Arc::new(AtomicUsize::new(0)),
            on_ping: Arc::new(Mutex::new(None)),
        }
    }
}

impl ReactorControl for FakeReactorControl {
    fn ping(&self) -> ControlResult<PingInfo> {
        self.beh.enter("ping".into())?;
        if let Some(f) = self.on_ping.lock().unwrap().as_ref() {
            f()?;
        }
        Ok(ping_info())
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        self.beh.enter("status".into())?;
        let v = status_variants();
        let n = self.status_counter.fetch_add(1, Ordering::SeqCst);
        Ok(v[n % v.len()].clone())
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        self.beh.enter("variables".into())?;
        Ok(var_snapshot())
    }
    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        self.beh.enter(format!("set_variable {name} {value:?}"))?;
        Ok(value)
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.beh.enter(format!("manual_set {session} {name} {value:?}"))?;
        Ok(value)
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.beh.enter(format!("release_manual {session} {resource}"))
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.beh.enter(format!("manual_keepalive {session}"))?;
        Ok(vec!["heater".into()])
    }
    fn script_state(&self, script: &str) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        self.beh.enter(format!("script_state {script}"))?;
        Ok(script_state_map())
    }
    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        self.beh.enter(format!("validate_config {config:?}"))?;
        Ok(config_check())
    }
    fn join(&self, config: RunConfig) -> ControlResult<()> {
        self.beh.enter(format!("join {config:?}"))
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        self.beh.enter(format!("activate_script {name}"))
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        self.beh.enter(format!("deactivate_script {name}"))
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        self.beh.enter("deactivate_all".into())
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.beh.enter(format!("measure {request:?}"))?;
        Ok(measure_result_for(&request))
    }
    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        self.beh.enter(format!("join_experiment {experiment:?}"))
    }
    fn leave_experiment(&self) -> ControlResult<()> {
        self.beh.enter("leave_experiment".into())
    }
}

// ---------------------------------------------------------------------------
// Fake supervisor
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct FakeSupervisor {
    pub beh: Arc<Beh<ControlError>>,
    /// If set, the current experiment (and the only one listed).
    pub exp: Arc<Mutex<Option<ExperimentInfo>>>,
}

impl FakeSupervisor {
    pub fn new() -> Self {
        FakeSupervisor { beh: Arc::new(Beh::new()), exp: Arc::new(Mutex::new(None)) }
    }
}

impl ControlService for FakeSupervisor {
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        self.beh.enter("rescan".into())?;
        Ok(device_summaries())
    }
    fn presence_ping(&self) -> ControlResult<()> {
        self.beh.enter("presence_ping".into())
    }
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        self.beh.enter(format!("restart_reactor {device}"))
    }
    fn time_status(&self) -> ControlResult<TimeStatus> {
        self.beh.enter("time_status".into())?;
        Ok(time_status())
    }
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        self.beh.enter(format!("confirm_time {now:?}"))?;
        Ok(time_status())
    }
    fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        self.beh.enter(format!("set_reactor_name {device} {name:?}"))
    }
    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        self.beh.enter(format!("create_experiment {request:?}"))?;
        Ok(experiment_info(true))
    }
    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        self.beh.enter("current_experiment".into())?;
        if let Some(e) = self.exp.lock().unwrap().clone() {
            return Ok(Some(e));
        }
        Ok(Some(experiment_info(true)))
    }
    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        self.beh.enter("list_experiments".into())?;
        if let Some(e) = self.exp.lock().unwrap().clone() {
            return Ok(vec![e]);
        }
        Ok(vec![experiment_info(true), experiment_info(false)])
    }
    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        self.beh.enter("end_experiment".into())?;
        Ok(experiment_info(false))
    }
    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        self.beh.enter(format!("set_experiment_notes {experiment:?} {notes:?}"))?;
        let mut e = experiment_info(experiment.is_none());
        e.file.notes = notes;
        Ok(e)
    }
    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        self.beh.enter(format!("delete_experiment {experiment}"))
    }
    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        self.beh.enter(format!("experiment_state {experiment:?}"))?;
        Ok(experiment_state())
    }
    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        self.beh.enter(format!("export_csv {request:?}"))?;
        Ok(ExportResult { files: vec!["a.csv".into(), "b.csv".into()], rows: 1_000_000_000_000 })
    }
    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        self.beh.enter("library".into())?;
        Ok(library_entries())
    }
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        self.beh.enter(format!("script_info {path}"))?;
        if path == "nope" {
            return Err(ControlError::NotFound { what: path.into() });
        }
        Ok(script_info())
    }
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        self.beh.enter(format!("reset_fault {device}"))
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        self.beh.enter(format!("reset_heater_lock {device}"))
    }
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

/// A private socket directory with the fakes served over the command queue
/// (on their external sockets, as the stack serves them) and the manager in
/// front of them, started on demand.
pub struct Harness {
    pub dir: tempfile::TempDir,
    /// The manager's data root and script library.
    pub data: tempfile::TempDir,
}

impl Harness {
    pub fn new() -> Self {
        Harness { dir: tempfile::tempdir().unwrap(), data: tempfile::tempdir().unwrap() }
    }

    pub fn config(&self) -> ManagerConfig {
        ManagerConfig {
            socket_dir: self.dir.path().to_path_buf(),
            local: LocalConfig {
                data_root: self.data.path().to_path_buf(),
                script_dir: self.data.path().join("scripts"),
                system_script_dir: None,
            },
            workers: 2,
        }
    }

    /// The manager, in this process.
    pub fn start_manager(&self) -> Manager {
        Manager::start(self.config()).unwrap()
    }

    pub fn hal(&self) -> HalClient {
        HalClient::new(chibio_manager::hal_socket(self.dir.path()))
    }
    pub fn reactors(&self) -> ReactorsClient {
        ReactorsClient::new(chibio_manager::reactors_socket(self.dir.path()))
    }
    pub fn control(&self) -> ControlClient {
        ControlClient::new(chibio_manager::control_socket(self.dir.path()))
    }

    /// The HAL's external socket (served over the command queue).
    pub fn hal_path(&self) -> PathBuf {
        hal_wire::ext_socket_path(self.dir.path())
    }
    /// The reactor's external socket (served over the command queue).
    pub fn reactor_path(&self) -> PathBuf {
        reactor_wire::ext_socket_path(self.dir.path(), &m0())
    }
    /// The supervisor's external socket (served over the command queue).
    pub fn control_path(&self) -> PathBuf {
        supervisor_wire::ext_socket_path(self.dir.path())
    }

    pub fn start_hal(&self, hal: &FakeHal) -> chibio_cq::Server {
        let b = hal_wire::server_builder().ext_listener(self.hal_path());
        hal_wire::serve(b, Arc::new(hal_wire::SyncHal::new(Arc::new(hal.clone()), Arc::new(hal.clone())))).unwrap()
    }
    /// The fake served over the command queue, as the reactor process
    /// serves its table (on the external socket only).
    pub fn start_reactor(&self, rc: &FakeReactorControl) -> chibio_cq::Server {
        self.start_reactor_for(&m0(), rc)
    }
    pub fn start_reactor_for(&self, device: &DeviceId, rc: &FakeReactorControl) -> chibio_cq::Server {
        let b = reactor_wire::server_builder().ext_listener(reactor_wire::ext_socket_path(self.dir.path(), device));
        reactor_wire::serve(b, Arc::new(reactor_wire::SyncReactor::new(Arc::new(rc.clone())))).unwrap()
    }
    /// The fake served over the command queue, as the supervisor serves
    /// its table (on the external socket only).
    pub fn start_supervisor(&self, s: &FakeSupervisor) -> chibio_cq::Server {
        let b = supervisor_wire::server_builder().ext_listener(self.control_path());
        supervisor_wire::serve(b, Arc::new(supervisor_wire::SyncSupervisor::new(Arc::new(s.clone())))).unwrap()
    }

    /// Sends a presence notice to the manager, as the supervisor does.
    pub fn notify(&self, device: &DeviceId, presence: Presence) {
        let c = manager_wire::Client::new(manager_wire::socket_path(self.dir.path()), "test");
        c.reactor_presence(PresenceNotice { device: device.clone(), presence }).unwrap();
    }
}

// ---------------------------------------------------------------------------
// Fault injection DTOs
// ---------------------------------------------------------------------------

/// A spec that uses every kind of field (target, nested enums, schedule).
pub fn fault_spec() -> FaultSpec {
    use chibio_api::backend::TempSensor;
    use chibio_api::fault::{Burst, Schedule, SensorFault};
    FaultSpec {
        target: FaultTarget::Device { device: m0() },
        fault: FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Fixed { value: 1000.0 } },
        schedule: Schedule {
            start_after: Duration::from_millis(1500),
            duration: Some(Duration::from_secs(60)),
            burst: Some(Burst { on: Duration::from_secs(2), off: Duration::from_millis(500) }),
            probability: 0.25,
            count: Some(9),
        },
    }
}

pub fn active_fault() -> ActiveFault {
    ActiveFault { id: FaultId(7), spec: fault_spec(), phase: FaultPhase::Idle, hits: 3 }
}

pub fn sim_snapshot(device: &DeviceId) -> SimSnapshot {
    SimSnapshot {
        device: device.clone(),
        slot: Slot::M4,
        od: 0.1 + 0.2,
        volume_ml: 20.0,
        overflow_ml: 0.0,
        temp_c: 36.25,
        board_c: 36.0,
        ext_c: 35.5,
        ambient_c: 25.0,
        powered: true,
        outputs: vec![SimOutput { output: Output::Heat, raw: 1234, level: 0.3 }, SimOutput { output: Output::Led(Led::D), raw: 0, level: 0.0 }],
        pumps: vec![SimPump { pump: PumpId::P2, drive: chibio_api::backend::PumpDrive::Reverse, on_total_s: 12.5 }],
    }
}

pub fn experiment_state() -> ExperimentState {
    let at = |t: f64| ScriptTime { t_wall: EpochMs(100), t_exp: t, uncertain: true };
    let name = |n: &str| VarName::new(n).unwrap();
    ExperimentState {
        experiment: experiment_info(false),
        reactors: vec![ReactorSavedState {
            device: m0(),
            saved_at: Some(EpochMs(200)),
            scripts: vec![ExperimentScript {
                name: "thermostat".into(),
                title: "Thermostat".into(),
                description: String::new(),
                path: "std/thermostat.rhai".into(),
                sha256: "ab".repeat(32),
                file: "/data/experiments/x/scripts/std/thermostat.rhai".into(),
                runs: vec![
                    ScriptRun { on: at(1.0), off: Some(at(2.0)), off_by: Some("user".into()) },
                    ScriptRun { on: at(3.0), off: None, off_by: None },
                ],
                variables: vec![SavedVariable { name: name("thermostat.target"), value: Value::Float(30.0), meta: None }],
                state: serde_json::json!({"n": 3}).as_object().unwrap().clone(),
            }],
            variables: [(name("hw.temp.ir"), Value::Float(29.5))].into(),
        }],
    }
}
