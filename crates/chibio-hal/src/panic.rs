//! The HAL process's panic hook.
//!
//! A panic in a HAL thread (`hal-safety`, `hal-exec-<slot>`, `hal-maint`,
//! `hal-watchdog`) must not leave a process running that no longer
//! enforces TTLs, leases and pump stops: the hook aborts, which stops the
//! watchdog toggling and so removes power from the reactors.
//!
//! The abort comes before any write that can block. The panic is logged
//! through `tracing`, whose writer never blocks (`chibio_cq::logging`);
//! the standard hook and a direct line on stderr are not used for HAL
//! threads, because with a stalled log reader (journald) they block, and a
//! `hal-safety` blocked in its panic hook would leave the watchdog toggling
//! with no TTL, lease or pump expiry running. The log writer gets
//! [`LOG_GRACE`] to write the line; if it can't, the line is lost.
//!
//! Panics in other threads (RPC handlers, which the RPC layer catches per
//! request) go to the standard hook as before.

use std::time::Duration;

/// How long a panicking HAL thread waits before it aborts, so the log
/// writer can write the panic's line. A sleep, not a write: bounded
/// whatever the log reader does.
pub const LOG_GRACE: Duration = Duration::from_millis(100);

/// Whether a panic in the thread called `name` aborts the process.
pub fn aborts(name: &str) -> bool {
    name.starts_with("hal-")
}

/// Installs the hook. Call once, early in `main`, after the logging.
pub fn install_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>");
        if aborts(name) {
            tracing::error!(
                thread = %name,
                "panic in a HAL thread: aborting (the watchdog stops, reactors lose power): {info}"
            );
            std::thread::sleep(LOG_GRACE);
            std::process::abort();
        }
        tracing::error!(thread = %name, "panic: {info}");
        default(info);
    }));
}
