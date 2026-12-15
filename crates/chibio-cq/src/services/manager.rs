//! The manager's command-queue listener (`manager.sock`): the wire layer
//! generated from [`manager_methods!`](crate::manager_methods!). The
//! supervisor sends it the presence notices (`reactor_presence`, one-way)
//! and polls its `ping`. The server side is the manager's (WP7); tests
//! serve a fake through the generated [`Ops`].

use std::path::{Path, PathBuf};

crate::manager_methods!(crate::service);

/// The manager's listener in `socket_dir`.
pub fn socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("manager.sock")
}
