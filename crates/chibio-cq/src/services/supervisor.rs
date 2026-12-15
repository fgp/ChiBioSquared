//! The supervisor on the command queue: the wire layer generated from
//! [`supervisor_methods!`](crate::supervisor_methods!), the client adapter
//! [`SupervisorClient`] (`ControlService`) and [`SyncSupervisor`], an
//! [`Ops`] over `ControlService`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chibio_api::control::{ControlResult, ControlService};

use crate::service::{CallOptions, Call, CqCallError, Reply, answer_sync};

crate::supervisor_methods!(crate::service);

/// The supervisor's stack socket in `socket_dir` (`control.sock`: the
/// reactors).
pub fn socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("control.sock")
}

/// The supervisor's external socket in `socket_dir` (`control.ext.sock`:
/// the outside clients, later the manager).
pub fn ext_socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("control.ext.sock")
}

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// The supervisor over the command queue: implements [`ControlService`].
#[derive(Clone, Debug)]
pub struct SupervisorClient {
    client: Client,
}

impl SupervisorClient {
    /// A client of the supervisor at `path` (`control.sock`).
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        SupervisorClient { client: Client::new(path, client_name) }
    }

    /// The adapter over an existing generated client.
    pub fn from_client(client: Client) -> Self {
        SupervisorClient { client }
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides.
    pub fn with_options(&self, options: CallOptions) -> Self {
        SupervisorClient { client: self.client.with_options(options) }
    }

    /// The same client with deadline `d` for every call.
    pub fn with_deadline(&self, d: Duration) -> Self {
        SupervisorClient { client: self.client.with_deadline(d) }
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        self.client.path()
    }
}

impl ControlService for SupervisorClient {
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        domain(self.client.rescan(None))
    }
    fn presence_ping(&self) -> ControlResult<()> {
        domain(self.client.presence_ping())
    }
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        domain(self.client.restart_reactor(device.clone(), None))
    }
    fn time_status(&self) -> ControlResult<TimeStatus> {
        domain(self.client.time_status(None))
    }
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        domain(self.client.confirm_time(now, None))
    }
    fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        domain(self.client.set_reactor_name(device.clone(), name, None))
    }
    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        domain(self.client.create_experiment(request, None))
    }
    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        domain(self.client.current_experiment(None))
    }
    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        domain(self.client.list_experiments(None))
    }
    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        domain(self.client.end_experiment(None))
    }
    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        domain(self.client.set_experiment_notes(experiment, notes, None))
    }
    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        domain(self.client.delete_experiment(experiment, None))
    }
    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        domain(self.client.export_csv(request, None))
    }
    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        domain(self.client.library(None))
    }
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        domain(self.client.script_info(path.to_string(), None))
    }
    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        domain(self.client.experiment_state(experiment, None))
    }
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        domain(self.client.reset_fault(device.clone(), None))
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        domain(self.client.reset_heater_lock(device.clone(), None))
    }
}

/// [`Ops`] over a blocking [`ControlService`]: answers each method on its
/// lane's thread, with the deadline handling of
/// [`run_sync`](crate::service::run_sync). The supervisor serves itself
/// through it; also for tests and in-process fakes.
pub struct SyncSupervisor {
    inner: Arc<dyn ControlService>,
}

impl SyncSupervisor {
    /// Serves `inner`.
    pub fn new(inner: Arc<dyn ControlService>) -> Self {
        SyncSupervisor { inner }
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for SyncSupervisor {
    fn rescan(&self, call: Call<rescan::Request>, reply: R<Vec<DeviceSummary>>) {
        answer_sync(call, reply, |_| self.inner.rescan())
    }
    fn presence_ping(&self, _call: Call<presence_ping::Request>) {
        if let Err(e) = self.inner.presence_ping() {
            tracing::warn!("presence_ping: {e}");
        }
    }
    fn restart_reactor(&self, call: Call<restart_reactor::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.restart_reactor(&a.device))
    }
    fn time_status(&self, call: Call<time_status::Request>, reply: R<TimeStatus>) {
        answer_sync(call, reply, |_| self.inner.time_status())
    }
    fn confirm_time(&self, call: Call<confirm_time::Request>, reply: R<TimeStatus>) {
        answer_sync(call, reply, |a| self.inner.confirm_time(a.now))
    }
    fn set_reactor_name(&self, call: Call<set_reactor_name::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.set_reactor_name(&a.device, a.name))
    }
    fn create_experiment(&self, call: Call<create_experiment::Request>, reply: R<ExperimentInfo>) {
        answer_sync(call, reply, |a| self.inner.create_experiment(a.request))
    }
    fn current_experiment(&self, call: Call<current_experiment::Request>, reply: R<Option<ExperimentInfo>>) {
        answer_sync(call, reply, |_| self.inner.current_experiment())
    }
    fn list_experiments(&self, call: Call<list_experiments::Request>, reply: R<Vec<ExperimentInfo>>) {
        answer_sync(call, reply, |_| self.inner.list_experiments())
    }
    fn end_experiment(&self, call: Call<end_experiment::Request>, reply: R<ExperimentInfo>) {
        answer_sync(call, reply, |_| self.inner.end_experiment())
    }
    fn set_experiment_notes(&self, call: Call<set_experiment_notes::Request>, reply: R<ExperimentInfo>) {
        answer_sync(call, reply, |a| self.inner.set_experiment_notes(a.experiment, a.notes))
    }
    fn delete_experiment(&self, call: Call<delete_experiment::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.delete_experiment(a.experiment))
    }
    fn experiment_state(&self, call: Call<experiment_state::Request>, reply: R<ExperimentState>) {
        answer_sync(call, reply, |a| self.inner.experiment_state(a.experiment))
    }
    fn export_csv(&self, call: Call<export_csv::Request>, reply: R<ExportResult>) {
        answer_sync(call, reply, |a| self.inner.export_csv(a.request))
    }
    fn reset_fault(&self, call: Call<reset_fault::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.reset_fault(&a.device))
    }
    fn reset_heater_lock(&self, call: Call<reset_heater_lock::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.reset_heater_lock(&a.device))
    }
    fn library(&self, call: Call<library::Request>, reply: R<Vec<LibraryEntry>>) {
        answer_sync(call, reply, |_| self.inner.library())
    }
    fn script_info(&self, call: Call<script_info::Request>, reply: R<ScriptInfo>) {
        answer_sync(call, reply, |a| self.inner.script_info(&a.path))
    }
}
