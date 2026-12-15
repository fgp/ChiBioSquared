//! Binding server sockets (docs/design.md, "Services and sockets"): create the directory (mode 0700),
//! refuse to start if another instance answers on the socket, remove stale
//! socket files, restrict permissions.

use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

/// Mode of the socket directory created by [`bind`].
pub const DIR_MODE: u32 = 0o700;
/// Mode of the socket file.
pub const SOCKET_MODE: u32 = 0o600;

/// Binds `path` and returns a non-blocking std listener, ready for the
/// `serve_*` functions. Does not need a tokio runtime.
///
/// * The parent directory is created (mode [`DIR_MODE`]) if missing; an
///   existing directory is left alone.
/// * If `path` exists: when a connection succeeds, another instance is
///   running and the error kind is `AddrInUse`; when it fails, a stale socket
///   file is removed. Anything that is not a socket is never removed (error
///   `AlreadyExists`).
pub fn bind(path: &Path) -> io::Result<UnixListener> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))?;
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another instance is already serving {}", path.display()),
                ));
            }
            Err(_) => std::fs::remove_file(path)?,
        },
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} exists and is not a socket", path.display()),
            ));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}
