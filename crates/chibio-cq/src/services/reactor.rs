//! A reactor process on the command queue: the wire layer generated from
//! [`reactor_methods!`](crate::reactor_methods!), the client adapter
//! [`ReactorClient`] (`ReactorControl`) and [`SyncReactor`], an [`Ops`]
//! over `ReactorControl`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chibio_api::control::{
    ControlResult, HistoryQuery, HistoryRange, LibraryScript, ReactorControl, RecordPage, RecordQuery, VariableUpdates,
};

use crate::service::{CallOptions, Call, CqCallError, Reply, answer_sync};

crate::reactor_methods!(crate::service);

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// The answer of the `ReactorControl` methods that are no longer on the
/// command queue (docs/rpc-methods.md: they move to the datastore and the
/// supervisor in WP5, and leave the trait then).
pub(crate) fn not_on_the_queue<T>(method: &str) -> ControlResult<T> {
    Err(ControlError::Internal { message: format!("{method}: not on the command queue") })
}

/// A reactor process over the command queue: implements
/// [`ReactorControl`]. Clones share the connections (one per thread).
#[derive(Clone, Debug)]
pub struct ReactorClient {
    client: Client,
}

impl ReactorClient {
    /// A client of the reactor at `path` (`reactor-<id>.sock`).
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        ReactorClient { client: Client::new(path, client_name) }
    }

    /// The adapter over an existing generated client.
    pub fn from_client(client: Client) -> Self {
        ReactorClient { client }
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides.
    pub fn with_options(&self, options: CallOptions) -> Self {
        ReactorClient { client: self.client.with_options(options) }
    }

    /// The same client with deadline `d` for every call (e.g. the
    /// supervisor's `LIVENESS` for `ping`).
    pub fn with_deadline(&self, d: Duration) -> Self {
        ReactorClient { client: self.client.with_deadline(d) }
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        self.client.path()
    }
}

impl ReactorControl for ReactorClient {
    fn ping(&self) -> ControlResult<PingInfo> {
        domain(self.client.ping(None))
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        domain(self.client.status(None))
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        domain(self.client.variables(None))
    }
    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        domain(self.client.set_variable(name.clone(), value, None))
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        domain(self.client.manual_set(session.clone(), name.clone(), value, None))
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        domain(self.client.release_manual(session.clone(), resource.to_string(), None))
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        domain(self.client.manual_keepalive(session.clone(), None))
    }
    fn script_state(&self, script: &str) -> ControlResult<JsonMap> {
        domain(self.client.script_state(script.to_string(), None))
    }
    fn join(&self, config: RunConfig) -> ControlResult<()> {
        domain(self.client.join(config, None))
    }
    fn library(&self) -> ControlResult<Vec<LibraryScript>> {
        not_on_the_queue("library")
    }
    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        domain(self.client.validate_config(config, None))
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        domain(self.client.activate_script(name.to_string(), None))
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        domain(self.client.deactivate_script(name.to_string(), None))
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        domain(self.client.deactivate_all(None))
    }
    fn history(&self, _query: HistoryQuery) -> ControlResult<HistoryRange> {
        not_on_the_queue("history")
    }
    fn variable_updates(&self, _after_seq: u64, _names: Vec<String>, _limit: u32) -> ControlResult<VariableUpdates> {
        not_on_the_queue("variable_updates")
    }
    fn records(&self, _query: RecordQuery) -> ControlResult<RecordPage> {
        not_on_the_queue("records")
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        domain(self.client.measure(request, None))
    }
    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        domain(self.client.join_experiment(experiment, None))
    }
    fn leave_experiment(&self) -> ControlResult<()> {
        domain(self.client.leave_experiment(None))
    }
}

/// [`Ops`] over a blocking [`ReactorControl`]: answers each method on the
/// thread that dispatches it (the dispatcher for `Inline`, the lane's
/// thread for `Lane`), with the deadline handling of
/// [`run_sync`](crate::service::run_sync). For tests and in-process fakes,
/// and a starting point for the reactor's server (WP6).
pub struct SyncReactor {
    inner: Arc<dyn ReactorControl>,
}

impl SyncReactor {
    /// Serves `inner`.
    pub fn new(inner: Arc<dyn ReactorControl>) -> Self {
        SyncReactor { inner }
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for SyncReactor {
    fn ping(&self, call: Call<ping::Request>, reply: R<PingInfo>) {
        answer_sync(call, reply, |_| self.inner.ping())
    }
    fn status(&self, call: Call<status::Request>, reply: R<ReactorStatus>) {
        answer_sync(call, reply, |_| self.inner.status())
    }
    fn variables(&self, call: Call<variables::Request>, reply: R<VarSnapshot>) {
        answer_sync(call, reply, |_| self.inner.variables())
    }
    fn set_variable(&self, call: Call<set_variable::Request>, reply: R<Value>) {
        answer_sync(call, reply, |a| self.inner.set_variable(&a.name, a.value))
    }
    fn manual_set(&self, call: Call<manual_set::Request>, reply: R<Value>) {
        answer_sync(call, reply, |a| self.inner.manual_set(&a.session, &a.name, a.value))
    }
    fn release_manual(&self, call: Call<release_manual::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.release_manual(&a.session, &a.resource))
    }
    fn manual_keepalive(&self, call: Call<manual_keepalive::Request>, reply: R<Vec<String>>) {
        answer_sync(call, reply, |a| self.inner.manual_keepalive(&a.session))
    }
    fn script_state(&self, call: Call<script_state::Request>, reply: R<JsonMap>) {
        answer_sync(call, reply, |a| self.inner.script_state(&a.script))
    }
    fn join(&self, call: Call<join::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.join(a.config))
    }
    fn validate_config(&self, call: Call<validate_config::Request>, reply: R<ConfigCheck>) {
        answer_sync(call, reply, |a| self.inner.validate_config(a.config))
    }
    fn activate_script(&self, call: Call<activate_script::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.activate_script(&a.name))
    }
    fn deactivate_script(&self, call: Call<deactivate_script::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.deactivate_script(&a.name))
    }
    fn deactivate_all(&self, call: Call<deactivate_all::Request>, reply: R<()>) {
        answer_sync(call, reply, |_| self.inner.deactivate_all())
    }
    fn join_experiment(&self, call: Call<join_experiment::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.join_experiment(a.experiment))
    }
    fn leave_experiment(&self, call: Call<leave_experiment::Request>, reply: R<()>) {
        answer_sync(call, reply, |_| self.inner.leave_experiment())
    }
    fn measure(&self, call: Call<measure::Request>, reply: R<MeasureResult>) {
        answer_sync(call, reply, |a| self.inner.measure(a.request))
    }
}
