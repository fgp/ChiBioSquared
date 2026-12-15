//! The board: the datalogger's memory (docs/proposal-rpc-redesign.md, 6.1).
//! No I/O and no lock of its own: [`Datalogger`](crate::Datalogger) keeps it
//! behind one mutex, which nothing holds while it writes to the database.
//!
//! Per device it holds the records of the open experiment (uncommitted ones,
//! and a window of committed ones), the newest checkpoint, and the newest
//! state; besides, the supervisor's `SystemPublish` and the subscribers.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::Duration;

use chibio_api::control::ReactorStatus;
use chibio_api::data::{Record, RecordsLost, RecordsLostReason};
use chibio_api::ids::DeviceId;
use chibio_api::vars::VarEntry;
use chibio_clock::{EpochMs, MonoTime};
use chibio_store_read::{
    CheckpointData, CommitReport, DataloggerHealth, DeviceHealth, DeviceStart, ListenRequest, RunConfig,
    ScriptStateMap, StatePublish, StreamItem, SystemPublish,
};

use crate::db::sanitize_record;
use crate::items::{Delivery, Item, Subscriber, records_items, state_items};

/// Identifies a subscription ([`Datalogger::unlisten`](crate::Datalogger::unlisten)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SubscriberId(u64);

/// A device's current state, merged from its `StatePublish`es.
#[derive(Clone, Debug, Default)]
struct State {
    version: u64,
    variables: BTreeMap<String, VarEntry>,
    status: Option<ReactorStatus>,
    script_states: BTreeMap<String, ScriptStateMap>,
}

impl State {
    /// Latest value wins; `full` replaces everything.
    fn apply(&mut self, p: &StatePublish) {
        if p.full {
            *self = State::default();
        }
        self.version = p.version;
        for v in &p.variables {
            self.variables.insert(v.meta.name.as_str().to_string(), v.clone());
        }
        if let Some(s) = &p.status {
            self.status = Some(s.clone());
        }
        for (name, s) in &p.script_states {
            self.script_states.insert(name.clone(), s.clone());
        }
    }

    fn snapshot(&self, device: &DeviceId) -> StatePublish {
        StatePublish {
            device: device.clone(),
            version: self.version,
            full: true,
            variables: self.variables.values().cloned().collect(),
            status: self.status.clone(),
            script_states: self.script_states.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        }
    }
}

/// One device.
#[derive(Debug)]
struct Dev {
    // --- records of the open experiment ---
    /// One above the highest `seq` accounted for (received, committed, or
    /// covered by a gap marker).
    next_expected: u64,
    /// Everything up to it is in the database.
    committed_seq: u64,
    /// Records up to it are no longer on the board (only in the database).
    evicted_upto: u64,
    /// Committed records, with the time of their commit, for at least the
    /// window (two commit intervals).
    window: VecDeque<(MonoTime, Record)>,
    uncommitted: Vec<Record>,
    /// The newest checkpoint not committed yet, with its generation (to
    /// tell whether a commit wrote this one or an older one).
    checkpoint: Option<(u64, CheckpointData)>,
    // --- state, independent of the experiment ---
    state: Option<State>,
    connected: bool,
}

impl Dev {
    fn new(db_last_seq: u64) -> Dev {
        Dev {
            next_expected: db_last_seq + 1,
            committed_seq: db_last_seq,
            evicted_upto: db_last_seq,
            window: VecDeque::new(),
            uncommitted: Vec::new(),
            checkpoint: None,
            state: None,
            connected: false,
        }
    }

    /// Forgets the records (a new experiment, or none), keeps the state.
    fn reset_records(&mut self, db_last_seq: u64) {
        let state = self.state.take();
        let connected = self.connected;
        *self = Dev { state, connected, ..Dev::new(db_last_seq) };
    }

    fn last_seq(&self) -> u64 {
        self.next_expected - 1
    }

    fn held(&self) -> impl Iterator<Item = &Record> {
        self.window.iter().map(|(_, r)| r).chain(&self.uncommitted)
    }
}

/// One subscription.
struct Sub {
    id: SubscriberId,
    devices: Option<BTreeSet<DeviceId>>,
    state: bool,
    sink: Box<dyn Subscriber>,
}

impl Sub {
    fn wants(&self, item: &Item) -> bool {
        match item.get() {
            StreamItem::State(_) | StreamItem::System(_) if !self.state => false,
            _ => match (&self.devices, item.device()) {
                (Some(set), Some(d)) => set.contains(d),
                _ => true,
            },
        }
    }
}

/// One device's part of a commit, copied out of the board.
#[derive(Clone, Debug)]
pub(crate) struct PlanItem {
    pub device: DeviceId,
    pub records: Vec<Record>,
    pub checkpoint: Option<(u64, CheckpointData)>,
    pub run_config: Option<RunConfig>,
}

/// Accepts `records` after `*next_expected`: duplicates (at or below what is
/// accounted for) dropped with a log line, bad records replaced by
/// `record_dropped`, every gap preceded by its `records_lost` marker.
/// `seen`: the device sent records before in this incarnation (else a gap is
/// what the datalogger's restart lost).
fn accept(device: &DeviceId, next_expected: &mut u64, seen: bool, records: Vec<Record>) -> Vec<Record> {
    let mut out = Vec::with_capacity(records.len());
    let mut dropped = 0usize;
    let below = *next_expected;
    for mut r in records {
        if r.seq < *next_expected {
            dropped += 1;
            continue;
        }
        sanitize_record(&mut r);
        if r.seq > *next_expected {
            let reason =
                if seen { RecordsLostReason::DataloggerUnreachable } else { RecordsLostReason::DataloggerRestart };
            let gap = RecordsLost { from: *next_expected, to: r.seq - 1, reason };
            tracing::warn!("{device}: records {}..={} were lost ({reason:?}); marking the gap", gap.from, gap.to);
            out.push(gap.marker(&r));
        }
        *next_expected = RecordsLost::covered_by(&r) + 1;
        out.push(r);
    }
    if dropped > 0 {
        tracing::warn!("{device}: dropped {dropped} duplicate records (it has up to seq {})", below - 1);
    }
    out
}

/// See the module docs.
pub(crate) struct Board {
    incarnation: u64,
    /// How long committed records stay ([`Dev::window`]).
    window: Duration,
    experiment: Option<String>,
    devices: BTreeMap<DeviceId, Dev>,
    /// Devices that sent records in this incarnation.
    seen: BTreeSet<DeviceId>,
    system: Option<SystemPublish>,
    /// The supervisor's reactor list (for `Gone`).
    listed: BTreeSet<DeviceId>,
    subs: Vec<Sub>,
    next_sub: u64,
    next_checkpoint_gen: u64,
    /// Experiment folders refused per device, so the log says it once.
    refused: BTreeMap<DeviceId, String>,
    last_commit: Option<EpochMs>,
    /// Consecutive failed commits and the last error.
    commit_failure: Option<(u32, String)>,
}

impl Board {
    pub fn new(incarnation: u64, window: Duration) -> Board {
        Board {
            incarnation,
            window,
            experiment: None,
            devices: BTreeMap::new(),
            seen: BTreeSet::new(),
            system: None,
            listed: BTreeSet::new(),
            subs: Vec::new(),
            next_sub: 0,
            next_checkpoint_gen: 0,
            refused: BTreeMap::new(),
            last_commit: None,
            commit_failure: None,
        }
    }

    fn dev(&mut self, device: &DeviceId) -> &mut Dev {
        self.devices.entry(device.clone()).or_insert_with(|| Dev::new(0))
    }

    // ---- experiments ------------------------------------------------------------

    /// Starts holding records for `folder`; `db_last` is the database's
    /// highest `seq` per device (gaps are counted from there).
    pub fn open_experiment(&mut self, folder: &str, db_last: &BTreeMap<DeviceId, u64>) {
        self.experiment = Some(folder.to_string());
        self.refused.clear();
        for (d, dev) in self.devices.iter_mut() {
            dev.reset_records(db_last.get(d).copied().unwrap_or(0));
        }
        for (d, last) in db_last {
            self.devices.entry(d.clone()).or_insert_with(|| Dev::new(*last));
        }
    }

    /// Stops holding records (after their final commit).
    pub fn close_experiment(&mut self) {
        self.experiment = None;
        for dev in self.devices.values_mut() {
            dev.reset_records(0);
        }
    }

    /// Whether records for `folder` are taken; logs a refusal once per device
    /// and folder.
    fn takes(&mut self, device: &DeviceId, folder: &str) -> bool {
        if self.experiment.as_deref() == Some(folder) {
            return true;
        }
        if self.refused.get(device).map(String::as_str) != Some(folder) {
            tracing::warn!(
                "{device}: dropping records for experiment {folder:?}; the open one is {:?}",
                self.experiment
            );
            self.refused.insert(device.clone(), folder.to_string());
        }
        false
    }

    // ---- input ------------------------------------------------------------------

    /// `append`: takes the records (gaps marked, duplicates dropped) and the
    /// checkpoint, and sends the records to the subscribers.
    pub fn append(&mut self, device: &DeviceId, folder: &str, records: Vec<Record>, checkpoint: Option<CheckpointData>) {
        self.set_connected(device, true);
        if !self.takes(device, folder) {
            return;
        }
        self.insert(device, records);
        if let Some(ck) = checkpoint {
            self.next_checkpoint_gen += 1;
            self.dev(device).checkpoint = Some((self.next_checkpoint_gen, ck));
        }
    }

    /// Accepts records into `uncommitted` and sends them on.
    fn insert(&mut self, device: &DeviceId, records: Vec<Record>) {
        let seen = !self.seen.insert(device.clone());
        let dev = self.dev(device);
        let accepted = accept(device, &mut dev.next_expected, seen, records);
        if accepted.is_empty() {
            return;
        }
        dev.uncommitted.extend(accepted.iter().cloned());
        if !self.subs.is_empty() {
            for item in records_items(device, &accepted) {
                self.emit(item);
            }
        }
    }

    /// `publish`: latest value wins.
    pub fn publish(&mut self, p: StatePublish) {
        self.set_connected(&p.device, true);
        self.dev(&p.device).state.get_or_insert_with(State::default).apply(&p);
        if !self.subs.is_empty() {
            for item in state_items(p) {
                self.emit(item);
            }
        }
    }

    /// `publish_system`: the supervisor's health and list. A device that left
    /// the list is `Gone`: its state is dropped (its records stay until they
    /// are committed).
    pub fn publish_system(&mut self, s: SystemPublish) {
        let listed: BTreeSet<DeviceId> = s.reactors.iter().map(|r| r.device_id.clone()).collect();
        let gone: Vec<DeviceId> = self.listed.difference(&listed).cloned().collect();
        self.listed = listed;
        for d in gone {
            if let Some(dev) = self.devices.get_mut(&d) {
                dev.state = None;
                dev.connected = false;
            }
            self.emit(StreamItem::Gone { device: d });
        }
        self.system = Some(s.clone());
        self.emit(StreamItem::System(Box::new(s)));
    }

    /// The reactor's link came up or dropped (from the transport; also
    /// implied by any `append` or `publish`).
    pub fn set_connected(&mut self, device: &DeviceId, connected: bool) {
        let dev = self.dev(device);
        if dev.connected != connected {
            dev.connected = connected;
            self.emit(StreamItem::Connection { device: device.clone(), connected });
        }
    }

    // ---- commits ----------------------------------------------------------------

    /// What a commit writes now: per device the uncommitted records and the
    /// newest checkpoint, if the records up to it (or their gap marker) are
    /// in the database or in this commit. A checkpoint ahead of the records
    /// waits (the records or their marker come with the next batch).
    pub fn plan(&self) -> Vec<PlanItem> {
        let mut out = Vec::new();
        for (d, dev) in &self.devices {
            let upto = dev.uncommitted.last().map_or(dev.committed_seq, RecordsLost::covered_by);
            let checkpoint = dev.checkpoint.clone().filter(|(_, c)| c.run.last_flushed_seq <= upto);
            if dev.uncommitted.is_empty() && checkpoint.is_none() {
                continue;
            }
            out.push(PlanItem { device: d.clone(), records: dev.uncommitted.clone(), checkpoint, run_config: None });
        }
        out
    }

    /// A forced commit's records, accepted against the board without taking
    /// them (they go on the board only when the commit succeeds, or fails
    /// without a run configuration), and a generation for its checkpoint.
    pub fn plan_forced(&mut self, device: &DeviceId, records: Vec<Record>) -> (Vec<Record>, u64) {
        let seen = self.seen.contains(device);
        let mut next = self.dev(device).next_expected;
        let accepted = accept(device, &mut next, seen, records);
        self.next_checkpoint_gen += 1;
        (accepted, self.next_checkpoint_gen)
    }

    /// After a forced commit: its records go on the board (committed or not)
    /// and are sent on; a checkpoint that failed to commit is kept if it is
    /// the newest.
    pub fn forced_done(&mut self, device: &DeviceId, records: Vec<Record>, failed_checkpoint: Option<(u64, CheckpointData)>) {
        self.insert(device, records);
        if let Some((generation, ck)) = failed_checkpoint {
            let dev = self.dev(device);
            if dev.checkpoint.as_ref().is_none_or(|(g, _)| *g < generation) {
                dev.checkpoint = Some((generation, ck));
            }
        }
    }

    /// A commit of `plan` succeeded: the committed records move to the
    /// window, the subscribers learn the new `committed_seq`, the window is
    /// trimmed.
    pub fn committed(&mut self, plan: &[PlanItem], reports: &[CommitReport], now: MonoTime, wall: EpochMs) {
        for (item, rep) in plan.iter().zip(reports) {
            let dev = self.dev(&item.device);
            dev.committed_seq = dev.committed_seq.max(rep.last_seq);
            let committed_seq = dev.committed_seq;
            let n = dev.uncommitted.partition_point(|r| r.seq <= committed_seq);
            dev.window.extend(dev.uncommitted.drain(..n).map(|r| (now, r)));
            if let (Some((planned, _)), Some((held, _))) = (&item.checkpoint, &dev.checkpoint) {
                if held <= planned {
                    dev.checkpoint = None;
                }
            }
            self.emit(StreamItem::Committed { device: item.device.clone(), committed_seq });
        }
        for dev in self.devices.values_mut() {
            while dev.window.front().is_some_and(|(t, _)| now.saturating_duration_since(*t) > self.window) {
                if let Some((_, r)) = dev.window.pop_front() {
                    dev.evicted_upto = RecordsLost::covered_by(&r);
                }
            }
        }
        self.last_commit = Some(wall);
        self.commit_failure = None;
    }

    /// A commit failed: everything stays for the next one; the health
    /// reports it.
    pub fn commit_failed(&mut self, error: String) {
        let n = self.commit_failure.as_ref().map_or(0, |(n, _)| *n) + 1;
        self.commit_failure = Some((n, error));
    }

    /// The highest `seq` seen for `device` (committed or not).
    pub fn last_seq(&self, device: &DeviceId) -> u64 {
        self.devices.get(device).map_or(0, Dev::last_seq)
    }

    // ---- subscriptions ----------------------------------------------------------

    /// The opening of a subscription: `Start`, the state snapshot if asked
    /// for, and the backlog above `after`.
    pub fn opening(&self, req: &ListenRequest) -> Vec<StreamItem> {
        let wanted = |d: &DeviceId| req.devices.as_ref().is_none_or(|ds| ds.contains(d));
        let mut out = Vec::new();
        let devices = self
            .devices
            .iter()
            .filter(|(d, _)| wanted(d))
            .map(|(d, dev)| {
                let after = req.after.get(d).copied().unwrap_or(0);
                DeviceStart {
                    device: d.clone(),
                    first_seq_held: dev.held().next().map_or(dev.next_expected, |r| r.seq),
                    last_seq: dev.last_seq(),
                    committed_seq: dev.committed_seq,
                    connected: dev.connected,
                    covered: after >= dev.evicted_upto,
                }
            })
            .collect();
        out.push(StreamItem::Start { incarnation: self.incarnation, devices });
        if req.state {
            if let Some(s) = &self.system {
                out.push(StreamItem::System(Box::new(s.clone())));
            }
            for (d, dev) in self.devices.iter().filter(|(d, _)| wanted(d)) {
                if let Some(s) = &dev.state {
                    out.extend(state_items(s.snapshot(d)));
                }
            }
        }
        for (d, dev) in self.devices.iter().filter(|(d, _)| wanted(d)) {
            let after = req.after.get(d).copied().unwrap_or(0);
            let backlog: Vec<Record> = dev.held().filter(|r| r.seq > after).cloned().collect();
            out.extend(records_items(d, &backlog));
        }
        out
    }

    /// Opens a subscription: delivers its opening, then registers it for the
    /// live items. `None` if the subscriber refused part of the opening (it
    /// is dropped; the client listens again from what it got).
    pub fn listen(&mut self, req: &ListenRequest, mut sink: Box<dyn Subscriber>) -> Option<SubscriberId> {
        for item in self.opening(req) {
            let item = Item::new(item);
            let d = sink.deliver(&item);
            if d != Delivery::Sent {
                tracing::info!("a subscriber took only part of its backlog ({d:?}); dropped");
                return None;
            }
        }
        self.next_sub += 1;
        let id = SubscriberId(self.next_sub);
        let devices = req.devices.as_ref().map(|ds| ds.iter().cloned().collect());
        self.subs.push(Sub { id, devices, state: req.state, sink });
        Some(id)
    }

    pub fn unlisten(&mut self, id: SubscriberId) {
        self.subs.retain(|s| s.id != id);
    }

    /// Sends a live item to every subscriber that wants it; drops those that
    /// don't take it.
    fn emit(&mut self, item: StreamItem) {
        if self.subs.is_empty() {
            return;
        }
        let item = Item::new(item);
        self.subs.retain_mut(|s| {
            if !s.wants(&item) {
                return true;
            }
            match s.sink.deliver(&item) {
                Delivery::Sent => true,
                d => {
                    tracing::info!("dropping subscriber {:?}: {d:?}", s.id);
                    false
                }
            }
        });
    }

    /// Shared parts of the health; the caller adds the database's.
    pub fn health(&self) -> DataloggerHealth {
        let mut alerts = Vec::new();
        if let Some((n, e)) = &self.commit_failure {
            alerts.push(format!("writing data failed ({n} attempts): {e}"));
        }
        DataloggerHealth {
            incarnation: self.incarnation,
            experiment: self.experiment.clone(),
            last_commit: self.last_commit,
            alerts,
            devices: self
                .devices
                .iter()
                .map(|(d, dev)| DeviceHealth {
                    device: d.clone(),
                    connected: dev.connected,
                    last_seq: dev.last_seq(),
                    committed_seq: dev.committed_seq,
                    uncommitted: dev.uncommitted.len(),
                })
                .collect(),
            subscribers: self.subs.len(),
        }
    }
}

/// For the tests: the records the board holds for `device`.
#[cfg(test)]
impl Board {
    pub fn held(&self, device: &DeviceId) -> (Vec<u64>, Vec<u64>) {
        self.devices.get(device).map_or_else(Default::default, |d| {
            (d.window.iter().map(|(_, r)| r.seq).collect(), d.uncommitted.iter().map(|r| r.seq).collect())
        })
    }
}
