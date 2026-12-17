//! Starting and stopping the manager ([`Manager::start`]): its tokio
//! runtime, the three tarpc listeners, the command-queue listener
//! `manager.sock`, and the `presence_ping` at the start.
//!
//! **Deadlines.** Every tarpc method carries the caller's absolute
//! deadline; the forwarder refuses a call whose deadline has passed and
//! hands it to the command queue otherwise (design.md 3.2). tarpc's own
//! (relative) deadline is the client's later fallback.
//!
//! **In flight.** At most [`MAX_IN_FLIGHT_PER_CHANNEL`] requests per tarpc
//! connection; the excess is rejected at once. Per target the forwarder
//! limits ordinary requests to
//! [`MAX_IN_FLIGHT_PER_TARGET`](crate::forward::MAX_IN_FLIGHT_PER_TARGET).

use std::os::unix::net::UnixListener as StdUnixListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chibio_api::control::{ControlError, PingInfo};
use chibio_cq::service::{Call, Reply};
use chibio_cq::services::{manager as manager_wire, supervisor as supervisor_wire};
use futures::StreamExt;
use futures::future::BoxFuture;
use tarpc::server::{BaseChannel, Channel};
use tarpc::tokio_serde::formats::Json;
use tokio::net::UnixListener;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::watch;

use crate::api::{ControlApi, HalApi, ReactorsApi};
use crate::forward::Forwarder;
use crate::live::Live;
use crate::local::{Local, LocalConfig, PresenceRecord};

/// Maximum requests in flight per tarpc connection.
pub const MAX_IN_FLIGHT_PER_CHANNEL: usize = 32;

/// How often the manager asks the supervisor for the reactors' presence
/// until the request went out.
const PRESENCE_PING_RETRY: Duration = Duration::from_secs(1);

/// The served side of the three tarpc services (cheap to clone: one per
/// request).
#[derive(Clone)]
pub struct Served {
    pub(crate) fwd: Arc<Forwarder>,
    pub(crate) local: Arc<Local>,
}

/// What the manager needs to start.
#[derive(Clone, Debug)]
pub struct ManagerConfig {
    /// Where its sockets are, and the stack's.
    pub socket_dir: PathBuf,
    pub local: LocalConfig,
    /// Worker threads of its runtime.
    pub workers: usize,
}

/// `manager.sock`: the supervisor's presence notices and `ping`.
pub struct CqOps {
    local: Arc<Local>,
    /// The runtime the joins run on.
    rt: tokio::runtime::Handle,
}

impl manager_wire::Ops for CqOps {
    fn reactor_presence(&self, call: Call<manager_wire::reactor_presence::Request>) {
        let n = call.args.notice;
        tracing::info!(device = %n.device, presence = ?n.presence, "reactor presence");
        self.local.presence().note(n.device.clone(), n.presence);
        self.local.live().presence(&n.device, n.presence);
        let _g = self.rt.enter();
        self.local.lifecycle().kick(&n.device);
    }

    fn ping(&self, _call: Call<manager_wire::ping::Request>, reply: Reply<PingInfo, ControlError>) {
        reply.ok(self.local.ping());
    }
}

/// A running manager. [`Manager::shutdown`] (or dropping it) stops it; both
/// are safe inside an async context.
pub struct Manager {
    rt: Option<Runtime>,
    stop: watch::Sender<bool>,
    stop_ping: Arc<AtomicBool>,
    cq: Option<chibio_cq::Server>,
    local: Arc<Local>,
    fwd: Arc<Forwarder>,
    live: Arc<Live>,
}

impl Manager {
    /// Binds the sockets and starts serving.
    pub fn start(cfg: ManagerConfig) -> std::io::Result<Manager> {
        let dir = cfg.socket_dir.clone();
        let rt = Builder::new_multi_thread()
            .worker_threads(cfg.workers.max(1))
            .thread_name("manager-rt")
            .enable_all()
            .build()?;
        let fwd = Arc::new(Forwarder::new(&dir));
        let live = Live::new(&dir);
        live.start();
        let local = Arc::new(Local::new(cfg.local, fwd.clone(), Arc::new(PresenceRecord::default()), live.clone()));
        let served = Served { fwd: fwd.clone(), local: local.clone() };
        let control = crate::sock::bind(&crate::control_socket(&dir))?;
        let hal = crate::sock::bind(&crate::hal_socket(&dir))?;
        let reactors = crate::sock::bind(&crate::reactors_socket(&dir))?;
        let (stop, rx) = watch::channel(false);
        {
            let _g = rt.enter();
            spawn_listener(control, rx.clone(), served.clone(), control_connection)?;
            spawn_listener(hal, rx.clone(), served.clone(), hal_connection)?;
            spawn_listener(reactors, rx, served, reactors_connection)?;
        }
        let ops = Arc::new(CqOps { local: local.clone(), rt: rt.handle().clone() });
        {
            let _g = rt.enter();
            local.lifecycle().start();
        }
        let cq = manager_wire::serve(
            manager_wire::server_builder().listener(manager_wire::socket_path(&dir)),
            ops,
        )?;
        let stop_ping = Arc::new(AtomicBool::new(false));
        start_presence_ping(&dir, stop_ping.clone());
        tracing::info!(dir = %dir.display(), "manager serving");
        Ok(Manager { rt: Some(rt), stop, stop_ping, cq: Some(cq), local, fwd, live })
    }

    /// The presence record (tests).
    pub fn presence(&self) -> &Arc<PresenceRecord> {
        self.local.presence()
    }

    /// The experiment lifecycle (tests: the join status).
    pub fn lifecycle(&self) -> &Arc<crate::lifecycle::Lifecycle> {
        self.local.lifecycle()
    }

    /// The live state (tests).
    pub fn live(&self) -> &Arc<Live> {
        &self.live
    }

    /// The forwarder (tests: in-flight counts).
    pub fn forwarder(&self) -> &Arc<Forwarder> {
        &self.fwd
    }

    /// Stops serving: the listeners close, connections end, requests in
    /// flight are dropped.
    pub fn shutdown(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        self.stop_ping.store(true, Ordering::SeqCst);
        self.live.stop();
        let _ = self.stop.send(true);
        if let Some(cq) = self.cq.take() {
            cq.shutdown();
        }
        if let Some(rt) = self.rt.take() {
            // The accept loops remove their sockets when they see the stop;
            // give them a moment, then drop whatever is left.
            std::thread::sleep(Duration::from_millis(20));
            rt.shutdown_background();
        }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Asks the supervisor (`presence_ping` on `control.sock`) to send every
/// running reactor's presence, once, retrying until it went out: the
/// manager may have missed notices while it was down.
fn start_presence_ping(dir: &Path, stop: Arc<AtomicBool>) {
    let client = supervisor_wire::Client::new(supervisor_wire::socket_path(dir), "manager");
    let spawned = std::thread::Builder::new().name("manager-presence-ping".into()).spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match client.presence_ping() {
                Ok(()) => {
                    tracing::info!("asked the supervisor for the reactors' presence");
                    return;
                }
                Err(e) => tracing::debug!("presence_ping not sent ({e}); retrying"),
            }
            std::thread::sleep(PRESENCE_PING_RETRY);
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("cannot start the presence-ping thread: {e}");
    }
}

fn spawn_listener(
    listener: StdUnixListener,
    stop: watch::Receiver<bool>,
    served: Served,
    connection: fn(tokio::net::UnixStream, Served) -> BoxFuture<'static, ()>,
) -> std::io::Result<()> {
    let listener = UnixListener::from_std(listener)?;
    tokio::spawn(accept_loop(listener, move |s| connection(s, served.clone()), stop));
    Ok(())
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
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
    // Stop: aborting the connection tasks drops their sockets, so peers see
    // EOF at once; futures of requests in flight are dropped.
    conns.shutdown().await;
    if let Ok(addr) = listener.local_addr()
        && let Some(path) = addr.as_pathname()
    {
        let _ = std::fs::remove_file(path);
    }
}

macro_rules! connection_fn {
    ($name:ident, $serve:path) => {
        fn $name(stream: tokio::net::UnixStream, server: Served) -> BoxFuture<'static, ()> {
            Box::pin(async move {
                let framed = tarpc::tokio_util::codec::Framed::new(
                    stream,
                    tarpc::tokio_util::codec::LengthDelimitedCodec::new(),
                );
                let transport = tarpc::serde_transport::new(framed, Json::default());
                let channel = BaseChannel::with_defaults(transport);
                let mut work = tokio::task::JoinSet::new();
                let mut requests =
                    Box::pin(channel.max_concurrent_requests(MAX_IN_FLIGHT_PER_CHANNEL).execute($serve(server)));
                while let Some(fut) = requests.next().await {
                    work.spawn(fut);
                    // Reap finished tasks so the set does not grow without bound.
                    while work.try_join_next().is_some() {}
                }
            })
        }
    };
}

connection_fn!(control_connection, ControlApi::serve);
connection_fn!(hal_connection, HalApi::serve);
connection_fn!(reactors_connection, ReactorsApi::serve);
