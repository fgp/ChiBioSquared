//! The manager's live data for its clients (docs/proposal-rpc-redesign.md
//! 6.6; docs/rpc-methods.md, "Manager", `watch_next`): a long poll over
//! the manager's window of recent items.
//!
//! * [`WatchCursor`]: where a client is. [`WatchCursor::default`] is a
//!   fresh cursor: its first answer is the consistent state under the
//!   filter, then the items after it.
//! * [`WatchFilter`]: (device, key prefix); an empty list means
//!   everything.
//! * [`WatchItem`]: what the window holds.
//! * [`WatchReply`]: items and the next cursor, or `Reload`.

use std::collections::BTreeMap;
use std::time::Duration;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::control::Presence;
use crate::ids::DeviceId;
use crate::stream::{Entry, HistoryItem, Record};

/// The longest `max_wait` of `watch_next`; a longer one is cut to it.
pub const MAX_WATCH_WAIT: Duration = Duration::from_secs(10);

/// Most items in one `watch_next` answer (the rest come with the next).
pub const MAX_WATCH_ITEMS: usize = 1000;

/// Where a client is in the manager's window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchCursor {
    /// The manager's epoch (random per start and new at every `Reset`
    /// from the datalogger); 0 for a fresh cursor.
    pub epoch: u64,
    /// The last window item delivered.
    pub counter: u64,
    /// Per device, the last `seq` delivered (the datalogger's numbers). In
    /// a fresh cursor: where the client's `history` ended; the window's
    /// records and history rows above it follow the state.
    #[serde(default)]
    pub seqs: BTreeMap<DeviceId, u64>,
}

impl WatchCursor {
    /// A fresh cursor that continues after `history` pages ending at
    /// `last_seq` of `device`.
    pub fn after(device: DeviceId, last_seq: u64) -> WatchCursor {
        WatchCursor { epoch: 0, counter: 0, seqs: [(device, last_seq)].into() }
    }

    /// Whether this is a fresh cursor.
    pub fn is_fresh(&self) -> bool {
        self.epoch == 0
    }
}

/// One entry of a `watch_next` filter: the keys of `device` under
/// `prefix` (`""`: all).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct WatchFilter {
    pub device: DeviceId,
    #[serde(default)]
    pub prefix: String,
}

/// A device's consistent state changed at a checkpoint: the entries it
/// changed (with their metadata), removed keys without a value. With
/// `full` the whole state under the filter: a fresh cursor's first
/// answer, or the first checkpoint after the device's state started over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateItem {
    pub device: DeviceId,
    /// The checkpoint's `seq`: the highest number given to the device
    /// before it.
    pub seq: u64,
    /// The device's experiment time at the checkpoint; `None` without a
    /// run.
    pub t_exp: Option<f64>,
    /// Real time of `t_exp`, translated by the manager from the
    /// experiment's `time_base` table; `None` where it can't be.
    #[serde(default)]
    pub t_real: Option<EpochMs>,
    /// The whole state: every key not listed is gone (removed keys are
    /// listed too, without a value, where the manager knew them).
    #[serde(default)]
    pub full: bool,
    pub entries: Vec<Entry>,
}

/// An item of the manager's window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchItem {
    /// A device's state at a checkpoint.
    State(StateItem),
    /// Event records of a device; without a device, the `system` events.
    Records { device: Option<DeviceId>, records: Vec<Record> },
    /// History values of a device (one per changed `record` variable).
    History { device: DeviceId, rows: Vec<HistoryItem> },
    /// Everything of the device up to `committed_seq` is in the database.
    Committed { device: DeviceId, committed_seq: u64 },
    /// The device's reactor connected to the datalogger (its state starts
    /// over) or its link dropped (stale).
    Connection { device: DeviceId, connected: bool },
    /// The system state changed (`hal/`, `system/`, `datalogger/`, and the
    /// manager's own `manager/`): the changed entries, removed keys
    /// without a value. With `full` (a fresh cursor's first answer) all of
    /// it.
    System {
        #[serde(default)]
        full: bool,
        entries: Vec<Entry>,
    },
    /// A presence notice of the supervisor: a reactor process started or
    /// ended (gone: its live state is dropped).
    Presence { device: DeviceId, presence: Presence },
    /// The manager's subscription to the datalogger is up or broken
    /// (while broken there is no live state).
    Datalogger { up: bool },
}

impl WatchItem {
    /// The device the item is about, if any.
    pub fn device(&self) -> Option<&DeviceId> {
        match self {
            WatchItem::State(s) => Some(&s.device),
            WatchItem::Records { device, .. } => device.as_ref(),
            WatchItem::History { device, .. }
            | WatchItem::Committed { device, .. }
            | WatchItem::Connection { device, .. }
            | WatchItem::Presence { device, .. } => Some(device),
            WatchItem::System { .. } | WatchItem::Datalogger { .. } => None,
        }
    }
}

/// The answer of `watch_next`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WatchReply {
    /// The items after the cursor (none if `max_wait` passed first) and
    /// the cursor to continue with.
    Items { items: Vec<WatchItem>, cursor: WatchCursor },
    /// The cursor is older than the window or of another epoch: drop what
    /// you hold above each device's committed `seq`, read `history` from
    /// there and start again with a fresh cursor.
    Reload { committed: BTreeMap<DeviceId, u64> },
}
