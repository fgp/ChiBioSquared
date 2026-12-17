//! The stack's log for its clients (docs/rpc-methods.md, "Manager",
//! `logs`): the manager reads the systemd journal of the stack's units
//! and hands out pages of it.
//!
//! * [`LogQuery`]: filters, where to start ([`LogQuery::cursor`] or
//!   [`LogQuery::since_us`]) and the direction.
//! * [`LogEntry`]: one journal entry, its known fields taken out.
//! * [`LogPage`]: entries (oldest first) and the cursors to go on with.

use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The longest `max_wait` of `logs`; a longer one is cut to it.
pub const MAX_LOG_WAIT: Duration = Duration::from_secs(10);

/// The most entries of one `logs` answer (a larger `limit` is cut to it).
pub const MAX_LOG_ENTRIES: u32 = 1000;

/// `limit` when the query gives none.
pub const DEFAULT_LOG_ENTRIES: u32 = 200;

/// A message longer than this is cut (bytes).
pub const MAX_LOG_MESSAGE: usize = 4 * 1024;

/// The other fields of an entry: at most this many …
pub const MAX_LOG_FIELDS: usize = 16;
/// … each value cut to this many bytes.
pub const MAX_LOG_FIELD_VALUE: usize = 256;

/// The `SYSLOG_IDENTIFIER`s of the stack's processes.
pub const STACK_PROCESSES: &[&str] = &[
    "chibio-supervisor",
    "chibio-hal",
    "chibio-reactor",
    "chibio-datalogger",
    "chibio-manager",
    "chibio-web",
];

/// Which way a page goes from its start.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogDirection {
    /// Back in time: from the cursor (excluded), else from the newest
    /// entry.
    #[default]
    Older,
    /// Forward: after the cursor, else from `since_us`, else from now.
    Newer,
}

/// Which part of the journal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogScope {
    /// The stack's units: `chibiosq.service` (the supervisor and its
    /// children) and `chibiosq-web.service`.
    #[default]
    Chibiosq,
    /// The whole journal: every unit, the kernel included.
    All,
}

/// A `logs` query. Every filter is optional; filters of different kinds
/// must all match.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogQuery {
    #[serde(default)]
    pub scope: LogScope,
    /// Entries of this device (journal field `DEVICE`).
    #[serde(default)]
    pub device: Option<String>,
    /// Entries of this script (`SCRIPT`).
    #[serde(default)]
    pub script: Option<String>,
    /// Entries of this process: its `SYSLOG_IDENTIFIER` (the stack's:
    /// [`STACK_PROCESSES`]; others: `kernel`, `sshd`, …), or a unit
    /// (`….service`, matched against `_SYSTEMD_UNIT`).
    #[serde(default)]
    pub process: Option<String>,
    /// Entries of this priority or more urgent (syslog 0 = emerg … 7 =
    /// debug; 4 = warnings and worse).
    #[serde(default)]
    pub max_priority: Option<u8>,
    /// Entries whose message contains this text (case ignored).
    #[serde(default)]
    pub text: Option<String>,
    /// Start at this journal cursor (a page's `older` or `newer`); the
    /// entry itself is not repeated.
    #[serde(default)]
    pub cursor: Option<String>,
    /// Without a cursor, [`LogDirection::Newer`] starts at this time
    /// (realtime, µs since the epoch).
    #[serde(default)]
    pub since_us: Option<i64>,
    #[serde(default)]
    pub direction: LogDirection,
    /// The most entries (default [`DEFAULT_LOG_ENTRIES`], at most
    /// [`MAX_LOG_ENTRIES`]).
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One journal entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogEntry {
    /// Realtime, µs since the epoch (`__REALTIME_TIMESTAMP`).
    pub time_us: i64,
    /// Syslog priority 0–7 (`PRIORITY`); `None` if the entry has none.
    pub priority: Option<u8>,
    /// `SYSLOG_IDENTIFIER`, else `_SYSTEMD_UNIT`, else `_COMM`; empty if
    /// none.
    pub process: String,
    /// `_SYSTEMD_UNIT`, if the entry has one.
    pub unit: Option<String>,
    /// `DEVICE`.
    pub device: Option<String>,
    /// `SCRIPT`.
    pub script: Option<String>,
    /// `MESSAGE`, cut to [`MAX_LOG_MESSAGE`].
    pub message: String,
    /// The entry's other fields (not the journal's own `_…` fields): at
    /// most [`MAX_LOG_FIELDS`], values cut to [`MAX_LOG_FIELD_VALUE`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
}

/// One page of `logs`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogPage {
    /// Oldest first, in both directions.
    pub entries: Vec<LogEntry>,
    /// Pass with [`LogDirection::Older`] for the entries before this page;
    /// `None`: the start of the journal is reached (or, going newer,
    /// nothing was read).
    pub older: Option<String>,
    /// Pass with [`LogDirection::Newer`] for the entries after this page;
    /// `None`: nothing was read (go on with `since_us` = `now_us`).
    pub newer: Option<String>,
    /// The manager's realtime when it answered, µs since the epoch.
    pub now_us: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_defaults_from_empty_json() {
        let q: LogQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q, LogQuery::default());
        assert_eq!(q.direction, LogDirection::Older);
        let q: LogQuery = serde_json::from_str(r#"{"direction":"newer","max_priority":4}"#).unwrap();
        assert_eq!(q.direction, LogDirection::Newer);
        assert_eq!(q.max_priority, Some(4));
        assert_eq!(q.scope, LogScope::Chibiosq);
        let q: LogQuery = serde_json::from_str(r#"{"scope":"all"}"#).unwrap();
        assert_eq!(q.scope, LogScope::All);
    }
}
