//! # chibio-manager — the manager (docs/design.md 2.1)
//!
//! The one door between the outside clients (the web, `chibioctl`) and the
//! stack. It serves generated tarpc services (JSON over Unix sockets) on its
//! own tokio runtime and forwards their calls over the command queue
//! (`CqMux`) to the HAL, the reactors and the supervisor, with the caller's
//! absolute deadline:
//!
//! | Socket | Service | Behind it |
//! |---|---|---|
//! | `control.json.sock` | [`api::ControlApi`] | the supervisor's calls (forwarded) and the manager's own ([`local`], [`lifecycle`]) |
//! | `hal.json.sock` | [`api::HalApi`] | the HAL, without `health` (the supervisor's only) |
//! | `reactors.json.sock` | [`api::ReactorsApi`] | every reactor, the device as first argument |
//! | `manager.sock` (cq) | [`server::CqOps`] | the supervisor's presence notices (each starts the device's join sequence) and `ping` |
//!
//! The same crate gives the clients their async tarpc clients
//! ([`api::AsyncControlClient`], [`api::AsyncHalClient`],
//! [`api::AsyncReactorsClient`]) and blocking facades over them that
//! implement the `chibio-api` traits ([`facade`]).
//!
//! | Module | Contents |
//! |---|---|
//! | [`api`] | the tarpc services and clients, expanded from the command queue's tables |
//! | [`finite`] | refusing the floats JSON cannot carry (NaN, infinity) |
//! | [`forward`] | the cq side: one `CqMux` per target, the in-flight limit, the urgent lane |
//! | [`journal`] | `logs`: pages of the systemd journal (`journalctl -o json`) |
//! | [`lifecycle`] | the experiment lifecycle (create, end, delete, …) and the reactors' joins |
//! | [`live`] | the datalogger subscription: live state, window, `watch_next` |
//! | [`local`] | the manager's own calls (the lifecycle's rows, `sysconfig`, `scripts`, `state`, `history`, …) |
//! | [`reads`] | `history` pages, `records`, `query` on an experiment database |
//! | [`server`] | starting and stopping the manager: listeners, runtime, presence |
//! | [`client`] | the reconnecting tarpc link of the clients |
//! | [`defaults`] | the system defaults of script settings (`get_default`, `set_default`) |
//! | [`download`] | an experiment's data as one reactor's CSV file or the zip of all (the web's `data.zip`, `chibioctl export`), streamed from `export_page` |
//! | [`facade`] | blocking facades implementing `ControlService`, `ReactorControl`, `Controller` … |
//! | [`runtime`], [`sock`] | the tokio runtime; binding sockets |
//! | [`storage`] | experiment folders and metadata, the current-experiment pointer, the CSV export, a device's stored state |

pub mod api;
pub mod client;
pub mod defaults;
pub mod download;
pub mod facade;
pub mod finite;
pub mod forward;
pub mod journal;
pub mod lifecycle;
pub mod live;
pub mod local;
pub mod reads;
pub mod runtime;
pub mod server;
pub mod sock;
pub mod storage;

use std::path::{Path, PathBuf};

pub use chibio_cq::service::deadlines;

/// A new experiment's id: 8 bytes of `/dev/urandom` (design.md 6.10).
pub fn random_experiment_id() -> chibio_api::ids::ExperimentId {
    use std::io::Read;
    let mut b = [0u8; 8];
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)) {
        Ok(()) => chibio_api::ids::ExperimentId::from_bits(u64::from_le_bytes(b)),
        // (Never on Linux; the hasher's seed is random too.)
        Err(_) => chibio_api::ids::ExperimentId::from_bits(random_generation()),
    }
}

/// A random join generation or live-stream epoch (design.md 6.3: never repeats
/// across restarts).
pub fn random_generation() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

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

/// Default socket directory during development.
pub const DEV_SOCKET_DIR: &str = "/tmp/chibio";
/// Socket directory of the systemd units, and `chibioctl`'s default.
pub const SERVICE_SOCKET_DIR: &str = "/run/chibio";
/// Environment variable overriding the socket directory for every binary.
pub const SOCKET_DIR_ENV: &str = "CHIBIO_SOCKET_DIR";

/// `<dir>/control.json.sock`: the manager's own calls and the supervisor's.
pub fn control_socket(dir: &Path) -> PathBuf {
    dir.join("control.json.sock")
}

/// `<dir>/hal.json.sock`: the HAL, forwarded.
pub fn hal_socket(dir: &Path) -> PathBuf {
    dir.join("hal.json.sock")
}

/// `<dir>/reactors.json.sock`: every reactor, forwarded.
pub fn reactors_socket(dir: &Path) -> PathBuf {
    dir.join("reactors.json.sock")
}

/// `<dir>/manager.lock`: held by the manager process for its whole life.
pub fn lock_path(dir: &Path) -> PathBuf {
    dir.join("manager.lock")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socket_paths() {
        let d = Path::new(DEV_SOCKET_DIR);
        assert_eq!(control_socket(d), Path::new("/tmp/chibio/control.json.sock"));
        assert_eq!(hal_socket(d), Path::new("/tmp/chibio/hal.json.sock"));
        assert_eq!(reactors_socket(d), Path::new("/tmp/chibio/reactors.json.sock"));
    }
}
