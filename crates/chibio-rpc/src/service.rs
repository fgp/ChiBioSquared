//! tarpc service definitions: the HAL's sync traits of `chibio-api`, 1:1, with owned
//! arguments. (The reactors and the supervisor are on the command queue since
//! WP6; the manager's generated tarpc services replace this in WP7.) (docs/design.md, "Communication").

// The generated client / server methods add `self` and a context to every
// service method's arguments.
#![allow(clippy::too_many_arguments)]

use std::time::Duration;

use chibio_api::fault::{ActiveFault, FaultId, FaultSpec, SimSnapshot};
use chibio_api::hal::*;
use chibio_api::ids::*;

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
