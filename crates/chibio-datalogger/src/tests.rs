//! In-process tests of the datalogger's core (proposal 5.1–5.3): the
//! senders' connections are ids, the database a temporary one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use chibio_api::ids::DeviceId;
use chibio_api::stream::{
    CheckpointArgs, Entry, EventBatch, EventRecord, KeyKind, ListenRequest, Meta, PlainValue, RecordsLostData,
    StreamItem, ValueBatch, keys,
};
use chibio_clock::{Clock, EpochMs, VirtualClock};

use super::*;
use crate::db::tests::{meta, script_files};
use crate::db::{ManagerDb, TimeBaseRow};

pub(crate) const DEV: &str = "49163623021729157794";
pub(crate) const DEV2: &str = "12296622731729157794";

pub(crate) fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

/// A datalogger on a temporary data root with the experiment open.
pub(crate) struct Rig {
    pub _tmp: tempfile::TempDir,
    pub clock: Arc<VirtualClock>,
    pub ds: Arc<Datalogger>,
    pub folder: String,
}

/// The first `time_base` row of an experiment created now on `clock`.
pub(crate) fn start_row(clock: &VirtualClock) -> TimeBaseRow {
    TimeBaseRow {
        segment: 0,
        exp: 0.0,
        boot: clock.boot_ns() as f64 / 1e9,
        real: Some(clock.wall()),
        boot_id: clock.boot_id(),
    }
}

impl Rig {
    /// The experiment is created 100 s into the boot of a virtual clock.
    pub fn new() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let folder = meta().folder;
        let clock = VirtualClock::new(meta().created);
        clock.advance(std::time::Duration::from_secs(100));
        let cfg = DataloggerConfig::new(tmp.path());
        let p = cfg.db_path(&folder);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        drop(ManagerDb::create(&p, &meta(), &start_row(&clock), &script_files(), &[]).unwrap());
        let ds = Datalogger::new(clock.clone(), cfg);
        ds.open_experiment(&folder).unwrap();
        Rig { _tmp: tmp, clock, ds, folder }
    }

    /// The same data root, a new datalogger (a restart).
    pub fn restart(&mut self) {
        let cfg = self.ds.config().clone();
        self.ds = Datalogger::new(self.clock.clone(), cfg);
        self.ds.open_experiment(&self.folder).unwrap();
    }

    /// The manager's handle of the experiment.
    pub fn manager_db(&self) -> ManagerDb {
        ManagerDb::open(&self.ds.config().db_path(&self.folder)).unwrap()
    }

    /// The stored time base.
    pub fn time_base(&self) -> Vec<TimeBaseRow> {
        self.reader().time_base().unwrap().rows
    }

    /// The supervisor's `system/time` (as `hello` + `value` on conn 99).
    pub fn system_time(&self, version: u64, trusted: bool) {
        system_time(&self.ds, version, trusted);
    }
}

/// The supervisor's `system/time` to `ds` (as `hello` + `value` on conn 99).
pub(crate) fn system_time(ds: &Datalogger, version: u64, trusted: bool) {
    let (_, so) = ds.hello(99, "supervisor/time", 5);
    if so {
        ds.start_over(99);
    }
    let t: BTreeMap<String, PlainValue> = [("trusted".to_string(), PlainValue::Bool(trusted))].into();
    ds.value(99, ValueBatch { entries: vec![Entry::set("system/time", PlainValue::Map(t)).at(version)] });
}

impl Rig {

    pub fn reader(&self) -> chibio_store_read::DbReader {
        chibio_store_read::DbReader::open(&self.ds.config().db_path(&self.folder)).unwrap()
    }

    pub fn stored(&self, device: &str) -> BTreeMap<String, PlainValue> {
        self.reader().state(&dev(device)).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    }

    /// The history values of `device`: (seq, var, value).
    pub fn history(&self, device: &str) -> Vec<(u64, String, Option<f64>)> {
        self.history_in(&self.folder, device)
    }

    /// The same in experiment `folder`.
    pub fn history_in(&self, folder: &str, device: &str) -> Vec<(u64, String, Option<f64>)> {
        let r = chibio_store_read::DbReader::open(&self.ds.config().db_path(folder)).unwrap();
        let mut st = r
            .connection()
            .prepare(
                "SELECT sv.seq, v.name, sv.value FROM sample_values sv JOIN variables v ON v.var = sv.var
                 JOIN devices d ON d.dev = sv.dev WHERE d.device_id = ?1 ORDER BY sv.seq, v.name",
            )
            .unwrap();
        st.query_map([device], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get::<_, Option<f64>>(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap()
    }

    /// The events of `device`: (seq, event).
    pub fn events(&self, device: &str) -> Vec<(u64, String)> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare(
                "SELECT r.seq, r.event FROM records r JOIN devices d ON d.dev = r.dev
                 WHERE d.device_id = ?1 AND r.kind = 1 ORDER BY r.seq",
            )
            .unwrap();
        st.query_map([device], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))).unwrap().collect::<std::result::Result<_, _>>().unwrap()
    }
}

/// A sender: connection `conn` of `device`'s thread `thread`.
pub(crate) struct Tx<'a> {
    pub ds: &'a Datalogger,
    pub conn: ConnId,
}

pub(crate) fn connect<'a>(ds: &'a Datalogger, conn: ConnId, device: &str, thread: &str, instance: u64) -> Tx<'a> {
    let (old, start_over) = ds.hello(conn, &format!("reactor-{device}/{thread}"), instance);
    for c in old {
        ds.closed(c);
    }
    if start_over {
        ds.start_over(conn);
    }
    Tx { ds, conn }
}

pub(crate) fn rec_meta() -> Meta {
    let mut m = Meta::new(KeyKind::Output { persist: true });
    m.record = true;
    m
}

impl Tx<'_> {
    pub fn set(&self, version: u64, key: &str, value: impl Into<PlainValue>) -> &Self {
        let mut e = Entry::set(key, value).at(version);
        if key.starts_with(keys::VAR) {
            e.meta = Some(rec_meta());
        }
        self.ds.value(self.conn, ValueBatch { entries: vec![e] });
        self
    }

    pub fn plain(&self, version: u64, key: &str, value: impl Into<PlainValue>) -> &Self {
        let mut e = Entry::set(key, value).at(version);
        e.meta = Some(Meta::new(KeyKind::Output { persist: true }));
        self.ds.value(self.conn, ValueBatch { entries: vec![e] });
        self
    }

    pub fn remove(&self, version: u64, key: &str) -> &Self {
        self.ds.value(self.conn, ValueBatch { entries: vec![Entry::remove(key).at(version)] });
        self
    }

    pub fn event(&self, name: &str) -> &Self {
        let r = EventRecord::immediate("test", name, serde_json::json!({}));
        self.ds.event(self.conn, EventBatch { records: vec![r] });
        self
    }

    pub fn checkpoint(&self) -> &Self {
        assert!(self.ds.checkpoint(self.conn, CheckpointArgs::default()).is_empty());
        self
    }

    /// A commit checkpoint, with the other connections "read" at once.
    pub fn commit(&self, sync: bool) -> &Self {
        let others = self.ds.checkpoint(self.conn, CheckpointArgs { commit: true, sync });
        if !others.is_empty() {
            self.ds.finish_checkpoint(self.conn);
        }
        self
    }

    /// Joins `folder` with `generation`.
    pub fn join(&self, v: u64, folder: &str, generation: i64) -> &Self {
        self.set(v, keys::RUN_EXPERIMENT, folder.to_string()).set(v + 1, keys::RUN_GENERATION, generation)
    }
}

/// A subscriber collecting what it gets.
#[derive(Clone, Default)]
pub(crate) struct Collect(pub Arc<Mutex<Vec<StreamItem>>>);

impl Subscriber for Collect {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery {
        self.0.lock().unwrap().push(item.get().clone());
        Delivery::Sent
    }
}

impl Collect {
    pub fn take(&self) -> Vec<StreamItem> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn listen(ds: &Datalogger) -> Collect {
    let c = Collect::default();
    ds.listen(&ListenRequest::default(), Box::new(c.clone())).unwrap();
    c
}

fn values_of(items: &[StreamItem]) -> Vec<(String, Option<PlainValue>)> {
    items
        .iter()
        .flat_map(|i| match i {
            StreamItem::Values { device: Some(_), entries } => entries.iter().map(|e| (e.key.clone(), e.value.clone())).collect(),
            _ => Vec::new(),
        })
        .collect()
}

#[test]
fn a_commit_checkpoint_commits_exactly_its_state_and_holds_what_follows() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 7).set(3, "var/a.x", 1i64).commit(true);
    assert!(rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))));
    assert!(rig.ds.inspect(|b| b.plan().sync), "a sync commit checkpoint runs with synchronous=FULL");
    let sub = listen(&rig.ds);
    sub.take();
    c.set(4, "var/a.x", 2i64).event("later").checkpoint();
    assert_eq!(rig.ds.inspect(|b| b.held_of(&Some(dev(DEV)))), 3);
    assert!(values_of(&sub.take()).is_empty(), "held items are not relayed");
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(1), "the commit holds exactly the checkpoint's state");
    let after = sub.take();
    let first_committed = after.iter().position(|i| matches!(i, StreamItem::Committed { .. })).unwrap();
    let first_value = after.iter().position(|i| matches!(i, StreamItem::Values { .. })).unwrap();
    assert!(first_committed < first_value, "the later items come after the commit: {after:?}");
    assert_eq!(values_of(&after), vec![("var/a.x".into(), Some(PlainValue::Int(2)))]);
    assert!(!rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))));
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(2));
    assert_eq!(rig.events(DEV).len(), 1);
}

#[test]
fn a_commit_checkpoint_naming_no_open_experiment_holds_nothing() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.set(1, "var/a.x", 1i64).commit(true);
    assert!(!rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))));
    c.join(2, "another", 1).commit(false);
    assert!(!rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))));
    // An idle reactor's state and events are relayed, never written or held.
    let sub = listen(&rig.ds);
    c.event("idle").set(5, "var/a.x", 2i64).checkpoint();
    let items = sub.take();
    assert!(items.iter().any(|i| matches!(i, StreamItem::Events { records, .. } if records[0].event == "idle")));
    rig.ds.commit_now().unwrap();
    assert!(rig.stored(DEV).is_empty());
    assert!(rig.events(DEV).is_empty());
}

#[test]
fn the_higher_version_wins_whatever_the_order_also_a_removal() {
    let rig = Rig::new();
    let a = connect(&rig.ds, 10, DEV, "coordinator", 1);
    let b = connect(&rig.ds, 11, DEV, "s1", 1);
    a.set(5, "var/a.k", 5i64).checkpoint();
    b.set(3, "var/a.k", 3i64).checkpoint();
    assert_eq!(rig.ds.inspect(|x| x.state_of(&Some(dev(DEV))))["var/a.k"], PlainValue::Int(5));
    // A removal (6) against an older value (4) arriving after it.
    a.remove(6, "var/a.k").checkpoint();
    b.set(4, "var/a.k", 4i64).checkpoint();
    assert!(!rig.ds.inspect(|x| x.state_of(&Some(dev(DEV)))).contains_key("var/a.k"));
}

#[test]
fn the_consistent_state_combines_the_connections_checkpoints() {
    let rig = Rig::new();
    let a = connect(&rig.ds, 10, DEV, "coordinator", 1);
    let b = connect(&rig.ds, 11, DEV, "s1", 1);
    a.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    b.set(4, "var/b.y", 2i64);
    assert!(!rig.ds.inspect(|x| x.state_of(&Some(dev(DEV)))).contains_key("var/b.y"), "pending until its checkpoint");
    b.checkpoint();
    let s = rig.ds.inspect(|x| x.state_of(&Some(dev(DEV))));
    assert_eq!((s["var/a.x"].clone(), s["var/b.y"].clone()), (PlainValue::Int(1), PlainValue::Int(2)));
    // A commit checkpoint on `a` asks for `b` to be read first.
    b.set(5, "var/b.y", 3i64).checkpoint();
    assert_eq!(rig.ds.checkpoint(10, CheckpointArgs { commit: true, sync: false }), vec![11]);
    // What `b` sent before (read now) goes in; then the commit checkpoint.
    b.set(6, "var/b.y", 4i64).checkpoint();
    rig.ds.finish_checkpoint(10);
    b.set(7, "var/b.y", 5i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/b.y"], PlainValue::Int(4));
}

#[test]
fn flush_waits_for_a_holding_device() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).commit(false);
    c.set(4, "var/a.x", 2i64).checkpoint();
    let (tx, rx) = std::sync::mpsc::channel();
    rig.ds.flush(Box::new(move |r| tx.send(r).unwrap()));
    assert!(rx.try_recv().is_err());
    rig.ds.commit_now().unwrap();
    // The marker came out behind the held items; one more commit for them.
    assert!(rx.try_recv().is_err());
    rig.ds.commit_now().unwrap();
    rx.try_recv().unwrap().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(2));
    // A device without a checkpoint: no state.
    connect(&rig.ds, 20, DEV2, "coordinator", 1);
    let rx = {
        let (tx, rx) = std::sync::mpsc::channel();
        rig.ds.flush(Box::new(move |r| tx.send(r).unwrap()));
        rx
    };
    rig.ds.commit_now().unwrap();
    rx.try_recv().unwrap().unwrap();
}

#[test]
fn the_end_of_a_connection_commits_its_events_and_last_checkpoint() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    // Killed between a checkpoint and later updates.
    c.set(4, "var/a.x", 2i64).event("after");
    rig.ds.closed(10);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(1), "the update after the last checkpoint is dropped");
    assert_eq!(rig.events(DEV).iter().map(|e| e.1.as_str()).collect::<Vec<_>>(), vec!["after"]);
    // Reconnecting (a new instance) doesn't discard what was stored.
    let c = connect(&rig.ds, 12, DEV, "coordinator", 2);
    c.set(1, "var/b.y", 1i64);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(1));
    assert!(rig.ds.inspect(|b| b.state_of(&Some(dev(DEV)))).is_empty(), "the new instance starts over");
}

#[test]
fn a_new_generation_replaces_the_rows_and_removed_keys_go() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).plain(4, "run/timer/s/tick", 10i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert!(rig.stored(DEV).contains_key("run/timer/s/tick"));
    // The timer fired: its key is removed.
    c.remove(5, "run/timer/s/tick").checkpoint();
    assert!(!rig.ds.inspect(|b| b.state_of(&Some(dev(DEV)))).contains_key("run/timer/s/tick"));
    rig.ds.commit_now().unwrap();
    assert!(!rig.stored(DEV).contains_key("run/timer/s/tick"));
    // A later join without `var/a.x` in its keys.
    let c = connect(&rig.ds, 11, DEV, "coordinator", 2);
    c.join(1, &rig.folder, 2).set(3, "var/b.y", 1i64).checkpoint();
    // The old connection's end held the device behind its commit: one
    // commit for it, one for the new state.
    rig.ds.commit_now().unwrap();
    rig.ds.commit_now().unwrap();
    let s = rig.stored(DEV);
    assert!(!s.contains_key("var/a.x") && s.contains_key("var/b.y"), "{s:?}");
}

#[test]
fn nothing_is_written_before_the_coordinators_first_checkpoint() {
    let rig = Rig::new();
    let s1 = connect(&rig.ds, 11, DEV, "s1", 1);
    s1.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert!(rig.stored(DEV).is_empty(), "a partial set is never stored");
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.set(4, "var/b.y", 2i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV).len(), 4);
}

#[test]
fn history_rows_follow_the_record_rules() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).set(4, "var/a.y", 1.5).plain(5, "var/a.n", 3i64);
    c.set(6, "var/a.m", PlainValue::Array(vec![PlainValue::Int(1)])).checkpoint();
    // A checkpoint changing nothing recorded: no row, no number.
    c.plain(7, "var/a.n", 4i64).checkpoint();
    c.set(8, "var/a.x", 2i64).checkpoint();
    c.set(9, "var/a.x", 2i64).checkpoint(); // the same value: no row
    c.remove(10, "var/a.y").checkpoint();
    rig.ds.commit_now().unwrap();
    let h = rig.history(DEV);
    let seqs: Vec<u64> = h.iter().map(|x| x.0).collect();
    assert_eq!(
        h.iter().map(|(_, n, v)| (n.as_str(), *v)).collect::<Vec<_>>(),
        vec![("a.x", Some(1.0)), ("a.y", Some(1.5)), ("a.x", Some(2.0)), ("a.y", None)],
        "non-scalar and non-record variables get no rows: {h:?}"
    );
    assert_eq!(seqs, vec![1, 1, 2, 3], "numbered without gaps");
    // Filling forward in the reader: a.x has a value in every bucket.
    let range = chibio_store_read::history_range(
        &rig.ds.config().db_path(&rig.folder),
        &dev(DEV),
        &["a.x".into()],
        -1.0,
        1.0e6,
        10,
    );
    // The rows have the experiment's time (0: created just now) and its
    // real time.
    let range = range.unwrap();
    let p = &range.series[0].points;
    assert!(!p.is_empty());
    assert!(p.iter().all(|p| p.t_real == Some(EpochMs(meta().created.0 + 100_000 + (p.t_exp * 1000.0).round() as i64))), "{p:?}");
}

/// Items of a device in the open experiment get the experiment time of
/// this boot's row: boot time plus its offset. An idle device's get none.
#[test]
fn times_are_the_experiment_time_of_this_boots_row() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    rig.clock.advance(std::time::Duration::from_millis(2500));
    let idle = connect(&rig.ds, 11, DEV2, "coordinator", 1);
    idle.event("idle");
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1);
    c.event("e1").set(3, "var/a.x", 1i64).checkpoint();
    let items = sub.take();
    let recs: Vec<(String, Option<f64>)> = items
        .iter()
        .filter_map(|i| match i {
            StreamItem::Events { records, .. } => Some((records[0].event.clone(), records[0].t_exp)),
            _ => None,
        })
        .collect();
    assert_eq!(recs, vec![("idle".to_string(), None), ("e1".to_string(), Some(2.5))]);
    assert!(items.iter().any(|i| matches!(i, StreamItem::History(h) if h.t_exp == Some(2.5) && h.t_real.is_none())));
    assert!(items.iter().any(|i| matches!(i, StreamItem::Checkpoint(ck) if ck.t_exp == Some(2.5))));
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.reader().state_commit(&dev(DEV)).unwrap().unwrap().t_exp, Some(2.5));
}

/// A new boot (a reboot of the virtual clock): until the manager writes
/// its row nothing has experiment time; after a repeated `open_experiment`
/// (the manager's, after it wrote the row) items continue from the highest
/// stored time, and the old row stays as it is.
#[test]
fn a_new_boot_continues_from_its_row() {
    let mut rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    rig.clock.advance(std::time::Duration::from_secs(10));
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    rig.clock.reboot();
    rig.clock.advance(std::time::Duration::from_secs(30));
    rig.restart();
    let (row, new) = rig.manager_db().boot_row(&rig.clock.boot_id()).unwrap();
    assert!(new);
    assert_eq!((row.segment, row.exp, row.boot, row.real), (1, 10.0, 0.0, None));
    rig.ds.open_experiment(&rig.folder).unwrap();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 2);
    c.join(1, &rig.folder, 2).set(3, "var/a.x", 2i64).checkpoint();
    rig.ds.commit_now().unwrap();
    let t: Vec<f64> = rig
        .reader()
        .connection()
        .prepare("SELECT t_exp FROM records WHERE kind = 0 ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert_eq!(t, vec![10.0, 40.0], "10 s in the first boot, then 30 s into the second");
    let tb = rig.time_base();
    assert_eq!(tb[0], start_row_at(&rig, 100.0), "the first row is untouched");
    assert_eq!(tb[1].real, None, "nobody anchored it: the clock isn't trusted");
}

/// The first row as `Rig::new` wrote it (created at `boot` s).
fn start_row_at(rig: &Rig, boot: f64) -> TimeBaseRow {
    let tb = rig.time_base();
    TimeBaseRow { segment: 0, exp: 0.0, boot, real: Some(meta().created.plus(std::time::Duration::from_secs(100))), boot_id: tb[0].boot_id.clone() }
}

/// Anchoring: a floating row of this boot gets its real time when the
/// clock turns trusted, back-projected to the row's instant; again when
/// the clock is set while trusted (the last anchor wins); not while it is
/// untrusted, and never an old boot's row.
#[test]
fn the_current_row_is_anchored_on_trust_and_on_a_clock_setting() {
    let mut rig = Rig::new();
    rig.clock.reboot();
    rig.clock.advance(std::time::Duration::from_secs(20));
    rig.restart();
    rig.manager_db().boot_row(&rig.clock.boot_id()).unwrap();
    rig.ds.open_experiment(&rig.folder).unwrap();
    let old = rig.time_base()[0].clone();
    // Not trusted: a clock setting changes nothing.
    rig.system_time(1, false);
    rig.clock.set_system_time(EpochMs(1_900_000_000_000)).unwrap();
    rig.ds.clock_was_set();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, None);
    // Trusted: anchored at the row's instant, 20 s of boot time ago.
    rig.clock.advance(std::time::Duration::from_secs(5));
    rig.system_time(2, true);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_000_000 - 20_000)), "back-projected: the setting was 20 s into the boot");
    // The clock is set while trusted (an NTP step, a user's setting): again.
    rig.clock.advance(std::time::Duration::from_secs(5));
    rig.clock.set_system_time(EpochMs(1_900_000_100_000)).unwrap();
    rig.ds.clock_was_set();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_100_000 - 30_000)), "the last anchor wins");
    assert_eq!(rig.time_base()[0], old, "an old boot's row is never touched");
    // A datalogger restart while trusted with the row anchored: nothing new.
    rig.restart();
    rig.system_time(3, true);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_070_000)));
}

/// A row the manager writes while the clock is trusted already is anchored
/// as soon as the datalogger reads it.
#[test]
fn a_new_row_under_a_trusted_clock_is_anchored_at_once() {
    let mut rig = Rig::new();
    rig.clock.reboot();
    rig.clock.advance(std::time::Duration::from_secs(7));
    rig.restart();
    rig.system_time(1, true);
    rig.ds.commit_now().unwrap();
    rig.manager_db().boot_row(&rig.clock.boot_id()).unwrap();
    rig.ds.open_experiment(&rig.folder).unwrap();
    rig.ds.commit_now().unwrap();
    let wall = rig.clock.wall();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(wall.0 - 7_000)));
}

/// The device check of anchoring: a real datalogger on the system clock
/// with its clock watch (`timerfd`, `TFD_TIMER_CANCEL_ON_SET`), an
/// experiment created now, the clock trusted. The system clock is set 5 s
/// forward with `date -s`, then back; each time the current boot's row of
/// the time base must get a new real time, projected back to its instant:
/// `real = wall_now - (boot_now - row.boot)`.
///
/// Sets the system clock and stops systemd-timesyncd meanwhile (root): on
/// the device only, `--ignored` (docs/FAULT-TEST-PLAN.md has no entry; the
/// coordinator's device agent runs it). At the end, also on a failure,
/// timesyncd is started again and NTP switched on; `timedatectl` then
/// reports whether the clock is synchronised again.
#[test]
#[ignore = "sets the system clock and stops timesyncd (root): run on the device"]
fn a_setting_of_the_system_clock_re_anchors_the_current_row() {
    use std::process::Command;
    use std::time::Duration;
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = Command::new("systemctl").args(["start", "systemd-timesyncd"]).status();
            let _ = Command::new("timedatectl").args(["set-ntp", "true"]).status();
            // (timesyncd needs a moment for its first sync.)
            for _ in 0..30 {
                let synced = Command::new("timedatectl")
                    .args(["show", "-p", "NTPSynchronized", "--value"])
                    .output()
                    .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes");
                if synced {
                    eprintln!("NTP synchronised again");
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            eprintln!("WARNING: NTP not synchronised 30 s after the test: check `timedatectl`");
        }
    }
    let _restore = Restore;
    assert!(Command::new("systemctl").args(["stop", "systemd-timesyncd"]).status().unwrap().success(), "stopping timesyncd");
    let tmp = tempfile::tempdir().unwrap();
    let clock = chibio_clock::SystemClock::shared();
    let cfg = DataloggerConfig::new(tmp.path());
    let folder = meta().folder;
    let p = cfg.db_path(&folder);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let start = TimeBaseRow {
        segment: 0,
        exp: 0.0,
        boot: clock.boot_ns() as f64 / 1e9,
        real: Some(clock.wall()),
        boot_id: clock.boot_id(),
    };
    drop(ManagerDb::create(&p, &meta(), &start, &script_files(), &[]).unwrap());
    let ds = Datalogger::new(clock.clone(), cfg);
    ds.open_experiment(&folder).unwrap();
    ds.spawn_clock_watch().expect("the clock watch");
    system_time(&ds, 1, true);
    ds.commit_now().unwrap();
    let row = || chibio_store_read::DbReader::open(&p).unwrap().time_base().unwrap().rows[0].clone();
    let mut prev = row().real.unwrap();
    eprintln!("row 0: boot {:.3} s, real {}", start.boot, prev.0);
    for (step, delta_ms) in [("5 seconds", 5000i64), ("5 seconds ago", -5000)] {
        let ok = Command::new("date").args(["-s", step]).status().unwrap().success();
        assert!(ok, "date -s {step:?}");
        let mut got = None;
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(100));
            ds.commit_now().unwrap();
            let real = row().real.unwrap();
            if real != prev {
                got = Some(real);
                break;
            }
        }
        let real = got.unwrap_or_else(|| panic!("the row's real time was not rewritten after date -s {step:?}"));
        let want = clock.wall().0 - ((clock.boot_ns() as f64 / 1e9 - start.boot) * 1000.0).round() as i64;
        eprintln!("date -s {step:?}: real {} (was {}, {:+} ms), back-projected now {want}", real.0, prev.0, real.0 - prev.0);
        assert!((real.0 - want).abs() < 300, "back-projected from boot time: {} vs {want}", real.0);
        assert!((real.0 - prev.0 - delta_ms).abs() < 1000, "moved with the clock: {:+} ms", real.0 - prev.0);
        prev = real;
    }
}

#[test]
fn numbers_continue_after_a_restart_and_an_unclean_stop_is_marked() {
    let mut rig = Rig::new();
    {
        let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
        rig.clock.advance(std::time::Duration::from_secs(100));
        c.join(1, &rig.folder, 1).event("a").event("b").checkpoint();
        rig.ds.commit_now().unwrap();
    }
    // Killed: no clean-stop mark.
    rig.restart();
    rig.ds.commit_now().unwrap();
    let ev = rig.events(DEV);
    assert_eq!(ev, vec![(1, "a".into()), (2, "b".into()), (3, RECORDS_LOST.into())]);
    // The marker carries the experiment time of the newest record before it.
    let t: Vec<Option<f64>> = rig
        .reader()
        .connection()
        .prepare("SELECT r.t_exp FROM records r JOIN devices d ON d.dev = r.dev WHERE d.device_id = ?1 ORDER BY r.seq")
        .unwrap()
        .query_map([DEV], |r| r.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert!(t[1].is_some() && t[2] == t[1], "{t:?}");
    {
        let c = connect(&rig.ds, 10, DEV, "coordinator", 2);
        c.join(1, &rig.folder, 1).event("c").checkpoint();
    }
    rig.ds.closed(10);
    rig.ds.begin_stop();
    rig.ds.finish_stop(true).unwrap();
    rig.restart();
    rig.ds.commit_now().unwrap();
    let ev = rig.events(DEV);
    assert_eq!(ev.last().unwrap(), &(4, "c".to_string()), "a clean stop marks nothing: {ev:?}");
}

#[test]
fn every_stream_starts_with_reset_and_the_full_state() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    for _ in 0..2 {
        let items = rig.ds.snapshot(&ListenRequest::default());
        assert_eq!(items[0], StreamItem::Reset);
        assert!(matches!(items[1], StreamItem::Start { .. }));
        assert!(matches!(&items[2], StreamItem::DeviceStart(d) if d.device == dev(DEV) && d.connected));
        assert!(values_of(&items).contains(&("var/a.x".into(), Some(PlainValue::Int(1)))));
        assert!(items.iter().any(|i| matches!(i, StreamItem::Checkpoint(_))));
    }
}

#[test]
fn a_thread_reconnecting_has_its_old_connection_read_first_a_new_instance_starts_over() {
    let rig = Rig::new();
    connect(&rig.ds, 10, DEV, "coordinator", 1).join(1, &rig.folder, 1).checkpoint();
    connect(&rig.ds, 11, DEV, "s1", 1).set(3, "var/a.x", 1i64).checkpoint();
    // The same thread again, same instance: only its old connection.
    assert_eq!(rig.ds.hello(12, &format!("reactor-{DEV}/s1"), 1), (vec![11], false));
    // A restarted reactor: all old connections, then the start-over.
    let (old, so) = rig.ds.hello(13, &format!("reactor-{DEV}/coordinator"), 2);
    assert_eq!((old, so), (vec![10, 11, 12], true));
}

/// Another writer holds the database: commits fail (after the busy
/// timeout) until it is dropped.
struct Blocker(rusqlite::Connection);

impl Blocker {
    fn new(rig: &Rig) -> Blocker {
        let c = rusqlite::Connection::open(rig.ds.config().db_path(&rig.folder)).unwrap();
        c.busy_timeout(std::time::Duration::from_millis(1)).unwrap();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        Blocker(c)
    }
}

impl Drop for Blocker {
    fn drop(&mut self) {
        let _ = self.0.execute_batch("ROLLBACK");
    }
}

impl Rig {
    /// The `data` of `device`'s `records_lost` events.
    fn lost(&self, device: &str) -> Vec<RecordsLostData> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare(
                "SELECT r.data FROM records r JOIN devices d ON d.dev = r.dev
                 WHERE d.device_id = ?1 AND r.event = 'records_lost' ORDER BY r.seq",
            )
            .unwrap();
        st.query_map([device], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|t| serde_json::from_str(&t.unwrap()).unwrap())
            .collect()
    }

    /// The `seq`s of every stored row of `device`.
    fn seqs(&self, device: &str) -> Vec<u64> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare("SELECT r.seq FROM records r JOIN devices d ON d.dev = r.dev WHERE d.device_id = ?1 ORDER BY r.seq")
            .unwrap();
        st.query_map([device], |r| r.get::<_, i64>(0)).unwrap().map(|x| x.unwrap() as u64).collect()
    }
}

#[test]
fn a_failed_commit_is_not_retried_its_rows_are_lost_and_marked() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    let stored_before = rig.seqs(DEV);
    // An event and a history row, then a commit checkpoint, later items
    // held behind it, and a flush whose marker waits behind them.
    c.event("e1").set(4, "var/a.x", 2i64).commit(false);
    c.set(5, "var/a.x", 3i64).checkpoint();
    assert!(rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))));
    let (tx, rx) = std::sync::mpsc::channel();
    rig.ds.flush(Box::new(move |r| tx.send(r).unwrap()));
    {
        let _b = Blocker::new(&rig);
        assert!(rig.ds.commit_now().is_err());
        // Never tried again; the flush behind it fails; the device goes on.
        assert!(!rig.ds.inspect(|b| b.commit_wanted()), "a failed commit is not retried");
        assert!(rx.try_recv().unwrap().is_err(), "the flush behind the failed commit fails");
        assert!(!rig.ds.inspect(|b| b.holding(&Some(dev(DEV)))), "the hold is released");
        assert_eq!(rig.ds.inspect(|b| b.state_of(&Some(dev(DEV))))["var/a.x"], PlainValue::Int(3));
        assert!(!rig.ds.health().healthy);
    }
    // The next trigger commits the state (still dirty), with a
    // records_lost event for the dropped rows.
    rig.ds.commit_now().unwrap();
    assert!(rig.ds.health().healthy);
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(3));
    assert!(!rig.events(DEV).iter().any(|e| e.1 == "e1"), "the failed commit's event is gone");
    let lost = rig.lost(DEV);
    assert_eq!(lost.len(), 1, "{lost:?}");
    let l = lost[0];
    assert_eq!(l.count, Some(2), "the event and the history row: {l:?}");
    let (first, last) = (l.first_seq.unwrap(), l.last_seq.unwrap());
    assert_eq!(first, stored_before.last().unwrap() + 1);
    assert_eq!(last, first + 1);
    let seqs = rig.seqs(DEV);
    assert!(seqs.iter().all(|s| *s < first || *s > last), "the gap is explained: {seqs:?} {l:?}");
    // After the gap the history starts with a full row.
    assert_eq!(rig.history(DEV).last().map(|h| (h.1.clone(), h.2)), Some(("a.x".into(), Some(3.0))));
}

#[test]
fn a_full_queue_drops_and_counts_and_never_stops_reading() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).checkpoint();
    let big = "x".repeat(1000);
    let mut n = 0;
    while !rig.ds.full() {
        let r = EventRecord::immediate("t", "e", serde_json::json!({ "x": big }));
        rig.ds.event(10, EventBatch { records: vec![r] });
        n += 1;
        assert!(n < 100_000);
    }
    assert!(!rig.ds.health().healthy);
    // Beyond the bound: events are dropped (counted), keyed values still
    // taken, held values replace each other.
    for _ in 0..10 {
        c.event("dropped");
    }
    c.set(4, "var/a.x", 1i64).commit(false);
    for i in 0..1000u64 {
        c.set(10 + i, "var/a.x", i as i64).checkpoint();
    }
    assert!(rig.ds.inspect(|b| b.held_of(&Some(dev(DEV)))) <= 3, "held values replace each other");
    rig.ds.commit_now().unwrap();
    assert!(!rig.ds.full());
    assert_eq!(rig.ds.inspect(|b| b.state_of(&Some(dev(DEV))))["var/a.x"], PlainValue::Int(999));
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(999));
    let ev = rig.events(DEV);
    assert_eq!(ev.iter().filter(|e| e.1 == "e").count(), n);
    assert!(!ev.iter().any(|e| e.1 == "dropped"));
    let lost = rig.lost(DEV);
    assert_eq!(lost.len(), 1, "{lost:?}");
    // The ten events, and the history rows of the held checkpoints that
    // found the queue full.
    assert!(lost[0].count.unwrap() >= 10 && lost[0].first_seq.is_none(), "{lost:?}");
}

#[test]
fn transactional_events_wait_for_their_connections_checkpoint() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let s = connect(&rig.ds, 11, DEV, "script/a-1", 1);
    let tx = |name: &str| {
        rig.ds.event(11, EventBatch { records: vec![EventRecord::transactional("a", name, serde_json::json!({}))] });
    };
    // Read before the run keys: it waits, and is stored with the state of
    // its checkpoint, which names the experiment.
    tx("t1");
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).checkpoint();
    let events_in = |items: &[StreamItem]| -> Vec<String> {
        items
            .iter()
            .flat_map(|i| match i {
                StreamItem::Events { records, .. } => records.iter().map(|r| r.event.clone()).collect(),
                _ => Vec::new(),
            })
            .collect()
    };
    assert!(events_in(&sub.take()).is_empty(), "not relayed before its checkpoint");
    s.set(3, "var/a.x", 1i64).checkpoint();
    assert_eq!(events_in(&sub.take()), vec!["t1".to_string()]);
    // Read before an immediate event, numbered after it: it gets its
    // checkpoint's time, so times grow with seq.
    tx("t3");
    std::thread::sleep(std::time::Duration::from_millis(5));
    c.event("mid");
    std::thread::sleep(std::time::Duration::from_millis(5));
    s.checkpoint();
    assert_eq!(events_in(&sub.take()), vec!["mid".to_string(), "t3".to_string()]);
    // An immediate event goes at once.
    c.event("now");
    // A connection that ends without a checkpoint drops it, like its keys.
    tx("t2");
    rig.ds.closed(11);
    assert_eq!(events_in(&sub.take()), vec!["now".to_string()]);
    rig.ds.commit_now().unwrap();
    rig.ds.commit_now().unwrap();
    let ev: Vec<String> = rig.events(DEV).into_iter().map(|e| e.1).collect();
    assert_eq!(ev, vec!["t1".to_string(), "mid".to_string(), "t3".to_string(), "now".to_string()]);
    let r = rig.reader();
    let times: Vec<f64> = r
        .connection()
        .prepare("SELECT t_exp FROM records ORDER BY dev, seq")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert!(times.windows(2).all(|w| w[0] <= w[1]), "experiment times grow with seq: {times:?}");
}

#[test]
fn a_new_experiment_in_the_same_incarnations_starts_with_a_full_history_row() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1i64).set(4, "var/a.y", 2i64).checkpoint();
    c.set(5, "var/a.x", 3i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.history(DEV).len(), 3);
    // The end of experiment A: the reactor goes idle, the experiment closes.
    c.remove(6, keys::RUN_EXPERIMENT).remove(7, keys::RUN_GENERATION).checkpoint();
    rig.ds.commit_now().unwrap();
    rig.ds.close_experiment(&rig.folder).unwrap();
    // Experiment B, same reactor process, same datalogger; a.x and a.y are
    // unchanged since A.
    let mut m = meta();
    m.folder = "2026-12-10T08-00-00_second".into();
    let p = rig.ds.config().db_path(&m.folder);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    drop(ManagerDb::create(&p, &m, &start_row(&rig.clock), &script_files(), &[]).unwrap());
    rig.ds.open_experiment(&m.folder).unwrap();
    c.join(8, &m.folder, 2).checkpoint();
    rig.ds.commit_now().unwrap();
    let h: Vec<(String, Option<f64>)> = rig.history_in(&m.folder, DEV).into_iter().map(|(_, n, v)| (n, v)).collect();
    assert_eq!(h, vec![("a.x".into(), Some(3.0)), ("a.y".into(), Some(2.0))], "B's first row has every record variable");
}

#[test]
fn a_non_finite_history_value_gets_no_row() {
    let rig = Rig::new();
    let c = connect(&rig.ds, 10, DEV, "coordinator", 1);
    c.join(1, &rig.folder, 1).set(3, "var/a.x", 1.0).checkpoint();
    c.set(4, "var/a.x", f64::NAN).set(5, "var/a.y", 2.0).checkpoint();
    rig.ds.commit_now().unwrap();
    let h: Vec<(String, Option<f64>)> = rig.history(DEV).into_iter().map(|(_, n, v)| (n, v)).collect();
    assert_eq!(h, vec![("a.x".into(), Some(1.0)), ("a.y".into(), Some(2.0))], "no NULL for a.x: {h:?}");
}

#[test]
fn system_events_are_stored_only_with_an_experiment_open() {
    let rig = Rig::new();
    let (_, so) = rig.ds.hello(99, "supervisor/watch", 5);
    if so {
        rig.ds.start_over(99);
    }
    let fault = |name: &str| EventBatch { records: vec![EventRecord::immediate("system", name, serde_json::json!({}))] };
    rig.ds.event(99, fault("fault_open"));
    rig.ds.close_experiment(&rig.folder).unwrap();
    let sub = listen(&rig.ds);
    rig.ds.event(99, fault("fault_closed"));
    assert!(sub.take().iter().any(|i| matches!(i, StreamItem::Events { device: None, records } if records[0].event == "fault_closed")));
    rig.ds.commit_now().unwrap();
    rig.ds.open_experiment(&rig.folder).unwrap();
    rig.ds.commit_now().unwrap();
    let ev: Vec<String> = rig.events("system").into_iter().map(|e| e.1).filter(|e| e != RECORDS_LOST).collect();
    assert_eq!(ev, vec!["fault_open"]);
}
