//! The clients' side of the manager's tarpc sockets: a lazily connected,
//! reconnecting link ([`Link`]) under the generated async clients of
//! [`crate::api`].
//!
//! Every call carries its absolute deadline (`CLOCK_MONOTONIC` ns) as an
//! argument: the manager forwards it to the stack unchanged. (tarpc's own
//! context deadline travels relative, so a request that waited in a
//! stopped manager's socket buffer would get a fresh one.) The tarpc
//! deadline is set a little later, so the manager's own answer
//! (`Timeout` from the stack) arrives.
//!
//! Error mapping: deadline expiry is `Timeout`; connect failure, a broken
//! or closed connection is `Unavailable`; a server that rejects a request
//! is `Internal` (`Unavailable` when it throttles); domain errors arrive
//! unchanged. A call is never repeated.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_cq::MonoNs;
use chibio_cq::service::TransportError;
use futures::future::BoxFuture;
use tarpc::client::RpcError;

/// How much later than the call's deadline tarpc gives up, so the
/// manager's answer to an expired call still arrives.
const TARPC_GRACE: Duration = Duration::from_millis(500);
/// Extra time the outer safety timeout allows beyond tarpc's deadline.
const GRACE: Duration = Duration::from_millis(250);

/// Connection and deadline settings of a client.
#[derive(Clone, Debug)]
pub struct ClientOptions {
    /// Time allowed for connecting (also bounded by the call's deadline).
    /// Default 1 s.
    pub connect_timeout: Duration,
    /// If set, replaces the deadline group of every method (a long poll's
    /// `max_wait` is added to it all the same).
    pub deadline: Option<Duration>,
    /// Per-method deadline groups (by method name), taking precedence over
    /// [`ClientOptions::deadline`].
    pub method_deadlines: HashMap<String, Duration>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        ClientOptions { connect_timeout: Duration::from_secs(1), deadline: None, method_deadlines: HashMap::new() }
    }
}

impl ClientOptions {
    /// The override of `method`'s deadline group, if any.
    pub fn override_for(&self, method: &str) -> Option<Duration> {
        self.method_deadlines.get(method).copied().or(self.deadline)
    }
}

/// A tarpc client type that can connect to a Unix socket.
pub trait Connect: Clone + Send + Sync + 'static {
    /// Connects and spawns the dispatch task. The returned flag is set when
    /// the dispatch task ends, i.e. the connection is dead.
    fn connect(path: PathBuf) -> BoxFuture<'static, io::Result<(Self, Arc<AtomicBool>)>>;
}

/// Implements [`Connect`] for a generated tarpc client.
#[macro_export]
#[doc(hidden)]
macro_rules! __impl_connect {
    ($client:ty) => {
        impl $crate::client::Connect for $client {
            fn connect(
                path: ::std::path::PathBuf,
            ) -> ::futures::future::BoxFuture<
                'static,
                ::std::io::Result<(Self, ::std::sync::Arc<::std::sync::atomic::AtomicBool>)>,
            > {
                Box::pin(async move {
                    let transport =
                        ::tarpc::serde_transport::unix::connect(&path, ::tarpc::tokio_serde::formats::Json::default)
                            .await?;
                    let new = <$client>::new(::tarpc::client::Config::default(), transport);
                    let closed = ::std::sync::Arc::new(::std::sync::atomic::AtomicBool::new(false));
                    let flag = closed.clone();
                    let dispatch = new.dispatch;
                    ::tokio::spawn(async move {
                        let _ = dispatch.await;
                        flag.store(true, ::std::sync::atomic::Ordering::SeqCst);
                    });
                    Ok((new.client, closed))
                })
            }
        }
    };
}

struct State<C> {
    generation: u64,
    conn: Option<(C, Arc<AtomicBool>)>,
}

/// A lazily connected, reconnecting channel to one socket. Clones share
/// the connection.
pub struct Link<C, E> {
    path: Arc<PathBuf>,
    state: Arc<tokio::sync::Mutex<State<C>>>,
    /// The options of this handle.
    pub opts: Arc<ClientOptions>,
    _error: PhantomData<fn() -> E>,
}

impl<C, E> Clone for Link<C, E> {
    fn clone(&self) -> Self {
        Link { path: self.path.clone(), state: self.state.clone(), opts: self.opts.clone(), _error: PhantomData }
    }
}

impl<C: Connect, E: TransportError> Link<C, E> {
    /// A link to `path`; connects at the first call.
    pub fn new(path: PathBuf) -> Self {
        Link {
            path: Arc::new(path),
            state: Arc::new(tokio::sync::Mutex::new(State { generation: 0, conn: None })),
            opts: Arc::new(ClientOptions::default()),
            _error: PhantomData,
        }
    }

    /// The same connection with other options.
    pub fn with_options(&self, opts: ClientOptions) -> Self {
        Link { opts: Arc::new(opts), ..self.clone() }
    }

    /// The socket path.
    pub fn path(&self) -> &std::path::Path {
        &self.path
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
        // call.
        let Ok(mut st) = tokio::time::timeout(GRACE, self.state.lock()).await else {
            return;
        };
        if st.generation == generation {
            st.conn = None;
        }
    }

    /// One call with the deadline `now + total`, no retries. `f` performs
    /// the tarpc call with the context and the absolute deadline
    /// (`CLOCK_MONOTONIC` ns).
    pub async fn call<T, F, Fut>(&self, method: &'static str, total: Duration, f: F) -> Result<T, E>
    where
        F: FnOnce(C, tarpc::context::Context, i64) -> Fut,
        Fut: Future<Output = Result<Result<T, E>, RpcError>>,
    {
        let deadline = Instant::now() + total;
        let mono = MonoNs::after(total);
        let (client, generation) = self.client(deadline).await?;
        let mut ctx = tarpc::context::current();
        ctx.deadline = deadline + TARPC_GRACE;
        let outer = tokio::time::Instant::from_std(deadline + TARPC_GRACE + GRACE);
        match tokio::time::timeout_at(outer, f(client, ctx, mono.as_nanos())).await {
            Ok(Ok(domain)) => domain,
            Ok(Err(RpcError::DeadlineExceeded)) | Err(_) => {
                Err(E::timeout(format!("{method}: deadline of {total:?} exceeded")))
            }
            // The server throttles a connection above its in-flight limit by
            // rejecting the excess request without running it.
            Ok(Err(RpcError::Server(e))) if e.kind == io::ErrorKind::WouldBlock => {
                Err(E::unavailable(format!("{method}: the manager is busy (too many requests in flight): {e}")))
            }
            Ok(Err(RpcError::Server(e))) => Err(E::internal(format!("{method}: server error: {e}"))),
            Ok(Err(e)) => {
                self.drop_connection(generation).await;
                Err(E::unavailable(format!("{method}: {e}")))
            }
        }
    }
}

/// Runs `fut` (an async client's call) to completion for a blocking caller.
///
/// * Outside a tokio runtime: the call runs on `rt`, the caller waits.
/// * Inside one: the call runs on a helper runtime
///   ([`facade_helper_handle`](crate::runtime::facade_helper_handle)),
///   never on the caller's runtime, so blocking the caller cannot starve
///   the call. On a multi-thread runtime the wait goes through
///   `tokio::task::block_in_place`; on a current-thread runtime it blocks
///   that runtime for the length of the call. Async code should use the
///   async clients.
pub fn block<T, E, Fut>(rt: &tokio::runtime::Handle, fut: Fut) -> Result<T, E>
where
    T: Send + 'static,
    E: TransportError + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task = async move {
        let _ = tx.send(fut.await);
    };
    let wait = move || rx.recv().unwrap_or_else(|_| Err(E::unavailable("the client runtime has shut down".to_string())));
    match tokio::runtime::Handle::try_current() {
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
