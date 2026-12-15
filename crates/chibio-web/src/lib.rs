//! # chibio-web — the stateless web service (docs/design.md, "Web service and UI")
//!
//! * [`api`]: `/api/v2`, the JSON interface, a thin layer over the
//!   supervisor's `ControlService` and the reactors' `ReactorControl`
//!   (async chibio-rpc clients, see [`backend`]) for commands, and the
//!   experiment databases (read-only, `chibio-store-read`) plus the datalogger
//!   for history.
//! * [`assets`]: the frontend (`web/`), embedded or from `--web-root`.
//! * [`stream`]: the live stream (`/api/v2/stream`, SSE) and state snapshot
//!   (`/api/v2/state`), fed by one subscription to the datalogger
//!   ([`live`]).
//! * [`library`]: the script library (from the supervisor).
//!
//! The service keeps no experiment data.

pub mod api;
mod archive;
pub mod assets;
pub mod backend;
pub mod datalogger;
pub mod error;
pub mod library;
pub mod live;
pub mod manual;
pub mod stream;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;

/// Where the web service finds the stack, and its timings.
#[derive(Clone, Debug)]
pub struct Config {
    /// The supervisor's socket (`control.sock`); the reactors' sockets come
    /// from its reactor list.
    pub supervisor_socket: PathBuf,
    /// The datalogger's socket (`datalogger.sock`).
    pub datalogger_socket: PathBuf,
    /// Serve the frontend from this directory instead of the embedded copy.
    pub web_root: Option<PathBuf>,
    /// The live thread outlives its last client this long.
    pub linger: Duration,
    /// Wait before the live thread listens again.
    pub backoff: Duration,
}

impl Config {
    /// The stack's sockets in `socket_dir`, default timings.
    pub fn in_dir(socket_dir: &Path) -> Config {
        Config {
            supervisor_socket: chibio_cq::services::supervisor::ext_socket_path(socket_dir),
            datalogger_socket: chibio_cq::services::datalogger::socket_path(socket_dir),
            web_root: None,
            linger: live::LINGER,
            backoff: live::BACKOFF,
        }
    }
}

/// Shared state of all handlers.
pub struct AppState {
    pub backend: backend::Backend,
    pub live: Arc<live::Live>,
    /// The script library and its declarations.
    pub library: Arc<dyn library::ScriptLibrary>,
    /// Manual-control sessions of the open stream connections.
    pub sessions: manual::Sessions,
    /// Serve the frontend from this directory instead of the embedded copy.
    pub web_root: Option<PathBuf>,
}

impl AppState {
    /// A state for the stack described by `cfg`, with the script library
    /// from the supervisor.
    pub fn new(cfg: Config) -> Arc<Self> {
        let library = Arc::new(library::FromSupervisor::new(&cfg.supervisor_socket));
        Self::with_library(cfg, library)
    }

    /// As [`new`](Self::new) with another script library (tests).
    pub fn with_library(cfg: Config, library: Arc<dyn library::ScriptLibrary>) -> Arc<Self> {
        Arc::new(AppState {
            backend: backend::Backend::new(&cfg.supervisor_socket),
            live: live::Live::new(&cfg.datalogger_socket, cfg.linger, cfg.backoff),
            library,
            sessions: manual::Sessions::default(),
            web_root: cfg.web_root,
        })
    }
}

/// The complete router: `/api/v2` and the frontend.
pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .nest("/api/v2", api::router())
        .route("/api", axum::routing::any(|| async { error::ApiError::not_found("no such endpoint") }))
        .route("/api/{*rest}", axum::routing::any(|| async { error::ApiError::not_found("no such endpoint") }))
        .fallback(assets::serve)
        .with_state(state)
}
