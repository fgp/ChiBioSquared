//! Notices when the real-time clock is set (a user's confirmation, an NTP
//! step, `date -s`): a `timerfd` on `CLOCK_REALTIME`, armed far in the
//! future with `TFD_TIMER_CANCEL_ON_SET`, whose `read` fails with
//! `ECANCELED` whenever the clock is set (docs/design.md, "Anchoring").
//! No polling. Slewing (NTP's rate adjustments) does not trigger it, and
//! needs no anchoring: boot time runs at the slewed rate too.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

/// A `timerfd` that reports every setting of `CLOCK_REALTIME`.
pub struct ClockSetWatch {
    fd: OwnedFd,
}

impl ClockSetWatch {
    /// Creates and arms it.
    pub fn new() -> io::Result<ClockSetWatch> {
        // SAFETY: plain syscall; the fd is owned below.
        let fd = unsafe { libc::timerfd_create(libc::CLOCK_REALTIME, libc::TFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh fd we own.
        let w = ClockSetWatch { fd: unsafe { OwnedFd::from_raw_fd(fd) } };
        w.arm()?;
        Ok(w)
    }

    /// Arms the timer at an absolute time far in the future (it never
    /// expires; only a clock setting ends the wait).
    fn arm(&self) -> io::Result<()> {
        let spec = libc::itimerspec {
            it_interval: libc::timespec { tv_sec: 0, tv_nsec: 0 },
            // 2^31 - 1 s: the largest `time_t` also on 32-bit armv7.
            it_value: libc::timespec { tv_sec: i32::MAX as libc::time_t, tv_nsec: 0 },
        };
        // SAFETY: valid fd and itimerspec.
        let rc = unsafe {
            libc::timerfd_settime(
                self.fd.as_raw_fd(),
                libc::TFD_TIMER_ABSTIME | libc::TFD_TIMER_CANCEL_ON_SET,
                &spec,
                std::ptr::null_mut(),
            )
        };
        if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Blocks until the clock is set (`Ok`), re-arming the timer for the
    /// next one. Other errors are returned.
    pub fn wait(&self) -> io::Result<()> {
        let mut buf = [0u8; 8];
        loop {
            // SAFETY: reads at most 8 bytes into `buf`.
            let n = unsafe { libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if n >= 0 {
                // Expired (only if the clock was set beyond 2038): re-arm.
                self.arm()?;
                continue;
            }
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::ECANCELED) => {
                    self.arm()?;
                    return Ok(());
                }
                Some(libc::EINTR) => continue,
                _ => return Err(e),
            }
        }
    }
}
