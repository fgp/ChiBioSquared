//! # chibio-web — the stateless web service (docs/design.md, "Web service and UI")
//!
//! * [`api`]: `/api/v2`, the JSON interface, a thin layer over the
//!   manager's services (async `chibio-manager` clients, see [`backend`]):
//!   commands, the experiments, the history (the manager's paged
//!   `history`).
//! * [`assets`]: the frontend (`web/`), embedded or from `--web-root`.
//! * [`stream`]: the live stream (`/api/v2/stream`, SSE) and the state at
//!   once (`/api/v2/state`): the manager's `watch_next` ([`live`]).
//! * [`library`]: the script library (the manager's `scripts`).
//!
//! The service keeps no experiment data and talks to nothing but the
//! manager (design.md 9.2).

pub mod api;
mod archive;
pub mod assets;
pub mod backend;
pub mod error;
pub mod library;
pub mod live;
pub mod manual;
pub mod stream;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;

/// Where the web service finds the manager.
#[derive(Clone, Debug)]
pub struct Config {
    /// The manager's `control.json.sock`.
    pub control_socket: PathBuf,
    /// The manager's `reactors.json.sock`.
    pub reactors_socket: PathBuf,
    /// Serve the frontend from this directory instead of the embedded copy.
    pub web_root: Option<PathBuf>,
}

impl Config {
    /// The manager's sockets in `socket_dir`.
    pub fn in_dir(socket_dir: &Path) -> Config {
        Config {
            control_socket: chibio_manager::control_socket(socket_dir),
            reactors_socket: chibio_manager::reactors_socket(socket_dir),
            web_root: None,
        }
    }
}

/// Shared state of all handlers.
pub struct AppState {
    pub backend: backend::Backend,
    /// The manager's `control.json.sock` (each stream opens its own
    /// connection to it).
    pub control_socket: PathBuf,
    /// Manual-control sessions of the open stream connections.
    pub sessions: manual::Sessions,
    /// Serve the frontend from this directory instead of the embedded copy.
    pub web_root: Option<PathBuf>,
}

impl AppState {
    /// A state for the stack described by `cfg`.
    pub fn new(cfg: Config) -> Arc<Self> {
        Arc::new(AppState {
            backend: backend::Backend::new(&cfg.control_socket, &cfg.reactors_socket),
            control_socket: cfg.control_socket,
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
