//! Serving the sync traits over tarpc (docs/design.md, "Transport").
//!
//! The implementations are blocking (`Arc<dyn Controller>` etc.). Every
//! handler runs the implementation through `tokio::task::spawn_blocking`, so
//! a runtime worker is never blocked. A panic in an implementation becomes
//! `Internal {..}` for that request only.
//!
//! **Deadlines.** tarpc drops a handler's future when the request's deadline
//! passes, and the client sees `Timeout`. How the blocking closure treats a
//! dead request depends on its [`Run`] mode:
//! * `Read` (read-only operations): the closure does not run if the deadline
//!   passed before it started (nothing queues up behind a stuck executor);
//! * `Mutate` (actuators, leases, scans: operations a client would repeat
//!   after a `Timeout`): the same, so a request the client has given up on
//!   cannot act later;
//! * `Safety` (HAL all-off, pump stops, release, force-release): never
//!   abandoned (once started they complete), and run on a thread of their own instead of the blocking pool,
//!   so threads parked behind a stuck executor cannot keep an all-off from
//!   starting.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::os::unix::net::UnixListener as StdUnixListener;
use std::sync::Arc;
use std::time::Instant;

use chibio_api::fault::{ActiveFault, FaultId, FaultSpec, SimSnapshot};
use chibio_api::hal::*;
use chibio_api::ids::*;
use futures::StreamExt;
use futures::future::BoxFuture;
use tarpc::context::Context;
use tarpc::server::{BaseChannel, Channel};
use tarpc::tokio_serde::formats::Json;
use tokio::net::UnixListener;
use tokio::runtime::Handle;
use tokio::sync::watch;

use crate::error::RpcErrorKind;
use crate::service::HalService;

/// Maximum requests in flight per connection (docs/design.md, "Transport").
pub const MAX_IN_FLIGHT_PER_CHANNEL: usize = 32;

fn panic_message(p: Box<dyn Any + Send>) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// What a handler's blocking closure does when its request is already dead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Run {
    /// Read-only: skipped once the deadline has passed.
    Read,
    /// Mutating, but a client may repeat it after `Timeout`: skipped once the
    /// deadline has passed, and the deadline is passed down.
    Mutate,
    /// Never abandoned, and not dependent on the shared blocking pool.
    Safety,
}

/// Safety requests running on their own threads right now; beyond
/// [`MAX_SAFETY_THREADS`] they use the blocking pool after all.
static SAFETY_THREADS: AtomicUsize = AtomicUsize::new(0);
const MAX_SAFETY_THREADS: usize = 64;

struct SafetySlot;

impl Drop for SafetySlot {
    fn drop(&mut self) {
        SAFETY_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `f` on the blocking pool; see [`Run`].
async fn blocking<T, E, F>(ctx: &Context, run: Run, f: F) -> Result<T, E>
where
    T: Send + 'static,
    E: RpcErrorKind,
    F: FnOnce() -> Result<T, E> + Send + 'static,
{
    let deadline = ctx.deadline;
    if run == Run::Safety && SAFETY_THREADS.fetch_add(1, Ordering::SeqCst) < MAX_SAFETY_THREADS {
        let slot = SafetySlot;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let spawned = std::thread::Builder::new().name("chibio-rpc-safety".into()).spawn(move || {
            let _slot = slot;
            let _ = tx.send(std::panic::catch_unwind(AssertUnwindSafe(f)));
        });
        if let Err(e) = spawned {
            return Err(E::unavailable(format!("cannot start a safety thread: {e}")));
        }
        return match rx.await {
            Ok(Ok(r)) => r,
            Ok(Err(p)) => {
                let msg = panic_message(p);
                tracing::error!("handler panicked: {msg}");
                Err(E::internal(format!("handler panicked: {msg}")))
            }
            Err(_) => Err(E::unavailable("safety operation dropped".to_string())),
        };
    } else if run == Run::Safety {
        // Over the cap: the slot was not taken after all.
        SAFETY_THREADS.fetch_sub(1, Ordering::SeqCst);
    }
    let task = tokio::task::spawn_blocking(move || {
        if run == Run::Safety {
            return f();
        }
        if Instant::now() >= deadline {
            return Err(E::timeout("deadline expired before the request was started".to_string()));
        }
        f()
    });
    match task.await {
        Ok(r) => r,
        Err(e) if e.is_panic() => {
            let msg = panic_message(e.into_panic());
            tracing::error!("handler panicked: {msg}");
            Err(E::internal(format!("handler panicked: {msg}")))
        }
        Err(_) => Err(E::unavailable("server is shutting down".to_string())),
    }
}

// ---------------------------------------------------------------------------
// Service implementations
// ---------------------------------------------------------------------------

/// Serves a [`Controller`] (which provides the per-device [`Reactor`]s) and a
/// [`HalAdmin`] as `HalService`.
#[derive(Clone)]
pub struct HalServer {
    controller: Arc<dyn Controller>,
    admin: Arc<dyn HalAdmin>,
}

impl HalServer {
    pub fn new(controller: Arc<dyn Controller>, admin: Arc<dyn HalAdmin>) -> Self {
        HalServer { controller, admin }
    }
}

impl HalService for HalServer {
    async fn devices(self, ctx: Context) -> HalResult<Vec<DeviceSummary>> {
        blocking(&ctx, Run::Read, move || self.controller.devices()).await
    }
    async fn scan(self, ctx: Context) -> HalResult<Vec<DeviceSummary>> {
        blocking(&ctx, Run::Mutate, move || self.controller.scan()).await
    }
    async fn health(self, ctx: Context, from: Option<Slot>) -> HalResult<HalHealth> {
        blocking(&ctx, Run::Read, move || self.controller.health(from)).await
    }
    async fn hal_info(self, ctx: Context) -> HalResult<HalInfo> {
        blocking(&ctx, Run::Read, move || self.controller.hal_info()).await
    }
    async fn info(self, ctx: Context, device: DeviceId) -> HalResult<ReactorInfo> {
        blocking(&ctx, Run::Read, move || self.controller.reactor(&device).info()).await
    }
    async fn acquire(
        self,
        ctx: Context,
        device: DeviceId,
        holder: String,
        resources: Vec<Resource>,
        duration: std::time::Duration,
    ) -> HalResult<LeaseGrant> {
        blocking(&ctx, Run::Mutate, move || self.controller.reactor(&device).acquire(&holder, &resources, duration)).await
    }
    async fn renew(
        self,
        ctx: Context,
        device: DeviceId,
        lease: LeaseId,
        duration: std::time::Duration,
    ) -> HalResult<LeaseGrant> {
        blocking(&ctx, Run::Mutate, move || self.controller.reactor(&device).renew(lease, duration)).await
    }
    async fn release(self, ctx: Context, device: DeviceId, lease: LeaseId) -> HalResult<()> {
        blocking(&ctx, Run::Safety, move || self.controller.reactor(&device).release(lease)).await
    }
    async fn set_outputs(
        self,
        ctx: Context,
        device: DeviceId,
        lease: LeaseId,
        levels: Vec<OutputLevel>,
        ttl: Option<std::time::Duration>,
    ) -> HalResult<()> {
        // Switching outputs off is a safety operation: never dropped for an
        // expired deadline. Anything that switches
        // something on may be repeated by the client, so it is.
        let run = if levels.iter().all(|l| l.level == 0.0) { Run::Safety } else { Run::Mutate };
        blocking(&ctx, run, move || self.controller.reactor(&device).set_outputs(lease, &levels, ttl)).await
    }
    async fn run_pump(
        self,
        ctx: Context,
        device: DeviceId,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: std::time::Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        // `run_pump(.., 0)` stops the pump: a safety operation.
        let run = if duration.is_zero() { Run::Safety } else { Run::Mutate };
        blocking(&ctx, run, move || self.controller.reactor(&device).run_pump(lease, pump, direction, duration, tag)).await
    }
    #[allow(clippy::too_many_arguments)]
    async fn pulse(
        self,
        ctx: Context,
        device: DeviceId,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: std::time::Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()> {
        blocking(&ctx, Run::Mutate, move || self.controller.reactor(&device).pulse(lease, output, level, duration, tag)).await
    }
    async fn wait_events(
        self,
        ctx: Context,
        device: DeviceId,
        after_seq: u64,
        max_wait: std::time::Duration,
    ) -> HalResult<ActionEvents> {
        // A long poll: occupies a blocking-pool thread for up to `max_wait`.
        blocking(&ctx, Run::Read, move || self.controller.reactor(&device).wait_events(after_seq, max_wait)).await
    }
    async fn stop_pumps(self, ctx: Context, device: DeviceId, lease: LeaseId) -> HalResult<()> {
        blocking(&ctx, Run::Safety, move || self.controller.reactor(&device).stop_pumps(lease)).await
    }
    async fn read_temperatures(self, ctx: Context, device: DeviceId) -> HalResult<Temperatures> {
        blocking(&ctx, Run::Read, move || self.controller.reactor(&device).read_temperatures()).await
    }
    async fn measure_spectrum(self, ctx: Context, device: DeviceId, request: SpectrumRequest) -> HalResult<Spectrum> {
        blocking(&ctx, Run::Read, move || self.controller.reactor(&device).measure_spectrum(&request)).await
    }
    async fn force_release(self, ctx: Context, device: DeviceId, holder_prefix: Option<String>) -> HalResult<u32> {
        blocking(&ctx, Run::Safety, move || self.admin.force_release(&device, holder_prefix.as_deref())).await
    }
    async fn all_off(self, ctx: Context, device: DeviceId) -> HalResult<()> {
        blocking(&ctx, Run::Safety, move || self.admin.all_off(&device)).await
    }
    async fn all_off_everywhere(self, ctx: Context) -> HalResult<()> {
        blocking(&ctx, Run::Safety, move || self.admin.all_off_everywhere()).await
    }
    async fn reset_fault(self, ctx: Context, device: DeviceId) -> HalResult<ReactorInfo> {
        blocking(&ctx, Run::Mutate, move || self.admin.reset_fault(&device)).await
    }
    async fn reset_heater_lock(self, ctx: Context, device: DeviceId) -> HalResult<()> {
        blocking(&ctx, Run::Mutate, move || self.admin.reset_heater_lock(&device)).await
    }
    async fn reprobe_slot(self, ctx: Context, slot: Slot) -> HalResult<SlotStatus> {
        blocking(&ctx, Run::Mutate, move || self.admin.reprobe_slot(slot)).await
    }
    async fn sim_set_od(self, ctx: Context, device: DeviceId, od: f64) -> HalResult<()> {
        blocking(&ctx, Run::Mutate, move || self.admin.sim_set_od(&device, od)).await
    }
    async fn fault_inject(self, ctx: Context, spec: FaultSpec) -> HalResult<FaultId> {
        blocking(&ctx, Run::Mutate, move || self.admin.fault_inject(spec)).await
    }
    async fn fault_clear(self, ctx: Context, id: Option<FaultId>) -> HalResult<u32> {
        blocking(&ctx, Run::Mutate, move || self.admin.fault_clear(id)).await
    }
    async fn fault_list(self, ctx: Context) -> HalResult<Vec<ActiveFault>> {
        blocking(&ctx, Run::Read, move || self.admin.fault_list()).await
    }
    async fn sim_snapshot(self, ctx: Context, device: DeviceId) -> HalResult<SimSnapshot> {
        blocking(&ctx, Run::Read, move || self.admin.sim_snapshot(&device)).await
    }
}

// ---------------------------------------------------------------------------
// Accept loop
// ---------------------------------------------------------------------------

/// A running server. Dropping the handle leaves the server running (it lives
/// as long as its runtime); call [`ServerHandle::shutdown`] to stop it.
pub struct ServerHandle {
    stop: watch::Sender<bool>,
    done: std::sync::mpsc::Receiver<()>,
}

impl ServerHandle {
    /// Stops accepting, closes every connection at once (requests in flight
    /// get no response; blocking work already started still completes) and
    /// waits until the accept loop and the connections are gone. Safe to call
    /// from a plain thread; do not call it from inside the RPC runtime.
    pub fn shutdown(self) {
        let _ = self.stop.send(true);
        let _ = self.done.recv();
    }
}

/// Serves HAL operations on `listener`. Spawns onto `rt`; returns at once.
pub fn serve_hal(
    rt: &Handle,
    listener: StdUnixListener,
    controller: Arc<dyn Controller>,
    admin: Arc<dyn HalAdmin>,
) -> std::io::Result<ServerHandle> {
    let server = HalServer::new(controller, admin);
    serve_with(rt, listener, move |stream| hal_connection(stream, server.clone()))
}

/// Accept loop: `connection` turns an accepted stream into the future that
/// serves it. (The per-service functions are concrete because the futures of
/// `async fn` in traits cannot be proven `Send` generically.)
fn serve_with<F>(rt: &Handle, listener: StdUnixListener, connection: F) -> std::io::Result<ServerHandle>
where
    F: Fn(tokio::net::UnixStream) -> BoxFuture<'static, ()> + Send + 'static,
{
    listener.set_nonblocking(true)?;
    let (stop_tx, stop_rx) = watch::channel(false);
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let _guard = rt.enter();
    let listener = UnixListener::from_std(listener)?;
    rt.spawn(async move {
        accept_loop(listener, connection, stop_rx).await;
        let _ = done_tx.send(());
    });
    Ok(ServerHandle { stop: stop_tx, done: done_rx })
}

async fn accept_loop<F>(listener: UnixListener, connection: F, mut stop: watch::Receiver<bool>)
where
    F: Fn(tokio::net::UnixStream) -> BoxFuture<'static, ()>,
{
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    conns.spawn(connection(stream));
                }
                Err(e) => {
                    tracing::warn!("accept failed: {e}");
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    // Stop: aborting the connection tasks drops their sockets, so peers see
    // EOF at once; futures of requests in flight are dropped.
    conns.shutdown().await;
    if let Ok(addr) = listener.local_addr() {
        if let Some(path) = addr.as_pathname() {
            let _ = std::fs::remove_file(path);
        }
    }
}

macro_rules! connection_fn {
    ($name:ident, $server:ty) => {
        fn $name(stream: tokio::net::UnixStream, server: $server) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                let framed = tarpc::tokio_util::codec::Framed::new(
                    stream,
                    tarpc::tokio_util::codec::LengthDelimitedCodec::new(),
                );
                let transport = tarpc::serde_transport::new(framed, Json::default());
                let channel = BaseChannel::with_defaults(transport);
                let mut work = tokio::task::JoinSet::new();
                let mut requests =
                    Box::pin(channel.max_concurrent_requests(MAX_IN_FLIGHT_PER_CHANNEL).execute(server.serve()));
                while let Some(fut) = requests.next().await {
                    work.spawn(fut);
                    // reap finished tasks so the set does not grow without bound
                    while work.try_join_next().is_some() {}
                }
            })
        }
    };
}

connection_fn!(hal_connection, HalServer);
