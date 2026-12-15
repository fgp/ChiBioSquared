//! An exclusive `flock` on a file that holds the owner's pid: "is a process
//! for this service alive, and which one?" without a socket round trip.
//! A small copy of `chibio_manager`'s former pidlock, so that processes on the command
//! queue don't link tarpc or tokio for it.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::fd::AsRawFd;
use std::path::Path;

/// A held lock; released when dropped or when the process exits (also when
/// it is killed: the kernel drops `flock`s with the last fd).
#[derive(Debug)]
pub struct PidLock {
    _file: File,
}

fn try_flock(f: &File) -> io::Result<()> {
    // SAFETY: plain flock on an open fd.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl PidLock {
    /// Takes the lock without waiting and writes our pid into the file.
    /// `Err` of kind `WouldBlock` if another process holds it.
    pub fn try_acquire(path: &Path) -> io::Result<PidLock> {
        let mut f = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
        try_flock(&f)?;
        f.set_len(0)?;
        f.rewind()?;
        writeln!(f, "{}", std::process::id())?;
        Ok(PidLock { _file: f })
    }
}

/// The pid of the process holding the lock at `path`, if any.
pub fn holder(path: &Path) -> Option<u32> {
    let mut f = File::open(path).ok()?;
    match try_flock(&f) {
        // Nobody holds it (our probe lock is released with `f`).
        Ok(()) => None,
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            let mut s = String::new();
            f.read_to_string(&mut s).ok()?;
            s.trim().parse().ok()
        }
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holder_is_reported_only_while_held() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.lock");
        assert_eq!(holder(&p), None);
        let l = PidLock::try_acquire(&p).unwrap();
        // flock locks belong to the open file description: a second open in
        // the same process conflicts, like another process would.
        assert_eq!(holder(&p), Some(std::process::id()));
        assert_eq!(PidLock::try_acquire(&p).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(l);
        assert_eq!(holder(&p), None);
        assert!(PidLock::try_acquire(&p).is_ok());
    }
}
