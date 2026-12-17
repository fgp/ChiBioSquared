//! Clock trust (docs/design.md, "Clock trust").
//!
//! The supervisor owns the trust state; reactor processes poll it through
//! `time_status` every 2 s and apply confirmations themselves.
//!
//! # Rules
//! * **NTP:** `Synced` when systemd-timesyncd reports synchronisation
//!   ([`NtpProbe`]: the flag file `/run/systemd/timesync/synchronized`, or
//!   `timedatectl show -p NTPSynchronized`; both read-only). Nothing else:
//!   stored data holds experiment time only, so there is no wall time to
//!   compare the clock with.
//! * **User:** `confirm_time` sets the system clock (`clock_settime`)
//!   and makes the state `UserConfirmed`. Only while `Unconfirmed`; a call
//!   while trusted changes nothing. The confirmation survives a supervisor
//!   restart within the same boot (`state/time_confirmation.json`, keyed by
//!   the kernel's boot ID).
//! * **Sticky:** once trusted, the state stays trusted for the life of the
//!   process (`UserConfirmed` may become `Synced` when NTP syncs). A later
//!   NTP correction is a clock *step*, not a loss of trust.
//! * **Discrepancy:** every wall-clock step (> 2 s, measured against the
//!   monotonic clock) is logged; one after a user confirmation while NTP is
//!   synchronised is the `clock_discrepancy` (logged as such; no data
//!   is rewritten).

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chibio_api::time::{ClockTrust, TimeSource, TimeStatus};
use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

/// systemd-timesyncd's flag file.
pub const TIMESYNC_FLAG: &str = "/run/systemd/timesync/synchronized";

/// A wall-clock step larger than this is reported.
const STEP_THRESHOLD_MS: i64 = 2000;

/// How often `timedatectl` is run at most.
const TIMEDATECTL_EVERY: Duration = Duration::from_secs(30);

/// Reads whether systemd-timesyncd has synchronised the clock.
pub struct NtpProbe {
    pub flag: PathBuf,
    /// Also ask `timedatectl show -p NTPSynchronized --value` (at most every
    /// 30 s) when the flag file is absent.
    pub timedatectl: bool,
    cache: Mutex<Option<(Instant, bool)>>,
}

impl NtpProbe {
    pub fn new(flag: impl Into<PathBuf>, timedatectl: bool) -> Self {
        NtpProbe {
            flag: flag.into(),
            timedatectl,
            cache: Mutex::new(None),
        }
    }

    pub fn synchronized(&self) -> bool {
        if self.flag.exists() {
            return true;
        }
        if !self.timedatectl {
            return false;
        }
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, v)) = *c {
            if at.elapsed() < TIMEDATECTL_EVERY {
                return v;
            }
        }
        let v = Command::new("timedatectl")
            .args(["show", "-p", "NTPSynchronized", "--value"])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes");
        *c = Some((Instant::now(), v));
        v
    }
}

/// `state/time_confirmation.json`: a user confirmation in this boot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfirmationFile {
    pub boot_id: String,
    pub confirmed_at: EpochMs,
}

/// The kernel's boot ID (changes at every boot).
#[cfg(target_os = "macos")]
pub fn boot_id() -> Option<String> {
    let mut buf = [0u8; 64];
    let mut len = buf.len();
    // SAFETY: sysctlbyname with a C string and a buffer of `len` bytes.
    let r = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let s = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?.to_str().ok()?;
    (r == 0 && !s.is_empty()).then(|| s.to_string())
}

/// The kernel's boot ID (changes at every boot).
#[cfg(target_os = "linux")]
pub fn boot_id() -> Option<String> {
    std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|s| s.trim().to_string())
}

/// What an update observed (for logging by the caller).
#[derive(Clone, Debug, PartialEq)]
pub enum TrustEvent {
    /// The state changed.
    Changed { from: ClockTrust, to: ClockTrust },
    /// The wall clock stepped by `delta_ms` relative to the monotonic clock
    /// (not by our own `confirm_time`). `discrepancy`: after a user
    /// confirmation, with NTP synchronised.
    Stepped { delta_ms: i64, discrepancy: bool },
}

/// The trust state machine. Pure: time and NTP readings are passed in.
#[derive(Clone, Debug)]
pub struct TrustTracker {
    trust: ClockTrust,
    ntp: bool,
    user_confirmed: bool,
    unconfirmed_since: Option<EpochMs>,
    last_confirmation: Option<(EpochMs, TimeSource)>,
    /// `wall − mono` at the last update, in ms.
    offset_ms: Option<i64>,
}

impl TrustTracker {
    /// The initial state at supervisor start. `user_confirmed_at`: a
    /// confirmation from this boot (from `time_confirmation.json`).
    pub fn new(user_confirmed_at: Option<EpochMs>) -> Self {
        TrustTracker {
            trust: ClockTrust::Unconfirmed,
            ntp: false,
            user_confirmed: user_confirmed_at.is_some(),
            unconfirmed_since: None,
            last_confirmation: user_confirmed_at.map(|t| (t, TimeSource::User)),
            offset_ms: None,
        }
    }

    pub fn trust(&self) -> ClockTrust {
        self.trust
    }

    /// Re-evaluates with a fresh NTP reading. `mono_ms` is monotonic time in
    /// ms (any origin, the same for every call).
    pub fn update(&mut self, ntp: bool, wall: EpochMs, mono_ms: i64) -> Vec<TrustEvent> {
        let mut ev = Vec::new();
        let offset = wall.0 - mono_ms;
        if let Some(prev) = self.offset_ms {
            let delta = offset - prev;
            if delta.abs() > STEP_THRESHOLD_MS {
                ev.push(TrustEvent::Stepped {
                    delta_ms: delta,
                    discrepancy: self.user_confirmed && ntp,
                });
            }
        }
        self.offset_ms = Some(offset);
        self.ntp = ntp;

        let from = self.trust;
        let to = if ntp {
            ClockTrust::Synced
        } else if from.is_trusted() {
            // Sticky; UserConfirmed stays until NTP takes over.
            from
        } else if self.user_confirmed {
            ClockTrust::UserConfirmed
        } else {
            ClockTrust::Unconfirmed
        };
        if to != from {
            if to == ClockTrust::Synced && !from.is_trusted() {
                self.last_confirmation = Some((wall, TimeSource::Ntp));
            }
            self.trust = to;
            ev.push(TrustEvent::Changed { from, to });
        }
        if self.trust.is_trusted() {
            self.unconfirmed_since = None;
        } else if self.unconfirmed_since.is_none() {
            self.unconfirmed_since = Some(wall);
        }
        ev
    }

    /// Records a user confirmation applied at `now` (the system clock was
    /// already set). Resets the step baseline so our own step is not
    /// reported.
    pub fn confirm_user(&mut self, now: EpochMs, mono_ms: i64) {
        self.user_confirmed = true;
        self.last_confirmation = Some((now, TimeSource::User));
        self.offset_ms = Some(now.0 - mono_ms);
        if !self.trust.is_trusted() {
            self.trust = ClockTrust::UserConfirmed;
        }
        self.unconfirmed_since = None;
    }

    pub fn status(&self, now: EpochMs) -> TimeStatus {
        TimeStatus {
            trust: self.trust,
            now,
            unconfirmed_since: self.unconfirmed_since,
            ntp_synchronized: self.ntp,
            last_confirmation: self.last_confirmation,
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const T: EpochMs = EpochMs(1_796_743_800_000);

    #[test]
    fn unconfirmed_until_ntp() {
        let mut t = TrustTracker::new(None);
        assert!(
            t.update(false, T, 0)
                .iter()
                .all(|e| !matches!(e, TrustEvent::Changed { .. }))
        );
        assert_eq!(t.trust(), ClockTrust::Unconfirmed);
        assert_eq!(t.status(T).unconfirmed_since, Some(T));
        let ev = t.update(true, EpochMs(T.0 + 2000), 2000);
        assert!(ev.contains(&TrustEvent::Changed {
            from: ClockTrust::Unconfirmed,
            to: ClockTrust::Synced
        }));
        let s = t.status(T);
        assert_eq!(s.trust, ClockTrust::Synced);
        assert_eq!(s.unconfirmed_since, None);
        assert_eq!(
            s.last_confirmation,
            Some((EpochMs(T.0 + 2000), TimeSource::Ntp))
        );
        // sticky
        t.update(false, EpochMs(T.0 + 4000), 4000);
        assert_eq!(t.trust(), ClockTrust::Synced);
    }

    #[test]
    fn user_confirmation_then_ntp_discrepancy() {
        let mut t = TrustTracker::new(None);
        t.update(false, EpochMs(1_600_000_000_000), 0);
        // the user sets the clock to T at mono 1000
        t.confirm_user(T, 1000);
        assert_eq!(t.trust(), ClockTrust::UserConfirmed);
        // our own step is not reported
        assert!(t.update(false, EpochMs(T.0 + 1000), 2000).is_empty());
        // NTP corrects it by +30 s
        let ev = t.update(true, EpochMs(T.0 + 2000 + 30_000), 3000);
        assert!(
            ev.contains(&TrustEvent::Stepped {
                delta_ms: 30_000,
                discrepancy: true
            }),
            "{ev:?}"
        );
        assert!(ev.contains(&TrustEvent::Changed {
            from: ClockTrust::UserConfirmed,
            to: ClockTrust::Synced
        }));
        assert_eq!(
            t.status(T).last_confirmation.map(|c| c.1),
            Some(TimeSource::User)
        );
    }

    #[test]
    fn persisted_confirmation_counts() {
        let mut t = TrustTracker::new(Some(T));
        t.update(false, T, 0);
        assert_eq!(t.trust(), ClockTrust::UserConfirmed);
    }
}
