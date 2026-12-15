//! The supervisor on the command queue: the wire layer generated from
//! [`supervisor_methods!`](crate::supervisor_methods!), the client adapter
//! [`SupervisorClient`] (`ControlService`) and [`SyncSupervisor`], an
//! [`Ops`] over `ControlService`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chibio_api::control::{ControlResult, ControlService, HistoryQuery, HistoryRange};

use crate::service::{CallOptions, Call, CqCallError, Reply, answer_sync};

crate::supervisor_methods!(crate::service);

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// The supervisor over the command queue: implements [`ControlService`].
/// `library` and `script_info`, not on the trait yet (WP5), are on the
/// generated [`Client`] ([`SupervisorClient::client`]).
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
    fn list_reactors(&self) -> ControlResult<Vec<ReactorEntry>> {
        domain(self.client.list_reactors(None))
    }
    fn rescan(&self) -> ControlResult<ScanResult> {
        domain(self.client.rescan(None))
    }
    fn health(&self) -> ControlResult<SystemHealth> {
        domain(self.client.health(None))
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
    fn experiment_history(
        &self,
        _experiment: Option<String>,
        _device: &DeviceId,
        _query: HistoryQuery,
    ) -> ControlResult<HistoryRange> {
        super::reactor::not_on_the_queue("experiment_history")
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

/// The library calls a [`SyncSupervisor`] answers, which `ControlService`
/// doesn't have yet (WP5 adds them).
pub trait Library: Send + Sync {
    /// The script library, as paths.
    fn library(&self) -> ControlResult<Vec<LibraryEntry>>;
    /// One library script's declarations.
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo>;
}

/// [`Ops`] over a blocking [`ControlService`] (and, optionally, a
/// [`Library`]): answers each method on its lane's thread, with the
/// deadline handling of [`run_sync`](crate::service::run_sync). Without a
/// library, `library` and `script_info` answer `Internal`. For tests and
/// in-process fakes, and a starting point for the supervisor's server
/// (WP6).
pub struct SyncSupervisor {
    inner: Arc<dyn ControlService>,
    library: Option<Arc<dyn Library>>,
}

impl SyncSupervisor {
    /// Serves `inner`.
    pub fn new(inner: Arc<dyn ControlService>) -> Self {
        SyncSupervisor { inner, library: None }
    }

    /// Serves `library` and `script_info` from `library`.
    pub fn with_library(mut self, library: Arc<dyn Library>) -> Self {
        self.library = Some(library);
        self
    }

    fn lib(&self, method: &str) -> ControlResult<&dyn Library> {
        self.library.as_deref().ok_or_else(|| ControlError::Internal { message: format!("{method}: no library served") })
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for SyncSupervisor {
    fn list_reactors(&self, call: Call<list_reactors::Request>, reply: R<Vec<ReactorEntry>>) {
        answer_sync(call, reply, |_| self.inner.list_reactors())
    }
    fn rescan(&self, call: Call<rescan::Request>, reply: R<ScanResult>) {
        answer_sync(call, reply, |_| self.inner.rescan())
    }
    fn health(&self, call: Call<health::Request>, reply: R<SystemHealth>) {
        answer_sync(call, reply, |_| self.inner.health())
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
        answer_sync(call, reply, |_| self.lib("library")?.library())
    }
    fn script_info(&self, call: Call<script_info::Request>, reply: R<ScriptInfo>) {
        answer_sync(call, reply, |a| self.lib("script_info")?.script_info(&a.path))
    }
}
