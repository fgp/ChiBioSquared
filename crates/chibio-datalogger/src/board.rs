//! The board (design.md 7.7, docs/datasink.md 5): the datalogger's memory,
//! without locks or I/O. Per device the state (per key the last value
//! received, applied at its connection's checkpoint), per connection the
//! updates since its last checkpoint, the uncommitted rows (events and
//! history rows) and a window of committed ones; the open experiment; the
//! system state; the subscribers.
//!
//! # Owners and consistency (docs/datasink.md 5.1)
//! Every key has one sender, its owner, on a connection of its own named
//! `reactor-<device>/<owner>` (or `supervisor/<owner>`). Per key the last
//! value received wins: no versions, no tombstones, no start-over. A
//! connection's updates wait until its checkpoint and are then applied; so
//! each owner's part of a device is consistent as of its own last
//! checkpoint. A value without a value is null: the key stays (review B3).
//! The end of a connection drops what it sent after its last checkpoint.
//!
//! # What is stored (docs/design.md 6.10, 7.3)
//! Every value and event carries the experiment its writer tagged it with.
//! Of a reactor, what is tagged with the open experiment's id is stored
//! (its keys in the `state` table, nulls as NULL, its events and history
//! rows); everything else is relayed to the subscribers only, without
//! experiment time, with the id it came with. A value or event with an id
//! that is not the open experiment's is a sender's mistake (or the resend
//! of an ended experiment's values after a restart): logged once per
//! connection and id. The system device's events are stored while an
//! experiment is open.
//!
//! # Times (docs/datasink.md 5.5)
//! Every value, event and checkpoint carries its sender's stamp (boot time,
//! µs); the experiment time of a stored item is that stamp
//! through the current boot's `time_base` row. A transactional event and
//! a history row have their checkpoint's stamp. A stamp of 0 (a sender
//! that stamps nothing) stands for the time the datalogger read it.
//!
//! # Clears (review G2)
//! A `clear` removes from the live view (never from the stored state) the
//! matching keys of its device whose last value is stamped at or before
//! it, at its connection's next checkpoint, before that checkpoint's
//! values. The device remembers the newest stamp per pattern: a value
//! stamped at or before it that arrives later on another connection (read
//! independently) for a key not in the live view stays out of it too.
//!
//! # The byte bound
//! The connections' updates and transactional events waiting for their
//! checkpoints and the uncommitted rows count against [`MAX_HELD_BYTES`].
//! The board never stops taking input: beyond the bound new events and
//! history rows are dropped and counted (a `records_lost` event at the
//! device's next commit), and a connection's waiting values replace each
//! other per key anyway.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use chibio_api::ids::{DeviceId, ExperimentId, Slot};
use chibio_api::limits::MAX_HELD_BYTES;
use chibio_api::stream::{
    CheckpointArgs, CheckpointItem, ClearPattern, DeviceStart, Entry, EventRecord, HistoryItem, KeyKind, ListenRequest,
    Meta, PlainValue, Record, RecordsLostData, SOURCE_DATALOGGER, StreamItem, keys,
};
use chibio_api::vars::{Value, VarName};
use chibio_clock::EpochMs;

use crate::db::{DeviceWrite, Row, RowBody, RowTimes, StateCommit};
use crate::items::{Delivery, Item, Subscriber};

/// A connection of the stack listener (the transport's id).
pub type ConnId = u64;

/// A device on the board; `None` is the system (the supervisor's state and
/// events; numbered and stored as the device `system`).
pub type DevKey = Option<DeviceId>;

/// The device id the system's rows are stored under.
pub fn system_device() -> DeviceId {
    DeviceId::new("system").expect("a valid device id")
}

/// When the datalogger read an item: its clock's boot time (ns) and wall
/// time (only for anchoring the time base, and for items without a source
/// stamp: nothing stores or sends it).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    pub boot_ns: i64,
    pub wall: EpochMs,
}

/// The open experiment's row of the current boot (`time_base`): what
/// experiment time is, and what anchoring rewrites.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BootRow {
    pub segment: u32,
    /// `exp - boot` (s): experiment time = boot time (s) + offset.
    pub offset: f64,
    /// The row's instant in boot time (s).
    pub boot: f64,
    /// The row has a real time.
    pub anchored: bool,
}

/// What a sender's connection carries, in the order read.
#[derive(Clone, Debug)]
pub enum Input {
    Values(Vec<Entry>),
    Events(Vec<EventRecord>),
    Checkpoint(CheckpointArgs),
    /// A `clear` (pattern, stamp).
    Clear(ClearPattern, u64),
    /// The connection ended.
    End,
}

fn event_bytes(e: &EventRecord) -> usize {
    e.source.len() + e.event.len() + e.data.to_string().len() + 16
}

fn entry_bytes(e: &Entry) -> usize {
    e.key.len() + e.value.as_ref().map_or(1, PlainValue::encoded_len) + e.meta.as_ref().map_or(0, |m| m.text_bytes() + 64) + 16
}

fn row_bytes(r: &Row) -> usize {
    64 + match &r.body {
        RowBody::Event { source, event, data } => source.len() + event.len() + data.to_string().len(),
        RowBody::History { values } => values.iter().map(|(n, _)| n.len() + 16).sum(),
    }
}

/// One key of a device's state.
#[derive(Clone, Debug)]
struct KeyState {
    /// `None`: null.
    value: Option<PlainValue>,
    meta: Option<Meta>,
    /// The source stamp of its last value.
    stamp: u64,
    /// Removed from the live view by a clear (kept until its value is
    /// written, if it is to be).
    cleared: bool,
    /// The experiment its value was tagged with.
    experiment: Option<ExperimentId>,
}

/// A sender's connection.
#[derive(Debug)]
struct Conn {
    dev: DevKey,
    name: String,
    /// Updates since its last checkpoint, the last received per key.
    pending: BTreeMap<String, Entry>,
    /// Their share of the byte bound.
    pending_bytes: usize,
    /// Clears since its last checkpoint.
    clears: Vec<(ClearPattern, u64)>,
    /// Transactional events since its last checkpoint, with their share of
    /// the byte bound (they get the checkpoint's times).
    events: Vec<(EventRecord, usize)>,
    /// The variable keys (`var/<name>`) received on it: the owner's.
    vars: BTreeSet<String>,
    /// Its next history row holds every recorded variable it sent (review
    /// G6): the first checkpoint of the connection, and the first after a
    /// new time base row, or lost history rows of the device.
    hist_all: bool,
    /// The foreign experiment ids it sent that were logged (once each).
    warned: BTreeSet<ExperimentId>,
}

/// Records of a device that were lost (dropped beyond the byte bound, or
/// in a failed commit) and not yet reported by a `records_lost` event.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Lost {
    count: u64,
    /// Some of them were not counted (a `records_lost` event without a
    /// count was itself lost): the count is reported as unknown.
    uncounted: bool,
    from: Option<f64>,
    to: Option<f64>,
    first_seq: Option<u64>,
    last_seq: Option<u64>,
}

impl Lost {
    fn add(&mut self, count: u64, t_exp: Option<f64>, seq: Option<u64>) {
        self.count += count;
        if let Some(t) = t_exp {
            self.from = Some(self.from.map_or(t, |f| f.min(t)));
            self.to = Some(self.to.map_or(t, |x| x.max(t)));
        }
        if let Some(s) = seq {
            self.first_seq = Some(self.first_seq.map_or(s, |f| f.min(s)));
            self.last_seq = Some(self.last_seq.map_or(s, |l| l.max(s)));
        }
    }

    /// What a `records_lost` event reported, when that event was itself
    /// lost in a failed commit: its losses are reported again by the next
    /// one (design.md 7.3: the first commit that succeeds writes them).
    fn add_reported(&mut self, l: &RecordsLostData) {
        match l.count {
            Some(n) => self.count += n,
            None => self.uncounted = true,
        }
        for t in [l.from, l.to].into_iter().flatten() {
            self.from = Some(self.from.map_or(t, |f| f.min(t)));
            self.to = Some(self.to.map_or(t, |x| x.max(t)));
        }
        for s in [l.first_seq, l.last_seq].into_iter().flatten() {
            self.first_seq = Some(self.first_seq.map_or(s, |f| f.min(s)));
            self.last_seq = Some(self.last_seq.map_or(s, |x| x.max(s)));
        }
    }

    fn any(&self) -> bool {
        self.count > 0 || self.uncounted
    }
}

/// Events and history rows of one experiment id that arrived while the
/// current experiment could not be opened ([`Board::set_not_open`]): only
/// relayed, never stored. Counted with their boot times (s), so the open
/// can report them as lost in experiment time.
#[derive(Clone, Copy, Debug)]
struct Unopened {
    count: u64,
    from: f64,
    to: f64,
}

/// A key changed with the open experiment's id and not written yet: the
/// value and metadata it came with (a later value of the key with another
/// id or none replaces the live view's, not this), and the change's tick.
#[derive(Clone, Debug)]
struct Dirty {
    tick: u64,
    value: Option<PlainValue>,
    meta: Option<Meta>,
}

/// A device on the board.
#[derive(Debug, Default)]
struct Dev {
    conns: BTreeSet<ConnId>,
    state: BTreeMap<String, KeyState>,
    /// Keys changed with the open experiment's id and not written yet.
    dirty: BTreeMap<String, Dirty>,
    /// The clears applied, the newest stamp per pattern.
    clears: Vec<(ClearPattern, u64)>,
    /// Records lost since the last `records_lost` event.
    lost: Lost,
    /// Per experiment id (the system's: `None`), the events and history
    /// rows relayed only while the current experiment could not be opened.
    unopened: BTreeMap<Option<ExperimentId>, Unopened>,
    next_seq: u64,
    committed_seq: u64,
    uncommitted: Vec<(Row, usize)>,
    /// Committed rows, with the boot time of their commit.
    window: VecDeque<(i64, Row)>,
    last_checkpoint: Option<CheckpointItem>,
    /// The highest experiment time of its checkpoints (the live device
    /// time, review G7).
    t_max: Option<f64>,
    /// The `state_commits` row to write (the last checkpoint that applied
    /// something stored), and the one written.
    commit_mark: Option<StateCommit>,
    commit_written: Option<StateCommit>,
}

impl Dev {
    fn new(next_seq: u64) -> Dev {
        Dev { next_seq: next_seq.max(1), committed_seq: next_seq.max(1) - 1, ..Dev::default() }
    }

    fn value(&self, key: &str) -> Option<&PlainValue> {
        self.state.get(key).and_then(|k| k.value.as_ref())
    }

    fn connected(&self) -> bool {
        !self.conns.is_empty()
    }
}

/// One subscriber.
struct Sub {
    id: u64,
    devices: Option<Vec<DeviceId>>,
    /// `None` while its start is sent; live items queue meanwhile.
    sink: Option<Box<dyn Subscriber>>,
    queued: Vec<Arc<Item>>,
}

impl Sub {
    fn wants(&self, item: &Item) -> bool {
        match (&self.devices, item.device()) {
            (Some(ds), Some(d)) => ds.contains(d),
            _ => true,
        }
    }
}

/// A `flush` waiting for its commit.
struct FlushWaiter {
    ticket: u64,
    done: Option<FlushDone>,
}

/// Called with a flush's result.
type FlushDone = Box<dyn FnOnce(Result<(), String>) + Send>;

/// Per device in a plan: the highest row `seq`, the dirty ticks written,
/// the `state_commits` row written.
type Mark = (DevKey, Option<u64>, BTreeMap<String, u64>, Option<StateCommit>);

/// What the committer writes: the plan of one commit.
pub struct Plan {
    pub ticket: u64,
    pub sync: bool,
    pub writes: Vec<DeviceWrite>,
    marks: Vec<Mark>,
    /// Anchor the time base row `segment` at this real time.
    pub anchor: Option<(u32, EpochMs)>,
}

/// See the module docs.
pub struct Board {
    pub incarnation: u64,
    window_ns: i64,
    /// The open experiment's row of this boot (`None`: none open, or the
    /// manager hasn't written it yet).
    time: Option<BootRow>,
    /// The open experiment: its folder and id.
    open: Option<(String, ExperimentId)>,
    devs: BTreeMap<DevKey, Dev>,
    conns: HashMap<ConnId, Conn>,
    subs: Vec<Sub>,
    next_sub: u64,
    /// The byte bound's counter.
    bytes: usize,
    /// `system/time` says trusted (`None`: no system state yet).
    trusted: Option<bool>,
    /// The current row is to be anchored at the next stamp (the clock
    /// turned trusted, or jumped while trusted).
    anchor_wanted: bool,
    /// An anchor for the next commit.
    anchor: Option<(u32, EpochMs)>,
    requested: u64,
    done: u64,
    sync_upto: u64,
    flushes: Vec<FlushWaiter>,
    tick: u64,
    /// The warnings about items of a foreign experiment (tests).
    foreign_warnings: u64,
    /// The warnings about items while the current experiment could not be
    /// opened (tests).
    unopened_warnings: u64,
    /// The experiment this process closed last (its late items warn).
    closed_last: Option<ExperimentId>,
    /// The senders' dropped updates since the start (docs/datasink.md
    /// 5.4).
    dropped_updates: u64,
    /// The experiment time of the last commit (for the datalogger's keys).
    pub last_commit: Option<f64>,
    pub commit_error: Option<String>,
    /// An experiment is current but could not be opened: why
    /// (`datalogger/alert/open`). Meanwhile its events and history rows are
    /// counted as lost ([`Dev::unopened`]).
    not_open: Option<String>,
}

/// The device of a sender's connection name (`reactor-<device>/<owner>`,
/// `supervisor/<owner>`); `None` for other clients (calls, subscriptions).
fn parse_device(name: &str) -> Option<DevKey> {
    let (base, _owner) = name.split_once('/')?;
    if base == "supervisor" {
        return Some(None);
    }
    let d = DeviceId::new(base.strip_prefix("reactor-")?).ok()?;
    Some(Some(d))
}

impl Board {
    pub fn new(incarnation: u64, window: std::time::Duration) -> Board {
        let mut devs = BTreeMap::new();
        devs.insert(None, Dev::new(1));
        Board {
            incarnation,
            time: None,
            window_ns: window.as_nanos().min(i64::MAX as u128) as i64,
            open: None,
            devs,
            conns: HashMap::new(),
            subs: Vec::new(),
            next_sub: 1,
            bytes: 0,
            trusted: None,
            anchor_wanted: false,
            anchor: None,
            requested: 0,
            done: 0,
            sync_upto: 0,
            flushes: Vec::new(),
            tick: 0,
            foreign_warnings: 0,
            unopened_warnings: 0,
            closed_last: None,
            dropped_updates: 0,
            last_commit: None,
            commit_error: None,
            not_open: None,
        }
    }

    pub fn open(&self) -> Option<&str> {
        self.open.as_ref().map(|(f, _)| f.as_str())
    }

    /// The open experiment's id.
    pub fn open_id(&self) -> Option<ExperimentId> {
        self.open.as_ref().map(|(_, id)| *id)
    }

    /// The byte bound is reached: new events and history rows are dropped
    /// (and counted).
    pub fn full(&self) -> bool {
        self.bytes >= MAX_HELD_BYTES
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Per device: the waiting updates' and the uncommitted rows' bytes
    /// (diagnostics of a full queue).
    pub fn queue_summary(&self) -> String {
        let mut out = format!("requested {} done {};", self.requested, self.done);
        let mut waiting: BTreeMap<&DevKey, (usize, usize)> = BTreeMap::new();
        for c in self.conns.values() {
            let w = waiting.entry(&c.dev).or_default();
            w.0 += c.pending.len() + c.events.len();
            w.1 += c.pending_bytes + c.events.iter().map(|(_, b)| b).sum::<usize>();
        }
        for (k, d) in &self.devs {
            let (n, held) = waiting.get(k).copied().unwrap_or_default();
            let unc: usize = d.uncommitted.iter().map(|(_, b)| *b).sum();
            if held == 0 && unc == 0 {
                continue;
            }
            let name = k.as_ref().map_or("system".to_string(), |d| d.to_string());
            out.push_str(&format!(
                " {name}: waiting {n} items {held} B, uncommitted {} rows {unc} B, conns {:?};",
                d.uncommitted.len(),
                d.conns,
            ));
        }
        out
    }

    /// A commit was asked for that isn't done.
    pub fn commit_wanted(&self) -> bool {
        self.requested > self.done
    }

    fn request(&mut self, sync: bool) -> u64 {
        self.requested += 1;
        if sync {
            self.sync_upto = self.requested;
        }
        self.requested
    }

    /// Asks for a commit (the interval, the stop).
    pub fn request_commit(&mut self) -> u64 {
        self.request(false)
    }

    /// Whether an item of `key` tagged `experiment` is stored: a reactor's
    /// if it is tagged with the open experiment's id (and this boot's time
    /// base row is there: it always is while open), the system's while an
    /// experiment is open.
    fn stores(&self, key: &DevKey, experiment: Option<ExperimentId>) -> bool {
        match key {
            None => self.open.is_some(),
            Some(_) => experiment.is_some() && experiment == self.open_id() && self.time.is_some(),
        }
    }

    /// Logs a value or event of connection `conn` tagged with an experiment
    /// that is not the open one, stamped `stamp_us` (once per connection
    /// and id). While an experiment is open, only an item written since it
    /// began is a foreign one: an idle reactor's values keep the id of the
    /// experiment they were last written in, and its sink sends them again
    /// on a new connection. While the current experiment could not be
    /// opened, its items are logged and counted apart
    /// ([`unopened_warnings`](Self::unopened_warnings)). With none current,
    /// only the items of the experiment this process closed last are: a
    /// member's items that came after the end.
    fn check_tag(&mut self, conn: ConnId, experiment: Option<ExperimentId>, stamp_us: u64, arrival: Stamp) {
        let Some(id) = experiment else { return };
        let open = self.open_id();
        if open == Some(id) {
            return;
        }
        let since_start = self.t_exp(stamp_us, arrival).is_some_and(|t| t >= 0.0);
        let unopened = open.is_none() && self.not_open.is_some();
        let warn = match open {
            Some(_) => since_start,
            None => unopened || self.closed_last == Some(id),
        };
        let Some(c) = self.conns.get_mut(&conn) else { return };
        if !warn || !c.warned.insert(id) {
            return;
        }
        match open {
            Some(o) => tracing::warn!(conn = %c.name, experiment = %id, open = %o, "items of another experiment than the open one: relayed, not stored"),
            None if unopened => tracing::warn!(conn = %c.name, experiment = %id, "items of an experiment while none is open: relayed, not stored"),
            None => tracing::warn!(conn = %c.name, experiment = %id, "items of the experiment ended last, after its end: relayed, not stored"),
        }
        if unopened {
            self.unopened_warnings += 1;
        } else {
            self.foreign_warnings += 1;
        }
    }

    /// Experiment time of a source stamp (µs; 0: `arrival`), `None`
    /// without the current boot's row.
    fn t_exp(&self, stamp_us: u64, arrival: Stamp) -> Option<f64> {
        let boot = boot_s(stamp_us, arrival);
        self.time.map(|t| boot + t.offset)
    }

    /// An event or history row of `key` tagged `experiment`, stamped
    /// `stamp_us`, was relayed only: while the current experiment could not
    /// be opened it is counted, to be reported as lost if the experiment
    /// it would have been stored in is opened (a reactor's untagged items
    /// would not have been stored anyway).
    fn lost_unopened(&mut self, key: &DevKey, experiment: Option<ExperimentId>, stamp_us: u64, arrival: Stamp) {
        if self.not_open.is_none() || (key.is_some() && experiment.is_none()) {
            return;
        }
        let tag = if key.is_some() { experiment } else { None };
        let b = boot_s(stamp_us, arrival);
        let d = self.devs.get_mut(key).expect("on the board");
        let u = d.unopened.entry(tag).or_insert(Unopened { count: 0, from: b, to: b });
        u.count += 1;
        u.from = u.from.min(b);
        u.to = u.to.max(b);
    }

    /// The times of an item of `key` stamped `stamp_us` and tagged
    /// `experiment`: experiment time only for one that is stored
    /// (experiment time is the experiment's).
    fn times(&self, key: &DevKey, stamp_us: u64, arrival: Stamp, experiment: Option<ExperimentId>) -> RowTimes {
        let store = self.stores(key, experiment);
        let t_exp = if store { self.t_exp(stamp_us, arrival) } else { None };
        let slot = self.devs.get(key).and_then(|d| d.value(keys::RUN_SLOT)).and_then(as_str).map(str::to_string);
        // The system's events are the open experiment's.
        let experiment = if key.is_none() && store { self.open_id() } else { experiment };
        RowTimes { t_exp, slot, experiment }
    }

    // ---- connections -----------------------------------------------------------

    /// A connection passed its hello. Returns the old connections of the
    /// same name, to read to their end and close before this one is read
    /// (design.md 7.7). Clients without a `<sender>/<owner>` name (calls,
    /// subscriptions) are not senders.
    pub fn hello(&mut self, conn: ConnId, client: &str) -> Vec<ConnId> {
        let Some(dev) = parse_device(client) else { return Vec::new() };
        let d = self.devs.entry(dev.clone()).or_insert_with(|| Dev::new(1));
        let first = !d.connected();
        let old: Vec<ConnId> = d.conns.iter().copied().filter(|c| self.conns.get(c).is_some_and(|x| x.name == client)).collect();
        d.conns.insert(conn);
        self.conns.insert(
            conn,
            Conn {
                dev: dev.clone(),
                name: client.to_string(),
                pending: BTreeMap::new(),
                pending_bytes: 0,
                clears: Vec::new(),
                events: Vec::new(),
                vars: BTreeSet::new(),
                hist_all: true,
                warned: BTreeSet::new(),
            },
        );
        if let (Some(device), true) = (dev, first) {
            self.relay(StreamItem::Connection { device, connected: true });
        }
        old
    }

    /// Whether `conn` is a sender's connection.
    pub fn is_sender(&self, conn: ConnId) -> bool {
        self.conns.contains_key(&conn)
    }

    /// Every sender's connection.
    pub fn sender_conns(&self) -> Vec<ConnId> {
        self.conns.keys().copied().collect()
    }

    /// A reactor's connection is open.
    pub fn reactors_connected(&self) -> bool {
        self.devs.iter().any(|(k, d)| k.is_some() && d.connected())
    }

    // ---- input -----------------------------------------------------------------

    /// One item read from a sender's connection, read at `arrival`.
    pub fn input(&mut self, conn: ConnId, input: Input, arrival: Stamp) {
        let Some(c) = self.conns.get(&conn) else { return };
        let key = c.dev.clone();
        match input {
            Input::Values(entries) => {
                if key.is_none() {
                    // The system has no consistency to keep: at once.
                    self.system_values(entries);
                    return;
                }
                for e in &entries {
                    self.check_tag(conn, e.experiment, e.stamp, arrival);
                }
                let Some(c) = self.conns.get_mut(&conn) else { return };
                for mut e in entries {
                    if keys::var_name(&e.key).is_some() {
                        c.vars.insert(e.key.clone());
                    }
                    if let Some(old) = c.pending.remove(&e.key) {
                        let b = entry_bytes(&old);
                        c.pending_bytes -= b;
                        self.bytes -= b;
                        // Metadata goes only when it changes: keep it until
                        // it is applied.
                        if e.meta.is_none() {
                            e.meta = old.meta;
                        }
                    }
                    let b = entry_bytes(&e);
                    c.pending_bytes += b;
                    self.bytes += b;
                    c.pending.insert(e.key.clone(), e);
                }
            }
            Input::Events(events) => {
                if key.is_some() {
                    for e in &events {
                        self.check_tag(conn, e.experiment, e.stamp, arrival);
                    }
                }
                // The system has no checkpoints: its events are immediate.
                let (tx, now): (Vec<EventRecord>, Vec<EventRecord>) =
                    events.into_iter().partition(|e| e.transactional && key.is_some());
                if !now.is_empty() {
                    let now = now.into_iter().map(|e| (e.stamp, e)).collect();
                    self.events(&key, now, arrival);
                }
                for e in tx {
                    if self.full() {
                        if self.stores(&key, e.experiment) {
                            let t = self.t_exp(e.stamp, arrival);
                            self.devs.get_mut(&key).expect("on the board").lost.add(1, t, None);
                        }
                        continue;
                    }
                    let b = event_bytes(&e);
                    let Some(c) = self.conns.get_mut(&conn) else { return };
                    c.events.push((e, b));
                    self.bytes += b;
                }
            }
            Input::Clear(pattern, stamp) => {
                if key.is_some() {
                    if let Some(c) = self.conns.get_mut(&conn) {
                        c.clears.push((pattern, stamp));
                    }
                }
            }
            Input::Checkpoint(args) => {
                self.dropped_updates += args.dropped;
                if key.is_some() {
                    self.checkpoint(&key, conn, args, arrival);
                }
            }
            Input::End => self.end(&key, conn),
        }
    }

    /// Numbers, relays and (those of the open experiment) stores events, each
    /// with its source stamp. Beyond the byte bound a stored event is
    /// dropped and counted instead.
    fn events(&mut self, key: &DevKey, events: Vec<(u64, EventRecord)>, arrival: Stamp) {
        if events.is_empty() {
            return;
        }
        let mut records = Vec::with_capacity(events.len());
        for (stamp, e) in events {
            let store = self.stores(key, e.experiment);
            let times = self.times(key, stamp, arrival, e.experiment);
            let row = Row { seq: 0, times, body: RowBody::Event { source: e.source, event: e.event, data: e.data } };
            let b = row_bytes(&row);
            let full = store && self.full();
            let d = self.devs.get_mut(key).expect("on the board");
            if full {
                d.lost.add(1, row.times.t_exp, None);
                continue;
            }
            // Only what is stored is numbered (relayed only: seq 0, none on
            // the stream), so the stored numbers are dense but for loss.
            let row = if store {
                d.next_seq += 1;
                Row { seq: d.next_seq - 1, ..row }
            } else {
                row
            };
            records.push(record_of(&row));
            if store {
                self.bytes += b;
                d.uncommitted.push((row, b));
            } else {
                self.lost_unopened(key, e.experiment, stamp, arrival);
            }
        }
        self.relay_records(key, records);
    }

    /// Adds an event made by the datalogger itself (`records_lost` after
    /// an unclean stop) to `device`'s uncommitted rows; `exp`: the
    /// experiment time of the device's newest stored record (the event's
    /// own, so experiment time never goes back).
    pub fn own_event(&mut self, device: &DevKey, event: &str, data: serde_json::Value, exp: Option<f64>) {
        let times = RowTimes { t_exp: exp, slot: None, experiment: self.open_id() };
        let d = self.devs.entry(device.clone()).or_insert_with(|| Dev::new(1));
        let seq = d.next_seq;
        d.next_seq += 1;
        let row = Row { seq, times, body: RowBody::Event { source: SOURCE_DATALOGGER.into(), event: event.into(), data } };
        let rec = record_of(&row);
        let b = row_bytes(&row);
        self.bytes += b;
        d.uncommitted.push((row, b));
        self.relay_records(device, vec![rec]);
    }

    fn relay_records(&mut self, key: &DevKey, records: Vec<Record>) {
        for item in chibio_cq::batch::events_items(key.clone(), records).unwrap_or_default() {
            self.relay(item);
        }
    }

    /// A connection's checkpoint: its clears, then its values, then its
    /// transactional events and its history row, all at the checkpoint's
    /// stamp (docs/datasink.md 5.5). What is tagged with the open
    /// experiment's id is stored; the rest goes to the live view only.
    fn checkpoint(&mut self, key: &DevKey, conn: ConnId, args: CheckpointArgs, arrival: Stamp) {
        let Some(c) = self.conns.get_mut(&conn) else { return };
        let pending = std::mem::take(&mut c.pending);
        let clears = std::mem::take(&mut c.clears);
        let tx_events = std::mem::take(&mut c.events);
        let hist_all = std::mem::replace(&mut c.hist_all, false);
        let owned: Vec<String> = if hist_all { c.vars.iter().cloned().collect() } else { Vec::new() };
        self.bytes -= std::mem::take(&mut c.pending_bytes);
        self.bytes -= tx_events.iter().map(|(_, b)| b).sum::<usize>();
        let open = self.open_id().filter(|_| self.time.is_some());
        self.tick += 1;
        let tick = self.tick;
        let device = key.clone().expect("a reactor");
        let d = self.devs.get_mut(key).expect("on the board");

        // The clears (review G2): the live view only. The clears applied
        // before this checkpoint also keep older values out (below).
        let prior = d.clears.clone();
        let mut removed: BTreeSet<String> = BTreeSet::new();
        for (p, stamp) in clears {
            for (k, s) in d.state.iter_mut() {
                if !s.cleared && s.stamp <= stamp && p.matches(k) {
                    s.cleared = true;
                    removed.insert(k.clone());
                }
            }
            match d.clears.iter_mut().find(|(q, _)| *q == p) {
                Some(x) => x.1 = x.1.max(stamp),
                None => d.clears.push((p, stamp)),
            }
        }

        // The values: per key the last received wins.
        let mut stored = false;
        let mut changed: Vec<Entry> = Vec::new();
        let mut hist_keys: Vec<String> = Vec::new();
        for (k, e) in pending {
            let cur = d.state.get(&k);
            let live = cur.is_some_and(|s| !s.cleared);
            let meta = e.meta.clone().or_else(|| cur.and_then(|s| s.meta.clone()));
            // Not in the live view, and stamped at or before a clear of it
            // read earlier: it stays out.
            let hidden = !live && prior.iter().any(|(p, s)| e.stamp <= *s && p.matches(&k));
            if keys::var_name(&k).is_some() {
                hist_keys.push(k.clone());
            }
            if e.experiment.is_some() && e.experiment == open {
                stored = true;
                d.dirty.insert(k.clone(), Dirty { tick, value: e.value.clone(), meta: meta.clone() });
            }
            if !hidden {
                removed.remove(&k);
                // A key coming back into the live view carries its metadata.
                let relay_meta = if e.meta.is_some() || live { e.meta.clone() } else { meta.clone() };
                changed.push(Entry { meta: relay_meta, ..e.clone() });
            }
            d.state.insert(k, KeyState { value: e.value, meta, stamp: e.stamp, cleared: hidden, experiment: e.experiment });
        }
        // Cleared keys are kept only until they are written.
        let dirty = &d.dirty;
        d.state.retain(|k, s| !s.cleared || dirty.contains_key(k));
        if !removed.is_empty() {
            for item in chibio_cq::batch::cleared_items(device.clone(), removed.into_iter().collect()).unwrap_or_default() {
                self.relay(item);
            }
        }
        for item in chibio_cq::batch::values_items(Some(device.clone()), changed).unwrap_or_default() {
            self.relay(item);
        }

        // The connection's transactional events and its history row, at the
        // checkpoint's stamp.
        stored |= tx_events.iter().any(|(e, _)| e.experiment.is_some() && e.experiment == open);
        self.events(key, tx_events.into_iter().map(|(e, _)| (args.stamp, e)).collect(), arrival);
        let candidates = if hist_all { owned } else { hist_keys };
        self.history(key, &candidates, hist_all, args.stamp, arrival);

        let t_exp = if stored { self.t_exp(args.stamp, arrival) } else { None };
        let d = self.devs.get_mut(key).expect("on the board");
        if let Some(t) = t_exp {
            d.t_max = Some(d.t_max.map_or(t, |m| m.max(t)));
        }
        let ck = CheckpointItem { device, seq: d.next_seq - 1, t_exp };
        if stored {
            d.commit_mark = Some(StateCommit { seq: d.next_seq - 1, t_exp: d.t_max });
        }
        d.last_checkpoint = Some(ck.clone());
        self.relay(StreamItem::Checkpoint(ck));
    }

    /// The history rows of a checkpoint stamped `stamp`: the recorded
    /// variables among `candidates` (`var/` keys), each with its current
    /// value (null: a gap). One row per experiment the values are tagged
    /// with (normally one): the open experiment's is stored, the others
    /// are relayed only. A `full` row leaves out keys a clear removed.
    fn history(&mut self, key: &DevKey, candidates: &[String], full: bool, stamp: u64, arrival: Stamp) {
        let d = self.devs.get_mut(key).expect("on the board");
        let mut groups: BTreeMap<Option<ExperimentId>, Vec<(String, Option<Value>)>> = BTreeMap::new();
        for k in candidates {
            // Only a variable's own key can be a history row: never a key
            // that carries another's metadata (`var/<v>/meta.record`,
            // design.md 7.14). `var_name` answers `None` for those.
            let Some(name) = keys::var_name(k) else { continue };
            let Some(s) = d.state.get(k) else { continue };
            if !s.meta.as_ref().is_some_and(|m| m.record) || (full && s.cleared) {
                continue;
            }
            let values = groups.entry(s.experiment).or_default();
            match &s.value {
                None => values.push((name.to_string(), None)),
                Some(v) => match v.as_scalar() {
                    None => tracing::error!(var = %name, "a record variable with a non-scalar value: no history row for it"),
                    // Refused where values are set (the store); a sender
                    // that sends one anyway gets no history value for it.
                    Some(Value::Float(f)) if !f.is_finite() => {
                        tracing::error!(var = %name, "a record variable with a non-finite value: no history value for it")
                    }
                    Some(x) => values.push((name.to_string(), Some(x))),
                },
            }
        }
        for (experiment, values) in groups {
            if values.is_empty() {
                continue;
            }
            let store = self.stores(key, experiment);
            let times = self.times(key, stamp, arrival, experiment);
            let row = Row { seq: 0, times, body: RowBody::History { values } };
            let b = row_bytes(&row);
            if store && self.full() {
                // Dropped: the next row of every owner of the device writes
                // all its record variables again.
                self.history_lost(key, row.times.t_exp, None);
                continue;
            }
            let d = self.devs.get_mut(key).expect("on the board");
            let row = if store {
                d.next_seq += 1;
                Row { seq: d.next_seq - 1, ..row }
            } else {
                row
            };
            let items = history_items(key.as_ref().expect("a reactor"), &row);
            if store {
                self.bytes += b;
                d.uncommitted.push((row, b));
            } else {
                self.lost_unopened(key, experiment, stamp, arrival);
            }
            for i in items {
                self.relay(i);
            }
        }
    }

    /// A history row of `key` was lost: counted, and each of its owners
    /// writes a full row next.
    fn history_lost(&mut self, key: &DevKey, t_exp: Option<f64>, seq: Option<u64>) {
        let d = self.devs.get_mut(key).expect("on the board");
        d.lost.add(1, t_exp, seq);
        for c in d.conns.clone() {
            if let Some(c) = self.conns.get_mut(&c) {
                c.hist_all = true;
            }
        }
    }

    /// A `records_lost` event (source `datalogger`) for every device that
    /// lost records since its last one; it goes into the next commit.
    pub fn report_lost(&mut self, now: Stamp) {
        if self.open.is_none() {
            for d in self.devs.values_mut() {
                d.lost = Lost::default();
            }
            return;
        }
        let keys: Vec<DevKey> = self.devs.iter().filter(|(_, d)| d.lost.any()).map(|(k, _)| k.clone()).collect();
        for key in keys {
            let times = self.times(&key, 0, now, self.open_id());
            let d = self.devs.get_mut(&key).expect("on the board");
            let l = std::mem::take(&mut d.lost);
            let data = RecordsLostData { count: (!l.uncounted).then_some(l.count), from: l.from, to: l.to, first_seq: l.first_seq, last_seq: l.last_seq };
            let seq = d.next_seq;
            d.next_seq += 1;
            let row = Row {
                seq,
                times,
                body: RowBody::Event {
                    source: SOURCE_DATALOGGER.into(),
                    event: crate::RECORDS_LOST.into(),
                    data: serde_json::to_value(data).unwrap_or_default(),
                },
            };
            let rec = record_of(&row);
            let b = row_bytes(&row);
            self.bytes += b;
            d.uncommitted.push((row, b));
            self.relay_records(&key, vec![rec]);
        }
    }

    /// The end of a connection: what it sent after its last checkpoint
    /// goes (its transactional events too); what it checkpointed is
    /// committed soon (a commit is asked for).
    fn end(&mut self, key: &DevKey, conn: ConnId) {
        let Some(c) = self.conns.remove(&conn) else { return };
        self.bytes -= c.pending_bytes;
        self.bytes -= c.events.iter().map(|(_, b)| b).sum::<usize>();
        let d = self.devs.get_mut(key).expect("on the board");
        d.conns.remove(&conn);
        let stale = !d.connected();
        if self.open.is_some() {
            self.request(false);
        }
        if let (Some(device), true) = (key.clone(), stale) {
            self.relay(StreamItem::Connection { device, connected: false });
        }
    }

    // ---- the system state ---------------------------------------------------

    fn system_values(&mut self, entries: Vec<Entry>) {
        let mut trust = None;
        let sys = self.devs.get_mut(&None).expect("system");
        for e in &entries {
            if e.key == "system/time" {
                trust = Some(time_trusted(e.value.as_ref()));
            }
            let meta = e.meta.clone().or_else(|| sys.state.get(&e.key).and_then(|s| s.meta.clone()));
            sys.state.insert(e.key.clone(), KeyState { value: e.value.clone(), meta, stamp: e.stamp, cleared: false, experiment: None });
        }
        if let Some(t) = trust {
            self.set_trusted(t);
        } else if self.trusted.is_none() && !entries.is_empty() {
            // The first system state says nothing about the clock: it
            // isn't trusted.
            self.trusted = Some(false);
        }
        for item in chibio_cq::batch::values_items(None, entries).unwrap_or_default() {
            self.relay(item);
        }
    }

    /// The clock trust changed. Turning trusted, the current boot's row is
    /// anchored (at the next stamp, [`anchor_now`](Self::anchor_now)).
    fn set_trusted(&mut self, trusted: bool) {
        let was = self.trusted;
        self.trusted = Some(trusted);
        if trusted && was != Some(true) {
            self.anchor_wanted = true;
        }
    }

    /// Whether the clock is trusted (`system/time`).
    pub fn trusted(&self) -> bool {
        self.trusted == Some(true)
    }

    /// The real-time clock was set (a user's confirmation, an NTP step,
    /// `date -s`): while it is trusted the current row is anchored again.
    pub fn clock_was_set(&mut self) {
        if self.trusted() {
            self.anchor_wanted = true;
        }
    }

    /// The open experiment's row of this boot, as read from the database
    /// (`None`: it has none yet). A row without a real time is anchored
    /// while the clock is trusted.
    pub fn set_time_base(&mut self, row: Option<BootRow>) {
        let changed = row.map(|r| r.segment) != self.time.map(|r| r.segment);
        self.time = row;
        if changed {
            // A new segment starts with every owner's full row (G6).
            for c in self.conns.values_mut() {
                c.hist_all = true;
            }
        }
        if changed && row.is_some_and(|r| !r.anchored) {
            self.anchor_wanted |= self.trusted();
        }
    }

    /// The current row and its anchor waiting for the next commit, if any.
    pub fn time_base(&self) -> (Option<BootRow>, Option<(u32, EpochMs)>) {
        (self.time, self.anchor)
    }

    /// Takes a wanted anchor at `now`: the real time of the row's instant,
    /// back-projected from the trusted clock (`real = wall - (boot_now -
    /// row.boot)`; boot time runs at the NTP rate like real time). It goes
    /// into the next commit; a later one replaces it (the last wins).
    pub fn anchor_now(&mut self, now: Stamp) {
        if !self.anchor_wanted || !self.trusted() {
            return;
        }
        self.anchor_wanted = false;
        let Some(t) = self.time.as_mut() else { return };
        let real = EpochMs(now.wall.0 - ((now.boot_ns as f64 / 1e9 - t.boot) * 1000.0).round() as i64);
        t.anchored = true;
        self.anchor = Some((t.segment, real));
        self.request(false);
    }

    /// Sets one of the datalogger's own keys (`datalogger/…`) in the system
    /// state and relays it (`None`: null).
    pub fn set_own(&mut self, key: String, value: Option<PlainValue>) {
        let sys = self.devs.get_mut(&None).expect("system");
        let prev = sys.state.get(&key);
        if prev.is_some_and(|s| s.value == value) || (prev.is_none() && value.is_none()) {
            return;
        }
        let mut e = Entry { key, value, meta: None, stamp: 0, experiment: None };
        if prev.is_none() {
            e.meta = Some(Meta::new(KeyKind::Status));
        }
        self.system_values(vec![e]);
    }

    /// Updates the datalogger's own keys: `datalogger/device/<id>`, the
    /// alerts, the open experiment, the last commit, the dropped updates.
    pub fn publish_own(&mut self) {
        let devs: Vec<(DeviceId, PlainValue)> = self
            .devs
            .iter()
            .filter_map(|(k, d)| {
                let k = k.clone()?;
                let mut m = BTreeMap::new();
                m.insert("connected".to_string(), PlainValue::Bool(d.connected()));
                m.insert("last_seq".to_string(), PlainValue::Int((d.next_seq - 1) as i64));
                m.insert("committed_seq".to_string(), PlainValue::Int(d.committed_seq as i64));
                m.insert("uncommitted".to_string(), PlainValue::Int(d.uncommitted.len() as i64));
                Some((k, PlainValue::Map(m)))
            })
            .collect();
        for (d, v) in devs {
            self.set_own(format!("{}device/{d}", keys::DATALOGGER), Some(v));
        }
        let full = self.full().then_some(PlainValue::Bool(true));
        self.set_own(format!("{}alert/queue_full", keys::DATALOGGER), full);
        let err = self.commit_error.clone().map(PlainValue::String);
        self.set_own(format!("{}alert/commit", keys::DATALOGGER), err);
        let not_open = self.not_open.clone().map(PlainValue::String);
        self.set_own(format!("{}alert/open", keys::DATALOGGER), not_open);
        let exp = self.open().map(|f| PlainValue::String(f.to_string()));
        self.set_own(format!("{}experiment", keys::DATALOGGER), exp);
        let lc = self.last_commit.map(PlainValue::Float);
        self.set_own(format!("{}last_commit", keys::DATALOGGER), lc);
        let dropped = PlainValue::Int(self.dropped_updates.min(i64::MAX as u64) as i64);
        self.set_own(keys::DATALOGGER_DROPPED_UPDATES.to_string(), Some(dropped));
    }

    /// The senders' dropped updates since the start.
    pub fn dropped_updates(&self) -> u64 {
        self.dropped_updates
    }

    // ---- experiments -----------------------------------------------------------

    /// `open_experiment`: `folder` with its `id`; `last` the database's
    /// highest `seq` per device.
    pub fn open_experiment(&mut self, folder: &str, id: ExperimentId, last: &BTreeMap<DeviceId, u64>) {
        self.open = Some((folder.to_string(), id));
        // What arrived while it could not be opened, and would have been
        // stored, is lost: reported by the next commit's `records_lost`
        // (in this boot's experiment time; the stamps are of this boot).
        self.not_open = None;
        let offset = self.time.map(|t| t.offset);
        for (k, d) in self.devs.iter_mut() {
            let tag = if k.is_some() { Some(id) } else { None };
            if let Some(u) = d.unopened.remove(&tag) {
                d.lost.add(u.count, offset.map(|o| u.from + o), None);
                d.lost.add(0, offset.map(|o| u.to + o), None);
            }
            d.unopened.clear();
        }
        let sys = system_device();
        for (device, &seq) in last {
            let key = if *device == sys { None } else { Some(device.clone()) };
            let d = self.devs.entry(key).or_insert_with(|| Dev::new(1));
            if d.next_seq <= seq {
                d.next_seq = seq + 1;
                d.committed_seq = d.committed_seq.max(seq);
            }
        }
        // Nothing sent before belongs to this experiment, but what carries
        // its id: values that arrived before the open (a datalogger whose
        // open at its start failed, opened by its retry once the owners had
        // sent their full states) are stored with the next commit, else a
        // value that does not change again would never be.
        self.tick += 1;
        let tick = self.tick;
        for d in self.devs.values_mut() {
            d.dirty.clear();
            for (k, st) in &d.state {
                if st.experiment == Some(id) {
                    d.dirty.insert(k.clone(), Dirty { tick, value: st.value.clone(), meta: st.meta.clone() });
                }
            }
            d.commit_mark = None;
            d.commit_written = None;
            d.t_max = None;
        }
    }

    pub fn close_experiment(&mut self) {
        self.closed_last = self.open_id().or(self.closed_last);
        self.open = None;
        self.time = None;
        self.anchor = None;
        for d in self.devs.values_mut() {
            d.lost = Lost::default();
            d.unopened.clear();
            d.dirty.clear();
            d.state.retain(|_, s| !s.cleared);
        }
    }

    /// Why the current experiment (the supervisor's pointer names one) is
    /// not open (`None`: it is open, or none is current). While set, its
    /// events and history rows that arrive are counted
    /// ([`lost_unopened`](Self::lost_unopened)); set to `None` without an
    /// open, the count goes. Shown as `datalogger/alert/open`
    /// ([`publish_own`](Self::publish_own)). Returns the reason before.
    pub fn set_not_open(&mut self, why: Option<String>) -> Option<String> {
        if why.is_none() {
            for d in self.devs.values_mut() {
                d.unopened.clear();
            }
        }
        std::mem::replace(&mut self.not_open, why)
    }

    // ---- commits ---------------------------------------------------------------

    /// What a commit writes now: every device's uncommitted rows and its
    /// keys changed with the open experiment's id.
    pub fn plan(&self) -> Plan {
        let ticket = self.requested;
        let mut writes = Vec::new();
        let mut marks = Vec::new();
        for (key, d) in &self.devs {
            let rows: Vec<Row> = d.uncommitted.iter().map(|(r, _)| r.clone()).collect();
            let top = rows.last().map(|r| r.seq);
            let device = key.clone().unwrap_or_else(system_device);
            let mut w = DeviceWrite { device, upserts: Vec::new(), rows, commit: None };
            if key.is_some() {
                // What came with the open experiment's id, not what came
                // last (a value without it may have replaced it since).
                for (k, x) in &d.dirty {
                    w.upserts.push((k.clone(), x.value.clone(), x.meta.clone()));
                }
                if d.commit_mark != d.commit_written {
                    w.commit = d.commit_mark.clone();
                }
            }
            if w.rows.is_empty() && w.upserts.is_empty() && w.commit.is_none() {
                continue;
            }
            writes.push(w);
            let ticks = d.dirty.iter().map(|(k, x)| (k.clone(), x.tick)).collect();
            marks.push((key.clone(), top, ticks, d.commit_mark.clone()));
        }
        Plan { ticket, sync: self.sync_upto > self.done, writes, marks, anchor: self.anchor }
    }

    /// The plan is committed (`now`: the monotonic time). Moves the rows to
    /// the window and answers the flushes it completes.
    pub fn committed(&mut self, plan: &Plan, now: Stamp) {
        if plan.anchor.is_some() && plan.anchor == self.anchor {
            self.anchor = None;
        }
        for (key, top, dirty, mark) in &plan.marks {
            let Some(d) = self.devs.get_mut(key) else { continue };
            if let Some(top) = *top {
                let n = d.uncommitted.iter().take_while(|(r, _)| r.seq <= top).count();
                for (r, b) in d.uncommitted.drain(..n) {
                    self.bytes -= b;
                    d.window.push_back((now.boot_ns, r));
                }
                d.committed_seq = d.committed_seq.max(top);
            }
            for (k, t) in dirty {
                if d.dirty.get(k).is_some_and(|x| x.tick == *t) {
                    d.dirty.remove(k);
                }
            }
            // Cleared keys were kept for this write only.
            let dirty_now = &d.dirty;
            d.state.retain(|k, s| !s.cleared || dirty_now.contains_key(k));
            if mark.is_some() {
                d.commit_written = mark.clone();
            }
            if let Some(device) = key.clone() {
                let committed_seq = d.committed_seq;
                self.relay(StreamItem::Committed { device, committed_seq });
            }
        }
        // The window: at least its duration.
        let cutoff = now.boot_ns - self.window_ns;
        for d in self.devs.values_mut() {
            while d.window.front().is_some_and(|(t, _)| *t < cutoff) {
                d.window.pop_front();
            }
        }
        self.done = self.done.max(plan.ticket);
        if let Some(t) = self.time.map(|t| now.boot_ns as f64 / 1e9 + t.offset) {
            self.last_commit = Some(t);
        }
        self.commit_error = None;
        self.finish_flushes(None);
    }

    /// The plan's commit failed. It is never tried again: its events and
    /// history rows are dropped (each device's next commit gets a
    /// `records_lost` event for them, [`report_lost`](Self::report_lost));
    /// the keys stay dirty, so the next commit (at the interval, a
    /// connection's end, a flush) writes them. The flushes waiting for it
    /// fail.
    pub fn commit_failed(&mut self, plan: &Plan, error: String) {
        self.commit_error = Some(error.clone());
        for (key, top, _, _) in &plan.marks {
            let Some(top) = *top else { continue };
            let Some(d) = self.devs.get_mut(key) else { continue };
            let n = d.uncommitted.iter().take_while(|(r, _)| r.seq <= top).count();
            let rows: Vec<(Row, usize)> = d.uncommitted.drain(..n).collect();
            for (r, b) in rows {
                self.bytes -= b;
                if matches!(r.body, RowBody::History { .. }) {
                    // The values after the gap need full rows.
                    self.history_lost(key, r.times.t_exp, Some(r.seq));
                } else {
                    let lost = &mut self.devs.get_mut(key).expect("on the board").lost;
                    lost.add(1, r.times.t_exp, Some(r.seq));
                    // A lost `records_lost` event: what it reported is
                    // reported again.
                    if let RowBody::Event { source, event, data } = &r.body {
                        if source == SOURCE_DATALOGGER && event == crate::RECORDS_LOST {
                            if let Ok(l) = serde_json::from_value::<RecordsLostData>(data.clone()) {
                                lost.add_reported(&l);
                            }
                        }
                    }
                }
            }
        }
        self.done = self.done.max(plan.ticket);
        self.finish_flushes(Some(error));
    }

    // ---- flush -----------------------------------------------------------------

    /// `flush`, after every connection was read to its current end: a
    /// commit (with `sync` forced to flash); `done` is called when it is
    /// done.
    pub fn flush(&mut self, sync: bool, done: FlushDone) {
        let ticket = self.request(sync);
        self.flushes.push(FlushWaiter { ticket, done: Some(done) });
    }

    /// Answers the flushes whose commit is done (`error`: it failed).
    fn finish_flushes(&mut self, error: Option<String>) {
        let done = self.done;
        let mut keep = Vec::new();
        for mut w in std::mem::take(&mut self.flushes) {
            if w.ticket <= done {
                if let Some(f) = w.done.take() {
                    f(match &error {
                        None => Ok(()),
                        Some(e) => Err(e.clone()),
                    });
                }
            } else {
                keep.push(w);
            }
        }
        self.flushes = keep;
    }

    // ---- subscriptions -----------------------------------------------------------

    fn relay(&mut self, item: StreamItem) {
        if self.subs.is_empty() {
            return;
        }
        let item = Item::new(item);
        self.subs.retain_mut(|s| {
            if !s.wants(&item) {
                return true;
            }
            match &mut s.sink {
                None => {
                    s.queued.push(item.clone());
                    true
                }
                Some(sink) => sink.deliver(&item) == Delivery::Sent,
            }
        });
    }

    /// The start of a stream (`Reset`, `Start`, the `DeviceStart`s, the
    /// state snapshot, the backlog), and a subscriber registered without
    /// its sink: live items queue for it until
    /// [`attach`](Self::attach).
    pub fn listen(&mut self, req: &ListenRequest) -> (u64, Vec<StreamItem>) {
        let id = self.next_sub;
        self.next_sub += 1;
        self.subs.push(Sub { id, devices: req.devices.clone(), sink: None, queued: Vec::new() });
        (id, self.opening(req))
    }

    /// The opening items of `req`.
    pub fn opening(&self, req: &ListenRequest) -> Vec<StreamItem> {
        let mut out = vec![StreamItem::Reset, StreamItem::Start { incarnation: self.incarnation }];
        let wanted = |d: &DeviceId| req.devices.as_ref().is_none_or(|ds| ds.contains(d));
        let sys = system_device();
        for (key, d) in &self.devs {
            let Some(device) = key else { continue };
            if !wanted(device) {
                continue;
            }
            let first = d.window.front().map(|(_, r)| r.seq).or_else(|| d.uncommitted.first().map(|(r, _)| r.seq)).unwrap_or(d.next_seq);
            let after = req.after.get(device).copied().unwrap_or(0);
            out.push(StreamItem::DeviceStart(DeviceStart {
                device: device.clone(),
                first_seq_held: first,
                last_seq: d.next_seq - 1,
                committed_seq: d.committed_seq,
                connected: d.connected(),
                covered: after + 1 >= first,
            }));
        }
        // The state snapshot: the live view (nulls included).
        for (key, d) in &self.devs {
            if key.as_ref().is_some_and(|k| !wanted(k)) {
                continue;
            }
            let entries: Vec<Entry> = d
                .state
                .iter()
                .filter(|(_, s)| !s.cleared)
                .map(|(k, s)| Entry {
                    key: k.clone(),
                    value: s.value.clone(),
                    meta: s.meta.clone(),
                    stamp: s.stamp,
                    experiment: s.experiment,
                })
                .collect();
            if !entries.is_empty() {
                out.extend(chibio_cq::batch::values_items(key.clone(), entries).unwrap_or_default());
            }
            if let Some(c) = &d.last_checkpoint {
                out.push(StreamItem::Checkpoint(c.clone()));
            }
        }
        // The backlog.
        for (key, d) in &self.devs {
            let did = key.clone().unwrap_or_else(|| sys.clone());
            if key.as_ref().is_some_and(|k| !wanted(k)) {
                continue;
            }
            let after = req.after.get(&did).copied().unwrap_or(0);
            let rows = d.window.iter().map(|(_, r)| r).chain(d.uncommitted.iter().map(|(r, _)| r)).filter(|r| r.seq > after);
            let mut events = Vec::new();
            for r in rows {
                match &r.body {
                    RowBody::Event { .. } => events.push(record_of(r)),
                    RowBody::History { .. } => {
                        out.extend(chibio_cq::batch::events_items(key.clone(), std::mem::take(&mut events)).unwrap_or_default());
                        if let Some(device) = key {
                            out.extend(history_items(device, r));
                        }
                    }
                }
            }
            out.extend(chibio_cq::batch::events_items(key.clone(), events).unwrap_or_default());
        }
        out
    }

    /// The start of subscription `id` was sent: its queued live items go to
    /// `sink` (non-blocking; a full buffer drops it) and it gets the live
    /// items from now on.
    pub fn attach(&mut self, id: u64, mut sink: Box<dyn Subscriber>) {
        let Some(i) = self.subs.iter().position(|s| s.id == id) else { return };
        let queued = std::mem::take(&mut self.subs[i].queued);
        for item in &queued {
            if sink.deliver(item) != Delivery::Sent {
                self.subs.remove(i);
                return;
            }
        }
        self.subs[i].sink = Some(sink);
    }

    /// Ends subscription `id`.
    pub fn unlisten(&mut self, id: u64) {
        self.subs.retain(|s| s.id != id);
    }

    // ---- for tests -------------------------------------------------------------

    /// The live view of `device`: per key its value (`None`: null).
    pub fn state_of(&self, device: &DevKey) -> BTreeMap<String, Option<PlainValue>> {
        self.devs
            .get(device)
            .map(|d| d.state.iter().filter(|(_, s)| !s.cleared).map(|(k, s)| (k.clone(), s.value.clone())).collect())
            .unwrap_or_default()
    }

    /// The live device time of `device`: the highest experiment time of its
    /// checkpoints (review G7).
    /// How many times items of a foreign experiment were logged.
    pub fn foreign_warnings(&self) -> u64 {
        self.foreign_warnings
    }

    /// How many times items were logged while the current experiment could
    /// not be opened.
    pub fn unopened_warnings(&self) -> u64 {
        self.unopened_warnings
    }

    pub fn device_time(&self, device: &DevKey) -> Option<f64> {
        self.devs.get(device).and_then(|d| d.t_max)
    }
}

/// Boot time (s) of a source stamp (µs; 0: `arrival`).
fn boot_s(stamp_us: u64, arrival: Stamp) -> f64 {
    if stamp_us == 0 { arrival.boot_ns as f64 / 1e9 } else { stamp_us as f64 / 1e6 }
}

fn as_str(v: &PlainValue) -> Option<&str> {
    match v {
        PlainValue::String(s) => Some(s),
        _ => None,
    }
}

/// `system/time`'s value says the clock is trusted: `true`, or a map with
/// `trusted: true`.
fn time_trusted(v: Option<&PlainValue>) -> bool {
    match v {
        Some(PlainValue::Bool(b)) => *b,
        Some(PlainValue::Map(m)) => matches!(m.get("trusted"), Some(PlainValue::Bool(true))),
        _ => false,
    }
}

fn slot_of(s: &Option<String>) -> Option<Slot> {
    s.as_deref().and_then(|s| s.parse().ok())
}

/// The stream record of an event row.
/// A row's number on the stream: none for one that is only relayed (seq
/// 0: not numbered).
fn seq_of(r: &Row) -> Option<u64> {
    (r.seq > 0).then_some(r.seq)
}

fn record_of(r: &Row) -> Record {
    let (source, event, data) = match &r.body {
        RowBody::Event { source, event, data } => (source.clone(), event.clone(), data.clone()),
        RowBody::History { .. } => ("reactor".into(), String::new(), serde_json::Value::Null),
    };
    Record {
        seq: seq_of(r),
        source,
        event,
        data,
        t_exp: r.times.t_exp,
        t_real: None,
        slot: slot_of(&r.times.slot),
        experiment: r.times.experiment,
    }
}

/// The `History` items of a history row, one per value.
fn history_items(device: &DeviceId, r: &Row) -> Vec<StreamItem> {
    let RowBody::History { values } = &r.body else { return Vec::new() };
    values
        .iter()
        .filter_map(|(name, v)| {
            Some(StreamItem::History(HistoryItem {
                device: device.clone(),
                seq: seq_of(r),
                t_exp: r.times.t_exp,
                t_real: None,
                slot: slot_of(&r.times.slot),
                var: VarName::new(name).ok()?,
                value: v.clone(),
                experiment: r.times.experiment,
            }))
        })
        .collect()
}
