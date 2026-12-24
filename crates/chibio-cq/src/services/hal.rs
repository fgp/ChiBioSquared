//! The HAL on the command queue: the wire layer generated from
//! [`hal_methods!`](crate::hal_methods!), the client adapter
//! [`HalClient`] (`Controller`, `HalAdmin`, and `Reactor` through
//! [`HalClient::device`]) and [`SyncHal`], an [`Ops`] over the blocking
//! traits.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chibio_api::hal::{Controller, HalAdmin, HalResult, Reactor};

use crate::service::{CallOptions, Call, CqCallError, Reply, answer_sync};

crate::hal_methods!(crate::service);

/// The stack's socket in `socket_dir` (reactor processes, the supervisor).
pub fn socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("hal.sock")
}

/// The external socket in `socket_dir` (the manager's forwarding,
/// `chibio-hal-client`).
pub fn ext_socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("hal.ext.sock")
}

// A `run_pump` / `pulse` caller without a deadline of its own passes
// `DEFAULT_START_DEADLINE`: the deadline these requests have by default.
const _: () = assert!(
    crate::service::deadlines::DEFAULT.as_nanos() == chibio_api::hal::DEFAULT_START_DEADLINE.as_nanos()
);

fn domain<T>(r: Result<T, CqCallError<HalError>>) -> HalResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// The HAL over the command queue, for the processes of the stack:
/// implements [`Controller`] and [`HalAdmin`]; [`HalClient::device`] (or
/// `Controller::reactor`) gives a [`Reactor`] per device. Clones share the
/// connections (one per thread) and the per-lease sequence counters, so a
/// process should create one and clone it.
#[derive(Clone, Debug)]
pub struct HalClient {
    client: Client,
}

impl HalClient {
    /// A client of the HAL at `path`; `client_name` appears in the HAL's
    /// logs (e.g. `reactor-<id>/adapters`).
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        HalClient { client: Client::new(path, client_name) }
    }

    /// The adapter over an existing generated client.
    pub fn from_client(client: Client) -> Self {
        HalClient { client }
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides (e.g. `info` and
    /// `health` at 3 s, as the reactor process uses them).
    pub fn with_options(&self, options: CallOptions) -> Self {
        HalClient { client: self.client.with_options(options) }
    }

    /// The same client with deadline `d` for every call (`wait_events`:
    /// for its margin).
    pub fn with_deadline(&self, d: Duration) -> Self {
        HalClient { client: self.client.with_deadline(d) }
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        self.client.path()
    }

    /// The [`Reactor`] of `id` (a concrete type, cheap to create).
    pub fn device(&self, id: &DeviceId) -> HalClientReactor {
        HalClientReactor { client: self.clone(), device: id.clone() }
    }
}

impl Controller for HalClient {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        domain(self.client.devices(None))
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(self.device(id))
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        domain(self.client.scan(None))
    }
    fn health(&self) -> HalResult<HalHealth> {
        domain(self.client.health(None))
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        domain(self.client.hal_info(None))
    }
}

impl HalAdmin for HalClient {
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32> {
        domain(self.client.force_release(device.clone(), holder_prefix.map(str::to_string), None))
    }
    fn all_off(&self, device: &DeviceId) -> HalResult<()> {
        domain(self.client.all_off(device.clone(), None))
    }
    fn all_off_everywhere(&self) -> HalResult<()> {
        domain(self.client.all_off_everywhere(None))
    }
    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo> {
        domain(self.client.reset_fault(device.clone(), None))
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()> {
        domain(self.client.reset_heater_lock(device.clone(), None))
    }
    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus> {
        domain(self.client.reprobe_slot(slot, None))
    }
    fn sim_set_od(&self, device: &DeviceId, od: f64) -> HalResult<()> {
        domain(self.client.sim_set_od(device.clone(), od, None))
    }
    fn fault_inject(&self, spec: FaultSpec) -> HalResult<FaultId> {
        domain(self.client.fault_inject(spec, None))
    }
    fn fault_clear(&self, id: Option<FaultId>) -> HalResult<u32> {
        domain(self.client.fault_clear(id, None))
    }
    fn fault_list(&self) -> HalResult<Vec<ActiveFault>> {
        domain(self.client.fault_list(None))
    }
    fn sim_snapshot(&self, device: &DeviceId) -> HalResult<SimSnapshot> {
        domain(self.client.sim_snapshot(device.clone(), None))
    }
}

/// The [`Reactor`] of one device, over a [`HalClient`].
#[derive(Clone, Debug)]
pub struct HalClientReactor {
    client: HalClient,
    device: DeviceId,
}

impl HalClientReactor {
    /// The same handle with deadline `d` for every call.
    pub fn with_deadline(&self, d: Duration) -> Self {
        HalClientReactor { client: self.client.with_deadline(d), device: self.device.clone() }
    }

    fn c(&self) -> &Client {
        &self.client.client
    }
}

impl Reactor for HalClientReactor {
    fn device_id(&self) -> &DeviceId {
        &self.device
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        domain(self.c().info(self.device.clone(), None))
    }
    fn acquire(&self, holder: &str, resources: &[Resource], duration: Duration) -> HalResult<LeaseGrant> {
        domain(self.c().acquire(self.device.clone(), holder.to_string(), resources.to_vec(), duration, None))
    }
    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        domain(self.c().renew(self.device.clone(), lease, duration, None))
    }
    fn release(&self, lease: LeaseId) -> HalResult<()> {
        let r = domain(self.c().release(self.device.clone(), lease, None));
        // Only a confirmed release ends the lease's numbering: after a
        // timeout the lease may still live, and restarting its count at 1
        // would make every later request `stale`.
        if r.is_ok() {
            self.c().seq_counters().forget(lease.0);
        }
        r
    }
    fn set_outputs(&self, lease: LeaseId, levels: &[OutputLevel], ttl: Option<Duration>) -> HalResult<()> {
        domain(self.c().set_outputs(self.device.clone(), lease, levels.to_vec(), ttl, None))
    }
    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Duration,
    ) -> HalResult<()> {
        domain(self.c().run_pump(self.device.clone(), lease, pump, direction, duration, tag, Some(deadline)))
    }
    fn pulse(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
        deadline: Duration,
    ) -> HalResult<()> {
        domain(self.c().pulse(self.device.clone(), lease, output, level, duration, tag, Some(deadline)))
    }
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        domain(self.c().wait_events(self.device.clone(), after_seq, max_wait, None))
    }
    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        domain(self.c().stop_pumps(self.device.clone(), lease, None))
    }
    fn read_temperatures(&self) -> HalResult<Temperatures> {
        domain(self.c().read_temperatures(self.device.clone(), None))
    }
    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        domain(self.c().measure_spectrum(self.device.clone(), req.clone(), None))
    }
}

/// [`Ops`] over the blocking traits: answers every method on the thread
/// that dispatches it (the dispatcher, for `Inline` and `Deferred`;
/// [`run_sync`](crate::service::run_sync)). For tests and in-process
/// fakes; the HAL's own server (`chibio-hal`) answers `Deferred` methods
/// from its executors. The sequence number is not checked.
pub struct SyncHal {
    controller: Arc<dyn Controller>,
    admin: Arc<dyn HalAdmin>,
}

impl SyncHal {
    /// Serves `controller` and `admin`.
    pub fn new(controller: Arc<dyn Controller>, admin: Arc<dyn HalAdmin>) -> Self {
        SyncHal { controller, admin }
    }

    fn dev(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        self.controller.reactor(id)
    }
}

type R<T> = Reply<T, HalError>;

/// The start deadline a timed action's request passes on: the time left
/// of its own (none: `Duration::MAX`).
fn start_deadline<A>(call: &Call<A>) -> Duration {
    call.deadline.map_or(Duration::MAX, crate::MonoNs::remaining)
}

impl Ops for SyncHal {
    fn devices(&self, call: Call<devices::Request>, reply: R<Vec<DeviceSummary>>) {
        answer_sync(call, reply, |_| self.controller.devices())
    }
    fn scan(&self, call: Call<scan::Request>, reply: R<Vec<DeviceSummary>>) {
        answer_sync(call, reply, |_| self.controller.scan())
    }
    fn health(&self, call: Call<health::Request>, reply: R<HalHealth>) {
        answer_sync(call, reply, |_| self.controller.health())
    }
    fn hal_info(&self, call: Call<hal_info::Request>, reply: R<HalInfo>) {
        answer_sync(call, reply, |_| self.controller.hal_info())
    }
    fn info(&self, call: Call<info::Request>, reply: R<ReactorInfo>) {
        answer_sync(call, reply, |a| self.dev(&a.device).info())
    }
    fn acquire(&self, call: Call<acquire::Request>, reply: R<LeaseGrant>) {
        answer_sync(call, reply, |a| self.dev(&a.device).acquire(&a.holder, &a.resources, a.duration))
    }
    fn renew(&self, call: Call<renew::Request>, reply: R<LeaseGrant>) {
        answer_sync(call, reply, |a| self.dev(&a.device).renew(a.lease, a.duration))
    }
    fn release(&self, call: Call<release::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.dev(&a.device).release(a.lease))
    }
    fn set_outputs(&self, call: Call<set_outputs::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.dev(&a.device).set_outputs(a.lease, &a.levels, a.ttl))
    }
    fn run_pump(&self, call: Call<run_pump::Request>, reply: R<()>) {
        let by = start_deadline(&call);
        answer_sync(call, reply, |a| self.dev(&a.device).run_pump(a.lease, a.pump, a.direction, a.duration, a.tag, by))
    }
    fn pulse(&self, call: Call<pulse::Request>, reply: R<()>) {
        let by = start_deadline(&call);
        answer_sync(call, reply, |a| self.dev(&a.device).pulse(a.lease, a.output, a.level, a.duration, a.tag, by))
    }
    fn wait_events(&self, call: Call<wait_events::Request>, reply: R<ActionEvents>) {
        answer_sync(call, reply, |a| self.dev(&a.device).wait_events(a.after_seq, a.max_wait))
    }
    fn stop_pumps(&self, call: Call<stop_pumps::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.dev(&a.device).stop_pumps(a.lease))
    }
    fn read_temperatures(&self, call: Call<read_temperatures::Request>, reply: R<Temperatures>) {
        answer_sync(call, reply, |a| self.dev(&a.device).read_temperatures())
    }
    fn measure_spectrum(&self, call: Call<measure_spectrum::Request>, reply: R<Spectrum>) {
        answer_sync(call, reply, |a| self.dev(&a.device).measure_spectrum(&a.request))
    }
    fn force_release(&self, call: Call<force_release::Request>, reply: R<u32>) {
        answer_sync(call, reply, |a| self.admin.force_release(&a.device, a.holder_prefix.as_deref()))
    }
    fn all_off(&self, call: Call<all_off::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.admin.all_off(&a.device))
    }
    fn all_off_everywhere(&self, call: Call<all_off_everywhere::Request>, reply: R<()>) {
        answer_sync(call, reply, |_| self.admin.all_off_everywhere())
    }
    fn reset_fault(&self, call: Call<reset_fault::Request>, reply: R<ReactorInfo>) {
        answer_sync(call, reply, |a| self.admin.reset_fault(&a.device))
    }
    fn reset_heater_lock(&self, call: Call<reset_heater_lock::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.admin.reset_heater_lock(&a.device))
    }
    fn reprobe_slot(&self, call: Call<reprobe_slot::Request>, reply: R<SlotStatus>) {
        answer_sync(call, reply, |a| self.admin.reprobe_slot(a.slot))
    }
    fn sim_set_od(&self, call: Call<sim_set_od::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.admin.sim_set_od(&a.device, a.od))
    }
    fn fault_inject(&self, call: Call<fault_inject::Request>, reply: R<FaultId>) {
        answer_sync(call, reply, |a| self.admin.fault_inject(a.spec))
    }
    fn fault_clear(&self, call: Call<fault_clear::Request>, reply: R<u32>) {
        answer_sync(call, reply, |a| self.admin.fault_clear(a.id))
    }
    fn fault_list(&self, call: Call<fault_list::Request>, reply: R<Vec<ActiveFault>>) {
        answer_sync(call, reply, |_| self.admin.fault_list())
    }
    fn sim_snapshot(&self, call: Call<sim_snapshot::Request>, reply: R<SimSnapshot>) {
        answer_sync(call, reply, |a| self.admin.sim_snapshot(&a.device))
    }
}
