//! Absolute `CLOCK_BOOTTIME` time in nanoseconds, the unit of request
//! deadlines.
//!
//! `CLOCK_BOOTTIME` is the same for every process on one machine, so a
//! deadline written by the client means the same instant to the server, and
//! a request that waited in a socket buffer can't come back with a fresh
//! deadline. This is real time, never the virtual `chibio_clock`: the
//! transport's waits are real socket waits.

use std::time::Duration;

/// A point in `CLOCK_BOOTTIME` time, in nanoseconds (the stack uses no
/// `CLOCK_MONOTONIC`: docs/design.md, "Time").
///
/// `std::time::Instant` can't be built from raw nanoseconds, so the wire
/// format needs its own type.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MonoNs(i64);

impl MonoNs {
    /// The current time.
    pub fn now() -> MonoNs {
        let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: clock_gettime only writes the timespec we pass.
        let rc = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut ts) };
        assert_eq!(rc, 0, "clock_gettime(CLOCK_BOOTTIME) failed");
        #[allow(clippy::useless_conversion)] // time_t and c_long are 32 bit on armv7
        MonoNs(i64::from(ts.tv_sec) * 1_000_000_000 + i64::from(ts.tv_nsec))
    }

    /// `d` from now.
    pub fn after(d: Duration) -> MonoNs {
        MonoNs::now().saturating_add(d)
    }

    /// The time from raw nanoseconds, as carried in a header.
    pub const fn from_nanos(ns: i64) -> MonoNs {
        MonoNs(ns)
    }

    /// The raw nanoseconds, as carried in a header.
    pub const fn as_nanos(self) -> i64 {
        self.0
    }

    /// `self + d`, saturating at the maximum.
    pub fn saturating_add(self, d: Duration) -> MonoNs {
        let ns = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
        MonoNs(self.0.saturating_add(ns))
    }

    /// `self - d`, saturating at the minimum.
    pub fn saturating_sub(self, d: Duration) -> MonoNs {
        let ns = i64::try_from(d.as_nanos()).unwrap_or(i64::MAX);
        MonoNs(self.0.saturating_sub(ns))
    }

    /// How long from now until `self`; zero if it has passed.
    pub fn remaining(self) -> Duration {
        let d = self.0.saturating_sub(MonoNs::now().0);
        Duration::from_nanos(u64::try_from(d).unwrap_or(0))
    }

    /// Whether `self` is now or in the past.
    pub fn has_passed(self) -> bool {
        MonoNs::now() >= self
    }
}
