//! Forwarding over the command queue (proposal 6.1): one generic function
//! for every forwarded call, [`Forwarder::call`].
//!
//! * **Targets.** The HAL (`hal.ext.sock`), the supervisor
//!   (`control.ext.sock`), the datalogger (`datalogger.ext.sock`: the
//!   manager's own `open_experiment`, `close_experiment`, `flush`) and each
//!   reactor (`reactor-<id>.ext.sock`), each
//!   reached over a multiplexed [`CqMux`] connection, made at the first
//!   call and again after it ended.
//! * **The in-flight limit.** At most [`MAX_IN_FLIGHT_PER_TARGET`] ordinary
//!   requests per target, so outside calls never fill a cq buffer; a
//!   request waits for its turn until its deadline. Long polls count.
//! * **The urgent lane.** Switch-offs (kind `safety`) and the calls marked
//!   urgent in rpc-methods.md (the reactor's session releases and stops)
//!   bypass the limit and use their own connection per target, so they
//!   never wait behind a full ordinary one. Ordinary and urgent calls are
//!   therefore not ordered against each other, and HAL output requests go
//!   out with `seq` 0 (proposal 4.8).
//! * **The deadline** is the caller's absolute one, unchanged; a request
//!   whose deadline has passed when it reaches the manager (e.g. after it
//!   sat in the socket of a stopped manager) is not forwarded.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chibio_api::ids::DeviceId;
use chibio_cq::service::{CqCallError, TransportError};
use chibio_cq::services::{
    datalogger as datalogger_wire, hal as hal_wire, reactor as reactor_wire, supervisor as supervisor_wire,
};
use chibio_cq::{CqError, CqMux, MethodKind, MonoNs};
use tokio::sync::Semaphore;

/// Most ordinary requests in flight per target.
pub const MAX_IN_FLIGHT_PER_TARGET: usize = 30;

/// The reactor's calls that take the urgent lane (rpc-methods.md,
/// "Manager", forwarded): session releases and stops.
pub const REACTOR_URGENT: &[&str] = &["release_manual", "manual_keepalive", "deactivate_script", "deactivate_all"];

/// A domain error that can say "your argument is wrong": the manager is
/// where an outside request meets the command queue's size limit, so a
/// request too large for it is the caller's (`InvalidArgument`), not a bug
/// between two of the stack's processes.
pub trait ArgumentError {
    fn invalid_argument(message: String) -> Self;
}

impl ArgumentError for chibio_api::control::ControlError {
    fn invalid_argument(message: String) -> Self {
        chibio_api::control::ControlError::InvalidArgument { message }
    }
}

impl ArgumentError for chibio_api::hal::HalError {
    fn invalid_argument(message: String) -> Self {
        chibio_api::hal::HalError::InvalidArgument { message }
    }
}

/// Whether a call takes the urgent lane: a switch-off, or one of `marked`.
pub fn is_urgent(kind: MethodKind, method: &str, marked: &[&str]) -> bool {
    kind == MethodKind::Safety || marked.contains(&method)
}

/// Where a forwarded call goes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Hal,
    Supervisor,
    Datalogger,
    Reactor(DeviceId),
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Target::Hal => f.write_str("the HAL"),
            Target::Supervisor => f.write_str("the supervisor"),
            Target::Datalogger => f.write_str("the datalogger"),
            Target::Reactor(d) => write!(f, "the reactor of {d}"),
        }
    }
}

impl Target {
    fn socket(&self, dir: &Path) -> PathBuf {
        match self {
            Target::Hal => hal_wire::ext_socket_path(dir),
            Target::Supervisor => supervisor_wire::ext_socket_path(dir),
            Target::Datalogger => datalogger_wire::ext_socket_path(dir),
            Target::Reactor(d) => reactor_wire::ext_socket_path(dir, d),
        }
    }

    fn service(&self) -> &'static str {
        match self {
            Target::Hal => hal_wire::SERVICE,
            Target::Supervisor => supervisor_wire::SERVICE,
            Target::Datalogger => datalogger_wire::SERVICE,
            Target::Reactor(_) => reactor_wire::SERVICE,
        }
    }
}

/// A lazily connected, reconnecting [`CqMux`] connection. A connection
/// that ended is replaced at the next call; a call is never repeated.
struct CqLink {
    path: PathBuf,
    hello: chibio_cq::ClientOptions,
    conn: tokio::sync::Mutex<Option<Arc<CqMux>>>,
}

impl CqLink {
    fn new(path: PathBuf, service: &str, client_name: &str) -> Self {
        let mut hello = chibio_cq::ClientOptions::new(service, client_name, chibio_cq::service::BUILD_VERSION);
        hello.send_buffer = chibio_cq::sock::STREAM_BUFFER;
        CqLink { path, hello, conn: tokio::sync::Mutex::new(None) }
    }

    /// The connection, (re)established if there is none or it ended.
    /// Waiting for it counts against the call's deadline.
    async fn mux<E: TransportError>(&self, method: &'static str, deadline: MonoNs) -> Result<Arc<CqMux>, E> {
        let until = tokio::time::Instant::now() + deadline.remaining();
        let timeout = || E::timeout(format!("{method}: connecting to {} timed out", self.path.display()));
        let mut conn = tokio::time::timeout_at(until, self.conn.lock()).await.map_err(|_| timeout())?;
        if let Some(m) = conn.as_ref().filter(|m| !m.is_closed()) {
            return Ok(m.clone());
        }
        *conn = None;
        let m = tokio::time::timeout_at(until, CqMux::connect(&self.path, &self.hello))
            .await
            .map_err(|_| timeout())?
            .map_err(|error| CqCallError::<E>::Transport { method, error }.into_domain())?;
        let m = Arc::new(m);
        *conn = Some(m.clone());
        Ok(m)
    }

    async fn call<Req, T, E>(&self, method: &'static str, command: u16, req: &Req, deadline: MonoNs) -> Result<T, E>
    where
        Req: serde::Serialize,
        T: serde::de::DeserializeOwned,
        E: TransportError + ArgumentError + serde::de::DeserializeOwned,
    {
        let body =
            chibio_cq::encode(req).map_err(|e| CqCallError::<E>::Codec { method, detail: e.to_string() }.into_domain())?;
        if body.len() > chibio_cq::MAX_REQUEST_BODY {
            return Err(E::invalid_argument(format!(
                "{method}: the request is too large ({} bytes encoded, at most {})",
                body.len(),
                chibio_cq::MAX_REQUEST_BODY
            )));
        }
        let mux = self.mux::<E>(method, deadline).await?;
        match mux.call(command, &body, deadline).await {
            Ok(b) => chibio_cq::decode(&b)
                .map_err(|e| CqCallError::<E>::Codec { method, detail: format!("reply: {e}") }.into_domain()),
            Err(CqError::Domain(b)) => Err(chibio_cq::decode::<E>(&b).unwrap_or_else(|e| {
                CqCallError::<E>::Codec { method, detail: format!("domain error: {e}") }.into_domain()
            })),
            Err(error) => Err(CqCallError::<E>::Transport { method, error }.into_domain()),
        }
    }
}

/// The connections to one target.
struct Links {
    ordinary: CqLink,
    urgent: CqLink,
    limit: Arc<Semaphore>,
}

/// The cq side of the manager: every forwarded call goes through
/// [`Forwarder::call`].
pub struct Forwarder {
    socket_dir: PathBuf,
    links: Mutex<HashMap<Target, Arc<Links>>>,
}

impl Forwarder {
    /// Forwards to the services in `socket_dir`.
    pub fn new(socket_dir: impl Into<PathBuf>) -> Self {
        Forwarder { socket_dir: socket_dir.into(), links: Mutex::new(HashMap::new()) }
    }

    fn links(&self, target: &Target) -> Arc<Links> {
        let mut m = self.links.lock().unwrap_or_else(|e| e.into_inner());
        m.entry(target.clone())
            .or_insert_with(|| {
                let path = target.socket(&self.socket_dir);
                Arc::new(Links {
                    ordinary: CqLink::new(path.clone(), target.service(), "manager"),
                    urgent: CqLink::new(path, target.service(), "manager/urgent"),
                    limit: Arc::new(Semaphore::new(MAX_IN_FLIGHT_PER_TARGET)),
                })
            })
            .clone()
    }

    /// Requests in flight on `target`'s ordinary connection now.
    pub fn in_flight(&self, target: &Target) -> usize {
        MAX_IN_FLIGHT_PER_TARGET - self.links(target).limit.available_permits()
    }

    /// Forwards one call (command `id`, request `req`) to `target`, on the
    /// urgent lane if `urgent`, with the absolute `deadline`.
    pub async fn call<Req, T, E>(
        &self,
        target: Target,
        method: &'static str,
        id: u16,
        urgent: bool,
        req: &Req,
        deadline: MonoNs,
    ) -> Result<T, E>
    where
        Req: serde::Serialize,
        T: serde::de::DeserializeOwned,
        E: TransportError + ArgumentError + serde::de::DeserializeOwned,
    {
        if deadline.has_passed() {
            return Err(E::timeout(format!("{method}: the deadline passed before the manager could forward it")));
        }
        let links = self.links(&target);
        if urgent {
            return links.urgent.call(method, id, req, deadline).await;
        }
        let permit = match tokio::time::timeout(deadline.remaining(), links.limit.clone().acquire_owned()).await {
            Ok(p) => p.expect("the semaphore is never closed"),
            Err(_) => {
                return Err(E::timeout(format!(
                    "{method}: {MAX_IN_FLIGHT_PER_TARGET} requests to {target} in flight until the deadline"
                )));
            }
        };
        let r = links.ordinary.call(method, id, req, deadline).await;
        drop(permit);
        r
    }
}
