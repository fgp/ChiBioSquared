//! # chibio-rpc — tarpc wiring (docs/design.md, "Communication")
//!
//! Carries the HAL's `chibio-api` service traits (`Controller`, `Reactor`,
//! `HalAdmin`) over tarpc on Unix sockets with the JSON codec, and gives the
//! outside clients (web, `chibioctl`) async clients of the reactors and the
//! supervisor over the command queue (`client::AsyncReactorClient`,
//! `client::AsyncSupervisorClient`, multiplexed `CqMux` connections to their
//! `.ext.sock` sockets). WP7 turns this crate into the manager.
//!
//! | Module | Contents |
//! |---|---|
//! | [`service`] | the tarpc service definition (`HalService`) |
//! | [`sock`] | binding sockets (directory, stale socket removal, permissions) |
//! | [`server`] | serving `Arc<dyn Trait>` implementations (blocking code runs on `spawn_blocking`) |
//! | [`client`] | reconnecting async clients (tarpc HAL; reactors and supervisor over cq) and the HAL's blocking facades |
//! | [`runtime`] | the per-process RPC tokio runtime |
//! | [`error`] | transport error to `HalError` / `ControlError` mapping |
//!
//! Servers are started from plain `main` threads with
//! `RpcRuntime::new()` + [`server::serve_hal`] etc.; blocking facades such as
//! [`client::HalClient`] are used from plain threads.

pub mod client;
pub mod error;
pub mod pidlock;
pub mod runtime;
pub mod server;
pub mod service;
pub mod sock;

use std::path::{Path, PathBuf};
use std::time::Duration;


pub use service::{HalService, HalServiceClient};

/// Resolves the socket directory: `explicit` (a `--socket-dir` argument) if
/// given, else `$CHIBIO_SOCKET_DIR`, else [`DEV_SOCKET_DIR`].
pub fn socket_dir(explicit: Option<&Path>) -> PathBuf {
    socket_dir_or(explicit, DEV_SOCKET_DIR)
}

/// [`socket_dir`] with another default than [`DEV_SOCKET_DIR`].
pub fn socket_dir_or(explicit: Option<&Path>, default: &str) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    match std::env::var_os(SOCKET_DIR_ENV) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => PathBuf::from(default),
    }
}

// ---------------------------------------------------------------------------
// Sockets
// ---------------------------------------------------------------------------

/// Default socket directory during development.
pub const DEV_SOCKET_DIR: &str = "/tmp/chibio";
/// Socket directory of the systemd units, and `chibioctl`'s default.
pub const SERVICE_SOCKET_DIR: &str = "/run/chibio";
/// Environment variable overriding the socket directory for every binary.
pub const SOCKET_DIR_ENV: &str = "CHIBIO_SOCKET_DIR";

/// `<dir>/hal.sock` — served by `chibio-hal`.
pub fn hal_socket(dir: &Path) -> PathBuf {
    dir.join("hal.sock")
}

// ---------------------------------------------------------------------------
// Deadlines (docs/design.md, "Deadlines"); callers may override per call.
// ---------------------------------------------------------------------------

/// Default deadlines per method group.
///
/// Deadlines are not a safety mechanism: outputs are kept safe inside the
/// HAL (leases, heater/UV TTL, pump cap, interlock), whatever a caller does.
/// A deadline only frees a caller from a component that hangs, so it must
/// never fire on one that is merely slow (queueing, CPU load, a slow eMMC
/// flush). Hence few, generous groups (docs/design.md, "Deadlines").
pub mod deadlines {
    use super::Duration;
    /// Every call without a longer group below.
    pub const DEFAULT: Duration = Duration::from_secs(30);
    /// `ReactorControl::measure` (an OD measurement takes
    /// n × ≈ 1.4 s).
    pub const MEASURE: Duration = Duration::from_secs(60);
    /// `scan`, `reset_fault`, `reprobe_slot`, `rescan`.
    pub const SCAN: Duration = Duration::from_secs(60);
    /// `deactivate_script`, `deactivate_all`, `join_experiment`, `leave_experiment`.
    pub const STOP: Duration = Duration::from_secs(120);
    /// `end_experiment`, `export_csv`.
    pub const LONG: Duration = Duration::from_secs(120);
    /// Added to `max_wait` for the deadline of the long poll
    /// `Reactor::wait_events` (the call is expected to take up to `max_wait`).
    pub const EVENT_WAIT_MARGIN: Duration = Duration::from_secs(10);
    /// Liveness polls of the supervisor (HAL `health`, reactor `status`):
    /// a hung child is detected after `max_poll_failures` of these.
    pub const LIVENESS: Duration = Duration::from_secs(10);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths() {
        let d = Path::new(DEV_SOCKET_DIR);
        assert_eq!(hal_socket(d), Path::new("/tmp/chibio/hal.sock"));
    }
}
