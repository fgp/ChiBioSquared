//! Children die with the supervisor (design.md 5): the supervisor keeps the
//! write end of a pipe and hands each child the read end as fd 3
//! (`--parent-pipe 3`). No child holds the write end, so when the
//! supervisor goes away, however it goes, every child sees end of file
//! there.
//!
//! [`watch`] starts the child's watcher: a thread of its own that blocks in
//! `poll` on that fd, independent of the dispatcher (which may be what
//! hangs). At end of file it raises `SIGTERM` in its own process, so the
//! child runs exactly the shutdown a `SIGTERM` starts (the HAL switches its
//! outputs off first).
//!
//! [`ParentPipe`] is the supervisor's side.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

/// The fd number the read end has in every child.
pub const CHILD_FD: RawFd = 3;

/// The supervisor's pipe: created once at start with `O_CLOEXEC`, so no
/// child inherits the write end; the read end is put on fd 3 of each child
/// by [`ParentPipe::install_in_child`].
#[derive(Debug)]
pub struct ParentPipe {
    read: OwnedFd,
    _write: OwnedFd,
}

impl ParentPipe {
    /// `pipe2(O_CLOEXEC)`.
    pub fn new() -> io::Result<ParentPipe> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: pipe2 into a live two-element array.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both fds were just created and are owned by nobody else.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        Ok(ParentPipe { read, _write: write })
    }

    /// The read end's fd in the supervisor (for
    /// [`install_in_child`](ParentPipe::install_in_child)).
    pub fn read_fd(&self) -> RawFd {
        self.read.as_raw_fd()
    }

    /// In the child, between `fork` and `exec` (`CommandExt::pre_exec`):
    /// puts `read_fd` on [`CHILD_FD`] without `CLOEXEC`. Async-signal-safe
    /// (only `dup2` and `fcntl`).
    pub fn install_in_child(read_fd: RawFd) -> io::Result<()> {
        // SAFETY: dup2/fcntl on fds of this (forked) process.
        unsafe {
            if read_fd == CHILD_FD {
                // dup2 onto itself would keep CLOEXEC.
                let flags = libc::fcntl(CHILD_FD, libc::F_GETFD);
                if flags < 0 || libc::fcntl(CHILD_FD, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::dup2(read_fd, CHILD_FD) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }
}

/// Starts the pipe watcher on `fd` (the child's `--parent-pipe`). The fd
/// gets `CLOEXEC` (nothing the child starts inherits it). At end of file or
/// an error on it, the watcher logs and raises `SIGTERM` in this process,
/// once.
pub fn watch(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl on an fd number; a bad fd is reported as an error.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0 {
            return Err(io::Error::other(format!("--parent-pipe {fd}: {}", io::Error::last_os_error())));
        }
        libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
    }
    std::thread::Builder::new().name("pipe-watcher".into()).spawn(move || {
        wait_for_eof(fd);
        tracing::warn!("the supervisor is gone (end of file on the parent pipe): shutting down as on SIGTERM");
        // SAFETY: kill(2) on our own process.
        unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    })?;
    Ok(())
}

/// Blocks until `fd` reports end of file, a hang-up or an error.
fn wait_for_eof(fd: RawFd) {
    let mut buf = [0u8; 64];
    loop {
        let mut p = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        // SAFETY: poll on one live pollfd.
        let n = unsafe { libc::poll(&mut p, 1, -1) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return;
        }
        if p.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            return;
        }
        if p.revents & libc::POLLIN != 0 {
            // Nobody writes; data would only be drained.
            // SAFETY: read into a live buffer.
            let r = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
            if r == 0 {
                return;
            }
            if r < 0 && io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn the_watcher_sees_the_write_end_close() {
        let p = ParentPipe::new().unwrap();
        let read = p.read.try_clone().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            wait_for_eof(read.as_raw_fd());
            let _ = tx.send(());
            drop(read);
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err(), "no end of file while the write end is open");
        let t0 = Instant::now();
        drop(p);
        rx.recv_timeout(Duration::from_secs(5)).expect("end of file after the write end closed");
        assert!(t0.elapsed() < Duration::from_secs(1));
    }
}
