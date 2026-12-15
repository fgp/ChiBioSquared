//! A reactor process on the command queue: the wire layer generated from
//! [`reactor_methods!`](crate::reactor_methods!), the client adapter
//! [`ReactorClient`] (`ReactorControl`) and [`SyncReactor`], an [`Ops`]
//! over `ReactorControl`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chibio_api::control::{ControlResult, ReactorControl};

use crate::service::{CallOptions, Call, CqCallError, Reply, answer_sync};

crate::reactor_methods!(crate::service);

/// The stack's socket of `device`'s reactor process in `socket_dir`
/// (`reactor-<id>.sock`: the supervisor).
pub fn socket_path(socket_dir: &Path, device: &DeviceId) -> PathBuf {
    socket_dir.join(format!("reactor-{device}.sock"))
}

/// The external socket of `device`'s reactor process in `socket_dir`
/// (`reactor-<id>.ext.sock`: the outside clients, later the manager).
pub fn ext_socket_path(socket_dir: &Path, device: &DeviceId) -> PathBuf {
    socket_dir.join(format!("reactor-{device}.ext.sock"))
}

/// The lock file a reactor process holds for its whole life, with its pid
/// inside ([`crate::pidlock`]): at most one process per device.
pub fn lock_path(socket_dir: &Path, device: &DeviceId) -> PathBuf {
    socket_dir.join(format!("reactor-{device}.lock"))
}

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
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
    fn lifecycle_state(&self) -> ControlResult<LifecycleState> {
        domain(self.client.lifecycle_state(None))
    }
    fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        domain(self.client.set_value(key.to_string(), value, None))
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
    fn join(&self, request: JoinRequest) -> ControlResult<()> {
        domain(self.client.join(request, None))
    }
    fn resume(&self, chunk: ResumeChunk) -> ControlResult<()> {
        domain(self.client.resume(chunk, None))
    }
    fn run(&self, request: RunRequest) -> ControlResult<()> {
        domain(self.client.run(request, None))
    }
    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<()> {
        domain(self.client.stop(experiment.to_string(), generation, None))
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
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        domain(self.client.measure(request, None))
    }
}

/// [`Ops`] over a blocking [`ReactorControl`]: answers each method on the
/// thread that dispatches it (the dispatcher for `Inline`, the lane's
/// thread for `Lane`), with the deadline handling of
/// [`run_sync`](crate::service::run_sync). For tests and in-process fakes
/// (the reactor process serves its own `Ops`, `chibio_control`'s `Served`).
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
    fn lifecycle_state(&self, call: Call<lifecycle_state::Request>, reply: R<LifecycleState>) {
        answer_sync(call, reply, |_| self.inner.lifecycle_state())
    }
    fn set_value(&self, call: Call<set_value::Request>, reply: R<PlainValue>) {
        answer_sync(call, reply, |a| self.inner.set_value(&a.key, a.value))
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
        answer_sync(call, reply, |a| self.inner.join(a.request))
    }
    fn resume(&self, call: Call<resume::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.resume(a.chunk))
    }
    fn run(&self, call: Call<run::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.run(a.request))
    }
    fn stop(&self, call: Call<stop::Request>, reply: R<()>) {
        answer_sync(call, reply, |a| self.inner.stop(&a.experiment, a.generation))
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
    fn measure(&self, call: Call<measure::Request>, reply: R<MeasureResult>) {
        answer_sync(call, reply, |a| self.inner.measure(a.request))
    }
}
