//! The manager's live data for its clients (docs/design.md
//! 7.8; docs/rpc-methods.md, "Manager", `watch_next`): a long poll over
//! the manager's window of recent items.
//!
//! * [`WatchCursor`]: where a client is. [`WatchCursor::default`] is a
//!   fresh cursor: its first answer is the consistent state under the
//!   filter, then the items after it.
//! * [`WatchFilter`]: (device, key prefix); an empty list means
//!   everything.
//! * [`WatchItem`]: what the window holds.
//! * [`WatchReply`]: items and the next cursor, or `Reload`.
//!
//! Three rules hold for every item, whatever its keys:
//!
//! * **Nulls.** An entry without a value (`State`, `System`) is a key set
//!   to null: it stays, with its metadata. Keys leave only through a
//!   `full` item (the whole state: a key not listed is gone), or with
//!   their device (`Presence` gone).
//! * **Experiment.** Every entry, record and history row carries the id
//!   of the experiment its writer tagged it with (`experiment`, absent:
//!   none; design.md 6.10), whether it was stored or not: a value of a
//!   reactor that is not running the current experiment (`manager/experiment`
//!   names its id) is not the experiment's.
//! * **Numbers.** Only what is stored has a `seq` (records and history
//!   rows of the current experiment), dense but for loss (a gap means
//!   loss, explained by a `records_lost` event). Records and rows that are
//!   only relayed have none: they reach the clients that are watching,
//!   are not tracked by the cursor's `seqs`, and are not repeated to a
//!   fresh cursor (it gets the current state).
//! * **History order.** The rows of one `History` item are in `t_exp`
//!   order, ties by `seq` (rows without `t_exp` and `seq`, which are not
//!   stored, first). Across items there is no such order: a row can
//!   be earlier in `t_exp` than one already sent (owners stamp their own
//!   rows, and nothing waits for a late one), so a client that draws or
//!   fills forward orders by (`t_exp`, `seq`) itself.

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
    /// Per device, the last `seq` delivered (the datalogger's numbers of
    /// stored records and rows; relayed-only ones have none). In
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

/// A device's state changed at a checkpoint of one of its owners
/// (docs/datasink.md 5.1): the entries it changed (with their metadata; an
/// entry without a value is a key set to null, docs/datasink.md 1). With
/// `full` the whole state under the filter: a fresh cursor's first
/// answer, the first checkpoint after a new subscription, or a checkpoint
/// at which a `clear` removed keys (review G2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StateItem {
    pub device: DeviceId,
    /// The checkpoint's `seq`: the highest number given to the device
    /// before it.
    pub seq: u64,
    /// The device's experiment time: the highest of its checkpoints'
    /// (docs/datasink.md G7); `None` while nothing it sent was stored.
    pub t_exp: Option<f64>,
    /// Real time of `t_exp`, translated by the manager from the
    /// experiment's `time_base` table; `None` where it can't be.
    #[serde(default)]
    pub t_real: Option<EpochMs>,
    /// The whole state: every key not listed is gone.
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
    /// History values of a device (one per changed `record` variable), in
    /// `t_exp` order, ties by `seq` (module docs: a later item can hold an
    /// earlier row).
    History { device: DeviceId, rows: Vec<HistoryItem> },
    /// Everything of the device up to `committed_seq` is in the database.
    Committed { device: DeviceId, committed_seq: u64 },
    /// The device's first sender connection to the datalogger opened, or
    /// its last one ended (stale). Nothing starts over (docs/datasink.md
    /// 5.1).
    Connection { device: DeviceId, connected: bool },
    /// The system state changed (`hal/`, `system/`, `datalogger/`, and the
    /// manager's own `manager/`): the changed entries (without a value: a
    /// key set to null, for every key). With `full` (a fresh cursor's
    /// first answer) all of it. A key `<owner>/alert/<…>` (e.g.
    /// `datalogger/alert/commit`, `manager/alert/join/<device>`) is a
    /// warning while it is not null; its value says what is wrong
    /// (design.md 7.9).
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
