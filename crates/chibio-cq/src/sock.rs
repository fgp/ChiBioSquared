//! `SOCK_SEQPACKET` sockets: bind, connect, accept, send, receive
//! (design.md 3.2).
//!
//! Every socket is `SOCK_CLOEXEC` (the supervisor spawns children) and
//! non-blocking once set up. Every send is `MSG_DONTWAIT | MSG_NOSIGNAL`:
//! a full buffer is an error, never a wait, and a dead peer is an error,
//! never a `SIGPIPE`.

use std::io;
use std::mem;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Mode of a socket directory created by [`bind`].
pub const DIR_MODE: u32 = 0o700;
/// Mode of the socket file.
pub const SOCKET_MODE: u32 = 0o600;
/// Send buffer of a call connection (one call at a time): a few
/// maximum-size messages.
pub const CALL_BUFFER: usize = 256 * 1024;
/// Send buffer of multiplexed connections, one-way streams and
/// subscriptions.
pub const STREAM_BUFFER: usize = 1024 * 1024;
/// Send buffer of a data sink's connection to the datalogger
/// (docs/datasink.md 4, review M3): with the sink's unsent events
/// ([`MAX_UNSENT_EVENT_BYTES`](chibio_api::limits::MAX_UNSENT_EVENT_BYTES))
/// what one owner holds at most.
pub const DATA_SINK_BUFFER: usize = 128 * 1024;

const LISTEN_BACKLOG: libc::c_int = 256;

/// The stack's default socket directory, as `chibio_manager::DEV_SOCKET_DIR`
/// (the systemd units pass `/run/chibio` explicitly). The same rule as
/// `chibio_manager::socket_dir`, copied so that processes that don't link
/// tarpc (the datalogger) resolve the directory the same way.
pub const DEFAULT_SOCKET_DIR: &str = "/tmp/chibio";
/// The environment variable naming the socket directory.
pub const SOCKET_DIR_ENV: &str = "CHIBIO_SOCKET_DIR";

/// The socket directory: `explicit` (a `--socket-dir` argument) if given,
/// else `$CHIBIO_SOCKET_DIR` if set and not empty, else
/// [`DEFAULT_SOCKET_DIR`].
pub fn socket_dir(explicit: Option<&Path>) -> std::path::PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    match std::env::var_os(SOCKET_DIR_ENV) {
        Some(v) if !v.is_empty() => std::path::PathBuf::from(v),
        _ => std::path::PathBuf::from(DEFAULT_SOCKET_DIR),
    }
}

fn cvt(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) }
}

fn sockaddr(path: &Path) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: sockaddr_un is plain old data; all zeroes is valid.
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket path {} is too long or contains NUL", path.display()),
        ));
    }
    for (d, s) in addr.sun_path.iter_mut().zip(bytes) {
        *d = *s as libc::c_char;
    }
    let len = mem::size_of::<libc::sa_family_t>() + bytes.len() + 1;
    Ok((addr, len as libc::socklen_t))
}

fn new_socket(nonblocking: bool) -> io::Result<OwnedFd> {
    let mut ty = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    if nonblocking {
        ty |= libc::SOCK_NONBLOCK;
    }
    // SAFETY: plain socket(2); on success we own the new fd.
    let fd = cvt(unsafe { libc::socket(libc::AF_UNIX, ty, 0) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd we own.
    let flags = cvt(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    cvt(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

fn setsockopt_int(fd: RawFd, opt: libc::c_int, value: libc::c_int) -> io::Result<()> {
    // SAFETY: setsockopt with a pointer to a live c_int and its size.
    cvt(unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            opt,
            (&value as *const libc::c_int).cast(),
            mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    })?;
    Ok(())
}

/// The kernel's send buffer limit of `fd` (`SO_SNDBUF`; the kernel doubles
/// the value it was set to, for bookkeeping overhead).
pub fn send_buffer(fd: BorrowedFd<'_>) -> io::Result<usize> {
    let mut v: libc::c_int = 0;
    let mut len = mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: getsockopt into a live c_int with its size.
    cvt(unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&mut v as *mut libc::c_int).cast(),
            &mut len,
        )
    })?;
    Ok(v as usize)
}

static FORCE_WARNED: AtomicBool = AtomicBool::new(false);

/// Sets the send buffer to `bytes`: with `SO_SNDBUFFORCE` (needs
/// `CAP_NET_ADMIN`, i.e. root on the device), falling back to `SO_SNDBUF`,
/// which the kernel caps at `net.core.wmem_max`. The fallback is logged
/// once per process. Returns whether the forced size was set.
pub fn set_send_buffer(fd: BorrowedFd<'_>, bytes: usize) -> io::Result<bool> {
    let v = libc::c_int::try_from(bytes).unwrap_or(libc::c_int::MAX);
    match setsockopt_int(fd.as_raw_fd(), libc::SO_SNDBUFFORCE, v) {
        Ok(()) => Ok(true),
        Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
            if !FORCE_WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!(
                    "SO_SNDBUFFORCE not permitted (no CAP_NET_ADMIN); send buffers are capped by net.core.wmem_max"
                );
            }
            setsockopt_int(fd.as_raw_fd(), libc::SO_SNDBUF, v)?;
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// Binds a listening `SOCK_SEQPACKET` socket at `path` (non-blocking),
/// like `chibio_manager::sock::bind`:
///
/// * the parent directory is created with mode [`DIR_MODE`] if missing;
///   an existing directory is left alone;
/// * if `path` exists and a connection to it succeeds, another instance is
///   serving: error `AddrInUse`. If the connection fails, the stale socket
///   file is removed. Anything that is not a socket is never removed
///   (error `AlreadyExists`);
/// * the socket file gets mode [`SOCKET_MODE`].
pub fn bind(path: &Path) -> io::Result<OwnedFd> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(DIR_MODE))?;
        }
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => match connect_raw(path, Duration::from_millis(100)) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another instance is already serving {}", path.display()),
                ));
            }
            // A stream socket of some other server: alive, not ours to remove.
            Err(e) if e.raw_os_error() == Some(libc::EPROTOTYPE) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("{} is served by a socket of another type", path.display()),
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
    let fd = new_socket(true)?;
    let (addr, len) = sockaddr(path)?;
    // SAFETY: bind/listen with a valid sockaddr_un and its length.
    cvt(unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) })?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE))?;
    cvt(unsafe { libc::listen(fd.as_raw_fd(), LISTEN_BACKLOG) })?;
    Ok(fd)
}

fn connect_raw(path: &Path, timeout: Duration) -> io::Result<OwnedFd> {
    let fd = new_socket(false)?;
    // A unix connect completes at once unless the listener's backlog is
    // full; then it waits up to SO_SNDTIMEO (0 would mean forever).
    let timeout = timeout.max(Duration::from_micros(1));
    let tv = libc::timeval {
        tv_sec: timeout.as_secs().min(i32::MAX as u64) as _,
        tv_usec: timeout.subsec_micros() as _,
    };
    // SAFETY: setsockopt with a live timeval and its size.
    cvt(unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDTIMEO,
            (&tv as *const libc::timeval).cast(),
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    })?;
    let (addr, len) = sockaddr(path)?;
    loop {
        // SAFETY: connect with a valid sockaddr_un and its length.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) };
        if rc == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) | Some(libc::EINPROGRESS) => {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "connect: the server's backlog stayed full"));
            }
            _ => return Err(e),
        }
    }
    set_nonblocking(fd.as_raw_fd())?;
    Ok(fd)
}

/// Connects to the server at `path`, waiting at most `timeout` for a full
/// backlog to make room (error kind `TimedOut`), and sets the send buffer
/// to `send_buffer` bytes. The socket is non-blocking.
pub fn connect(path: &Path, timeout: Duration, send_buffer: usize) -> io::Result<OwnedFd> {
    let fd = connect_raw(path, timeout)?;
    set_send_buffer(fd.as_fd(), send_buffer)?;
    Ok(fd)
}

/// Connects to the server at `path` without waiting: a full backlog is an
/// error of kind `WouldBlock`. Sets the send buffer to `send_buffer` bytes.
/// The socket is non-blocking.
pub fn try_connect(path: &Path, send_buffer: usize) -> io::Result<OwnedFd> {
    let fd = new_socket(true)?;
    let (addr, len) = sockaddr(path)?;
    loop {
        // SAFETY: connect with a valid sockaddr_un and its length.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) };
        if rc == 0 {
            break;
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            // An interrupted connect that completed meanwhile.
            Some(libc::EISCONN) => break,
            Some(libc::EAGAIN) | Some(libc::EINPROGRESS) => {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "connect: the server's backlog is full"));
            }
            _ => return Err(e),
        }
    }
    set_send_buffer(fd.as_fd(), send_buffer)?;
    Ok(fd)
}

/// Whether the peer of `fd` has hung up (`POLLRDHUP`, `POLLHUP` or
/// `POLLERR` now), without waiting.
pub fn hung_up(fd: BorrowedFd<'_>) -> bool {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLRDHUP, revents: 0 };
    // SAFETY: poll on one live pollfd, not waiting.
    let rc = unsafe { libc::poll(&mut p, 1, 0) };
    rc > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR) != 0
}

/// Accepts one connection from a non-blocking listener: `Ok(None)` when
/// none is waiting. The new socket is non-blocking and `SOCK_CLOEXEC`.
pub fn accept(listener: BorrowedFd<'_>) -> io::Result<Option<OwnedFd>> {
    loop {
        // SAFETY: accept4 without an address; on success we own the fd.
        let rc = unsafe {
            libc::accept4(
                listener.as_raw_fd(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            )
        };
        if rc >= 0 {
            return Ok(Some(unsafe { OwnedFd::from_raw_fd(rc) }));
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::EINTR) | Some(libc::ECONNABORTED) => continue,
            Some(libc::EAGAIN) => return Ok(None),
            _ => return Err(e),
        }
    }
}

/// The pid of the peer, from `SO_PEERCRED`.
pub fn peer_pid(fd: BorrowedFd<'_>) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: getsockopt into a live ucred with its size.
    let rc = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.pid as u32)
}

/// Why a send failed.
#[derive(Debug, thiserror::Error)]
pub enum SendError {
    /// `EAGAIN`, `ENOBUFS`: the send buffer is full. Not delivered.
    #[error("send buffer full")]
    Busy,
    /// `ENOMEM`: no kernel memory. Not delivered.
    #[error("no kernel memory")]
    NoMemory,
    /// `EMSGSIZE`: larger than the send buffer allows. Not delivered.
    #[error("message too large for the socket")]
    TooLarge,
    /// `EPIPE`, `ENOTCONN`, `ECONNREFUSED`, `ECONNRESET`: the peer is gone.
    #[error("peer gone")]
    PeerGone,
    /// Anything else.
    #[error("send: {0}")]
    Other(io::Error),
}

/// Sends one message, never blocking and never raising `SIGPIPE`. A
/// `SOCK_SEQPACKET` send either queues the whole message or fails.
pub fn send(fd: BorrowedFd<'_>, msg: &[u8]) -> Result<(), SendError> {
    loop {
        // SAFETY: send from a live buffer with its length.
        let rc = unsafe {
            libc::send(
                fd.as_raw_fd(),
                msg.as_ptr().cast(),
                msg.len(),
                libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
            )
        };
        if rc >= 0 {
            debug_assert_eq!(rc as usize, msg.len(), "SOCK_SEQPACKET wrote part of a message");
            return Ok(());
        }
        let e = io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) | Some(libc::ENOBUFS) => SendError::Busy,
            Some(libc::ENOMEM) => SendError::NoMemory,
            Some(libc::EMSGSIZE) => SendError::TooLarge,
            Some(libc::EPIPE) | Some(libc::ENOTCONN) | Some(libc::ECONNREFUSED) | Some(libc::ECONNRESET) => {
                SendError::PeerGone
            }
            _ => SendError::Other(e),
        });
    }
}

/// Sends one message, waiting while the send buffer is full, with no time
/// limit: it returns once the peer has read enough to make room, or fails
/// when the peer is gone. For the data stream's full state after a
/// (re)connect (design.md 6.10); every other send is
/// [`send`].
pub fn send_blocking(fd: BorrowedFd<'_>, msg: &[u8]) -> Result<(), SendError> {
    loop {
        match send(fd, msg) {
            Err(SendError::NoMemory) => std::thread::sleep(Duration::from_millis(10)),
            Err(SendError::Busy) => {
                let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
                // SAFETY: poll on one live pollfd. Errors (EINTR) just loop.
                unsafe { libc::poll(&mut p, 1, -1) };
                if p.revents & (libc::POLLHUP | libc::POLLERR) != 0 && p.revents & libc::POLLOUT == 0 {
                    return Err(SendError::PeerGone);
                }
            }
            r => return r,
        }
    }
}

/// Receives one message without blocking: `Ok(0)` is end of file, error
/// kind `WouldBlock` means nothing is queued. A message longer than `buf`
/// is truncated; size `buf` one byte above [`crate::MAX_MESSAGE`] to see
/// that.
pub fn recv(fd: BorrowedFd<'_>, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        // SAFETY: recv into a live buffer with its length.
        let rc = unsafe { libc::recv(fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len(), libc::MSG_DONTWAIT) };
        if rc >= 0 {
            return Ok(rc as usize);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Waits until `fd` is readable (or hung up) or `timeout` passes. Returns
/// whether it is ready.
pub fn poll_readable(fd: BorrowedFd<'_>, timeout: Duration) -> io::Result<bool> {
    let mut p = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let ts = libc::timespec {
        tv_sec: timeout.as_secs().min(i32::MAX as u64) as _,
        tv_nsec: timeout.subsec_nanos() as _,
    };
    loop {
        // SAFETY: ppoll on one live pollfd, with a live timespec.
        let rc = unsafe { libc::ppoll(&mut p, 1, &ts, std::ptr::null()) };
        if rc >= 0 {
            return Ok(rc > 0);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::EINTR) {
            return Err(e);
        }
    }
}

/// Shuts both directions of the connection down: the peer sees end of
/// file; queued messages it hasn't read yet stay readable for it.
pub fn shutdown(fd: BorrowedFd<'_>) {
    // SAFETY: shutdown on a live fd; errors (already shut) don't matter.
    unsafe { libc::shutdown(fd.as_raw_fd(), libc::SHUT_RDWR) };
}
