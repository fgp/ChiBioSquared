//! tarpc service definitions: the sync traits of `chibio-api`, 1:1, with owned
//! arguments (docs/design.md, "Communication").

// The generated client / server methods add `self` and a context to every
// service method's arguments.
#![allow(clippy::too_many_arguments)]

use std::time::Duration;

use chibio_api::clock::EpochMs;
use chibio_api::control::*;
use chibio_api::fault::{ActiveFault, FaultId, FaultSpec, SimSnapshot};
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::time::TimeStatus;
use chibio_api::vars::{VarName, VarSnapshot, Value};

// ---------------------------------------------------------------------------
// Service definitions
// ---------------------------------------------------------------------------

/// The HAL (`hal.sock`): `Controller` + `Reactor` (per device) + `HalAdmin`.
#[tarpc::service]
pub trait HalService {
    // Controller
    async fn devices() -> HalResult<Vec<DeviceSummary>>;
    async fn scan() -> HalResult<Vec<DeviceSummary>>;
    async fn health(from: Option<Slot>) -> HalResult<HalHealth>;
    async fn hal_info() -> HalResult<HalInfo>;
    // Reactor
    async fn info(device: DeviceId) -> HalResult<ReactorInfo>;
    async fn acquire(device: DeviceId, holder: String, resources: Vec<Resource>, duration: Duration) -> HalResult<LeaseGrant>;
    async fn renew(device: DeviceId, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant>;
    async fn release(device: DeviceId, lease: LeaseId) -> HalResult<()>;
    async fn set_outputs(device: DeviceId, lease: LeaseId, levels: Vec<OutputLevel>, ttl: Option<Duration>) -> HalResult<()>;
    async fn run_pump(device: DeviceId, lease: LeaseId, pump: PumpId, direction: Direction, duration: Duration, tag: Option<ActionTag>) -> HalResult<()>;
    async fn pulse(device: DeviceId, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> HalResult<()>;
    async fn wait_events(device: DeviceId, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents>;
    async fn stop_pumps(device: DeviceId, lease: LeaseId) -> HalResult<()>;
    async fn read_temperatures(device: DeviceId) -> HalResult<Temperatures>;
    async fn measure_spectrum(device: DeviceId, request: SpectrumRequest) -> HalResult<Spectrum>;
    // HalAdmin
    async fn force_release(device: DeviceId, holder_prefix: Option<String>) -> HalResult<u32>;
    async fn all_off(device: DeviceId) -> HalResult<()>;
    async fn all_off_everywhere() -> HalResult<()>;
    async fn reset_fault(device: DeviceId) -> HalResult<ReactorInfo>;
    async fn reset_heater_lock(device: DeviceId) -> HalResult<()>;
    async fn reprobe_slot(slot: Slot) -> HalResult<SlotStatus>;
    async fn sim_set_od(device: DeviceId, od: f64) -> HalResult<()>;
    async fn fault_inject(spec: FaultSpec) -> HalResult<FaultId>;
    async fn fault_clear(id: Option<FaultId>) -> HalResult<u32>;
    async fn fault_list() -> HalResult<Vec<ActiveFault>>;
    async fn sim_snapshot(device: DeviceId) -> HalResult<SimSnapshot>;
}

/// One reactor process (`reactor-<id>.sock`): `ReactorControl`.
#[tarpc::service]
pub trait ReactorService {
    async fn ping() -> ControlResult<PingInfo>;
    async fn status() -> ControlResult<ReactorStatus>;
    async fn variables() -> ControlResult<VarSnapshot>;
    async fn set_variable(name: VarName, value: Value) -> ControlResult<Value>;
    async fn manual_set(session: ManualSession, name: VarName, value: Value) -> ControlResult<Value>;
    async fn release_manual(session: ManualSession, resource: String) -> ControlResult<()>;
    async fn manual_keepalive(session: ManualSession) -> ControlResult<Vec<String>>;
    async fn script_state(script: String) -> ControlResult<serde_json::Map<String, serde_json::Value>>;
    async fn join(config: RunConfig) -> ControlResult<()>;
    async fn activate_script(name: String) -> ControlResult<()>;
    async fn deactivate_script(name: String) -> ControlResult<()>;
    async fn deactivate_all() -> ControlResult<()>;
    async fn validate_config(config: RunConfig) -> ControlResult<ConfigCheck>;
    async fn measure(request: MeasureRequest) -> ControlResult<MeasureResult>;
    async fn join_experiment(experiment: ExperimentRef) -> ControlResult<()>;
    async fn leave_experiment() -> ControlResult<()>;
}

/// The supervisor (`control.sock`): `ControlService`.
#[tarpc::service]
pub trait SupervisorService {
    async fn list_reactors() -> ControlResult<Vec<ReactorEntry>>;
    async fn rescan() -> ControlResult<Vec<DeviceSummary>>;
    async fn health() -> ControlResult<SystemHealth>;
    async fn restart_reactor(device: DeviceId) -> ControlResult<()>;
    async fn time_status() -> ControlResult<TimeStatus>;
    async fn confirm_time(now: EpochMs) -> ControlResult<TimeStatus>;
    async fn set_reactor_name(device: DeviceId, name: Option<String>) -> ControlResult<()>;
    async fn create_experiment(request: CreateExperiment) -> ControlResult<ExperimentInfo>;
    async fn current_experiment() -> ControlResult<Option<ExperimentInfo>>;
    async fn list_experiments() -> ControlResult<Vec<ExperimentInfo>>;
    async fn end_experiment() -> ControlResult<ExperimentInfo>;
    async fn set_experiment_notes(experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo>;
    async fn delete_experiment(experiment: String) -> ControlResult<()>;
    async fn experiment_state(experiment: Option<String>) -> ControlResult<ExperimentState>;
    async fn export_csv(request: ExportRequest) -> ControlResult<ExportResult>;
    async fn library() -> ControlResult<Vec<LibraryEntry>>;
    async fn script_info(path: String) -> ControlResult<ScriptInfo>;
    async fn reset_fault(device: DeviceId) -> ControlResult<()>;
    async fn reset_heater_lock(device: DeviceId) -> ControlResult<()>;
}

