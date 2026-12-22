//! The live state and the window (design.md 7.8): the manager is the
//! datalogger's one subscriber.
//!
//! * **The subscription.** One thread (`manager-live`) listens on
//!   `datalogger.ext.sock` with each device's committed `seq` as `after`,
//!   applies the items to [`Live`] and listens again 1 s after the
//!   subscription ended. While it is broken the window gets
//!   `Datalogger {up: false}` and [`Live::state`] answers `Unavailable`.
//! * **The live state.** Per device the state of each of its owners as of
//!   that owner's last checkpoint (docs/datasink.md 5.1), built from the
//!   subscription alone: the datalogger relays a connection's `cleared`
//!   keys and its `values` just before its `checkpoint`, so they are held
//!   as pending and applied at the checkpoint, in order (the clear first:
//!   the view is never half cleared). Nothing starts over when an owner
//!   reconnects: its keys stay until it sends them again. A null value is
//!   kept as a key without a value; only a `cleared` item removes keys
//!   (G2), and a checkpoint that removed some is relayed as the device's
//!   full state. A `reset` (a new subscription) drops every device's state:
//!   the datalogger's opening snapshot that follows is the whole live view.
//!   A `gone` presence notice drops the device. The device's experiment
//!   time is the highest of its checkpoints' (G7: owners stamp their own
//!   checkpoints), none once a checkpoint has none (not recorded) or the
//!   experiment changes. The system state (device-less `values`) applies
//!   as it arrives, nulls kept; the manager's own keys (`manager/…`,
//!   [`Live::set_key`]) are part of it and follow the same rule: one of
//!   them, once set, stays (unset: a null).
//! * **History rows** are relayed one per item, so each `History` item's
//!   rows are in `t_exp` order, ties by `seq`; [`Live::recent`] sorts the
//!   window's rows the same way. Across items a row can be earlier than
//!   one sent before (owners stamp their own rows, G7).
//! * **The window**: the last items, each with a counter: at most
//!   [`WINDOW_ITEMS`] of them and [`WINDOW_BYTES`] (their MessagePack
//!   size: an item can carry many records or rows);
//!   a `reset` drops its uncommitted records and history rows and starts a
//!   new epoch, so every client reloads. When the current experiment
//!   changes, the records and history rows go too (they are the previous
//!   experiment's; [`Live::set_experiment`]). `watch_next` reads it
//!   ([`Live::watch_next`]); nothing is held per client.
//! * **Times.** The stream carries experiment time only. `watch_next`
//!   adds the real time to what it answers, from the current
//!   experiment's `time_base` table ([`Live::set_experiment`]), read
//!   again at most every [`TIME_BASE_TTL`] (the datalogger anchors a row
//!   when the clock becomes trusted or is set).

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chibio_api::control::{ControlError, ControlResult, Presence};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{CheckpointItem, Entry, HistoryItem, ListenRequest, PlainValue, Record, StreamItem};
use chibio_api::watch::{MAX_WATCH_ITEMS, MAX_WATCH_WAIT, StateItem, WatchCursor, WatchFilter, WatchItem, WatchReply};
use chibio_cq::MonoNs;
use chibio_store_read::TimeBase;
use chibio_cq::services::datalogger::{DataloggerListen, ext_socket_path};

/// Items the window holds at most.
pub const WINDOW_ITEMS: usize = 20_000;
/// Bytes (encoded as MessagePack) the window's items hold at most; the
/// newest item stays even if it alone is larger.
pub const WINDOW_BYTES: usize = 4 * 1024 * 1024;
/// The wait before listening again.
pub const RELISTEN: Duration = Duration::from_secs(1);
/// How long the time base read for the replies is used.
pub const TIME_BASE_TTL: Duration = Duration::from_secs(2);
/// The manager's own keys in the system state.
pub const MANAGER: &str = "manager/";

/// `manager/name/<device>`: a reactor's readable name in the current
/// experiment.
pub fn name_key(device: &DeviceId) -> String {
    format!("{MANAGER}name/{device}")
}

/// `manager/join/<device>`: a device's join status (design.md 7.10).
pub fn join_key(device: &DeviceId) -> String {
    format!("{MANAGER}join/{device}")
}

/// `manager/alert/join/<device>`: a warning while the confirmation of a
/// device's join keeps failing (a text; null otherwise). Like every
/// `<owner>/alert/…` key: non-null is a warning (design.md 7.9).
pub fn join_alert_key(device: &DeviceId) -> String {
    format!("{MANAGER}alert/join/{device}")
}

/// `manager/experiment`: the current experiment (`ExperimentInfo` as plain
/// data); null without one.
pub const EXPERIMENT_KEY: &str = "manager/experiment";

/// A relayed change waiting for its checkpoint.
enum Pending {
    /// A value (null included).
    Set(Box<Entry>),
    /// A key a `clear` removed from the live view.
    Clear(String),
}

#[derive(Default)]
struct Dev {
    /// The state: every key with its last value (`None`: null), its
    /// metadata kept.
    state: BTreeMap<String, Entry>,
    /// Relayed changes waiting for their checkpoint, in order.
    pending: Vec<Pending>,
    /// The next checkpoint is relayed as the full state (after a reset).
    full: bool,
    checkpoint: Option<CheckpointItem>,
    /// The highest experiment time of the checkpoints (G7).
    t_exp: Option<f64>,
}

struct Inner {
    up: bool,
    epoch: u64,
    /// The last counter given.
    counter: u64,
    /// Counter, item, its encoded size.
    window: VecDeque<(u64, WatchItem, usize)>,
    /// The sum of the window's sizes.
    window_bytes: usize,
    devices: BTreeMap<DeviceId, Dev>,
    /// The datalogger's system state.
    system: BTreeMap<String, Entry>,
    /// The manager's own keys.
    own: BTreeMap<String, Entry>,
    presence: BTreeMap<DeviceId, Presence>,
    committed: BTreeMap<DeviceId, u64>,
    /// Per device, the highest `seq` of a record or history row the window
    /// dropped.
    dropped: BTreeMap<DeviceId, u64>,
}

/// The current experiment's time base, as last read.
#[derive(Default)]
struct TimeCache {
    db: Option<PathBuf>,
    /// Whether `db` was set (by [`Live::set_experiment`]).
    set: bool,
    base: TimeBase,
    read_at: Option<std::time::Instant>,
}

impl TimeCache {
    fn get(&mut self) -> &TimeBase {
        let fresh = self.read_at.is_some_and(|t| t.elapsed() < TIME_BASE_TTL);
        if !fresh && let Some(db) = &self.db {
            // A failed read keeps the last one (or none).
            match chibio_store_read::DbReader::open(db).and_then(|r| r.time_base()) {
                Ok(b) => self.base = b,
                Err(e) => tracing::debug!("reading the time base of {}: {e}", db.display()),
            }
            self.read_at = Some(std::time::Instant::now());
        }
        &self.base
    }
}

/// Adds the real times to `item` (the stream has experiment time only).
fn with_real(item: &mut WatchItem, tb: &TimeBase) {
    match item {
        WatchItem::State(s) => s.t_real = s.t_exp.and_then(|t| tb.real_of(t)),
        WatchItem::Records { records, .. } => {
            for r in records {
                r.t_real = r.t_exp.and_then(|t| tb.real_of(t));
            }
        }
        WatchItem::History { rows, .. } => {
            for r in rows {
                r.t_real = r.t_exp.and_then(|t| tb.real_of(t));
            }
        }
        _ => {}
    }
}

/// The same for a reply.
fn reply_with_real(mut reply: WatchReply, tb: &mut TimeCache) -> WatchReply {
    if let WatchReply::Items { items, .. } = &mut reply
        && items.iter().any(|i| matches!(i, WatchItem::State(_) | WatchItem::Records { .. } | WatchItem::History { .. }))
    {
        let base = tb.get();
        for it in items {
            with_real(it, base);
        }
    }
    reply
}

/// History rows in `t_exp` order, ties by `seq`; rows without `t_exp` (not
/// stored) first.
fn sort_rows(rows: &mut [HistoryItem]) {
    rows.sort_by(|a, b| match (a.t_exp, b.t_exp) {
        (Some(x), Some(y)) => x.total_cmp(&y),
        (x, y) => x.is_some().cmp(&y.is_some()),
    }
    .then(a.seq.cmp(&b.seq)));
}

fn new_epoch() -> u64 {
    loop {
        let e = crate::random_generation();
        if e != 0 {
            return e;
        }
    }
}

/// An item's size in the window: its MessagePack encoding.
fn item_size(item: &WatchItem) -> usize {
    chibio_cq::encode(item).map_or(0, |b| b.len())
}

/// The highest `seq` an item carries for its device; none for records and
/// history rows that are only relayed (not stored: not numbered, not
/// tracked by the cursors, design.md 7.8).
fn item_seq(item: &WatchItem) -> Option<u64> {
    match item {
        WatchItem::State(s) => Some(s.seq),
        WatchItem::Records { records, .. } => records.iter().filter_map(|r| r.seq).max(),
        WatchItem::History { rows, .. } => rows.iter().filter_map(|r| r.seq).max(),
        _ => None,
    }
}

/// `item` as `filter` lets it pass (a `State` cut to its prefixes), or
/// `None`.
fn pass(item: &WatchItem, filter: &[WatchFilter]) -> Option<WatchItem> {
    if filter.is_empty() {
        return Some(item.clone());
    }
    fn of<'a>(filter: &'a [WatchFilter], d: &'a DeviceId) -> impl Iterator<Item = &'a str> + 'a {
        filter.iter().filter(move |f| &f.device == d).map(|f| f.prefix.as_str())
    }
    match item {
        WatchItem::System { .. } | WatchItem::Presence { .. } | WatchItem::Datalogger { .. } => Some(item.clone()),
        WatchItem::Records { device: None, .. } => Some(item.clone()),
        WatchItem::State(s) => {
            of(filter, &s.device).next()?;
            let entries: Vec<Entry> =
                s.entries.iter().filter(|e| of(filter, &s.device).any(|p| e.key.starts_with(p))).cloned().collect();
            if entries.is_empty() && !s.full {
                return None;
            }
            Some(WatchItem::State(StateItem { entries, ..s.clone() }))
        }
        other => {
            let d = other.device()?;
            of(filter, d).next().is_some().then(|| other.clone())
        }
    }
}

fn under<'a>(m: &'a BTreeMap<String, Entry>, prefix: &'a str) -> impl Iterator<Item = &'a Entry> + 'a {
    m.range(prefix.to_string()..).take_while(move |(k, _)| k.starts_with(prefix)).map(|(_, e)| e)
}

impl Inner {
    fn push(&mut self, item: WatchItem) {
        self.counter += 1;
        let size = item_size(&item);
        self.window.push_back((self.counter, item, size));
        self.window_bytes += size;
        while self.window.len() > WINDOW_ITEMS || (self.window_bytes > WINDOW_BYTES && self.window.len() > 1) {
            let Some((_, old, size)) = self.window.pop_front() else { break };
            self.window_bytes -= size;
            if let (Some(d), Some(s)) = (old.device().cloned(), item_seq(&old))
                && matches!(old, WatchItem::Records { .. } | WatchItem::History { .. })
            {
                let e = self.dropped.entry(d).or_default();
                *e = (*e).max(s);
            }
        }
    }

    /// The counter of the oldest item held (`counter + 1` if none).
    fn first(&self) -> u64 {
        self.window.front().map_or(self.counter + 1, |(c, _, _)| *c)
    }

    fn set_down(&mut self) {
        if self.up {
            self.up = false;
            self.push(WatchItem::Datalogger { up: false });
        }
    }

    /// Another experiment: the window's records and history rows go (as if
    /// dropped at its front: a client that continues after them reloads),
    /// and the devices' experiment times (the highest seen).
    fn drop_rows(&mut self) {
        for d in self.devices.values_mut() {
            d.t_exp = None;
        }
        let dropped = &mut self.dropped;
        self.window.retain(|(_, it, _)| {
            let row = matches!(it, WatchItem::Records { device: Some(_), .. } | WatchItem::History { .. });
            if row && let (Some(d), Some(s)) = (it.device(), item_seq(it)) {
                let e = dropped.entry(d.clone()).or_default();
                *e = (*e).max(s);
            }
            !row
        });
        self.window_bytes = self.window.iter().map(|(_, _, size)| size).sum();
    }

    /// A new stream: the uncommitted window goes, a new epoch.
    fn reset(&mut self) {
        let committed = self.committed.clone();
        self.window.retain(|(_, it, _)| match it {
            WatchItem::Records { device: Some(d), .. } | WatchItem::History { device: d, .. } => {
                item_seq(it).is_some_and(|s| s <= committed.get(d).copied().unwrap_or(0))
            }
            _ => false,
        });
        self.window_bytes = self.window.iter().map(|(_, _, size)| size).sum();
        self.epoch = new_epoch();
        self.system.clear();
        // The opening snapshot that follows is the datalogger's whole live
        // view.
        for d in self.devices.values_mut() {
            *d = Dev { full: true, ..Dev::default() };
        }
        self.up = true;
        self.push(WatchItem::Datalogger { up: true });
    }

    fn apply(&mut self, item: StreamItem) {
        match item {
            StreamItem::Reset => self.reset(),
            StreamItem::Start { .. } => {}
            StreamItem::DeviceStart(ds) => {
                self.committed.insert(ds.device, ds.committed_seq);
            }
            StreamItem::Values { device: Some(d), entries } => {
                self.devices.entry(d).or_default().pending.extend(entries.into_iter().map(|e| Pending::Set(Box::new(e))));
            }
            StreamItem::Values { device: None, entries } => {
                // (A null is kept: an ordinary value, docs/datasink.md 1.)
                for e in &entries {
                    let meta = e.meta.clone().or_else(|| self.system.get(&e.key).and_then(|o| o.meta.clone()));
                    self.system.insert(e.key.clone(), Entry { meta, ..e.clone() });
                }
                self.push(WatchItem::System { full: false, entries });
            }
            StreamItem::Events { device, records } => self.push(WatchItem::Records { device, records }),
            StreamItem::Checkpoint(ck) => self.checkpoint(ck),
            // (One row: in time order, watch.rs.)
            StreamItem::History(h) => self.push(WatchItem::History { device: h.device.clone(), rows: vec![h] }),
            StreamItem::Committed { device, committed_seq } => {
                self.committed.insert(device.clone(), committed_seq);
                self.push(WatchItem::Committed { device, committed_seq });
            }
            // A clear's keys leave the view at the checkpoint that follows
            // (G2).
            StreamItem::Cleared { device, keys } => {
                self.devices.entry(device).or_default().pending.extend(keys.into_iter().map(Pending::Clear));
            }
            // Nothing starts over (docs/datasink.md 5.1): only relayed.
            StreamItem::Connection { device, connected } => self.push(WatchItem::Connection { device, connected }),
        }
    }

    fn checkpoint(&mut self, ck: CheckpointItem) {
        let d = self.devices.entry(ck.device.clone()).or_default();
        let pending = std::mem::take(&mut d.pending);
        let mut full = std::mem::take(&mut d.full);
        // Newest last: one entry per key.
        let mut changed: BTreeMap<String, Entry> = BTreeMap::new();
        for p in pending {
            match p {
                Pending::Set(e) => {
                    let e = *e;
                    let meta = e.meta.clone().or_else(|| d.state.get(&e.key).and_then(|o| o.meta.clone()));
                    let e = Entry { meta, ..e };
                    d.state.insert(e.key.clone(), e.clone());
                    changed.insert(e.key.clone(), e);
                }
                Pending::Clear(k) => {
                    // A removed key: clients learn it from a full state.
                    if d.state.remove(&k).is_some() {
                        full = true;
                    }
                    changed.remove(&k);
                }
            }
        }
        // The highest seen (G7); none for a device not recorded.
        d.t_exp = ck.t_exp.map(|t| d.t_exp.map_or(t, |m| m.max(t)));
        let entries: Vec<Entry> = if full { d.state.values().cloned().collect() } else { changed.into_values().collect() };
        let item = StateItem {
            device: ck.device.clone(),
            seq: ck.seq,
            t_exp: d.t_exp,
            t_real: None,
            full,
            entries,
        };
        d.checkpoint = Some(ck);
        self.push(WatchItem::State(item));
    }

    /// The first answer of a fresh cursor, or `Reload`.
    fn fresh(&self, cursor: &WatchCursor, filter: &[WatchFilter]) -> WatchReply {
        let mut items = vec![WatchItem::Datalogger { up: self.up }];
        let mut seqs = cursor.seqs.clone();
        if self.up {
            let entries = self.system.values().chain(self.own.values()).cloned().collect();
            items.push(WatchItem::System { full: true, entries });
            for (dev, d) in &self.devices {
                let Some(ck) = &d.checkpoint else { continue };
                let item = WatchItem::State(StateItem {
                    device: dev.clone(),
                    seq: ck.seq,
                    t_exp: d.t_exp,
                    t_real: None,
                    full: true,
                    entries: d.state.values().cloned().collect(),
                });
                if let Some(it) = pass(&item, filter) {
                    items.push(it);
                }
            }
        }
        for (dev, p) in &self.presence {
            items.push(WatchItem::Presence { device: dev.clone(), presence: *p });
        }
        // The records and history rows after the client's `history`.
        for (dev, after) in &cursor.seqs {
            if self.dropped.get(dev).is_some_and(|d| d > after) {
                return WatchReply::Reload { committed: self.committed.clone() };
            }
            for (_, it, _) in &self.window {
                if it.device() == Some(dev)
                    && matches!(it, WatchItem::Records { .. } | WatchItem::History { .. })
                    && item_seq(it).is_some_and(|s| s > *after)
                    && let Some(it) = pass(it, filter)
                {
                    if let Some(s) = item_seq(&it) {
                        let e = seqs.entry(dev.clone()).or_default();
                        *e = (*e).max(s);
                    }
                    items.push(it);
                }
            }
        }
        WatchReply::Items { items, cursor: WatchCursor { epoch: self.epoch, counter: self.counter, seqs } }
    }

    /// The items after `cursor` (none: `None`), or `Reload`.
    fn after(&self, cursor: &WatchCursor, filter: &[WatchFilter]) -> Result<(Vec<WatchItem>, WatchCursor), WatchReply> {
        if cursor.epoch != self.epoch || cursor.counter + 1 < self.first() || cursor.counter > self.counter {
            return Err(WatchReply::Reload { committed: self.committed.clone() });
        }
        let mut next = cursor.clone();
        let mut items = Vec::new();
        let start = self.window.partition_point(|(c, _, _)| *c <= cursor.counter);
        for (c, it, _) in self.window.iter().skip(start) {
            if items.len() >= MAX_WATCH_ITEMS {
                break;
            }
            next.counter = *c;
            if let Some(it) = pass(it, filter) {
                if let (Some(d), Some(s)) = (it.device(), item_seq(&it)) {
                    let e = next.seqs.entry(d.clone()).or_default();
                    *e = (*e).max(s);
                }
                items.push(it);
            }
        }
        Ok((items, next))
    }
}

/// See the module docs.
pub struct Live {
    inner: Mutex<Inner>,
    /// The newest counter (and an epoch change): wakes the long polls.
    tx: tokio::sync::watch::Sender<u64>,
    socket: PathBuf,
    stop: AtomicBool,
    time: Mutex<TimeCache>,
}

impl Live {
    /// The live state of the datalogger in `socket_dir` (not listening
    /// yet: [`Live::start`]).
    pub fn new(socket_dir: &std::path::Path) -> Arc<Live> {
        let (tx, _) = tokio::sync::watch::channel(0);
        Arc::new(Live {
            inner: Mutex::new(Inner {
                up: false,
                epoch: new_epoch(),
                counter: 0,
                window: VecDeque::new(),
                window_bytes: 0,
                devices: BTreeMap::new(),
                system: BTreeMap::new(),
                own: BTreeMap::new(),
                presence: BTreeMap::new(),
                committed: BTreeMap::new(),
                dropped: BTreeMap::new(),
            }),
            tx,
            socket: ext_socket_path(socket_dir),
            stop: AtomicBool::new(false),
            time: Mutex::new(TimeCache::default()),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wake(&self, i: &Inner) {
        self.tx.send_replace(i.counter);
    }

    /// Starts the subscription thread.
    pub fn start(self: &Arc<Self>) {
        let me = self.clone();
        let spawned = std::thread::Builder::new().name("manager-live".into()).spawn(move || me.run());
        if let Err(e) = spawned {
            tracing::error!("cannot start the live thread: {e}");
        }
    }

    /// Ends the subscription thread (within 200 ms).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn run(self: Arc<Self>) {
        while !self.stop.load(Ordering::SeqCst) {
            let after = self.lock().committed.clone();
            let request = ListenRequest { devices: None, after };
            match DataloggerListen::connect(&self.socket, "manager/live", request) {
                Ok(mut l) => {
                    tracing::info!("listening to the datalogger");
                    loop {
                        if self.stop.load(Ordering::SeqCst) {
                            return;
                        }
                        match l.next(Duration::from_millis(200)) {
                            Ok(Some(item)) => {
                                let mut i = self.lock();
                                i.apply(item);
                                self.wake(&i);
                            }
                            Ok(None) => {}
                            Err(e) => {
                                tracing::info!("the datalogger ended the subscription: {e}");
                                break;
                            }
                        }
                    }
                }
                Err(e) => tracing::debug!("listening to the datalogger: {e}"),
            }
            {
                let mut i = self.lock();
                i.set_down();
                self.wake(&i);
            }
            let until = std::time::Instant::now() + RELISTEN;
            while std::time::Instant::now() < until && !self.stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    /// Applies one stream item (tests drive [`Live`] without a datalogger).
    #[doc(hidden)]
    pub fn apply(&self, item: StreamItem) {
        let mut i = self.lock();
        i.apply(item);
        self.wake(&i);
    }

    /// A presence notice: `Gone` drops the device's live state.
    pub fn presence(&self, device: &DeviceId, presence: Presence) {
        let mut i = self.lock();
        if i.presence.get(device) == Some(&presence) && presence == Presence::Present {
            return;
        }
        i.presence.insert(device.clone(), presence);
        if presence == Presence::Gone {
            i.devices.remove(device);
        }
        i.push(WatchItem::Presence { device: device.clone(), presence });
        self.wake(&i);
    }

    /// Sets one of the manager's own keys (`manager/…`) in the system
    /// state; `None` sets it to null (it stays, like every key).
    pub fn set_key(&self, key: String, value: Option<PlainValue>) {
        debug_assert!(key.starts_with(MANAGER));
        let mut i = self.lock();
        if i.own.get(&key).is_some_and(|e| e.value == value) {
            return;
        }
        let e = match value {
            Some(v) => Entry::set(key.clone(), v),
            None => Entry::null(key.clone()),
        };
        i.own.insert(key, e.clone());
        i.push(WatchItem::System { full: false, entries: vec![e] });
        self.wake(&i);
    }

    /// The current experiment's database (`None`: none): its `time_base`
    /// gives the replies' real times. When it changes (not at the first
    /// call, the manager's start), the window's records and history rows
    /// go: they are the previous experiment's (the datalogger numbers a
    /// device's rows on across experiments).
    pub fn set_experiment(&self, db: Option<PathBuf>) {
        let mut t = self.time.lock().unwrap_or_else(|e| e.into_inner());
        if t.set && t.db == db {
            return;
        }
        if t.set {
            self.lock().drop_rows();
        }
        *t = TimeCache { db, set: true, ..TimeCache::default() };
    }

    /// Whether the subscription is up.
    pub fn up(&self) -> bool {
        self.lock().up
    }

    /// `state(device, prefix)`: a consistent snapshot of the device's keys
    /// under `prefix` (`None`: the system state, the manager's keys
    /// included). An unknown device has none. `Unavailable` while the
    /// subscription is broken.
    pub fn state(&self, device: Option<&DeviceId>, prefix: &str) -> ControlResult<Vec<Entry>> {
        let i = self.lock();
        if !i.up {
            return Err(ControlError::Unavailable {
                message: "the datalogger can't be reached: there is no live state".into(),
            });
        }
        Ok(match device {
            Some(d) => i.devices.get(d).map_or(Vec::new(), |d| under(&d.state, prefix).cloned().collect()),
            None => {
                let mut v: Vec<Entry> = under(&i.system, prefix).chain(under(&i.own, prefix)).cloned().collect();
                v.sort_by(|a, b| a.key.cmp(&b.key));
                v
            }
        })
    }

    /// The stored event records of `device` in the window in `seq` order,
    /// and its stored history rows in `t_exp` order, ties by `seq`
    /// (possibly not committed yet); those only relayed (no `seq`) are
    /// left out.
    pub fn recent(&self, device: &DeviceId) -> (Vec<Record>, Vec<HistoryItem>) {
        let i = self.lock();
        let (mut recs, mut rows) = (Vec::new(), Vec::new());
        for (_, it, _) in &i.window {
            match it {
                WatchItem::Records { device: Some(d), records } if d == device => {
                    recs.extend(records.iter().filter(|r| r.seq.is_some()).cloned())
                }
                WatchItem::History { device: d, rows: r } if d == device => {
                    rows.extend(r.iter().filter(|r| r.seq.is_some()).cloned())
                }
                _ => {}
            }
        }
        sort_rows(&mut rows);
        (recs, rows)
    }

    /// `watch_next` (design.md 7.8): the items after `cursor` under `filter`,
    /// waiting up to `max_wait` (at most [`MAX_WATCH_WAIT`]) and never past
    /// `deadline` for one.
    pub async fn watch_next(
        &self,
        cursor: WatchCursor,
        filter: Vec<WatchFilter>,
        max_wait: Duration,
        deadline: MonoNs,
    ) -> WatchReply {
        let reply = self.watch_items(cursor, filter, max_wait, deadline).await;
        // (A short read of a few rows, at most every TIME_BASE_TTL.)
        reply_with_real(reply, &mut self.time.lock().unwrap_or_else(|e| e.into_inner()))
    }

    async fn watch_items(
        &self,
        cursor: WatchCursor,
        filter: Vec<WatchFilter>,
        max_wait: Duration,
        deadline: MonoNs,
    ) -> WatchReply {
        // Answer a little before the deadline, so the answer arrives.
        let wait = max_wait.min(MAX_WATCH_WAIT).min(deadline.remaining().saturating_sub(Duration::from_millis(500)));
        let until = tokio::time::Instant::now() + wait;
        let mut cursor = cursor;
        loop {
            let mut rx = {
                let i = self.lock();
                if cursor.is_fresh() {
                    return i.fresh(&cursor, &filter);
                }
                match i.after(&cursor, &filter) {
                    Err(reload) => return reload,
                    Ok((items, next)) => {
                        if !items.is_empty() || tokio::time::Instant::now() >= until {
                            return WatchReply::Items { items, cursor: next };
                        }
                        cursor = next;
                    }
                }
                self.tx.subscribe()
            };
            if tokio::time::timeout_at(until, rx.changed()).await.is_err() {
                // The deadline: one more look, then the empty answer.
                let i = self.lock();
                return match i.after(&cursor, &filter) {
                    Err(reload) => reload,
                    Ok((items, next)) => WatchReply::Items { items, cursor: next },
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use chibio_api::vars::{Value, VarName};

    use super::*;

    fn rows(device: &DeviceId, from: u64, n: u64) -> WatchItem {
        let row = |seq: u64| HistoryItem {
            device: device.clone(),
            seq: Some(seq),
            t_exp: Some(seq as f64),
            t_real: None,
            slot: None,
            var: VarName::new("od.value").unwrap(),
            value: Some(Value::String("x".repeat(200))),
            experiment: None,
        };
        WatchItem::History { device: device.clone(), rows: (from..from + n).map(row).collect() }
    }

    /// Another experiment drops the window's history rows and records
    /// (noted as dropped, so a cursor before them reloads); the first
    /// call (the manager's start) and the same experiment again keep them.
    #[test]
    fn another_experiment_drops_the_rows() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(dir.path());
        let d: DeviceId = "49163623021729157794".parse().unwrap();
        {
            let mut i = live.lock();
            i.push(rows(&d, 1, 10));
            i.push(WatchItem::Datalogger { up: true });
        }
        let a = Some(PathBuf::from("/a/experiment.sqlite"));
        live.set_experiment(a.clone());
        live.set_experiment(a);
        assert_eq!(live.recent(&d).1.len(), 10);
        live.set_experiment(Some(PathBuf::from("/b/experiment.sqlite")));
        assert!(live.recent(&d).1.is_empty());
        let i = live.lock();
        assert_eq!(i.window.len(), 1, "the other items stay");
        assert_eq!(i.window_bytes, i.window.iter().map(|(_, _, s)| s).sum::<usize>());
        assert_eq!(i.dropped.get(&d), Some(&10));
    }

    /// The manager's own keys follow the rule of every key: unset, one
    /// stays as a null (in the state, the window and a fresh answer); the
    /// same value again sends nothing.
    #[test]
    fn own_keys_unset_are_nulls() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(dir.path());
        live.apply(StreamItem::Reset);
        let k = format!("{MANAGER}name/x");
        let last = || live.lock().window.back().map(|(c, it, _)| (*c, it.clone()));
        live.set_key(k.clone(), Some(PlainValue::String("a".into())));
        live.set_key(k.clone(), None);
        let (c, item) = last().unwrap();
        assert_eq!(item, WatchItem::System { full: false, entries: vec![Entry::null(k.clone())] });
        live.set_key(k.clone(), None);
        assert_eq!(last().unwrap().0, c, "nothing new");
        assert_eq!(live.state(None, MANAGER).unwrap(), vec![Entry::null(k.clone())]);
        let i = live.lock();
        let WatchReply::Items { items, .. } = i.fresh(&WatchCursor::default(), &[]) else { panic!() };
        assert!(
            items.iter().any(|it| matches!(it, WatchItem::System { full: true, entries } if entries.contains(&Entry::null(k.clone())))),
            "{items:?}"
        );
    }

    /// `recent` gives the window's history rows in `t_exp` order, ties by
    /// `seq`, whatever order they arrived in.
    #[test]
    fn recent_rows_are_in_time_order() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(dir.path());
        let d: DeviceId = "49163623021729157794".parse().unwrap();
        let row = |seq, t| {
            let WatchItem::History { mut rows, .. } = rows(&d, seq, 1) else { unreachable!() };
            rows[0].t_exp = Some(t);
            WatchItem::History { device: d.clone(), rows }
        };
        {
            let mut i = live.lock();
            for (seq, t) in [(1, 5.0), (2, 3.0), (3, 5.0), (4, 4.0)] {
                i.push(row(seq, t));
            }
        }
        let got: Vec<u64> = live.recent(&d).1.iter().filter_map(|r| r.seq).collect();
        assert_eq!(got, [2, 4, 1, 3]);
    }

    /// Items with many rows are bounded by bytes, not only by count; the
    /// dropped rows are noted so an old cursor reloads.
    #[test]
    fn the_window_is_bounded_in_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(dir.path());
        let d: DeviceId = "49163623021729157794".parse().unwrap();
        let mut i = live.lock();
        for k in 0..200 {
            i.push(rows(&d, k * 1000 + 1, 1000));
        }
        let size = item_size(&rows(&d, 1, 1000));
        assert!(size > 200_000, "{size}");
        assert!(i.window_bytes <= WINDOW_BYTES, "{}", i.window_bytes);
        assert_eq!(i.window_bytes, i.window.iter().map(|(_, _, s)| s).sum::<usize>());
        assert!(i.window.len() < 200 && i.window.len() >= WINDOW_BYTES / size - 1, "{}", i.window.len());
        assert!(i.dropped.get(&d).is_some_and(|s| *s >= 1000));
        // One item larger than the bound stays, alone.
        i.push(rows(&d, 1_000_000, 30_000));
        assert_eq!(i.window.len(), 1);
    }
    /// A device's checkpoints (docs/datasink.md 4, G2, G7): a null stays a
    /// key; a `Cleared` before the checkpoint's values removes keys and
    /// makes the item the full state; a reconnecting owner (`Connection`)
    /// replaces nothing; the device time is the highest checkpoint's.
    #[test]
    fn checkpoints_nulls_clears_and_the_device_time() {
        use chibio_api::stream::CheckpointItem;
        let dir = tempfile::tempdir().unwrap();
        let live = Live::new(dir.path());
        let d: DeviceId = "49163623021729157794".parse().unwrap();
        let values = |entries| StreamItem::Values { device: Some(d.clone()), entries };
        let ck = |seq, t| StreamItem::Checkpoint(CheckpointItem { device: d.clone(), seq, t_exp: t });
        let last = || {
            let i = live.lock();
            match &i.window.back().unwrap().1 {
                WatchItem::State(s) => s.clone(),
                other => panic!("{other:?}"),
            }
        };
        let keys = || live.state(Some(&d), "").unwrap().into_iter().map(|e| (e.key, e.value)).collect::<Vec<_>>();
        live.apply(StreamItem::Reset);
        live.apply(values(vec![Entry::set("var/a", 1i64), Entry::set("var/b", 2i64), Entry::null("var/n")]));
        live.apply(ck(1, Some(5.0)));
        let st = last();
        assert_eq!((st.entries.len(), st.t_exp), (3, Some(5.0)), "{st:?}");
        assert_eq!(keys(), [("var/a".into(), Some(1i64.into())), ("var/b".into(), Some(2i64.into())), ("var/n".into(), None)]);
        // A reconnect, a change, a checkpoint with a lower time.
        live.apply(StreamItem::Connection { device: d.clone(), connected: true });
        live.apply(values(vec![Entry::null("var/a")]));
        live.apply(ck(2, Some(4.0)));
        let st = last();
        assert!(!st.full);
        assert_eq!(st.entries, vec![Entry::null("var/a")]);
        assert_eq!(st.t_exp, Some(5.0), "the highest checkpoint's time");
        assert_eq!(keys().len(), 3, "nothing replaced");
        // A clear, then a value, then the checkpoint.
        live.apply(StreamItem::Cleared { device: d.clone(), keys: vec!["var/a".into(), "var/b".into()] });
        live.apply(values(vec![Entry::set("var/c", 3i64)]));
        live.apply(ck(3, Some(6.0)));
        let st = last();
        assert!(st.full);
        assert_eq!(st.t_exp, Some(6.0));
        let mut got: Vec<&str> = st.entries.iter().map(|e| e.key.as_str()).collect();
        got.sort();
        assert_eq!(got, ["var/c", "var/n"]);
        assert_eq!(keys(), [("var/c".into(), Some(3i64.into())), ("var/n".into(), None)]);
        // A clear of nothing there: an incremental item.
        live.apply(StreamItem::Cleared { device: d.clone(), keys: vec!["var/gone".into()] });
        live.apply(ck(4, Some(6.5)));
        assert!(!last().full);
        // A new stream: the device's first item is its full state.
        live.apply(StreamItem::Reset);
        live.apply(values(vec![Entry::set("var/c", 3i64)]));
        live.apply(ck(1, Some(7.0)));
        let st = last();
        assert!(st.full);
        assert_eq!(keys(), [("var/c".into(), Some(3i64.into()))], "the old view is gone");
    }
}
