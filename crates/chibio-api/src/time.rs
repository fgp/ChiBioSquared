//! Clock trust (docs/design.md, "Clock trust").

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

/// Whether the device's wall clock can be trusted. Owned by the supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClockTrust {
    /// `systemd-timesyncd` reports NTP synchronisation.
    Synced,
    /// Not synchronised and not confirmed (or the wall clock is earlier than
    /// the newest persisted `last_commit_wall`). Data timestamps are
    /// tentative.
    Unconfirmed,
    /// A user confirmed the time (`ControlService::confirm_time`), which set
    /// the system clock.
    UserConfirmed,
}

impl ClockTrust {
    /// `Synced` or `UserConfirmed`.
    pub fn is_trusted(self) -> bool {
        !matches!(self, ClockTrust::Unconfirmed)
    }
}

/// Who confirmed the time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimeSource {
    Ntp,
    User,
}

impl TimeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            TimeSource::Ntp => "ntp",
            TimeSource::User => "user",
        }
    }
}

/// Result of `ControlService::time_status` / `confirm_time`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimeStatus {
    pub trust: ClockTrust,
    /// The device's current wall time.
    pub now: EpochMs,
    /// Since when the clock has been `Unconfirmed` (for the UI banner).
    pub unconfirmed_since: Option<EpochMs>,
    /// The newest `last_commit_wall` found in any persisted state.
    pub newest_commit_wall: Option<EpochMs>,
    /// Raw `NTPSynchronized` reading (`false` if unreadable).
    pub ntp_synchronized: bool,
    /// When and how the time was last confirmed.
    pub last_confirmation: Option<(EpochMs, TimeSource)>,
}

/// Formats `t` as `YYYY-MM-DDTHH-MM-SS` (UTC, dashes instead of colons, so it
/// is safe in file names and sorts chronologically). Used for experiment
/// folder names (docs/design.md, "Storage layout on disk").
pub fn folder_timestamp(t: EpochMs) -> String {
    let secs = t.0.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}-{:02}-{:02}", sod / 3600, (sod % 3600) / 60, sod % 60)
}

/// Days since 1970-01-01 → (year, month, day), proleptic Gregorian
/// (H. Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_timestamps() {
        assert_eq!(folder_timestamp(EpochMs(0)), "1970-01-01T00-00-00");
        // 2026-12-08T15:30:00Z
        assert_eq!(folder_timestamp(EpochMs(1_796_743_800_000)), "2026-12-08T15-30-00");
        assert_eq!(folder_timestamp(EpochMs(951_782_400_000)), "2000-02-29T00-00-00");
    }
}
