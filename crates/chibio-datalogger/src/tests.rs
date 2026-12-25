//! In-process tests of the datalogger's core (design.md 7.7,
//! docs/datasink.md 5): the senders' connections are ids, the database a
//! temporary one.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::ids::{DeviceId, ExperimentId};
use chibio_api::stream::{
    CheckpointArgs, ClearPattern, Entry, EventBatch, EventRecord, KeyKind, ListenRequest, Meta, PlainValue,
    RecordsLostData, StreamItem, ValueBatch, keys,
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

/// A datalogger on a temporary data root with the experiment open; `DEV`
/// is a member running it (its senders tag their items with the
/// experiment's id, [`connect`]).
pub(crate) struct Rig {
    pub _tmp: tempfile::TempDir,
    pub clock: Arc<VirtualClock>,
    pub ds: Arc<Datalogger>,
    pub folder: String,
    /// The experiment's id.
    pub id: ExperimentId,
}

/// The experiment of [`meta`] created now on `clock`.
pub(crate) fn meta_now(clock: &VirtualClock) -> crate::db::ExperimentMeta {
    let mut m = meta();
    m.created = clock.wall();
    m
}

impl Rig {
    /// The experiment is created 100 s into the boot of a virtual clock
    /// (the datalogger's first open writes its first time base row).
    pub fn new() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let folder = meta().folder;
        let clock = VirtualClock::new(meta().created);
        clock.advance(std::time::Duration::from_secs(100));
        let cfg = DataloggerConfig::new(tmp.path());
        let p = cfg.db_path(&folder);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        drop(ManagerDb::create(&p, &meta_now(&clock), &script_files(), &[]).unwrap());
        let ds = Datalogger::new(clock.clone(), cfg);
        let opened = ds.open_experiment(&folder).unwrap();
        assert_eq!(opened.id, meta().id);
        Rig { _tmp: tmp, clock, ds, folder, id: meta().id }
    }

    /// The same data root, a new datalogger (a restart); it opens the
    /// experiment again.
    pub fn restart(&mut self) {
        let cfg = self.ds.config().clone();
        self.ds = Datalogger::new(self.clock.clone(), cfg);
        self.ds.open_experiment(&self.folder).unwrap();
    }

    /// The stored time base.
    pub fn time_base(&self) -> Vec<TimeBaseRow> {
        self.reader().time_base().unwrap().rows
    }

    /// The supervisor's `system/time` (as `hello` + `value` on conn 99).
    pub fn system_time(&self, trusted: bool) {
        system_time(&self.ds, trusted);
    }

    /// The source stamp of now (boot time, µs).
    pub fn now(&self) -> u64 {
        stamp_of(&self.clock)
    }

    /// The live view of `device`.
    pub fn live(&self, device: &str) -> BTreeMap<String, Option<PlainValue>> {
        self.ds.inspect(|b| b.state_of(&Some(dev(device))))
    }

    /// `device`'s `state` rows, NULLs included: key, value (as text).
    pub fn state_rows(&self, device: &str) -> BTreeMap<String, Option<String>> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare("SELECT s.key, CAST(s.value AS TEXT) FROM state s JOIN devices d ON d.dev = s.dev WHERE d.device_id = ?1")
            .unwrap();
        st.query_map([device], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<std::result::Result<_, _>>().unwrap()
    }

    /// The history rows of `device` in `seq` order: (seq, t_exp, values).
    pub fn rows(&self, device: &str) -> Vec<HistRow> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare(
                "SELECT r.seq, r.t_exp FROM records r JOIN devices d ON d.dev = r.dev
                 WHERE d.device_id = ?1 AND r.kind = 0 ORDER BY r.seq",
            )
            .unwrap();
        let rows: Vec<(u64, Option<f64>)> =
            st.query_map([device], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect();
        let h = self.history(device);
        rows.into_iter()
            .map(|(seq, t)| (seq, t, h.iter().filter(|x| x.0 == seq).map(|x| (x.1.clone(), x.2)).collect()))
            .collect()
    }
}

/// A history row: seq, t_exp, its values (variable, value).
pub(crate) type HistRow = (u64, Option<f64>, Vec<(String, Option<f64>)>);

/// The source stamp of now on `clock` (boot time, µs).
pub(crate) fn stamp_of(clock: &VirtualClock) -> u64 {
    (clock.boot_ns() / 1000) as u64
}

/// The supervisor's `system/time` to `ds` (as `hello` + `value` on conn 99).
pub(crate) fn system_time(ds: &Datalogger, trusted: bool) {
    ds.hello(99, "supervisor/time");
    let t: BTreeMap<String, PlainValue> = [("trusted".to_string(), PlainValue::Bool(trusted))].into();
    ds.value(99, ValueBatch { entries: vec![Entry::set("system/time", PlainValue::Map(t))] });
}

impl Rig {

    pub fn reader(&self) -> chibio_store_read::DbReader {
        chibio_store_read::DbReader::open(&self.ds.config().db_path(&self.folder)).unwrap()
    }

    /// The stored state of `device` (without nulls).
    pub fn stored(&self, device: &str) -> BTreeMap<String, PlainValue> {
        self.reader().state(&dev(device)).unwrap().into_iter().filter_map(|e| Some((e.key, e.value?))).collect()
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

/// A sender: connection `conn` of `device`'s owner `owner`; its items are
/// stamped with the rig's clock.
pub(crate) struct Tx<'a> {
    pub ds: &'a Datalogger,
    pub clock: &'a VirtualClock,
    pub conn: ConnId,
    /// The experiment its items are tagged with from now on.
    pub tag: std::cell::Cell<Option<ExperimentId>>,
}

/// Connects owner `owner` of `device` as `conn`: its old connection of the
/// same name is "read" to its end and closed first (design.md 7.7).
/// `DEV`'s items are tagged with the rig's experiment (a member running
/// it), every other device's with none (idle).
pub(crate) fn connect<'a>(rig: &'a Rig, conn: ConnId, device: &str, owner: &str) -> Tx<'a> {
    let tag = (device == DEV).then_some(rig.id);
    connect_to(&rig.ds, &rig.clock, conn, device, owner, tag)
}

/// The same, tagging the sender's items with `tag`.
pub(crate) fn connect_to<'a>(
    ds: &'a Datalogger,
    clock: &'a VirtualClock,
    conn: ConnId,
    device: &str,
    owner: &str,
    tag: Option<ExperimentId>,
) -> Tx<'a> {
    for c in ds.hello(conn, &format!("reactor-{device}/{owner}")) {
        ds.closed(c);
    }
    Tx { ds, clock, conn, tag: std::cell::Cell::new(tag) }
}

pub(crate) fn rec_meta() -> Meta {
    let mut m = Meta::new(KeyKind::Output { persist: true });
    m.record = true;
    m
}

impl Tx<'_> {
    fn now(&self) -> u64 {
        stamp_of(self.clock)
    }

    /// From now on its items are tagged with `tag`.
    pub fn tagged(&self, tag: Option<ExperimentId>) -> &Self {
        self.tag.set(tag);
        self
    }

    /// A value (a `var/` key with recording metadata), stamped now.
    pub fn set(&self, key: &str, value: impl Into<PlainValue>) -> &Self {
        self.set_at(self.now(), key, value)
    }

    /// The same with stamp `stamp`.
    pub fn set_at(&self, stamp: u64, key: &str, value: impl Into<PlainValue>) -> &Self {
        let mut e = Entry::set(key, value).stamped(stamp).in_experiment(self.tag.get());
        if key.starts_with(keys::VAR) {
            e.meta = Some(rec_meta());
        }
        self.ds.value(self.conn, ValueBatch { entries: vec![e] });
        self
    }

    /// A value without recording.
    pub fn plain(&self, key: &str, value: impl Into<PlainValue>) -> &Self {
        let mut e = Entry::set(key, value).stamped(self.now()).in_experiment(self.tag.get());
        e.meta = Some(Meta::new(KeyKind::Output { persist: true }));
        self.ds.value(self.conn, ValueBatch { entries: vec![e] });
        self
    }

    /// A null.
    pub fn null(&self, key: &str) -> &Self {
        self.ds.value(self.conn, ValueBatch { entries: vec![Entry::null(key).stamped(self.now()).in_experiment(self.tag.get())] });
        self
    }

    pub fn event(&self, name: &str) -> &Self {
        let r = EventRecord::immediate("test", name, serde_json::json!({})).stamped(self.now()).in_experiment(self.tag.get());
        self.ds.event(self.conn, EventBatch { records: vec![r] });
        self
    }

    pub fn tx_event(&self, name: &str) -> &Self {
        let r = EventRecord::transactional("test", name, serde_json::json!({})).stamped(self.now()).in_experiment(self.tag.get());
        self.ds.event(self.conn, EventBatch { records: vec![r] });
        self
    }

    pub fn clear(&self, pattern: ClearPattern, stamp: u64) -> &Self {
        self.ds.clear(self.conn, pattern, stamp);
        self
    }

    pub fn checkpoint(&self) -> &Self {
        self.checkpoint_dropped(0)
    }

    pub fn checkpoint_dropped(&self, dropped: u64) -> &Self {
        self.ds.checkpoint(self.conn, CheckpointArgs { stamp: self.now(), dropped });
        self
    }

    /// The connection ends.
    pub fn end(&self) {
        self.ds.closed(self.conn);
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

fn events_in(items: &[StreamItem]) -> Vec<String> {
    items
        .iter()
        .flat_map(|i| match i {
            StreamItem::Events { records, .. } => records.iter().map(|r| r.event.clone()).collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn int(i: i64) -> Option<PlainValue> {
    Some(PlainValue::Int(i))
}

/// Several owners of a device, each on its own connection: an owner's
/// values wait for its checkpoint; the live view combines every owner's
/// last checkpoint; per key the last value received wins, whatever its
/// stamp (docs/datasink.md 5.1).
#[test]
fn each_owners_values_wait_for_its_checkpoint_and_the_last_received_wins() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    let b = connect(&rig, 11, DEV, "script:s");
    a.set("var/hw.x", 1i64).checkpoint();
    b.set("var/s.y", 2i64);
    assert!(!rig.live(DEV).contains_key("var/s.y"), "pending until its checkpoint");
    b.checkpoint();
    let l = rig.live(DEV);
    assert_eq!((l["var/hw.x"].clone(), l["var/s.y"].clone()), (int(1), int(2)));
    // An older stamp read later still wins: no versions.
    let early = rig.now();
    rig.clock.advance(Duration::from_secs(1));
    b.set("var/s.y", 3i64).checkpoint();
    b.set_at(early, "var/s.y", 4i64).checkpoint();
    assert_eq!(rig.live(DEV)["var/s.y"], int(4));
    rig.ds.commit_now().unwrap();
    let s = rig.stored(DEV);
    assert_eq!((s["var/hw.x"].clone(), s["var/s.y"].clone()), (PlainValue::Int(1), PlainValue::Int(4)));
    // Updates after an owner's last checkpoint go with its connection.
    b.set("var/s.y", 5i64).end();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.live(DEV)["var/s.y"], int(4));
    assert_eq!(rig.stored(DEV)["var/s.y"], PlainValue::Int(4));
}

/// A value without a value is null (review B3): the live view keeps the
/// key with null, the state table a NULL, the history row a gap.
#[test]
fn a_null_stays_a_key_a_null_row_and_a_history_gap() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let a = connect(&rig, 10, DEV, "script:s");
    a.set("var/s.x", 1.5).plain("status/paused", true).checkpoint();
    a.null("var/s.x").null("status/paused").checkpoint();
    a.set("var/s.x", 2.5).checkpoint();
    a.null("var/s.x").checkpoint();
    let l = rig.live(DEV);
    assert_eq!((l.get("var/s.x"), l.get("status/paused")), (Some(&None), Some(&None)));
    assert!(values_of(&sub.take()).contains(&("status/paused".into(), None)), "relayed as null");
    rig.ds.commit_now().unwrap();
    let rows = rig.state_rows(DEV);
    assert_eq!((rows.get("var/s.x"), rows.get("status/paused")), (Some(&None), Some(&None)), "{rows:?}");
    let h: Vec<Option<f64>> = rig.history(DEV).into_iter().map(|x| x.2).collect();
    assert_eq!(h, vec![Some(1.5), None, Some(2.5), None]);
    // A stream's start carries the nulls too.
    let snap = rig.ds.snapshot(&ListenRequest::default());
    assert!(values_of(&snap).contains(&("var/s.x".into(), None)));
}

/// History (docs/datasink.md 5.2, 5.5, review G6): one row per owner
/// checkpoint at the checkpoint's stamp, holding the record variables that
/// owner sent since its previous checkpoint; its connection's first row
/// holds all of them. Non-record and non-scalar variables get no values.
#[test]
fn history_rows_are_per_owner_checkpoint_at_its_stamp() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    let b = connect(&rig, 11, DEV, "script:s");
    a.set("var/hw.t", 30.0).set("var/hw.u", 1.0).plain("var/hw.n", 3i64).checkpoint();
    b.set("var/s.x", 1i64).set("var/s.m", PlainValue::Array(vec![PlainValue::Int(1)])).checkpoint();
    // A checkpoint changing nothing recorded: no row.
    rig.clock.advance(Duration::from_secs(2));
    a.plain("var/hw.n", 4i64).checkpoint();
    // Only what the owner sent; the other owner's keys are not repeated.
    let at = rig.now();
    rig.clock.advance(Duration::from_secs(3));
    a.set("var/hw.t", 31.0);
    // The row gets its checkpoint's stamp, not the time it was read.
    a.ds.checkpoint(10, CheckpointArgs { stamp: at, dropped: 0 });
    rig.ds.commit_now().unwrap();
    let rows = rig.rows(DEV);
    let f = |v: &[(&str, f64)]| v.iter().map(|(n, x)| (n.to_string(), Some(*x))).collect::<Vec<_>>();
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert_eq!(rows[0].2, f(&[("hw.t", 30.0), ("hw.u", 1.0)]));
    assert_eq!(rows[1].2, f(&[("s.x", 1.0)]));
    assert_eq!(rows[2].2, f(&[("hw.t", 31.0)]));
    assert_eq!(rows.iter().map(|r| r.1).collect::<Vec<_>>(), vec![Some(0.0), Some(0.0), Some(2.0)], "the senders' stamps");
    // Filling forward in the reader: hw.t has a value in every bucket, with
    // the experiment's real time.
    let range = chibio_store_read::history_range(&rig.ds.config().db_path(&rig.folder), &dev(DEV), &["hw.t".into()], -1.0, 1.0e6, 10).unwrap();
    let p = &range.series[0].points;
    assert!(!p.is_empty());
    assert!(p.iter().all(|p| p.t_real == Some(EpochMs(meta().created.0 + 100_000 + (p.t_exp * 1000.0).round() as i64))), "{p:?}");
}

/// One owner reconnects (its process part restarted, or a lost
/// connection): its old connection is read to its end and closed first;
/// nothing starts over: the other owners' keys stay, its own stay until it
/// sends them again; its first checkpoint writes its full history row.
#[test]
fn a_reconnecting_owner_sends_its_full_state_others_are_untouched() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    let b = connect(&rig, 11, DEV, "script:s");
    a.set("var/hw.t", 30.0).set("var/hw.u", 1.0).checkpoint();
    b.set("var/s.x", 1i64).checkpoint();
    a.set("var/hw.t", 31.0).checkpoint();
    b.set("var/s.x", 2i64); // not checkpointed
    assert_eq!(rig.ds.hello(12, &format!("reactor-{DEV}/script:s")), vec![11], "the old connection of the name");
    rig.ds.closed(11);
    let b2 = Tx { ds: &rig.ds, clock: &rig.clock, conn: 12, tag: std::cell::Cell::new(Some(rig.id)) };
    assert_eq!(rig.live(DEV)["var/s.x"], int(1), "nothing after the old connection's last checkpoint");
    assert_eq!(rig.live(DEV)["var/hw.t"], Some(PlainValue::Float(31.0)), "the other owner untouched");
    b2.set("var/s.x", 3i64).set("var/s.z", 4i64).checkpoint();
    // A reactor restart: every owner reconnects, nothing starts over.
    let a2 = connect(&rig, 13, DEV, "adapters");
    assert_eq!(rig.live(DEV).len(), 4, "no start-over: {:?}", rig.live(DEV));
    a2.set("var/hw.t", 32.0).set("var/hw.u", 1.0).checkpoint();
    rig.ds.commit_now().unwrap();
    let rows = rig.rows(DEV);
    let names = |i: usize| rows[i].2.iter().map(|x| x.0.as_str()).collect::<Vec<_>>();
    assert_eq!(rows.len(), 5, "{rows:?}");
    assert_eq!(names(3), vec!["s.x", "s.z"], "b2's first row: all it sent");
    assert_eq!(names(4), vec!["hw.t", "hw.u"], "a2's first row: all it sent");
    let s = rig.stored(DEV);
    assert_eq!(s.len(), 4, "{s:?}");
    assert_eq!(s["var/s.x"], PlainValue::Int(3));
}

/// Only what is tagged with the open experiment's id is stored
/// (docs/design.md 6.10): an idle reactor's items (no id) and those of
/// another experiment are relayed only, without experiment time; the same
/// connection's items with the id are stored. Items of a foreign id
/// written since the experiment began are logged once per connection and
/// id; one written before it (an idle reactor's value of an earlier
/// experiment, resent) is not; with none open, only the late items of the
/// experiment closed last are.
#[test]
fn only_items_of_the_open_experiment_are_stored() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let o = connect(&rig, 20, DEV2, "adapters");
    o.set("var/hw.t", 1.0).plain("hw.id", "x").event("before").checkpoint();
    let items = sub.take();
    assert!(values_of(&items).contains(&("var/hw.t".into(), Some(PlainValue::Float(1.0)))), "relayed");
    assert!(items.iter().any(|i| matches!(i, StreamItem::Checkpoint(c) if c.device == dev(DEV2) && c.t_exp.is_none())), "no experiment time: {items:?}");
    assert!(items.iter().any(|i| matches!(i, StreamItem::History(h) if h.experiment.is_none() && h.t_exp.is_none() && h.seq.is_none())), "{items:?}");
    assert!(items.iter().any(|i| matches!(i, StreamItem::Events { records, .. } if records[0].seq.is_none())), "not numbered: {items:?}");
    rig.ds.commit_now().unwrap();
    assert!(rig.seqs(DEV2).is_empty() && rig.stored(DEV2).is_empty());
    let warnings = || rig.ds.inspect(|b| b.foreign_warnings());
    assert_eq!(warnings(), 0, "no id: no warning");
    // Tagged with the experiment: stored, and relayed with its id.
    o.tagged(Some(rig.id)).set("var/hw.u", 2.0).event("after").checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV2).keys().cloned().collect::<Vec<_>>(), vec!["var/hw.u".to_string()], "nothing sent before");
    assert_eq!(rig.events(DEV2).into_iter().map(|e| e.1).collect::<Vec<_>>(), vec!["after"]);
    let items = sub.take();
    assert!(items.iter().any(|i| matches!(i, StreamItem::Values { entries, .. } if entries.iter().any(|e| e.key == "var/hw.u" && e.experiment == Some(rig.id)))));
    assert!(items.iter().any(|i| matches!(i, StreamItem::Events { records, .. } if records[0].experiment == Some(rig.id) && records[0].t_exp.is_some())));
    // An earlier experiment's value, written before this one began (an
    // idle reactor's shadow, resent): relayed only, no warning.
    let earlier = Some(ExperimentId::from_bits(0xbeef));
    o.tagged(earlier).set_at(rig.now() - 50_000_000, "var/hw.v", 5.0).checkpoint();
    assert_eq!(rig.live(DEV2)["var/hw.v"], Some(PlainValue::Float(5.0)), "relayed");
    assert_eq!(warnings(), 0, "written before the experiment began: no warning");
    // Another experiment's, written since this one began: relayed only,
    // and warned about once.
    rig.clock.advance(Duration::from_secs(1));
    let other = Some(ExperimentId::from_bits(0xdead));
    o.tagged(other).set("var/hw.u", 3.0).event("foreign").checkpoint();
    o.set("var/hw.u", 4.0).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV2)["var/hw.u"], PlainValue::Float(2.0));
    assert!(!rig.events(DEV2).iter().any(|e| e.1 == "foreign"));
    // Only what is stored is numbered: the stored numbers are dense.
    let seqs = rig.seqs(DEV2);
    assert_eq!(seqs, (1..=seqs.len() as u64).collect::<Vec<_>>(), "no gap");
    assert_eq!(rig.live(DEV2)["var/hw.u"], Some(PlainValue::Float(4.0)), "the live view has it");
    assert_eq!(warnings(), 1, "once per connection and id");
    // Once per connection and id: another connection warns again.
    let o2 = connect(&rig, 21, DEV2, "script:s");
    o2.tagged(other).set("var/s.x", 1.0).checkpoint();
    assert_eq!(warnings(), 2);
    // With no experiment open: the experiment closed last's late items are
    // warned about, any other id's are not.
    rig.ds.close_experiment(&rig.folder).unwrap();
    let o3 = connect(&rig, 22, DEV, "script:s");
    o3.set("var/s.x", 2.0).checkpoint();
    assert_eq!(warnings(), 3);
    o3.tagged(other).set("var/s.y", 2.0).checkpoint();
    assert_eq!(warnings(), 3, "not the experiment closed last");
    assert_eq!(rig.ds.inspect(|b| b.unopened_warnings()), 0);
}

/// A datalogger restart (nothing uncommitted survives it) with the owners
/// coming back in any order, each sending its full state first (as a sink
/// does on a new connection, with the ids its values were written with):
/// the stored state of each device is each owner's last checkpointed state.
#[test]
fn after_a_datalogger_restart_owners_come_back_in_any_order() {
    let mut rig = Rig::new();
    let owners = ["adapters", "lifecycle", "script:a", "script:b"];
    let key = |o: &str| format!("var/{}.v", o.replace("script:", "").replace("lifecycle", "c").replace("adapters", "hw"));
    let mut want: BTreeMap<(&str, String), i64> = BTreeMap::new();
    let mut conn = 10;
    for round in 0..4i64 {
        let order: Vec<(&str, &str)> = if round % 2 == 0 {
            [DEV, DEV2].iter().flat_map(|d| owners.iter().map(move |o| (*d, *o))).collect()
        } else {
            owners.iter().rev().flat_map(|o| [DEV2, DEV].into_iter().map(move |d| (d, *o))).collect()
        };
        for (d, o) in order {
            conn += 1;
            let t = connect_to(&rig.ds, &rig.clock, conn, d, o, Some(rig.id));
            let k = key(o);
            // The full state of the new connection, then a step.
            if let Some(v) = want.get(&(d, k.clone())) {
                t.set(&k, *v).checkpoint();
            }
            let v = round * 100 + conn as i64;
            t.set(&k, v).checkpoint();
            want.insert((d, k.clone()), v);
            // Something after the checkpoint: lost with the connection.
            t.set(&k, -1i64);
        }
        if round % 2 == 1 {
            rig.ds.commit_now().unwrap();
        }
        rig.restart();
    }
    for d in [DEV, DEV2] {
        let s = rig.stored(d);
        let w: BTreeMap<String, PlainValue> =
            want.iter().filter(|((x, _), _)| *x == d).map(|((_, k), v)| (k.clone(), PlainValue::Int(*v))).collect();
        // Rounds 1 and 3 were committed; round 3 was the last.
        assert_eq!(s, w, "{d}");
    }
}

/// `clear` (review G2): the matching keys of its device stamped at or
/// before it leave the live view at its connection's checkpoint (before
/// its values); the stored state keeps them. A later-stamped value from
/// another connection survives, and an older one read after the clear
/// stays out.
#[test]
fn a_clear_removes_older_keys_from_the_live_view_only() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let c = connect(&rig, 10, DEV, "lifecycle");
    let s = connect(&rig, 11, DEV, "script:s");
    let t = connect(&rig, 12, DEV, "script:t");
    s.set("var/s.x", 1i64).plain("run/timer/s/tick", 5i64).checkpoint();
    t.set("var/t.y", 2i64).checkpoint();
    c.set("var/hw.z", 0i64).checkpoint();
    let before = rig.now();
    rig.clock.advance(Duration::from_secs(1));
    // Script t sends a value stamped after the clear, but its connection
    // is read before the lifecycle lane's checkpoint.
    let clear_at = rig.now();
    rig.clock.advance(Duration::from_secs(1));
    t.set("var/t.y", 3i64).checkpoint();
    c.clear(ClearPattern::script_keys(), clear_at);
    sub.take();
    assert!(rig.live(DEV).contains_key("var/s.x"), "applied at the checkpoint");
    c.set("status/x", 1i64).checkpoint();
    let items = sub.take();
    let cleared = items.iter().position(|i| matches!(i, StreamItem::Cleared { keys, .. } if keys == &["run/timer/s/tick".to_string(), "var/s.x".to_string()]));
    let vals = items.iter().position(|i| matches!(i, StreamItem::Values { .. }));
    assert!(cleared.is_some() && cleared < vals, "cleared first: {items:?}");
    let l = rig.live(DEV);
    assert_eq!(l.keys().cloned().collect::<Vec<_>>(), vec!["status/x", "var/hw.z", "var/t.y"], "var/hw stays, t.y is newer");
    // A value of s stamped before the clear, read after it: stays out of
    // the live view, but is stored.
    s.set_at(before, "var/s.x", 9i64).checkpoint();
    assert!(!rig.live(DEV).contains_key("var/s.x"));
    // A newer one comes back, with its metadata.
    s.set("var/s.x", 10i64).checkpoint();
    assert_eq!(rig.live(DEV)["var/s.x"], int(10));
    rig.ds.commit_now().unwrap();
    let st = rig.stored(DEV);
    assert_eq!(st["run/timer/s/tick"], PlainValue::Int(5), "the stored state keeps cleared keys");
    assert_eq!(st["var/s.x"], PlainValue::Int(10));
    let snap = rig.ds.snapshot(&ListenRequest::default());
    assert!(!values_of(&snap).iter().any(|(k, _)| k == "run/timer/s/tick"));
}

/// A datalogger that could not open the experiment at its start (the
/// database locked) gets the owners' full states first and is told to open
/// it later: what carries the experiment's id is stored then, also a value
/// that does not change again (device stress, 2026-12-22).
#[test]
fn values_of_the_experiment_read_before_its_open_are_stored() {
    let mut rig = Rig::new();
    let a = connect(&rig, 10, DEV, "script:s");
    a.set("var/s.x", 1i64).set("script/s/n", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    // A new datalogger, nothing open yet; the owner sends its full state.
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    let a = connect(&rig, 11, DEV, "script:s");
    a.set("var/s.x", 2i64).set("script/s/n", 2i64).checkpoint();
    rig.ds.open_experiment(&rig.folder).unwrap();
    rig.ds.commit_now().unwrap();
    let st = rig.stored(DEV);
    assert_eq!(st["var/s.x"], PlainValue::Int(2));
    assert_eq!(st["script/s/n"], PlainValue::Int(2));
}

/// A key changed with the open experiment's id and sent again without it
/// before the commit (a restarted reactor process's idle values, the
/// untagged status after a `stop`) is stored with the value and metadata
/// that carried the id; the live view has the newest (review 2, finding 2).
#[test]
fn a_changed_key_is_stored_with_the_value_that_carried_the_id() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    a.set("var/hw.heat", 0.7).plain("status/x", 1i64).checkpoint();
    a.end();
    let b = connect(&rig, 11, DEV, "adapters");
    b.tagged(None).set("var/hw.heat", 0.0).plain("status/x", 0i64).checkpoint();
    rig.ds.commit_now().unwrap();
    let st = rig.stored(DEV);
    assert_eq!(st["var/hw.heat"], PlainValue::Float(0.7), "{st:?}");
    assert_eq!(st["status/x"], PlainValue::Int(1), "{st:?}");
    assert_eq!(rig.live(DEV)["var/hw.heat"], Some(PlainValue::Float(0.0)), "the live view has the newest");
    // A later value with the id is stored again.
    b.tagged(Some(rig.id)).set("var/hw.heat", 0.2).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/hw.heat"], PlainValue::Float(0.2));
}

/// The supervisor's pointer naming the rig's experiment.
fn set_pointer(rig: &Rig) {
    let pointer = serve::current_pointer(&rig.ds.config().data_root);
    std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    let p = chibio_api::data::CurrentExperimentFile {
        schema: chibio_api::data::SCHEMA_VERSION,
        folder: rig.folder.clone(),
        set_at: rig.clock.wall(),
    };
    std::fs::write(&pointer, serde_json::to_string(&p).unwrap()).unwrap();
}

/// `datalogger/alert/open` (null: none).
fn open_alert(ds: &Datalogger) -> Option<PlainValue> {
    ds.inspect(|b| b.state_of(&None)).get("datalogger/alert/open").cloned().flatten()
}

/// A restarted datalogger that cannot open the current experiment (the
/// database locked) tries again on its own. Meanwhile
/// `datalogger/alert/open` says why, and what would have been stored is
/// relayed only and counted: once open, a `records_lost` event marks it,
/// and the state catches up (review 2, finding 1).
#[test]
fn a_current_experiment_that_cannot_be_opened_is_retried_alerted_and_its_gap_marked() {
    let mut rig = Rig::new();
    set_pointer(&rig);
    let a = connect(&rig, 10, DEV, "adapters");
    a.set("var/hw.t", 1.0).checkpoint();
    rig.ds.commit_now().unwrap();
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    {
        let _b = Blocker::new(&rig);
        assert_eq!(rig.ds.open_current(), None);
        let al = open_alert(&rig.ds);
        assert!(matches!(&al, Some(PlainValue::String(s)) if s.contains(&rig.folder) && s.contains("not open")), "{al:?}");
        let a = connect(&rig, 11, DEV, "adapters");
        let o = connect(&rig, 12, DEV2, "adapters");
        rig.clock.advance(Duration::from_secs(1));
        // An event and a history row of the experiment, and an untagged
        // event (never stored anyway).
        a.set("var/hw.t", 2.0).event("e1").checkpoint();
        o.event("idle");
        rig.clock.advance(Duration::from_secs(1));
        a.event("e2").checkpoint();
        assert!(rig.ds.inspect(|b| b.open().is_none()));
        // The current experiment's items: logged apart, not as foreign.
        assert_eq!(rig.ds.inspect(|b| (b.unopened_warnings(), b.foreign_warnings())), (1, 0));
    }
    // The committer's retry, every OPEN_RETRY while nothing is open.
    rig.ds.spawn_committer().unwrap();
    while rig.clock.participant_count() == 0 {
        std::thread::sleep(Duration::from_millis(5));
    }
    rig.clock.advance(Duration::ZERO);
    rig.clock.advance(OPEN_RETRY);
    assert_eq!(rig.ds.inspect(|b| b.open().map(str::to_string)), Some(rig.folder.clone()));
    assert_eq!(open_alert(&rig.ds), None, "cleared by the open");
    rig.ds.shutdown_committer();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/hw.t"], PlainValue::Float(2.0), "the state catches up");
    assert!(!rig.events(DEV).iter().any(|e| e.1 == "e1" || e.1 == "e2"));
    // The unclean stop's event (count unknown), and the one for the gap.
    let lost = rig.lost(DEV);
    let gap: Vec<&RecordsLostData> = lost.iter().filter(|l| l.count.is_some()).collect();
    assert_eq!(gap.len(), 1, "{lost:?}");
    assert_eq!(gap[0].count, Some(3), "two events and a history row: {lost:?}");
    let (from, to) = (gap[0].from.unwrap(), gap[0].to.unwrap());
    assert!((to - from - 1.0).abs() < 1e-6, "{lost:?}");
    assert!(rig.lost(DEV2).iter().all(|l| l.count.is_none()), "nothing of DEV2 would have been stored");
}

/// A pointer that names no experiment any more clears the alert without
/// an open; an ended experiment is not opened.
#[test]
fn no_current_experiment_clears_the_open_alert() {
    let mut rig = Rig::new();
    set_pointer(&rig);
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    {
        let _b = Blocker::new(&rig);
        assert_eq!(rig.ds.open_current(), None);
    }
    assert!(open_alert(&rig.ds).is_some());
    std::fs::remove_file(serve::current_pointer(&rig.ds.config().data_root)).unwrap();
    assert_eq!(rig.ds.open_current(), None);
    assert_eq!(open_alert(&rig.ds), None);
    set_pointer(&rig);
    ManagerDb::open(&rig.ds.config().db_path(&rig.folder)).unwrap().end(rig.clock.wall()).unwrap();
    assert_eq!(rig.ds.open_current(), None);
    assert_eq!(open_alert(&rig.ds), None);
}

/// The create's race (review 3, B1): the retry reads the pointer while the
/// manager's own open holds the writer; that open fails and the manager
/// clears the pointer; the retry's open, which then succeeds, finds the
/// pointer cleared and closes the experiment again (else nothing would
/// close it, and every later create would find it open).
#[test]
fn an_open_retry_after_a_failed_create_closes_the_experiment_again() {
    let mut rig = Rig::new();
    set_pointer(&rig);
    // A new boot: the retry's open writes its row (so it is seen to run).
    rig.clock.reboot();
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    let pointer = serve::current_pointer(&rig.ds.config().data_root);
    let retry = {
        // The manager's open, in progress.
        let _manager = lock(&rig.ds.writer);
        let ds = rig.ds.clone();
        let h = std::thread::spawn(move || ds.open_current());
        // The retry has read the pointer and waits for the writer.
        std::thread::sleep(Duration::from_millis(500));
        // The manager's open failed: the pointer goes.
        std::fs::remove_file(&pointer).unwrap();
        h
    };
    assert_eq!(retry.join().unwrap(), None);
    assert_eq!(rig.time_base().len(), 2, "the retry's open ran");
    assert!(lock(&rig.ds.writer).is_none(), "closed again");
    assert!(rig.ds.inspect(|b| b.open().is_none()));
}

/// An open that fails after the clean-stop mark was read (here: writing
/// this boot's time base row) leaves the mark: the retry finds the stop
/// clean and marks nothing lost (review 3, B2).
#[test]
fn a_failed_open_leaves_the_clean_stop_mark_for_the_next_one() {
    let mut rig = Rig::new();
    connect(&rig, 10, DEV, "lifecycle").event("a").checkpoint().end();
    rig.ds.commit_now().unwrap();
    rig.ds.begin_stop();
    rig.ds.finish_stop(true).unwrap();
    rig.clock.reboot();
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    let side = rusqlite::Connection::open(rig.ds.config().db_path(&rig.folder)).unwrap();
    side.execute_batch("CREATE TRIGGER no_row BEFORE INSERT ON time_base BEGIN SELECT RAISE(ABORT, 'no row'); END")
        .unwrap();
    assert!(rig.ds.open_experiment(&rig.folder).is_err());
    side.execute_batch("DROP TRIGGER no_row").unwrap();
    drop(side);
    rig.ds.open_experiment(&rig.folder).unwrap();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.events(DEV), vec![(1, "a".to_string())]);
    assert!(rig.lost(DEV).is_empty(), "{:?}", rig.lost(DEV));
}

/// `datalogger/dropped_updates`: the sum of the checkpoints' `dropped`
/// since the datalogger's start, in memory (docs/datasink.md 5.4).
#[test]
fn dropped_updates_sum_the_checkpoints() {
    let mut rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    let b = connect(&rig, 11, DEV2, "script:s");
    a.checkpoint_dropped(3);
    b.checkpoint_dropped(4);
    a.checkpoint();
    let sys = |rig: &Rig| rig.ds.inspect(|b| b.state_of(&None)).get(keys::DATALOGGER_DROPPED_UPDATES).cloned().flatten();
    assert_eq!(sys(&rig), Some(PlainValue::Int(7)));
    rig.restart();
    connect(&rig, 12, DEV, "adapters").checkpoint_dropped(1);
    assert_eq!(sys(&rig), Some(PlainValue::Int(1)), "memory only: from 0 after a restart");
}

/// `flush`: after everything read before is committed; `sync` forces the
/// commit to flash.
#[test]
fn flush_answers_after_the_commit_and_sync_forces_flash() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    a.set("var/hw.t", 1.0).checkpoint();
    for sync in [false, true] {
        let (tx, rx) = std::sync::mpsc::channel();
        rig.ds.flush(sync, Box::new(move |r| tx.send(r).unwrap()));
        assert!(rx.try_recv().is_err());
        assert_eq!(rig.ds.inspect(|b| b.plan().sync), sync);
        rig.ds.commit_now().unwrap();
        rx.try_recv().unwrap().unwrap();
    }
    assert_eq!(rig.stored(DEV)["var/hw.t"], PlainValue::Float(1.0));
    assert!(!rig.ds.inspect(|b| b.plan().sync), "sync only for its commit");
}

/// Transactional events (a script's `deactivate()`) are stored with their
/// connection's checkpoint, at its stamp, and dropped if the connection
/// ends without one; immediate events go at once.
#[test]
fn transactional_events_wait_for_their_connections_checkpoint() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let s = connect(&rig, 11, DEV, "script:a");
    let c = connect(&rig, 10, DEV, "lifecycle");
    s.tx_event("t1");
    assert!(events_in(&sub.take()).is_empty(), "not relayed before its checkpoint");
    s.set("var/a.x", 1i64).checkpoint();
    assert_eq!(events_in(&sub.take()), vec!["t1".to_string()]);
    s.tx_event("t3");
    rig.clock.advance(Duration::from_millis(5));
    c.event("mid");
    rig.clock.advance(Duration::from_millis(5));
    s.checkpoint();
    assert_eq!(events_in(&sub.take()), vec!["mid".to_string(), "t3".to_string()]);
    c.event("now");
    s.tx_event("t2");
    s.end();
    assert_eq!(events_in(&sub.take()), vec!["now".to_string()]);
    rig.ds.commit_now().unwrap();
    let ev: Vec<String> = rig.events(DEV).into_iter().map(|e| e.1).collect();
    assert_eq!(ev, vec!["t1".to_string(), "mid".to_string(), "t3".to_string(), "now".to_string()]);
    let t: Vec<i64> = rig
        .reader()
        .connection()
        .prepare("SELECT t_exp FROM records WHERE kind = 1 ORDER BY seq")
        .unwrap()
        .query_map([], |r| r.get::<_, f64>(0))
        .unwrap()
        .map(|t| (t.unwrap() * 1000.0).round() as i64)
        .collect();
    assert_eq!(t, vec![0, 5, 10, 10], "the event's stamp (ms); a transactional one its checkpoint's");
}

/// Stored items get the experiment time of their source stamps through
/// this boot's row: boot time plus its offset. Items of no experiment get
/// none.
#[test]
fn times_are_the_experiment_time_of_this_boots_row() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    rig.clock.advance(Duration::from_millis(2500));
    let idle = connect(&rig, 11, DEV2, "lifecycle");
    idle.event("idle");
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.event("e1").set("var/a.x", 1i64).checkpoint();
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
    // The device time is the highest experiment time of its checkpoints
    // (review G7): an older stamp doesn't take it back.
    c.ds.checkpoint(10, CheckpointArgs { stamp: rig.now() - 1_000_000, dropped: 0 });
    assert_eq!(rig.ds.inspect(|b| b.device_time(&Some(dev(DEV)))), Some(2.5));
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.reader().state_commit(&dev(DEV)).unwrap().unwrap().t_exp, Some(2.5));
}

/// A new boot (a reboot of the virtual clock): the datalogger, opening the
/// experiment at its start, writes the boot's row before it stores
/// anything (the only writer of the time base, design.md 8.1); items
/// continue from the highest stored time, a repeated `open_experiment`
/// answers the same row, and the old row stays as it is.
#[test]
fn a_new_boot_continues_from_its_row() {
    let mut rig = Rig::new();
    let c = connect(&rig, 10, DEV, "lifecycle");
    rig.clock.advance(Duration::from_secs(10));
    c.set("var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    rig.clock.reboot();
    rig.clock.advance(Duration::from_secs(30));
    rig.restart();
    let tb = rig.time_base();
    assert_eq!(tb.len(), 2);
    assert_eq!((tb[1].segment, tb[1].exp, tb[1].boot, tb[1].real), (1, 10.0, 0.0, None));
    assert_eq!(tb[1].boot_id, rig.clock.boot_id());
    let opened = rig.ds.open_experiment(&rig.folder).unwrap();
    assert_eq!((opened.id, opened.segment, opened.time_offset_s), (rig.id, 1, 10.0));
    assert_eq!(rig.time_base().len(), 2, "a repeated open writes nothing");
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.set("var/a.x", 2i64).checkpoint();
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
    TimeBaseRow { segment: 0, exp: 0.0, boot, real: Some(meta().created.plus(Duration::from_secs(100))), boot_id: tb[0].boot_id.clone() }
}

/// Anchoring: a floating row of this boot gets its real time when the
/// clock turns trusted, back-projected to the row's instant; again when
/// the clock is set while trusted (the last anchor wins); not while it is
/// untrusted, and never an old boot's row.
#[test]
fn the_current_row_is_anchored_on_trust_and_on_a_clock_setting() {
    let mut rig = Rig::new();
    rig.clock.reboot();
    rig.clock.advance(Duration::from_secs(20));
    rig.restart();
    let old = rig.time_base()[0].clone();
    // Not trusted: a clock setting changes nothing.
    rig.system_time(false);
    rig.clock.set_system_time(EpochMs(1_900_000_000_000)).unwrap();
    rig.ds.clock_was_set();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, None);
    // Trusted: anchored at the row's instant, 20 s of boot time ago.
    rig.clock.advance(Duration::from_secs(5));
    rig.system_time(true);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_000_000 - 20_000)), "back-projected: the setting was 20 s into the boot");
    // The clock is set while trusted (an NTP step, a user's setting): again.
    rig.clock.advance(Duration::from_secs(5));
    rig.clock.set_system_time(EpochMs(1_900_000_100_000)).unwrap();
    rig.ds.clock_was_set();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_100_000 - 30_000)), "the last anchor wins");
    assert_eq!(rig.time_base()[0], old, "an old boot's row is never touched");
    // A datalogger restart while trusted with the row anchored: nothing new.
    rig.restart();
    rig.system_time(true);
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.time_base()[1].real, Some(EpochMs(1_900_000_070_000)));
}

/// A new boot's row written while the clock is trusted already is
/// anchored at once.
#[test]
fn a_new_row_under_a_trusted_clock_is_anchored_at_once() {
    let mut rig = Rig::new();
    rig.clock.reboot();
    rig.clock.advance(Duration::from_secs(7));
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    rig.system_time(true);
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
/// timesyncd is started again (its unit state is not changed); `timedatectl` then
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
    let mut m = meta();
    m.created = clock.wall();
    drop(ManagerDb::create(&p, &m, &script_files(), &[]).unwrap());
    let ds = Datalogger::new(clock.clone(), cfg);
    ds.open_experiment(&folder).unwrap();
    let start = chibio_store_read::DbReader::open(&p).unwrap().time_base().unwrap().rows[0].clone();
    ds.spawn_clock_watch().expect("the clock watch");
    system_time(&ds, true);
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
        let c = connect(&rig, 10, DEV, "lifecycle");
        rig.clock.advance(Duration::from_secs(100));
        c.event("a").event("b").checkpoint();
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
    connect(&rig, 10, DEV, "lifecycle").event("c").checkpoint().end();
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
    connect(&rig, 10, DEV, "lifecycle").set("var/a.x", 1i64).checkpoint();
    for _ in 0..2 {
        let items = rig.ds.snapshot(&ListenRequest::default());
        assert_eq!(items[0], StreamItem::Reset);
        assert!(matches!(items[1], StreamItem::Start { .. }));
        assert!(matches!(&items[2], StreamItem::DeviceStart(d) if d.device == dev(DEV) && d.connected));
        assert!(values_of(&items).contains(&("var/a.x".into(), Some(PlainValue::Int(1)))));
        assert!(items.iter().any(|i| matches!(i, StreamItem::Checkpoint(_))));
    }
}

/// `Connection` items: when a device's first sender connection opens and
/// its last ends; an owner's connection of the same name replaces only its
/// old one.
#[test]
fn connection_items_follow_the_devices_first_and_last_connection() {
    let rig = Rig::new();
    let sub = listen(&rig.ds);
    let conns = |items: Vec<StreamItem>| -> Vec<bool> {
        items.into_iter().filter_map(|i| if let StreamItem::Connection { connected, .. } = i { Some(connected) } else { None }).collect()
    };
    connect(&rig, 10, DEV, "lifecycle");
    connect(&rig, 11, DEV, "script:s");
    assert_eq!(conns(sub.take()), vec![true]);
    assert_eq!(rig.ds.hello(12, &format!("reactor-{DEV}/script:s")), vec![11]);
    rig.ds.closed(11);
    rig.ds.closed(10);
    assert!(conns(sub.take()).is_empty());
    rig.ds.closed(12);
    assert_eq!(conns(sub.take()), vec![false]);
    // Calls and subscriptions are no senders.
    assert!(rig.ds.hello(13, "chibioctl").is_empty());
    assert!(!rig.ds.inspect(|b| b.is_sender(13)));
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
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.set("var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    let stored_before = rig.seqs(DEV);
    // An event and a history row, and a flush waiting for their commit.
    c.event("e1").set("var/a.x", 2i64).checkpoint();
    let (tx, rx) = std::sync::mpsc::channel();
    rig.ds.flush(false, Box::new(move |r| tx.send(r).unwrap()));
    {
        let _b = Blocker::new(&rig);
        assert!(rig.ds.commit_now().is_err());
        // Never tried again; the flush fails; the device goes on.
        assert!(!rig.ds.inspect(|b| b.commit_wanted()), "a failed commit is not retried");
        assert!(rx.try_recv().unwrap().is_err(), "the flush fails with its commit");
        c.set("var/a.x", 3i64).checkpoint();
        assert_eq!(rig.live(DEV)["var/a.x"], int(3));
        assert!(!rig.ds.health().healthy);
    }
    // The next trigger commits the keys (still dirty), with a records_lost
    // event for the dropped rows.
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
}

/// Two failed commits in a row: the second loses the `records_lost` event
/// of the first, whose losses are then reported by the next one (device
/// stress, 2026-12-22: an unmarked `seq` gap after a long database lock).
#[test]
fn losses_of_a_lost_records_lost_event_are_reported_again() {
    let rig = Rig::new();
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.set("var/a.x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    c.event("e1").set("var/a.x", 2i64).checkpoint();
    {
        let _b = Blocker::new(&rig);
        assert!(rig.ds.commit_now().is_err());
        c.event("e2").set("var/a.x", 3i64).checkpoint();
        // This commit carries the records_lost event of the first one.
        assert!(rig.ds.commit_now().is_err());
    }
    rig.ds.commit_now().unwrap();
    let lost = rig.lost(DEV);
    assert_eq!(lost.len(), 1, "{lost:?}");
    let seqs = rig.seqs(DEV);
    for w in seqs.windows(2) {
        for s in w[0] + 1..w[1] {
            assert!(lost.iter().any(|l| (l.first_seq.unwrap()..=l.last_seq.unwrap()).contains(&s)), "seq {s} lost and not marked: {seqs:?} {lost:?}");
        }
    }
    // 2 + 2 rows and the lost records_lost event.
    assert_eq!(lost[0].count, Some(5), "{lost:?}");
}

/// After lost history rows each owner's next row is a full row.
#[test]
fn after_lost_history_rows_each_owner_writes_a_full_row() {
    let rig = Rig::new();
    let a = connect(&rig, 10, DEV, "adapters");
    let b = connect(&rig, 11, DEV, "script:s");
    a.set("var/hw.t", 1.0).set("var/hw.u", 1.0).checkpoint();
    b.set("var/s.x", 1.0).set("var/s.y", 1.0).checkpoint();
    rig.ds.commit_now().unwrap();
    a.set("var/hw.t", 2.0).checkpoint();
    {
        let _b = Blocker::new(&rig);
        assert!(rig.ds.commit_now().is_err());
    }
    a.set("var/hw.t", 3.0).checkpoint();
    b.set("var/s.x", 3.0).checkpoint();
    rig.ds.commit_now().unwrap();
    let rows = rig.rows(DEV);
    let names = |r: &HistRow| r.2.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    let n = rows.len();
    assert_eq!(names(&rows[n - 2]), vec!["hw.t", "hw.u"]);
    assert_eq!(names(&rows[n - 1]), vec!["s.x", "s.y"]);
}

#[test]
fn a_full_queue_drops_and_counts_and_never_stops_reading() {
    let rig = Rig::new();
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.checkpoint();
    let big = "x".repeat(1000);
    let mut n = 0;
    while !rig.ds.full() {
        let r = EventRecord::immediate("t", "e", serde_json::json!({ "x": big })).in_experiment(Some(rig.id));
        rig.ds.event(10, EventBatch { records: vec![r] });
        n += 1;
        assert!(n < 100_000);
    }
    assert!(!rig.ds.health().healthy);
    // Beyond the bound: events and history rows are dropped (counted),
    // values still taken; waiting values replace each other.
    for _ in 0..10 {
        c.event("dropped");
    }
    let before = rig.ds.inspect(|b| b.bytes());
    for i in 0..1000i64 {
        c.set("var/a.x", i);
    }
    assert!(rig.ds.inspect(|b| b.bytes()) < before + 1000, "waiting values replace each other");
    c.checkpoint();
    for i in 0..100i64 {
        c.set("var/a.x", 1000 + i).checkpoint();
    }
    rig.ds.commit_now().unwrap();
    assert!(!rig.ds.full());
    assert_eq!(rig.live(DEV)["var/a.x"], int(1099));
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.stored(DEV)["var/a.x"], PlainValue::Int(1099));
    let ev = rig.events(DEV);
    assert_eq!(ev.iter().filter(|e| e.1 == "e").count(), n);
    assert!(!ev.iter().any(|e| e.1 == "dropped"));
    let lost = rig.lost(DEV);
    assert_eq!(lost.len(), 1, "{lost:?}");
    // The ten events, and the history rows that found the queue full.
    assert!(lost[0].count.unwrap() >= 111 && lost[0].first_seq.is_none(), "{lost:?}");
}

/// A new experiment with the same reactor processes: what they send tagged
/// with the old experiment's id is not stored in the new one; the values
/// tagged with the new id (the reactor re-tags its values at a first
/// start's `run`) are, each owner's first row with every one of them. The new experiment's
/// first time base row is the datalogger's, at its creation.
#[test]
fn a_new_experiment_stores_only_its_own_items() {
    let rig = Rig::new();
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.set("var/a.x", 1i64).set("var/a.y", 2i64).checkpoint();
    c.set("var/a.x", 3i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert_eq!(rig.history(DEV).len(), 3);
    rig.ds.close_experiment(&rig.folder).unwrap();
    let mut m = meta_now(&rig.clock);
    m.folder = "2026-12-10T08-00-00_second".into();
    m.id = ExperimentId::from_bits(0xb);
    let p = rig.ds.config().db_path(&m.folder);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    drop(ManagerDb::create(&p, &m, &script_files(), &[]).unwrap());
    rig.clock.advance(Duration::from_secs(3));
    let opened = rig.ds.open_experiment(&m.folder).unwrap();
    assert_eq!((opened.id, opened.segment), (m.id, 0));
    assert!((opened.time_offset_s + rig.clock.boot_ns() as f64 / 1e9 - 3.0).abs() < 1e-6, "time 0 at the creation: {opened:?}");
    c.plain("status/x", 1i64).checkpoint();
    rig.ds.commit_now().unwrap();
    assert!(rig.history_in(&m.folder, DEV).is_empty(), "the old experiment's items stay out");
    c.tagged(Some(m.id)).set("var/a.x", 3i64).set("var/a.y", 2i64).checkpoint();
    rig.ds.commit_now().unwrap();
    let h: Vec<(String, Option<f64>)> = rig.history_in(&m.folder, DEV).into_iter().map(|(_, n, v)| (n, v)).collect();
    assert_eq!(h, vec![("a.x".into(), Some(3.0)), ("a.y".into(), Some(2.0))], "B's first row has every record variable");
}

#[test]
fn a_non_finite_history_value_gets_no_value() {
    let rig = Rig::new();
    let c = connect(&rig, 10, DEV, "lifecycle");
    c.set("var/a.x", 1.0).checkpoint();
    c.set("var/a.x", f64::NAN).set("var/a.y", 2.0).checkpoint();
    rig.ds.commit_now().unwrap();
    let h: Vec<(String, Option<f64>)> = rig.history(DEV).into_iter().map(|(_, n, v)| (n, v)).collect();
    assert_eq!(h, vec![("a.x".into(), Some(1.0)), ("a.y".into(), Some(2.0))], "no NULL for a.x: {h:?}");
}

#[test]
fn system_events_are_stored_only_with_an_experiment_open() {
    let rig = Rig::new();
    rig.ds.hello(99, "supervisor/watch");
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

/// After a reboot every stored item has experiment time (review finding
/// 2): the datalogger writes the new boot's row when it opens the
/// experiment, before it stores anything; what arrives before it opens it
/// is relayed only.
#[test]
fn after_a_reboot_nothing_is_stored_without_experiment_time() {
    let mut rig = Rig::new();
    let c = connect(&rig, 10, DEV, "adapters");
    rig.clock.advance(Duration::from_secs(10));
    c.set("var/hw.stir.level", 0.5f64).checkpoint();
    rig.ds.commit_now().unwrap();
    rig.clock.reboot();
    rig.clock.advance(Duration::from_secs(5));
    // A new datalogger: a reactor is faster than its open.
    let cfg = rig.ds.config().clone();
    rig.ds = Datalogger::new(rig.clock.clone(), cfg);
    let c = connect(&rig, 11, DEV, "adapters");
    c.set("var/hw.stir.level", 0.6f64).event("early").checkpoint();
    rig.ds.open_experiment(&rig.folder).unwrap();
    c.set("var/hw.stir.level", 0.7f64).event("heater_locked").checkpoint();
    rig.ds.commit_now().unwrap();
    let rows: Vec<(i64, i64, Option<f64>)> = rig
        .reader()
        .connection()
        .prepare("SELECT seq, kind, t_exp FROM records ORDER BY seq")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<std::result::Result<_, _>>()
        .unwrap();
    assert!(rows.iter().all(|r| r.2.is_some()), "rows without experiment time: {rows:?}");
    assert_eq!(rig.events(DEV).into_iter().map(|e| e.1).filter(|e| e != RECORDS_LOST).collect::<Vec<_>>(), vec!["heater_locked"]);
    assert_eq!(rig.stored(DEV)["var/hw.stir.level"], PlainValue::Float(0.7));
    assert_eq!(rig.time_base().len(), 2);
}
