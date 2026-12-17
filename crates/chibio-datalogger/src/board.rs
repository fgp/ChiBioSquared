//! The board (proposal 5.1, 5.2): the datalogger's memory, without locks
//! or I/O. Per device the consistent state (with the removed keys'
//! versions), per connection the updates since its last checkpoint, the
//! held queue behind a commit checkpoint, the uncommitted rows (events and
//! history rows) and a window of committed ones; the system state; the
//! subscribers.
//!
//! # The byte bound
//! The held items, the uncommitted rows and the transactional events
//! waiting for their checkpoint count against [`MAX_HELD_BYTES`]. The
//! board never stops taking input: beyond the bound new events and history
//! rows are dropped and counted, held keyed values replace older held
//! values of the same connection (and a checkpoint between them), and the
//! keyed state is a map anyway. What was dropped is reported by a
//! `records_lost` event at the device's next commit.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use chibio_api::ids::{DeviceId, Slot};
use chibio_api::limits::{MAX_BOARD_DEVICES, MAX_HELD_BYTES};
use chibio_api::stream::{
    CheckpointArgs, CheckpointItem, DeviceStart, Entry, EventRecord, FlushReport, FlushState, HistoryItem, KeyKind,
    ListenRequest, Meta, PlainValue, Record, RecordsLostData, SOURCE_DATALOGGER, StreamItem, keys,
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

/// When the datalogger read an item.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stamp {
    pub t_wall: EpochMs,
    pub t_mono: i64,
}

/// What a sender's connection carries, in the order read.
#[derive(Clone, Debug)]
pub enum Input {
    Values(Vec<Entry>),
    Events(Vec<EventRecord>),
    Checkpoint(CheckpointArgs),
    /// The connection ended.
    End,
    /// A new incarnation of the sender: the device's state starts over.
    StartOver,
    /// A `flush` barrier's marker.
    Barrier(u64),
}

impl Input {
    /// Its share of the byte bound.
    fn bytes(&self) -> usize {
        match self {
            Input::Values(es) => es.iter().map(entry_bytes).sum(),
            Input::Events(es) => es.iter().map(event_bytes).sum(),
            _ => 16,
        }
    }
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

/// One key of a device's consistent state.
#[derive(Clone, Debug)]
struct KeyState {
    /// `None`: removed (kept for its version until `waiting` is empty).
    value: Option<PlainValue>,
    version: u64,
    meta: Option<Meta>,
    /// The connections that haven't checkpointed since the removal.
    waiting: BTreeSet<ConnId>,
}

/// A sender's connection.
#[derive(Debug)]
struct Conn {
    dev: DevKey,
    name: String,
    /// The coordinator's connection: its checkpoint holds the whole keyed
    /// view.
    coordinator: bool,
    /// Updates since its last checkpoint, newest version per key.
    pending: BTreeMap<String, Entry>,
    /// Transactional events since its last checkpoint, with their share of
    /// the byte bound (they get the checkpoint's times).
    events: Vec<(EventRecord, usize)>,
}

/// Records of a device that were lost (dropped beyond the byte bound, or
/// in a failed commit) and not yet reported by a `records_lost` event.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Lost {
    count: u64,
    from: Option<EpochMs>,
    to: Option<EpochMs>,
    first_seq: Option<u64>,
    last_seq: Option<u64>,
}

impl Lost {
    fn add(&mut self, count: u64, wall: EpochMs, seq: Option<u64>) {
        self.count += count;
        self.from = Some(self.from.map_or(wall, |f| f.min(wall)));
        self.to = Some(self.to.map_or(wall, |t| t.max(wall)));
        if let Some(s) = seq {
            self.first_seq = Some(self.first_seq.map_or(s, |f| f.min(s)));
            self.last_seq = Some(self.last_seq.map_or(s, |l| l.max(s)));
        }
    }
}

/// A held item.
#[derive(Debug)]
struct Held {
    conn: ConnId,
    input: Input,
    stamp: Stamp,
    bytes: usize,
}

/// A device on the board.
#[derive(Debug, Default)]
struct Dev {
    /// The sender process's instance.
    instance: Option<u64>,
    conns: BTreeSet<ConnId>,
    state: BTreeMap<String, KeyState>,
    /// A checkpoint since the state started over.
    has_state: bool,
    /// The coordinator checkpointed since the state started over: the
    /// state may be written.
    writable: bool,
    /// Keys changed since they were last written, with the change's tick.
    dirty: BTreeMap<String, u64>,
    /// Replace all of the device's rows at the next write.
    replace_all: bool,
    written_generation: Option<PlainValue>,
    /// History: the last value given per record variable.
    hist_prev: BTreeMap<String, Option<Value>>,
    hist_all: bool,
    hist_segment: Option<Option<u32>>,
    /// History: the run (`run/experiment`, `run/generation`) of the last
    /// history row; a new run starts with a full row.
    hist_run: Option<(Option<PlainValue>, Option<PlainValue>)>,
    /// Records lost since the last `records_lost` event.
    lost: Lost,
    next_seq: u64,
    committed_seq: u64,
    uncommitted: Vec<(Row, usize)>,
    /// Committed rows, with the monotonic time of their commit.
    window: VecDeque<(i64, Row)>,
    last_checkpoint: Option<CheckpointItem>,
    commit_stamp: Option<StateCommit>,
    held: VecDeque<Held>,
    /// Holding behind the commit with this ticket.
    hold: Option<u64>,
}

impl Dev {
    fn new(next_seq: u64) -> Dev {
        Dev { next_seq: next_seq.max(1), committed_seq: next_seq.max(1) - 1, replace_all: true, hist_all: true, ..Dev::default() }
    }

    fn value(&self, key: &str) -> Option<&PlainValue> {
        self.state.get(key).and_then(|k| k.value.as_ref())
    }

    fn connected(&self) -> bool {
        !self.conns.is_empty()
    }
}

/// The run context of an item, from its device's state.
#[derive(Clone, Debug, Default)]
struct Context {
    experiment: Option<String>,
    segment: Option<u32>,
    slot: Option<String>,
    time_base: Option<(f64, i64, String)>,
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

/// A `flush` waiting for its markers and its commit.
struct FlushWaiter {
    id: u64,
    markers: usize,
    ticket: u64,
    report: FlushReport,
    done: Option<FlushDone>,
}

/// Called with a flush's result.
type FlushDone = Box<dyn FnOnce(Result<FlushReport, String>) + Send>;

/// Per device in a plan: the highest row `seq`, the dirty ticks written,
/// the generation written.
type Mark = (DevKey, Option<u64>, BTreeMap<String, u64>, Option<Option<PlainValue>>);

/// What the committer writes: the plan of one commit.
pub struct Plan {
    pub ticket: u64,
    pub sync: bool,
    pub writes: Vec<DeviceWrite>,
    marks: Vec<Mark>,
    pub correction: Option<(String, EpochMs, i64)>,
}

/// See the module docs.
pub struct Board {
    pub incarnation: u64,
    boot_id: String,
    window_ns: i64,
    open: Option<String>,
    devs: BTreeMap<DevKey, Dev>,
    conns: HashMap<ConnId, Conn>,
    subs: Vec<Sub>,
    next_sub: u64,
    /// The byte bound's counter.
    bytes: usize,
    /// `system/time` says trusted (`None`: no system state yet).
    trusted: Option<bool>,
    correction: Option<(EpochMs, i64)>,
    requested: u64,
    done: u64,
    sync_upto: u64,
    flushes: Vec<FlushWaiter>,
    next_flush: u64,
    tick: u64,
    own_version: u64,
    /// The newest wall/monotonic time seen (for the datalogger's keys).
    pub last_commit: Option<EpochMs>,
    pub commit_error: Option<String>,
}

fn parse_device(name: &str) -> Option<(DevKey, &str, bool)> {
    let (base, thread) = name.split_once('/')?;
    if base == "supervisor" {
        return Some((None, thread, false));
    }
    let d = DeviceId::new(base.strip_prefix("reactor-")?).ok()?;
    Some((Some(d), thread, thread == "coordinator"))
}

impl Board {
    pub fn new(incarnation: u64, boot_id: String, window: std::time::Duration) -> Board {
        let mut devs = BTreeMap::new();
        devs.insert(None, Dev::new(1));
        Board {
            incarnation,
            boot_id,
            window_ns: window.as_nanos().min(i64::MAX as u128) as i64,
            open: None,
            devs,
            conns: HashMap::new(),
            subs: Vec::new(),
            next_sub: 1,
            bytes: 0,
            trusted: None,
            correction: None,
            requested: 0,
            done: 0,
            sync_upto: 0,
            flushes: Vec::new(),
            next_flush: 1,
            tick: 0,
            own_version: 0,
            last_commit: None,
            commit_error: None,
        }
    }

    pub fn open(&self) -> Option<&str> {
        self.open.as_deref()
    }

    /// The byte bound is reached: new events and history rows are dropped
    /// (and counted).
    pub fn full(&self) -> bool {
        self.bytes >= MAX_HELD_BYTES
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Per device: held items and bytes, the uncommitted rows' bytes, the
    /// ticket it holds behind (diagnostics of a full queue).
    pub fn queue_summary(&self) -> String {
        let mut out = format!("requested {} done {};", self.requested, self.done);
        for (k, d) in &self.devs {
            let held: usize = d.held.iter().map(|h| h.bytes).sum();
            let unc: usize = d.uncommitted.iter().map(|(_, b)| *b).sum();
            if held == 0 && unc == 0 && d.hold.is_none() {
                continue;
            }
            let name = k.as_ref().map_or("system".to_string(), |d| d.to_string());
            out.push_str(&format!(
                " {name}: held {} items {held} B, uncommitted {} rows {unc} B, hold {:?}, conns {:?}, writable {}, names {};",
                d.held.len(),
                d.uncommitted.len(),
                d.hold,
                d.conns,
                d.writable,
                d.value(keys::RUN_EXPERIMENT).and_then(as_str) == self.open.as_deref() && self.open.is_some(),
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

    fn tentative(&self) -> bool {
        self.trusted != Some(true)
    }

    // ---- connections -----------------------------------------------------------

    /// A connection passed its hello. Returns the connections to read to
    /// their end and close first (an old connection of the same name; all
    /// of the device's connections of an older instance), and whether the
    /// device's state starts over after them ([`Input::StartOver`], given
    /// by the caller once they are read). Clients without a
    /// `<sender>/<thread>` name (calls, subscriptions) are not senders.
    pub fn hello(&mut self, conn: ConnId, client: &str, instance: u64) -> (Vec<ConnId>, bool) {
        let Some((dev, _, coordinator)) = parse_device(client) else { return (Vec::new(), false) };
        let d = self.devs.entry(dev.clone()).or_insert_with(|| Dev::new(1));
        let start_over = d.instance != Some(instance);
        let old: Vec<ConnId> = d
            .conns
            .iter()
            .copied()
            .filter(|c| start_over || self.conns.get(c).is_some_and(|x| x.name == client))
            .collect();
        d.instance = Some(instance);
        d.conns.insert(conn);
        self.conns.insert(conn, Conn { dev, name: client.to_string(), coordinator, pending: BTreeMap::new(), events: Vec::new() });
        (old, start_over)
    }

    /// Whether `conn` is a sender's connection.
    pub fn is_sender(&self, conn: ConnId) -> bool {
        self.conns.contains_key(&conn)
    }

    /// The other open connections of `conn`'s device.
    pub fn siblings(&self, conn: ConnId) -> Vec<ConnId> {
        let Some(c) = self.conns.get(&conn) else { return Vec::new() };
        self.devs.get(&c.dev).map_or(Vec::new(), |d| d.conns.iter().copied().filter(|x| *x != conn).collect())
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

    /// One item read from a sender's connection: applied, or held if its
    /// device holds behind a commit checkpoint.
    pub fn input(&mut self, conn: ConnId, input: Input, stamp: Stamp) {
        let Some(c) = self.conns.get(&conn) else { return };
        let key = c.dev.clone();
        let d = self.devs.get(&key).expect("a connection's device is on the board");
        if d.hold.is_some() {
            self.hold_item(&key, conn, input, stamp);
            return;
        }
        self.apply(&key, conn, input, stamp);
    }

    /// Holds an item behind the device's commit. Beyond the byte bound
    /// events are dropped (counted), values replace the connection's last
    /// held values, and a checkpoint between two held values of the
    /// connection is merged with the next one.
    fn hold_item(&mut self, key: &DevKey, conn: ConnId, input: Input, stamp: Stamp) {
        if self.full() {
            let names_open = self.names_open(key);
            let d = self.devs.get_mut(key).expect("on the board");
            // This connection's last three held items, newest first.
            let mine: Vec<usize> = d.held.iter().enumerate().rev().filter(|(_, h)| h.conn == conn).map(|(i, _)| i).take(3).collect();
            let is_values = |i: usize| matches!(d.held[i].input, Input::Values(_));
            let is_light_checkpoint = |i: usize| matches!(d.held[i].input, Input::Checkpoint(c) if !c.commits());
            match input {
                Input::Events(events) => {
                    if names_open {
                        for _ in &events {
                            d.lost.add(1, stamp.t_wall, None);
                        }
                    }
                    return;
                }
                Input::Values(entries) => {
                    if let Some(&last) = mine.first().filter(|&&i| is_values(i)) {
                        self.merge_held(key, last, entries);
                        return;
                    }
                    self.push_held(key, conn, Input::Values(entries), stamp);
                    return;
                }
                Input::Checkpoint(args) if !args.commits() => match mine.as_slice() {
                    // Nothing since the last one.
                    [c, ..] if is_light_checkpoint(*c) => return,
                    // values a, checkpoint, values b, now another checkpoint:
                    // b goes into a, the first checkpoint stands for both.
                    [b, c, a, ..] if is_values(*b) && is_light_checkpoint(*c) && is_values(*a) => {
                        let (b, a) = (*b, *a);
                        let h = d.held.remove(b).expect("an index of held");
                        self.bytes -= h.bytes;
                        let Input::Values(entries) = h.input else { unreachable!("checked") };
                        self.merge_held(key, a, entries);
                        return;
                    }
                    _ => {
                        self.push_held(key, conn, Input::Checkpoint(args), stamp);
                        return;
                    }
                },
                other => {
                    self.push_held(key, conn, other, stamp);
                    return;
                }
            }
        }
        self.push_held(key, conn, input, stamp);
    }

    fn push_held(&mut self, key: &DevKey, conn: ConnId, input: Input, stamp: Stamp) {
        let bytes = input.bytes();
        self.bytes += bytes;
        self.devs.get_mut(key).expect("on the board").held.push_back(Held { conn, input, stamp, bytes });
    }

    /// Merges `entries` into the held values at `i` (newest version per
    /// key).
    fn merge_held(&mut self, key: &DevKey, i: usize, entries: Vec<Entry>) {
        let d = self.devs.get_mut(key).expect("on the board");
        let h = &mut d.held[i];
        let Input::Values(held) = &mut h.input else { return };
        for mut e in entries {
            match held.iter_mut().find(|x| x.key == e.key) {
                Some(x) if x.version > e.version => {}
                Some(x) => {
                    if e.meta.is_none() {
                        e.meta = x.meta.take();
                    }
                    *x = e;
                }
                None => held.push(e),
            }
        }
        let bytes = h.input.bytes();
        self.bytes = self.bytes - h.bytes + bytes;
        h.bytes = bytes;
    }

    /// The device's state (pending updates included) names the open
    /// experiment: its records are stored.
    fn names_open(&self, key: &DevKey) -> bool {
        let ctx = self.context(key);
        ctx.experiment.is_some() && ctx.experiment == self.open
    }

    fn apply(&mut self, key: &DevKey, conn: ConnId, input: Input, stamp: Stamp) {
        match input {
            Input::Values(entries) => {
                if key.is_none() {
                    self.system_values(entries);
                    return;
                }
                let Some(c) = self.conns.get_mut(&conn) else { return };
                for mut e in entries {
                    match c.pending.get(&e.key) {
                        Some(p) if p.version > e.version => continue,
                        Some(p) if e.meta.is_none() => e.meta = p.meta.clone(),
                        _ => {}
                    }
                    c.pending.insert(e.key.clone(), e);
                }
            }
            Input::Events(events) => {
                // The system has no checkpoints: its events are immediate.
                let (tx, now): (Vec<EventRecord>, Vec<EventRecord>) =
                    events.into_iter().partition(|e| e.transactional && key.is_some());
                if !now.is_empty() {
                    let ctx = self.context(key);
                    self.events(key, now.into_iter().map(|e| (e, stamp)).collect(), &ctx);
                }
                for e in tx {
                    if self.full() {
                        if self.names_open(key) {
                            self.devs.get_mut(key).expect("on the board").lost.add(1, stamp.t_wall, None);
                        }
                        continue;
                    }
                    let b = event_bytes(&e);
                    let Some(c) = self.conns.get_mut(&conn) else { return };
                    c.events.push((e, b));
                    self.bytes += b;
                }
            }
            Input::Checkpoint(args) => {
                if key.is_some() {
                    self.checkpoint(key, conn, args, stamp);
                }
            }
            Input::End => self.end(key, conn),
            Input::StartOver => self.start_over(key),
            Input::Barrier(id) => {
                // (A flush that failed with a commit is gone.)
                if self.flushes.iter().any(|w| w.id == id) {
                    let ticket = self.request(false);
                    if let Some(w) = self.flushes.iter_mut().find(|w| w.id == id) {
                        w.markers -= 1;
                        w.ticket = w.ticket.max(ticket);
                    }
                }
            }
        }
    }

    fn start_over(&mut self, key: &DevKey) {
        let d = self.devs.get_mut(key).expect("on the board");
        d.state.clear();
        d.dirty.clear();
        d.has_state = false;
        d.writable = false;
        d.replace_all = true;
        d.hist_all = true;
        d.hist_prev.clear();
        d.last_checkpoint = None;
        match key {
            Some(device) => self.relay(StreamItem::Connection { device: device.clone(), connected: true }),
            None => {
                // The supervisor restarted: its system state starts over
                // (the datalogger's own keys stay).
                let own: BTreeMap<String, KeyState> =
                    std::mem::take(&mut self.devs.get_mut(&None).expect("system").state)
                        .into_iter()
                        .filter(|(k, _)| k.starts_with(keys::DATALOGGER))
                        .collect();
                self.devs.get_mut(&None).expect("system").state = own;
            }
        }
    }

    /// The run context from the device's state as it stands, pending
    /// updates included (newest version per key).
    fn context(&self, key: &DevKey) -> Context {
        let Some(d) = self.devs.get(key) else { return Context::default() };
        if key.is_none() {
            return Context { experiment: self.open.clone(), ..Context::default() };
        }
        let get = |k: &str| -> Option<&PlainValue> {
            let mut best: Option<(u64, Option<&PlainValue>)> = d.state.get(k).map(|s| (s.version, s.value.as_ref()));
            for c in &d.conns {
                if let Some(e) = self.conns.get(c).and_then(|c| c.pending.get(k)) {
                    if best.is_none_or(|(v, _)| e.version > v) {
                        best = Some((e.version, e.value.as_ref()));
                    }
                }
            }
            best.and_then(|(_, v)| v)
        };
        context_of(get)
    }

    /// The context of the consistent state only.
    fn consistent_context(&self, key: &DevKey) -> Context {
        match self.devs.get(key) {
            Some(d) if key.is_some() => context_of(|k| d.value(k)),
            _ => Context { experiment: self.open.clone(), ..Context::default() },
        }
    }

    fn times(&self, ctx: &Context, stamp: Stamp) -> RowTimes {
        let t_exp = ctx.time_base.as_ref().and_then(|(exp, mono, boot)| {
            (*boot == self.boot_id).then(|| exp + (stamp.t_mono - mono) as f64 / 1e9)
        });
        RowTimes {
            t_wall: stamp.t_wall,
            t_mono: stamp.t_mono,
            boot_id: self.boot_id.clone(),
            t_exp,
            t_tentative: self.tentative(),
            segment: ctx.segment,
            slot: ctx.slot.clone(),
        }
    }

    /// Numbers, relays and (if `ctx` names the open experiment) stores
    /// events, each with when it was read. Beyond the byte bound a stored
    /// event is dropped and counted instead.
    fn events(&mut self, key: &DevKey, events: Vec<(EventRecord, Stamp)>, ctx: &Context) {
        if events.is_empty() {
            return;
        }
        let store = ctx.experiment.is_some() && ctx.experiment == self.open;
        let mut records = Vec::with_capacity(events.len());
        for (e, stamp) in events {
            let times = self.times(ctx, stamp);
            let row = Row { seq: 0, times, body: RowBody::Event { source: e.source, event: e.event, data: e.data } };
            let b = row_bytes(&row);
            let full = store && self.full();
            let d = self.devs.get_mut(key).expect("on the board");
            if full {
                d.lost.add(1, stamp.t_wall, None);
                continue;
            }
            let row = Row { seq: d.next_seq, ..row };
            d.next_seq += 1;
            records.push(record_of(&row));
            if store {
                self.bytes += b;
                d.uncommitted.push((row, b));
            }
        }
        self.relay_records(key, records);
    }

    /// Adds an event made by the datalogger itself (`records_lost` after
    /// an unclean stop) to `device`'s uncommitted rows; `exp`: the
    /// experiment time and segment of the device's newest stored record
    /// (the event's own, so experiment time never goes back).
    pub fn own_event(&mut self, device: &DevKey, event: &str, data: serde_json::Value, stamp: Stamp, exp: Option<(f64, Option<u32>)>) {
        let times = RowTimes {
            t_wall: stamp.t_wall,
            t_mono: stamp.t_mono,
            boot_id: self.boot_id.clone(),
            t_exp: exp.map(|e| e.0),
            t_tentative: self.tentative(),
            segment: exp.and_then(|e| e.1),
            slot: None,
        };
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

    fn checkpoint(&mut self, key: &DevKey, conn: ConnId, args: CheckpointArgs, stamp: Stamp) {
        let Some(c) = self.conns.get_mut(&conn) else { return };
        let pending = std::mem::take(&mut c.pending);
        let tx_events = std::mem::take(&mut c.events);
        let coordinator = c.coordinator;
        self.bytes -= tx_events.iter().map(|(_, b)| b).sum::<usize>();
        self.tick += 1;
        let tick = self.tick;
        let d = self.devs.get_mut(key).expect("on the board");
        let others: BTreeSet<ConnId> = d.conns.iter().copied().filter(|x| *x != conn).collect();
        // Merge: newest version per key.
        let mut changed: Vec<Entry> = Vec::new();
        for (k, e) in pending {
            let cur = d.state.get(&k);
            if cur.is_some_and(|s| s.version > e.version) {
                continue;
            }
            let meta = e.meta.clone().or_else(|| cur.and_then(|s| s.meta.clone()));
            let waiting = if e.value.is_none() { others.clone() } else { BTreeSet::new() };
            d.state.insert(k.clone(), KeyState { value: e.value.clone(), version: e.version, meta, waiting });
            d.dirty.insert(k.clone(), tick);
            changed.push(e);
        }
        // This connection has checkpointed: its removals can't be undone by
        // an older value from it any more.
        d.state.retain(|_, s| {
            s.waiting.remove(&conn);
            s.value.is_some() || !s.waiting.is_empty()
        });
        d.has_state = true;
        d.writable |= coordinator;
        let device = key.clone().expect("a reactor");
        for item in chibio_cq::batch::values_items(Some(device.clone()), changed.clone()).unwrap_or_default() {
            self.relay(item);
        }
        // The connection's transactional events, in the run context of the
        // state they belong to and with the checkpoint's times (so that
        // times grow with `seq`: an immediate event read after them may
        // already have a number); then history.
        let ctx = self.consistent_context(key);
        self.events(key, tx_events.into_iter().map(|(e, _)| (e, stamp)).collect(), &ctx);
        let times = self.times(&ctx, stamp);
        if ctx.experiment.is_some() {
            self.history(key, &changed, &ctx, &times);
        }
        let d = self.devs.get_mut(key).expect("on the board");
        let ck = CheckpointItem {
            device: device.clone(),
            seq: d.next_seq - 1,
            t_wall: stamp.t_wall,
            t_mono: stamp.t_mono,
            commit: args.commit,
            sync: args.sync,
        };
        d.last_checkpoint = Some(ck.clone());
        d.commit_stamp = Some(StateCommit {
            seq: d.next_seq - 1,
            t_wall: stamp.t_wall,
            t_mono: stamp.t_mono,
            boot_id: times.boot_id.clone(),
            t_exp: times.t_exp,
            t_tentative: times.t_tentative,
        });
        self.relay(StreamItem::Checkpoint(ck));
        if args.commit {
            self.commit_hold(key, args.sync);
        }
    }

    fn history(&mut self, key: &DevKey, changed: &[Entry], ctx: &Context, times: &RowTimes) {
        let store = ctx.experiment == self.open;
        let d = self.devs.get_mut(key).expect("on the board");
        let new_segment = d.hist_segment != Some(ctx.segment);
        d.hist_segment = Some(ctx.segment);
        // A new experiment or join in the same incarnations: its first row
        // is full, and nothing of the previous run counts as given.
        let run = (d.value(keys::RUN_EXPERIMENT).cloned(), d.value(keys::RUN_GENERATION).cloned());
        if d.hist_run.as_ref() != Some(&run) {
            if d.hist_run.is_some() {
                d.hist_all = true;
                d.hist_prev.clear();
            }
            d.hist_run = Some(run);
        }
        let all = d.hist_all || new_segment;
        d.hist_all = false;
        let is_record = |s: &KeyState| s.meta.as_ref().is_some_and(|m| m.record);
        let candidates: Vec<String> = if all {
            d.state.iter().filter(|(k, s)| k.starts_with(keys::VAR) && is_record(s) && s.value.is_some()).map(|(k, _)| k.clone()).collect()
        } else {
            changed.iter().filter(|e| e.key.starts_with(keys::VAR)).map(|e| e.key.clone()).collect()
        };
        let mut values = Vec::new();
        for k in candidates {
            let Some(s) = d.state.get(&k) else {
                // Removed and already forgotten: a null row if it had a value.
                let name = k[keys::VAR.len()..].to_string();
                if matches!(d.hist_prev.get(&name), Some(Some(_))) {
                    d.hist_prev.insert(name.clone(), None);
                    values.push((name, None));
                }
                continue;
            };
            if !is_record(s) {
                continue;
            }
            let name = k[keys::VAR.len()..].to_string();
            match &s.value {
                None => {
                    if matches!(d.hist_prev.get(&name), Some(Some(_))) {
                        d.hist_prev.insert(name.clone(), None);
                        values.push((name, None));
                    }
                }
                Some(v) => match v.as_scalar() {
                    None => tracing::error!(var = %name, "a record variable with a non-scalar value: no history row for it"),
                    // Refused where values are set (the store); a sender
                    // that sends one anyway gets no history value for it.
                    Some(Value::Float(f)) if !f.is_finite() => {
                        tracing::error!(var = %name, "a record variable with a non-finite value: no history value for it")
                    }
                    Some(x) => {
                        if all || d.hist_prev.get(&name) != Some(&Some(x.clone())) {
                            d.hist_prev.insert(name.clone(), Some(x.clone()));
                            values.push((name, Some(x)));
                        }
                    }
                },
            }
        }
        if values.is_empty() {
            return;
        }
        let row = Row { seq: 0, times: times.clone(), body: RowBody::History { values } };
        let b = row_bytes(&row);
        if store && self.full() {
            // Dropped: the next row writes every record variable again.
            let d = self.devs.get_mut(key).expect("on the board");
            d.lost.add(1, times.t_wall, None);
            d.hist_all = true;
            return;
        }
        let d = self.devs.get_mut(key).expect("on the board");
        let row = Row { seq: d.next_seq, ..row };
        d.next_seq += 1;
        let items = history_items(key.as_ref().expect("a reactor"), &row);
        if store {
            self.bytes += b;
            d.uncommitted.push((row, b));
        }
        for i in items {
            self.relay(i);
        }
    }

    /// A `records_lost` event (source `datalogger`) for every device that
    /// lost records since its last one; it goes into the next commit.
    pub fn report_lost(&mut self, stamp: Stamp) {
        if self.open.is_none() {
            for d in self.devs.values_mut() {
                d.lost = Lost::default();
            }
            return;
        }
        let keys: Vec<DevKey> = self.devs.iter().filter(|(_, d)| d.lost.count > 0).map(|(k, _)| k.clone()).collect();
        for key in keys {
            let ctx = self.consistent_context(&key);
            let times = self.times(&ctx, stamp);
            let d = self.devs.get_mut(&key).expect("on the board");
            let l = std::mem::take(&mut d.lost);
            let data = RecordsLostData { count: Some(l.count), from: l.from, to: l.to, first_seq: l.first_seq, last_seq: l.last_seq };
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

    /// A commit checkpoint (or a connection's end): if the device's state
    /// names the open experiment, its items are held until a commit after
    /// now is done.
    fn commit_hold(&mut self, key: &DevKey, sync: bool) {
        let ctx = self.consistent_context(key);
        if ctx.experiment.is_none() || ctx.experiment != self.open {
            return;
        }
        let ticket = self.request(sync);
        self.devs.get_mut(key).expect("on the board").hold = Some(ticket);
    }

    fn end(&mut self, key: &DevKey, conn: ConnId) {
        let Some(c) = self.conns.remove(&conn) else { return };
        // What it sent after its last checkpoint goes, events included.
        drop(c.pending);
        self.bytes -= c.events.iter().map(|(_, b)| b).sum::<usize>();
        let d = self.devs.get_mut(key).expect("on the board");
        d.conns.remove(&conn);
        d.state.retain(|_, s| {
            s.waiting.remove(&conn);
            s.value.is_some() || !s.waiting.is_empty()
        });
        let stale = !d.connected();
        if key.is_some() {
            self.commit_hold(key, false);
            if stale {
                self.relay(StreamItem::Connection { device: key.clone().expect("a reactor"), connected: false });
            }
        }
    }

    // ---- the system state ---------------------------------------------------

    fn system_values(&mut self, entries: Vec<Entry>) {
        let mut changed = Vec::new();
        let mut trust = None;
        let sys = self.devs.get_mut(&None).expect("system");
        for e in entries {
            if sys.state.get(&e.key).is_some_and(|s| s.version > e.version && !e.key.starts_with(keys::DATALOGGER)) {
                continue;
            }
            if e.key == "system/time" {
                trust = Some(time_trusted(e.value.as_ref()));
            }
            match &e.value {
                Some(v) => {
                    let meta = e.meta.clone().or_else(|| sys.state.get(&e.key).and_then(|s| s.meta.clone()));
                    sys.state.insert(
                        e.key.clone(),
                        KeyState { value: Some(v.clone()), version: e.version, meta, waiting: BTreeSet::new() },
                    );
                }
                None => {
                    sys.state.remove(&e.key);
                }
            }
            changed.push(e);
        }
        if let Some(t) = trust {
            self.set_trusted(t);
        } else if self.trusted.is_none() && !changed.is_empty() {
            // The first system state says nothing about the clock: it
            // isn't trusted.
            self.trusted = Some(false);
        }
        for item in chibio_cq::batch::values_items(None, changed).unwrap_or_default() {
            self.relay(item);
        }
    }

    /// The clock trust changed. Turning trusted, the tentative rows of this
    /// boot get their wall time from the trusted clock (in memory now, in
    /// the database at the next commit).
    fn set_trusted(&mut self, trusted: bool) {
        let was = self.trusted;
        self.trusted = Some(trusted);
        if trusted && was != Some(true) {
            self.correction = Some((EpochMs(0), 0)); // filled by the caller's stamp
        }
    }

    /// Applies a pending tentative-time correction with `now`.
    pub fn correct_tentative(&mut self, now: Stamp) {
        if self.correction.is_none() {
            return;
        }
        self.correction = Some((now.t_wall, now.t_mono));
        for d in self.devs.values_mut() {
            for (r, _) in &mut d.uncommitted {
                if r.times.t_tentative && r.times.boot_id == self.boot_id {
                    r.times.t_wall = EpochMs(now.t_wall.0 - (now.t_mono - r.times.t_mono) / 1_000_000);
                    r.times.t_tentative = false;
                }
            }
            if let Some(c) = &mut d.commit_stamp {
                if c.t_tentative && c.boot_id == self.boot_id {
                    c.t_wall = EpochMs(now.t_wall.0 - (now.t_mono - c.t_mono) / 1_000_000);
                    c.t_tentative = false;
                }
            }
        }
    }

    /// Sets one of the datalogger's own keys (`datalogger/…`) in the system
    /// state and relays it.
    pub fn set_own(&mut self, key: String, value: Option<PlainValue>) {
        let sys = self.devs.get_mut(&None).expect("system");
        let same = match (&value, sys.state.get(&key)) {
            (None, None) => true,
            (Some(v), Some(s)) => s.value.as_ref() == Some(v),
            _ => false,
        };
        if same {
            return;
        }
        self.own_version += 1;
        let mut e = Entry { key, value, version: self.own_version, meta: None };
        if !sys.state.contains_key(&e.key) {
            e.meta = Some(Meta::new(KeyKind::Status));
        }
        self.system_values(vec![e]);
    }

    /// Updates the `datalogger/device/<id>` keys and the queue alert.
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
        let exp = self.open.clone().map(PlainValue::String);
        self.set_own(format!("{}experiment", keys::DATALOGGER), exp);
        let lc = self.last_commit.map(|t| PlainValue::Int(t.0));
        self.set_own(format!("{}last_commit", keys::DATALOGGER), lc);
    }

    // ---- experiments -----------------------------------------------------------

    /// `open_experiment`: `last` the database's highest `seq` per device.
    /// Every device's state is written whole at its next write.
    pub fn open_experiment(&mut self, folder: &str, last: &BTreeMap<DeviceId, u64>) {
        self.open = Some(folder.to_string());
        let sys = system_device();
        for (device, &seq) in last {
            let key = if *device == sys { None } else { Some(device.clone()) };
            let d = self.devs.entry(key).or_insert_with(|| Dev::new(1));
            if d.next_seq <= seq {
                d.next_seq = seq + 1;
                d.committed_seq = d.committed_seq.max(seq);
            }
        }
        for d in self.devs.values_mut() {
            d.replace_all = true;
            d.written_generation = None;
        }
    }

    pub fn close_experiment(&mut self) {
        self.open = None;
        for d in self.devs.values_mut() {
            d.lost = Lost::default();
        }
    }

    // ---- commits ---------------------------------------------------------------

    /// What a commit writes now: every device's uncommitted rows, and the
    /// consistent state of each device whose state names the open
    /// experiment and may be written.
    pub fn plan(&self) -> Plan {
        let ticket = self.requested;
        let mut writes = Vec::new();
        let mut marks = Vec::new();
        let open = self.open.clone();
        for (key, d) in &self.devs {
            let rows: Vec<Row> = d.uncommitted.iter().map(|(r, _)| r.clone()).collect();
            let top = rows.last().map(|r| r.seq);
            let device = key.clone().unwrap_or_else(system_device);
            let mut w = DeviceWrite { device, replace_all: false, upserts: vec![], deletes: vec![], rows, commit: None };
            let mut dirty = BTreeMap::new();
            let mut generation = None;
            let names = key.is_some() && open.is_some() && d.value(keys::RUN_EXPERIMENT).and_then(as_str) == open.as_deref();
            if names && d.writable && d.has_state {
                let generation_now = d.value(keys::RUN_GENERATION).cloned();
                let replace = d.replace_all || generation_now != d.written_generation;
                w.replace_all = replace;
                if replace {
                    w.upserts = d
                        .state
                        .iter()
                        .filter_map(|(k, s)| s.value.as_ref().map(|v| (k.clone(), v.clone(), s.meta.clone())))
                        .collect();
                } else {
                    for k in d.dirty.keys() {
                        match d.state.get(k) {
                            Some(KeyState { value: Some(v), meta, .. }) => w.upserts.push((k.clone(), v.clone(), meta.clone())),
                            _ => w.deletes.push(k.clone()),
                        }
                    }
                }
                dirty = d.dirty.clone();
                generation = Some(generation_now);
                w.commit = d.commit_stamp.clone();
            }
            if w.rows.is_empty() && w.commit.is_none() {
                continue;
            }
            writes.push(w);
            marks.push((key.clone(), top, dirty, generation));
        }
        let correction = self.correction.filter(|(w, _)| w.0 != 0).map(|(w, m)| (self.boot_id.clone(), w, m));
        Plan { ticket, sync: self.sync_upto > self.done, writes, marks, correction }
    }

    /// The plan is committed (`now`: the monotonic time). Moves the rows to
    /// the window, releases the devices holding behind it (applying their
    /// held items in order) and answers the flushes it completes.
    pub fn committed(&mut self, plan: &Plan, now: Stamp) {
        if plan.correction.is_some() {
            self.correction = None;
        }
        for (key, top, dirty, generation) in &plan.marks {
            let Some(d) = self.devs.get_mut(key) else { continue };
            if let Some(top) = *top {
                let n = d.uncommitted.iter().take_while(|(r, _)| r.seq <= top).count();
                for (r, b) in d.uncommitted.drain(..n) {
                    self.bytes -= b;
                    d.window.push_back((now.t_mono, r));
                }
                d.committed_seq = d.committed_seq.max(top);
            }
            for (k, t) in dirty {
                if d.dirty.get(k) == Some(t) {
                    d.dirty.remove(k);
                }
            }
            if let Some(g) = generation {
                d.written_generation = g.clone();
                d.replace_all = false;
            }
            if let Some(device) = key.clone() {
                let committed_seq = d.committed_seq;
                self.relay(StreamItem::Committed { device, committed_seq });
            }
        }
        // The window: at least its duration.
        let cutoff = now.t_mono - self.window_ns;
        for d in self.devs.values_mut() {
            while d.window.front().is_some_and(|(t, _)| *t < cutoff) {
                d.window.pop_front();
            }
        }
        self.done = self.done.max(plan.ticket);
        self.last_commit = Some(now.t_wall);
        self.commit_error = None;
        self.release();
        self.finish_flushes();
    }

    /// The plan's commit failed. It is never tried again: its events and
    /// history rows are dropped (each device's next commit gets a
    /// `records_lost` event for them, [`report_lost`](Self::report_lost));
    /// the keyed state stays dirty, so the next commit (at the interval, a
    /// commit checkpoint, a connection's end, a flush) writes it whole.
    /// The flushes waiting for it fail, and the devices holding behind it
    /// go on.
    pub fn commit_failed(&mut self, plan: &Plan, error: String) {
        self.commit_error = Some(error.clone());
        for (key, top, _, _) in &plan.marks {
            let Some(top) = *top else { continue };
            let Some(d) = self.devs.get_mut(key) else { continue };
            let n = d.uncommitted.iter().take_while(|(r, _)| r.seq <= top).count();
            for (r, b) in d.uncommitted.drain(..n) {
                self.bytes -= b;
                if matches!(r.body, RowBody::History { .. }) {
                    // The values after the gap need a full row.
                    d.hist_all = true;
                }
                d.lost.add(1, r.times.t_wall, Some(r.seq));
            }
        }
        self.done = self.done.max(plan.ticket);
        // The flushes behind it: those whose commit it was, and those whose
        // markers wait in a device's queue behind it.
        let mut behind: BTreeSet<u64> = BTreeSet::new();
        for d in self.devs.values() {
            if d.hold.is_some_and(|t| t <= self.done) {
                behind.extend(d.held.iter().filter_map(|h| match h.input {
                    Input::Barrier(id) => Some(id),
                    _ => None,
                }));
            }
        }
        let done = self.done;
        let mut keep = Vec::new();
        for mut w in std::mem::take(&mut self.flushes) {
            if (w.markers == 0 && w.ticket <= done) || behind.contains(&w.id) {
                if let Some(f) = w.done.take() {
                    f(Err(error.clone()));
                }
            } else {
                keep.push(w);
            }
        }
        self.flushes = keep;
        self.release();
    }

    /// Applies the held items of the devices whose commit is done, until one
    /// holds again.
    fn release(&mut self) {
        let keys: Vec<DevKey> = self.devs.keys().cloned().collect();
        for key in keys {
            loop {
                let d = self.devs.get_mut(&key).expect("on the board");
                match d.hold {
                    Some(t) if t <= self.done => d.hold = None,
                    Some(_) => break,
                    None => {}
                }
                let Some(h) = d.held.pop_front() else { break };
                self.bytes -= h.bytes;
                self.apply(&key, h.conn, h.input, h.stamp);
            }
        }
    }

    // ---- flush -----------------------------------------------------------------

    /// `flush`, after every connection was read to its current end: a
    /// marker into each holding device's queue, then a commit; `done` is
    /// called when everything read before is committed.
    pub fn flush(&mut self, done: Box<dyn FnOnce(Result<FlushReport, String>) + Send>) {
        let id = self.next_flush;
        self.next_flush += 1;
        let mut markers = 0;
        let mut report = FlushReport::default();
        for (key, d) in &mut self.devs {
            let Some(device) = key else { continue };
            if d.hold.is_some() {
                d.held.push_back(Held { conn: 0, input: Input::Barrier(id), stamp: Stamp { t_wall: EpochMs(0), t_mono: 0 }, bytes: 0 });
                markers += 1;
            }
            if report.devices.len() < MAX_BOARD_DEVICES {
                // `NoState` until the coordinator's checkpoint: before it nothing
                // of the device is written (`plan`).
                report.devices.insert(device.clone(), if d.writable { FlushState::Committed } else { FlushState::NoState });
            } else {
                report.more += 1;
            }
        }
        let ticket = self.request(false);
        self.flushes.push(FlushWaiter { id, markers, ticket, report, done: Some(done) });
    }

    fn finish_flushes(&mut self) {
        let done = self.done;
        let mut keep = Vec::new();
        for mut w in std::mem::take(&mut self.flushes) {
            if w.markers == 0 && w.ticket <= done {
                if let Some(f) = w.done.take() {
                    f(Ok(std::mem::take(&mut w.report)));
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
        // The state snapshot.
        for (key, d) in &self.devs {
            if key.as_ref().is_some_and(|k| !wanted(k)) {
                continue;
            }
            let entries: Vec<Entry> = d
                .state
                .iter()
                .filter_map(|(k, s)| {
                    s.value.as_ref().map(|v| Entry { key: k.clone(), value: Some(v.clone()), version: s.version, meta: s.meta.clone() })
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

    /// The consistent state of `device` (values only).
    pub fn state_of(&self, device: &DevKey) -> BTreeMap<String, PlainValue> {
        self.devs
            .get(device)
            .map(|d| d.state.iter().filter_map(|(k, s)| s.value.clone().map(|v| (k.clone(), v))).collect())
            .unwrap_or_default()
    }

    /// The number of items `device` holds.
    pub fn held_of(&self, device: &DevKey) -> usize {
        self.devs.get(device).map_or(0, |d| d.held.len())
    }

    /// Whether `device` holds behind a commit.
    pub fn holding(&self, device: &DevKey) -> bool {
        self.devs.get(device).is_some_and(|d| d.hold.is_some())
    }
}

fn as_str(v: &PlainValue) -> Option<&str> {
    match v {
        PlainValue::String(s) => Some(s),
        _ => None,
    }
}

fn context_of<'a>(get: impl Fn(&str) -> Option<&'a PlainValue>) -> Context {
    let experiment = get(keys::RUN_EXPERIMENT).and_then(as_str).map(str::to_string);
    let segment = match get(keys::RUN_SEGMENT) {
        Some(PlainValue::Int(i)) => u32::try_from(*i).ok(),
        _ => None,
    };
    let slot = get(keys::RUN_SLOT).and_then(as_str).map(str::to_string);
    let time_base = match get(keys::RUN_TIME_BASE) {
        Some(PlainValue::Map(m)) => {
            let exp = match m.get("exp") {
                Some(PlainValue::Float(f)) => Some(*f),
                Some(PlainValue::Int(i)) => Some(*i as f64),
                _ => None,
            };
            let mono = match m.get("mono_ns") {
                Some(PlainValue::Int(i)) => Some(*i),
                _ => None,
            };
            let boot = m.get("boot_id").and_then(as_str).map(str::to_string);
            match (exp, mono, boot) {
                (Some(e), Some(m), Some(b)) => Some((e, m, b)),
                _ => None,
            }
        }
        _ => None,
    };
    Context { experiment, segment, slot, time_base }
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
fn record_of(r: &Row) -> Record {
    let (source, event, data) = match &r.body {
        RowBody::Event { source, event, data } => (source.clone(), event.clone(), data.clone()),
        RowBody::History { .. } => ("reactor".into(), String::new(), serde_json::Value::Null),
    };
    Record {
        seq: r.seq,
        source,
        event,
        data,
        t_wall: r.times.t_wall,
        t_mono: r.times.t_mono,
        boot_id: r.times.boot_id.clone(),
        t_exp: r.times.t_exp,
        t_tentative: r.times.t_tentative,
        segment: r.times.segment,
        slot: slot_of(&r.times.slot),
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
                seq: r.seq,
                t_wall: r.times.t_wall,
                t_exp: r.times.t_exp,
                t_tentative: r.times.t_tentative,
                segment: r.times.segment,
                slot: slot_of(&r.times.slot),
                var: VarName::new(name).ok()?,
                value: v.clone(),
            }))
        })
        .collect()
}
