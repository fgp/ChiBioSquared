//! Clients (docs/design.md, "Communication").
//!
//! Two layers:
//! * **async clients** ([`AsyncHalClient`], [`AsyncReactorClient`],
//!   [`AsyncSupervisorClient`]): one method per service method, owned
//!   arguments, returning the domain `Result`. They connect lazily, reconnect
//!   after a transport failure, apply per-method deadlines and never retry a
//!   call. Cheap to clone; clones share the connection.
//! * **blocking facades** ([`HalClient`], [`HalClientReactor`],
//!   [`ReactorClient`], [`SupervisorClient`]) that implement the sync traits
//!   of `chibio-api` and are used from plain threads. They run the async
//!   client on an RPC runtime and wait for the result. They are safe to call
//!   from any thread, including RPC handlers on tokio's blocking pool: inside
//!   a tokio context the call runs on a separate helper runtime (see
//!   `block`). Async code should still use the async clients.
//!
//! Error mapping ([`crate::error`]): deadline expiry is `Timeout`; connect
//! failure, a broken or closed connection is `Unavailable`; a server that
//! rejects a request is `Internal`; domain errors arrive unchanged.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_api::clock::EpochMs;
use chibio_api::control::*;
use chibio_api::fault::{ActiveFault, FaultId, FaultSpec, SimSnapshot};
use chibio_api::hal::*;
use chibio_api::ids::*;
use chibio_api::time::TimeStatus;
use chibio_api::vars::{VarName, VarSnapshot, Value};
use futures::future::BoxFuture;
use tarpc::client::RpcError;
use tarpc::tokio_serde::formats::Json;
use tokio::runtime::Handle;

use crate::deadlines::*;
use crate::error::RpcErrorKind;
use crate::service::{HalServiceClient, ReactorServiceClient, SupervisorServiceClient};

/// Extra time the outer safety timeout allows beyond the call's deadline
/// (tarpc normally reports the expiry itself).
const GRACE: Duration = Duration::from_millis(250);

/// Connection and deadline settings of a client.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// Time allowed for connecting (also bounded by the call's deadline).
    /// Default 1 s.
    pub connect_timeout: Duration,
    /// If set, replaces the default deadline of every method.
    pub deadline: Option<Duration>,
    /// Per-method deadlines (by trait method name, e.g. `"measure_spectrum"`),
    /// taking precedence over [`ClientOptions::deadline`].
    pub method_deadlines: HashMap<String, Duration>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions { connect_timeout: Duration::from_secs(1), deadline: None, method_deadlines: HashMap::new() }
    }
}

impl ClientOptions {
    /// The deadline for `method`, whose group default is `default`.
    pub fn deadline_for(&self, method: &str, default: Duration) -> Duration {
        self.method_deadlines.get(method).copied().or(self.deadline).unwrap_or(default)
    }
}

// ---------------------------------------------------------------------------
// Connection handling
// ---------------------------------------------------------------------------

/// A tarpc client type that can connect to a Unix socket.
pub(crate) trait Connect: Clone + Send + Sync + 'static {
    /// Connects and spawns the dispatch task. The returned flag is set when
    /// the dispatch task ends, i.e. the connection is dead.
    fn connect(path: PathBuf) -> BoxFuture<'static, io::Result<(Self, Arc<AtomicBool>)>>;
}

macro_rules! impl_connect {
    ($client:ty) => {
        impl Connect for $client {
            fn connect(path: PathBuf) -> BoxFuture<'static, io::Result<(Self, Arc<AtomicBool>)>> {
                Box::pin(async move {
                    let transport = tarpc::serde_transport::unix::connect(&path, Json::default).await?;
                    let new = <$client>::new(tarpc::client::Config::default(), transport);
                    let closed = Arc::new(AtomicBool::new(false));
                    let flag = closed.clone();
                    let dispatch = new.dispatch;
                    tokio::spawn(async move {
                        let _ = dispatch.await;
                        flag.store(true, Ordering::SeqCst);
                    });
                    Ok((new.client, closed))
                })
            }
        }
    };
}
impl_connect!(HalServiceClient);
impl_connect!(ReactorServiceClient);
impl_connect!(SupervisorServiceClient);

struct State<C> {
    generation: u64,
    conn: Option<(C, Arc<AtomicBool>)>,
}

/// A lazily connected, reconnecting channel to one server.
pub(crate) struct Link<C, E> {
    path: Arc<PathBuf>,
    state: Arc<tokio::sync::Mutex<State<C>>>,
    opts: Arc<ClientOptions>,
    _error: PhantomData<fn() -> E>,
}

impl<C, E> Clone for Link<C, E> {
    fn clone(&self) -> Self {
        Link { path: self.path.clone(), state: self.state.clone(), opts: self.opts.clone(), _error: PhantomData }
    }
}

impl<C: Connect, E: RpcErrorKind> Link<C, E> {
    fn new(path: PathBuf) -> Self {
        Link {
            path: Arc::new(path),
            state: Arc::new(tokio::sync::Mutex::new(State { generation: 0, conn: None })),
            opts: Arc::new(ClientOptions::default()),
            _error: PhantomData,
        }
    }

    fn with_options(&self, opts: ClientOptions) -> Self {
        Link { opts: Arc::new(opts), ..self.clone() }
    }

    /// The connection, (re)established if there is none or it is dead.
    async fn client(&self, deadline: Instant) -> Result<(C, u64), E> {
        // Waiting for the lock (another caller may be connecting for up to
        // `connect_timeout`) counts against the call's deadline too.
        let mut st = match tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), self.state.lock()).await {
            Ok(st) => st,
            Err(_) => return Err(E::timeout(format!("waiting to connect to {} timed out", self.path.display()))),
        };
        if let Some((c, closed)) = &st.conn {
            if !closed.load(Ordering::SeqCst) {
                return Ok((c.clone(), st.generation));
            }
            st.conn = None;
        }
        let budget = self.opts.connect_timeout.min(deadline.saturating_duration_since(Instant::now()));
        let path = (*self.path).clone();
        match tokio::time::timeout(budget, C::connect(path)).await {
            Ok(Ok((c, closed))) => {
                st.generation += 1;
                st.conn = Some((c.clone(), closed));
                Ok((c, st.generation))
            }
            Ok(Err(e)) => Err(E::unavailable(format!("cannot connect to {}: {e}", self.path.display()))),
            Err(_) => Err(E::timeout(format!("connecting to {} timed out", self.path.display()))),
        }
    }

    async fn drop_connection(&self, generation: u64) {
        // Bounded: a connect in progress holds the lock. If it is not free
        // soon, leave the dead connection to the `closed` check of the next
        // `client` call.
        let Ok(mut st) = tokio::time::timeout(GRACE, self.state.lock()).await else {
            return;
        };
        if st.generation == generation {
            st.conn = None;
        }
    }

    /// One call, no retries. `f` performs the tarpc call with the given
    /// context.
    async fn call<T, F, Fut>(&self, method: &'static str, default: Duration, f: F) -> Result<T, E>
    where
        F: FnOnce(C, tarpc::context::Context) -> Fut,
        Fut: Future<Output = Result<Result<T, E>, RpcError>>,
    {
        let total = self.opts.deadline_for(method, default);
        self.call_total(method, total, f).await
    }

    /// [`call`](Self::call) with the total deadline given (for calls that
    /// are meant to take long, like long polls).
    async fn call_total<T, F, Fut>(&self, method: &'static str, total: Duration, f: F) -> Result<T, E>
    where
        F: FnOnce(C, tarpc::context::Context) -> Fut,
        Fut: Future<Output = Result<Result<T, E>, RpcError>>,
    {        let deadline = Instant::now() + total;
        let (client, generation) = self.client(deadline).await?;
        let mut ctx = tarpc::context::current();
        ctx.deadline = deadline;
        let outer = tokio::time::Instant::from_std(deadline + GRACE);
        match tokio::time::timeout_at(outer, f(client, ctx)).await {
            Ok(Ok(domain)) => domain,
            Ok(Err(RpcError::DeadlineExceeded)) | Err(_) => {
                Err(E::timeout(format!("{method}: deadline of {total:?} exceeded")))
            }
            // The server throttles a connection above its in-flight limit by
            // rejecting the excess request without running it.
            Ok(Err(RpcError::Server(e))) if e.kind == io::ErrorKind::WouldBlock => {
                Err(E::unavailable(format!("{method}: server busy (too many requests in flight): {e}")))
            }
            Ok(Err(RpcError::Server(e))) => Err(E::internal(format!("{method}: server error: {e}"))),
            Ok(Err(e)) => {
                self.drop_connection(generation).await;
                Err(E::unavailable(format!("{method}: {e}")))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Async clients
// ---------------------------------------------------------------------------

macro_rules! async_client {
    (
        $(#[$meta:meta])*
        $name:ident, $client:ty, $err:ty;
        $( $method:ident ( $($arg:ident : $aty:ty),* ) -> $ret:ty = $deadline:expr; )*
    ) => {
        $(#[$meta])*
        #[derive(Clone)]
        pub struct $name {
            link: Link<$client, $err>,
        }

        impl $name {
            /// A client for the server on `socket`. Connects on the first call.
            pub fn new(socket: impl Into<PathBuf>) -> Self {
                $name { link: Link::new(socket.into()) }
            }

            /// A client sharing this connection but with other options.
            pub fn with_options(&self, options: ClientOptions) -> Self {
                $name { link: self.link.with_options(options) }
            }

            /// A client sharing this connection whose every call has the
            /// deadline `deadline` instead of the method defaults.
            pub fn with_deadline(&self, deadline: Duration) -> Self {
                let mut o = (*self.link.opts).clone();
                o.deadline = Some(deadline);
                self.with_options(o)
            }

            /// The socket path.
            pub fn socket(&self) -> &Path {
                &self.link.path
            }

            $(
                pub async fn $method(&self $(, $arg: $aty)*) -> Result<$ret, $err> {
                    self.link
                        .call(stringify!($method), $deadline, move |c, ctx| async move { c.$method(ctx $(, $arg)*).await })
                        .await
                }
            )*
        }
    };
}

async_client! {
    /// Async client of the HAL (`hal.sock`); all `Controller`, `Reactor` and
    /// `HalAdmin` operations, the device as first argument where needed.
    AsyncHalClient, HalServiceClient, HalError;
    devices() -> Vec<DeviceSummary> = DEFAULT;
    scan() -> Vec<DeviceSummary> = SCAN;
    health(from: Option<Slot>) -> HalHealth = DEFAULT;
    hal_info() -> HalInfo = DEFAULT;
    info(device: DeviceId) -> ReactorInfo = DEFAULT;
    acquire(device: DeviceId, holder: String, resources: Vec<Resource>, duration: Duration) -> LeaseGrant = DEFAULT;
    renew(device: DeviceId, lease: LeaseId, duration: Duration) -> LeaseGrant = DEFAULT;
    release(device: DeviceId, lease: LeaseId) -> () = DEFAULT;
    set_outputs(device: DeviceId, lease: LeaseId, levels: Vec<OutputLevel>, ttl: Option<Duration>) -> () = DEFAULT;
    run_pump(device: DeviceId, lease: LeaseId, pump: PumpId, direction: Direction, duration: Duration, tag: Option<ActionTag>) -> () = DEFAULT;
    pulse(device: DeviceId, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> () = DEFAULT;
    stop_pumps(device: DeviceId, lease: LeaseId) -> () = DEFAULT;
    read_temperatures(device: DeviceId) -> Temperatures = DEFAULT;
    measure_spectrum(device: DeviceId, request: SpectrumRequest) -> Spectrum = DEFAULT;
    force_release(device: DeviceId, holder_prefix: Option<String>) -> u32 = DEFAULT;
    all_off(device: DeviceId) -> () = DEFAULT;
    all_off_everywhere() -> () = DEFAULT;
    reset_fault(device: DeviceId) -> ReactorInfo = SCAN;
    reset_heater_lock(device: DeviceId) -> () = DEFAULT;
    reprobe_slot(slot: Slot) -> SlotStatus = SCAN;
    sim_set_od(device: DeviceId, od: f64) -> () = DEFAULT;
    fault_inject(spec: FaultSpec) -> FaultId = DEFAULT;
    fault_clear(id: Option<FaultId>) -> u32 = DEFAULT;
    fault_list() -> Vec<ActiveFault> = DEFAULT;
    sim_snapshot(device: DeviceId) -> SimSnapshot = DEFAULT;
}

impl AsyncHalClient {
    /// `Reactor::wait_events`, a long poll: the call's deadline is
    /// `max_wait` plus a margin (`deadlines::EVENT_WAIT_MARGIN`, or the
    /// margin set by `with_deadline` / `method_deadlines["wait_events"]`).
    pub async fn wait_events(&self, device: DeviceId, after_seq: u64, max_wait: Duration) -> Result<ActionEvents, HalError> {
        let total = max_wait + self.link.opts.deadline_for("wait_events", EVENT_WAIT_MARGIN);
        self.link
            .call_total("wait_events", total, move |c, ctx| async move { c.wait_events(ctx, device, after_seq, max_wait).await })
            .await
    }
}

async_client! {
    /// Async client of a reactor process (`reactor-<id>.sock`).
    AsyncReactorClient, ReactorServiceClient, ControlError;
    ping() -> PingInfo = DEFAULT;
    status() -> ReactorStatus = DEFAULT;
    variables() -> VarSnapshot = DEFAULT;
    set_variable(name: VarName, value: Value) -> Value = DEFAULT;
    manual_set(session: ManualSession, name: VarName, value: Value) -> Value = DEFAULT;
    release_manual(session: ManualSession, resource: String) -> () = DEFAULT;
    manual_keepalive(session: ManualSession) -> Vec<String> = DEFAULT;
    script_state(script: String) -> serde_json::Map<String, serde_json::Value> = DEFAULT;
    join(config: RunConfig) -> () = DEFAULT;
    activate_script(name: String) -> () = DEFAULT;
    deactivate_script(name: String) -> () = STOP;
    deactivate_all() -> () = STOP;
    validate_config(config: RunConfig) -> ConfigCheck = DEFAULT;
    measure(request: MeasureRequest) -> MeasureResult = MEASURE;
    join_experiment(experiment: ExperimentRef) -> () = STOP;
    leave_experiment() -> () = STOP;
}

async_client! {
    /// Async client of the supervisor (`control.sock`).
    AsyncSupervisorClient, SupervisorServiceClient, ControlError;
    list_reactors() -> Vec<ReactorEntry> = DEFAULT;
    rescan() -> Vec<DeviceSummary> = SCAN;
    health() -> SystemHealth = DEFAULT;
    restart_reactor(device: DeviceId) -> () = DEFAULT;
    time_status() -> TimeStatus = DEFAULT;
    confirm_time(now: EpochMs) -> TimeStatus = DEFAULT;
    set_reactor_name(device: DeviceId, name: Option<String>) -> () = DEFAULT;
    create_experiment(request: CreateExperiment) -> ExperimentInfo = DEFAULT;
    current_experiment() -> Option<ExperimentInfo> = DEFAULT;
    list_experiments() -> Vec<ExperimentInfo> = DEFAULT;
    end_experiment() -> ExperimentInfo = LONG;
    set_experiment_notes(experiment: Option<String>, notes: String) -> ExperimentInfo = DEFAULT;
    delete_experiment(experiment: String) -> () = DEFAULT;
    experiment_state(experiment: Option<String>) -> ExperimentState = DEFAULT;
    export_csv(request: ExportRequest) -> ExportResult = LONG;
    library() -> Vec<LibraryEntry> = DEFAULT;
    script_info(path: String) -> ScriptInfo = DEFAULT;
    reset_fault(device: DeviceId) -> () = SCAN;
    reset_heater_lock(device: DeviceId) -> () = DEFAULT;
}

// ---------------------------------------------------------------------------
// Blocking facades
// ---------------------------------------------------------------------------

/// Runs `fut` and waits for its result on the calling thread.
///
/// * From a plain thread (the normal case): `fut` runs on the facade's
///   runtime `rt`.
/// * From a thread inside a tokio runtime context (an async task, a
///   `spawn_blocking` thread such as an RPC handler, a `block_on`): `fut` runs
///   on the separate helper runtime ([`crate::runtime::facade_helper_handle`]),
///   never on the caller's runtime, so blocking the caller cannot starve the
///   call. On a multi-thread runtime the wait goes through
///   `tokio::task::block_in_place`, which moves a worker's other tasks to
///   another thread (a no-op on `spawn_blocking` threads). On a
///   current-thread runtime the wait blocks that runtime for the length of
///   the call: its other tasks stall, but nothing deadlocks. Async code should
///   still prefer the async clients.
fn block<T, E, Fut>(rt: &Handle, fut: Fut) -> Result<T, E>
where
    T: Send + 'static,
    E: RpcErrorKind,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task = async move {
        let _ = tx.send(fut.await);
    };
    let wait = move || rx.recv().unwrap_or_else(|_| Err(E::unavailable("the RPC runtime has shut down".to_string())));
    match Handle::try_current() {
        Err(_) => {
            rt.spawn(task);
            wait()
        }
        Ok(current) => {
            crate::runtime::facade_helper_handle().spawn(task);
            match current.runtime_flavor() {
                tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(wait),
                _ => wait(),
            }
        }
    }
}

macro_rules! facade_common {
    ($name:ident, $async:ident) => {
        impl $name {
            /// A client for `socket` on the process-global RPC runtime.
            pub fn new(socket: impl Into<PathBuf>) -> Self {
                Self::with_runtime(socket, crate::runtime::global_handle())
            }

            /// A client for `socket` using the given RPC runtime.
            pub fn with_runtime(socket: impl Into<PathBuf>, rt: Handle) -> Self {
                $name { inner: $async::new(socket), rt }
            }

            /// A client sharing this connection with other options.
            pub fn with_options(&self, options: ClientOptions) -> Self {
                $name { inner: self.inner.with_options(options), rt: self.rt.clone() }
            }

            /// A client sharing this connection whose every call has the
            /// deadline `deadline`.
            pub fn with_deadline(&self, deadline: Duration) -> Self {
                $name { inner: self.inner.with_deadline(deadline), rt: self.rt.clone() }
            }

            /// The socket path.
            pub fn socket(&self) -> &Path {
                self.inner.socket()
            }
        }
    };
}

/// Blocking client of the HAL: implements [`Controller`] and [`HalAdmin`];
/// [`HalClient::device`] (or `Controller::reactor`) gives a [`Reactor`] per
/// device.
#[derive(Clone)]
pub struct HalClient {
    inner: AsyncHalClient,
    rt: Handle,
}
facade_common!(HalClient, AsyncHalClient);

impl HalClient {
    /// The [`Reactor`] handle of `id` (a concrete type, cheap to create).
    pub fn device(&self, id: &DeviceId) -> HalClientReactor {
        HalClientReactor { client: self.clone(), device: id.clone() }
    }

    fn run<T, Fut>(&self, f: impl FnOnce(AsyncHalClient) -> Fut) -> HalResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = HalResult<T>> + Send + 'static,
    {
        block(&self.rt, f(self.inner.clone()))
    }
}

impl Controller for HalClient {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        self.run(|c| async move { c.devices().await })
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(self.device(id))
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        self.run(|c| async move { c.scan().await })
    }
    fn health(&self, from: Option<Slot>) -> HalResult<HalHealth> {
        self.run(move |c| async move { c.health(from).await })
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        self.run(|c| async move { c.hal_info().await })
    }
}

impl HalAdmin for HalClient {
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32> {
        let (device, prefix) = (device.clone(), holder_prefix.map(str::to_string));
        self.run(|c| async move { c.force_release(device, prefix).await })
    }
    fn all_off(&self, device: &DeviceId) -> HalResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.all_off(device).await })
    }
    fn all_off_everywhere(&self) -> HalResult<()> {
        self.run(|c| async move { c.all_off_everywhere().await })
    }
    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo> {
        let device = device.clone();
        self.run(|c| async move { c.reset_fault(device).await })
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.reset_heater_lock(device).await })
    }
    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus> {
        self.run(|c| async move { c.reprobe_slot(slot).await })
    }
    fn sim_set_od(&self, device: &DeviceId, od: f64) -> HalResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.sim_set_od(device, od).await })
    }
    fn fault_inject(&self, spec: FaultSpec) -> HalResult<FaultId> {
        self.run(|c| async move { c.fault_inject(spec).await })
    }
    fn fault_clear(&self, id: Option<FaultId>) -> HalResult<u32> {
        self.run(|c| async move { c.fault_clear(id).await })
    }
    fn fault_list(&self) -> HalResult<Vec<ActiveFault>> {
        self.run(|c| async move { c.fault_list().await })
    }
    fn sim_snapshot(&self, device: &DeviceId) -> HalResult<SimSnapshot> {
        let device = device.clone();
        self.run(|c| async move { c.sim_snapshot(device).await })
    }
}

/// The [`Reactor`] of one device, over the HAL connection of a [`HalClient`].
#[derive(Clone)]
pub struct HalClientReactor {
    client: HalClient,
    device: DeviceId,
}

impl HalClientReactor {
    /// The same handle with another deadline for every call.
    pub fn with_deadline(&self, deadline: Duration) -> Self {
        HalClientReactor { client: self.client.with_deadline(deadline), device: self.device.clone() }
    }

    fn run<T, Fut>(&self, f: impl FnOnce(AsyncHalClient, DeviceId) -> Fut) -> HalResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = HalResult<T>> + Send + 'static,
    {
        block(&self.client.rt, f(self.client.inner.clone(), self.device.clone()))
    }
}

impl Reactor for HalClientReactor {
    fn device_id(&self) -> &DeviceId {
        &self.device
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        self.run(|c, d| async move { c.info(d).await })
    }
    fn acquire(&self, holder: &str, resources: &[Resource], duration: Duration) -> HalResult<LeaseGrant> {
        let (holder, resources) = (holder.to_string(), resources.to_vec());
        self.run(|c, d| async move { c.acquire(d, holder, resources, duration).await })
    }
    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant> {
        self.run(|c, d| async move { c.renew(d, lease, duration).await })
    }
    fn release(&self, lease: LeaseId) -> HalResult<()> {
        self.run(|c, d| async move { c.release(d, lease).await })
    }
    fn set_outputs(&self, lease: LeaseId, levels: &[OutputLevel], ttl: Option<Duration>) -> HalResult<()> {
        let levels = levels.to_vec();
        self.run(|c, d| async move { c.set_outputs(d, lease, levels, ttl).await })
    }
    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        self.run(|c, d| async move { c.run_pump(d, lease, pump, direction, duration, tag).await })
    }
    fn pulse(&self, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> HalResult<()> {
        self.run(|c, d| async move { c.pulse(d, lease, output, level, duration, tag).await })
    }
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents> {
        self.run(|c, d| async move { c.wait_events(d, after_seq, max_wait).await })
    }
    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()> {
        self.run(|c, d| async move { c.stop_pumps(d, lease).await })
    }
    fn read_temperatures(&self) -> HalResult<Temperatures> {
        self.run(|c, d| async move { c.read_temperatures(d).await })
    }
    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum> {
        let req = req.clone();
        self.run(|c, d| async move { c.measure_spectrum(d, req).await })
    }
}

/// Blocking client of a reactor process: implements [`ReactorControl`].
#[derive(Clone)]
pub struct ReactorClient {
    inner: AsyncReactorClient,
    rt: Handle,
}
facade_common!(ReactorClient, AsyncReactorClient);

impl ReactorClient {

    fn run<T, Fut>(&self, f: impl FnOnce(AsyncReactorClient) -> Fut) -> ControlResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = ControlResult<T>> + Send + 'static,
    {
        block(&self.rt, f(self.inner.clone()))
    }
}

impl ReactorControl for ReactorClient {
    fn ping(&self) -> ControlResult<PingInfo> {
        self.run(|c| async move { c.ping().await })
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        self.run(|c| async move { c.status().await })
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        self.run(|c| async move { c.variables().await })
    }
    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        let name = name.clone();
        self.run(|c| async move { c.set_variable(name, value).await })
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        let (session, name) = (session.clone(), name.clone());
        self.run(|c| async move { c.manual_set(session, name, value).await })
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        let (session, resource) = (session.clone(), resource.to_string());
        self.run(|c| async move { c.release_manual(session, resource).await })
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        let session = session.clone();
        self.run(|c| async move { c.manual_keepalive(session).await })
    }
    fn script_state(&self, script: &str) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        let script = script.to_string();
        self.run(|c| async move { c.script_state(script).await })
    }
    fn join(&self, config: RunConfig) -> ControlResult<()> {
        self.run(|c| async move { c.join(config).await })
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        let name = name.to_string();
        self.run(|c| async move { c.activate_script(name).await })
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        let name = name.to_string();
        self.run(|c| async move { c.deactivate_script(name).await })
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        self.run(|c| async move { c.deactivate_all().await })
    }
    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        self.run(|c| async move { c.validate_config(config).await })
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.run(|c| async move { c.measure(request).await })
    }
    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        self.run(|c| async move { c.join_experiment(experiment).await })
    }
    fn leave_experiment(&self) -> ControlResult<()> {
        self.run(|c| async move { c.leave_experiment().await })
    }
}

/// Blocking client of the supervisor: implements [`ControlService`].
#[derive(Clone)]
pub struct SupervisorClient {
    inner: AsyncSupervisorClient,
    rt: Handle,
}
facade_common!(SupervisorClient, AsyncSupervisorClient);

impl SupervisorClient {

    fn run<T, Fut>(&self, f: impl FnOnce(AsyncSupervisorClient) -> Fut) -> ControlResult<T>
    where
        T: Send + 'static,
        Fut: Future<Output = ControlResult<T>> + Send + 'static,
    {
        block(&self.rt, f(self.inner.clone()))
    }
}

impl ControlService for SupervisorClient {
    fn list_reactors(&self) -> ControlResult<Vec<ReactorEntry>> {
        self.run(|c| async move { c.list_reactors().await })
    }
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        self.run(|c| async move { c.rescan().await })
    }
    fn health(&self) -> ControlResult<SystemHealth> {
        self.run(|c| async move { c.health().await })
    }
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.restart_reactor(device).await })
    }
    fn time_status(&self) -> ControlResult<TimeStatus> {
        self.run(|c| async move { c.time_status().await })
    }
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        self.run(|c| async move { c.confirm_time(now).await })
    }
    fn set_reactor_name(&self, device: &DeviceId, name: Option<String>) -> ControlResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.set_reactor_name(device, name).await })
    }
    fn create_experiment(&self, request: CreateExperiment) -> ControlResult<ExperimentInfo> {
        self.run(|c| async move { c.create_experiment(request).await })
    }
    fn current_experiment(&self) -> ControlResult<Option<ExperimentInfo>> {
        self.run(|c| async move { c.current_experiment().await })
    }
    fn list_experiments(&self) -> ControlResult<Vec<ExperimentInfo>> {
        self.run(|c| async move { c.list_experiments().await })
    }
    fn end_experiment(&self) -> ControlResult<ExperimentInfo> {
        self.run(|c| async move { c.end_experiment().await })
    }
    fn set_experiment_notes(&self, experiment: Option<String>, notes: String) -> ControlResult<ExperimentInfo> {
        self.run(|c| async move { c.set_experiment_notes(experiment, notes).await })
    }
    fn delete_experiment(&self, experiment: String) -> ControlResult<()> {
        self.run(|c| async move { c.delete_experiment(experiment).await })
    }
    fn experiment_state(&self, experiment: Option<String>) -> ControlResult<ExperimentState> {
        self.run(|c| async move { c.experiment_state(experiment).await })
    }
    fn export_csv(&self, request: ExportRequest) -> ControlResult<ExportResult> {
        self.run(|c| async move { c.export_csv(request).await })
    }
    fn library(&self) -> ControlResult<Vec<LibraryEntry>> {
        self.run(|c| async move { c.library().await })
    }
    fn script_info(&self, path: &str) -> ControlResult<ScriptInfo> {
        let path = path.to_string();
        self.run(|c| async move { c.script_info(path).await })
    }
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.reset_fault(device).await })
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        let device = device.clone();
        self.run(|c| async move { c.reset_heater_lock(device).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Waiting for the connection lock (held by a
    /// caller that is connecting) is bounded by the call's own deadline.
    #[test]
    fn waiting_for_the_connection_lock_respects_the_deadline() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let link: Link<HalServiceClient, HalError> = Link::new(PathBuf::from("/nonexistent/hal.sock"));
            let _held = link.state.lock().await;
            let t = Instant::now();
            let r = link.client(Instant::now() + Duration::from_millis(100)).await;
            let waited = t.elapsed();
            assert!(matches!(r, Err(HalError::Timeout { .. })), "{:?}", r.err());
            assert!(waited < Duration::from_secs(2), "{waited:?}");
        });
    }
}
