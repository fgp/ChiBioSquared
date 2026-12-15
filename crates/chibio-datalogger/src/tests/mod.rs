//! Tests of the datalogger core (no transport). The multi-process crash test
//! is in `crash`.

mod crash;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::data::{Record, RecordBody, RecordsLost, RecordsLostReason, events};
use chibio_api::vars::Value;
use chibio_clock::{EpochMs, VirtualClock};
use chibio_store_read::{
    AppendBatch, DbReader, DeviceStart, ForcedCommit, ListenRequest, StatePublish, StreamItem,
};

use crate::db::tests::{DEV_A, DEV_B, ckpt_after, create_db, dev, run_config, sample};
use crate::db::db_path;
use crate::items::{MAX_ITEM_BYTES, encoded_len};
use crate::{Datalogger, DataloggerConfig, Delivery, Item, Subscriber};

pub(crate) const FOLDER: &str = "2026-12-09T08-00-00_test";

/// A data root with one experiment database.
pub(crate) fn data_root(dir: &Path) -> DataloggerConfig {
    let cfg = DataloggerConfig::new(dir);
    let p = cfg.db_path(FOLDER);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    drop(create_db(&p));
    cfg
}

struct Rig {
    _tmp: tempfile::TempDir,
    clock: Arc<VirtualClock>,
    ds: Arc<Datalogger>,
    cfg: DataloggerConfig,
}

fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    let clock = VirtualClock::new(EpochMs(1_796_800_000_000));
    let ds = Datalogger::new(clock.clone(), cfg.clone());
    ds.open_experiment(FOLDER).unwrap();
    Rig { _tmp: tmp, clock, ds, cfg }
}

impl Rig {
    /// A datalogger restarted on the same data (the old one is dropped
    /// without committing: a crash).
    fn restart(&mut self) {
        self.ds = Datalogger::new(self.clock.clone(), self.cfg.clone());
        self.ds.open_experiment(FOLDER).unwrap();
    }

    fn db_records(&self, d: &str) -> Vec<Record> {
        DbReader::open(&self.cfg.db_path(FOLDER)).unwrap().records(&dev(d), 0, None).unwrap()
    }

    fn append(&self, d: &str, seqs: impl IntoIterator<Item = u64>) {
        self.ds.append(batch(d, seqs));
    }
}

fn batch(d: &str, seqs: impl IntoIterator<Item = u64>) -> AppendBatch {
    AppendBatch {
        device: dev(d),
        folder: FOLDER.into(),
        records: seqs.into_iter().map(|s| sample(s, &[("a.x", Value::Float(s as f64))])).collect(),
        checkpoint: None,
    }
}

fn seqs(recs: &[Record]) -> Vec<u64> {
    recs.iter().map(|r| r.seq).collect()
}

/// `seq` strictly increasing, gaps only after a marker that accounts for
/// them.
fn assert_gaps_marked(recs: &[Record]) {
    let mut covered = 0;
    for r in recs {
        assert_eq!(r.seq, covered + 1, "unmarked gap before {}", r.seq);
        covered = RecordsLost::covered_by(r);
    }
}

/// A subscriber that keeps what it gets, up to `capacity` items.
#[derive(Clone)]
struct Collect {
    items: Arc<Mutex<Vec<StreamItem>>>,
    capacity: usize,
}

impl Collect {
    fn new(capacity: usize) -> Collect {
        Collect { items: Arc::new(Mutex::new(Vec::new())), capacity }
    }
    fn take(&self) -> Vec<StreamItem> {
        std::mem::take(&mut *self.items.lock().unwrap())
    }
}

impl Subscriber for Collect {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery {
        let mut items = self.items.lock().unwrap();
        if items.len() >= self.capacity {
            return Delivery::Full;
        }
        items.push(item.get().clone());
        Delivery::Sent
    }
}

/// The records of `Records` items, in order.
fn records_of(items: &[StreamItem]) -> Vec<u64> {
    items
        .iter()
        .flat_map(|i| match i {
            StreamItem::Records { records, .. } => seqs(records),
            _ => Vec::new(),
        })
        .collect()
}

fn start_of(items: &[StreamItem], d: &str) -> DeviceStart {
    match &items[0] {
        StreamItem::Start { devices, .. } => devices.iter().find(|s| s.device == dev(d)).cloned().unwrap(),
        i => panic!("not a start: {i:?}"),
    }
}

#[test]
fn gaps_are_marked_and_duplicates_dropped() {
    let mut r = rig();
    r.append(DEV_A, 1..=3);
    r.append(DEV_A, [2, 3]); // duplicates
    r.append(DEV_A, [6]); // 4 and 5 lost on the way
    r.ds.commit_now().unwrap();
    let recs = r.db_records(DEV_A);
    assert_eq!(seqs(&recs), vec![1, 2, 3, 4, 6]);
    assert_gaps_marked(&recs);
    let m = &recs[3];
    assert_eq!(RecordsLost::of(m), Some(RecordsLost { from: 4, to: 5, reason: RecordsLostReason::DataloggerUnreachable }));
    assert_eq!(m.t_exp, recs[4].t_exp);
    assert!(matches!(&m.body, RecordBody::Event { event, .. } if event == events::RECORDS_LOST));

    // Held but not committed: lost in a crash of the datalogger.
    r.append(DEV_A, [7, 8]);
    r.restart();
    // The reactor runs on: 9 is next; 7 and 8 are lost, and 5 is old.
    r.append(DEV_A, [5, 9]);
    r.ds.commit_now().unwrap();
    let recs = r.db_records(DEV_A);
    assert_eq!(seqs(&recs), vec![1, 2, 3, 4, 6, 7, 9]);
    assert_gaps_marked(&recs);
    assert_eq!(RecordsLost::of(&recs[5]), Some(RecordsLost { from: 7, to: 8, reason: RecordsLostReason::DataloggerRestart }));
    // A later gap in the same process is "unreachable" again.
    r.append(DEV_A, [11]);
    r.ds.commit_now().unwrap();
    let recs = r.db_records(DEV_A);
    assert_eq!(RecordsLost::of(&recs[7]).unwrap().reason, RecordsLostReason::DataloggerUnreachable);
    assert_eq!(r.ds.health().devices[0].committed_seq, 11);
}

#[test]
fn bad_records_become_record_dropped_and_other_experiments_are_refused() {
    let r = rig();
    let mut b = batch(DEV_A, [1]);
    b.records[0].t_exp = f64::NAN;
    r.ds.append(b);
    let mut other = batch(DEV_A, [2]);
    other.folder = "another".into();
    r.ds.append(other);
    r.ds.commit_now().unwrap();
    let recs = r.db_records(DEV_A);
    assert_eq!(seqs(&recs), vec![1]);
    assert!(matches!(&recs[0].body, RecordBody::Event { event, .. } if event == events::RECORD_DROPPED));
}

#[test]
fn one_commit_for_all_devices_with_their_checkpoints() {
    let r = rig();
    let mut a = batch(DEV_A, 1..=3);
    a.checkpoint = Some(ckpt_after(3, 10, 1));
    r.ds.append(a);
    // B's checkpoint is ahead of its records: it waits for them.
    let mut b = batch(DEV_B, 1..=2);
    b.checkpoint = Some(ckpt_after(4, 20, 2));
    r.ds.append(b);
    r.ds.commit_now().unwrap();
    let rd = DbReader::open(&r.cfg.db_path(FOLDER)).unwrap();
    assert_eq!((rd.last_seq(&dev(DEV_A)).unwrap(), rd.last_seq(&dev(DEV_B)).unwrap()), (3, 2));
    assert_eq!(rd.checkpoint(&dev(DEV_A)).unwrap().unwrap().last_record_seq, 3);
    assert_eq!(rd.checkpoint(&dev(DEV_B)).unwrap(), None);
    r.append(DEV_B, 3..=5);
    r.ds.commit_now().unwrap();
    let c = rd.checkpoint(&dev(DEV_B)).unwrap().unwrap();
    assert_eq!((c.last_record_seq, c.data.run.elapsed_s), (4, 2.0));
    // Nothing left to commit: the checkpoints are not written again.
    let h = r.ds.health();
    assert!(h.alerts.is_empty());
    assert!(h.devices.iter().all(|d| d.uncommitted == 0));
}

/// The number of commits in a WAL file: frames whose header has a non-zero
/// "database size after commit" (the WAL format of sqlite.org/fileformat).
fn wal_commits(db: &Path) -> usize {
    let mut p = db.as_os_str().to_owned();
    p.push("-wal");
    let wal = std::fs::read(std::path::PathBuf::from(p)).unwrap_or_default();
    if wal.len() < 32 {
        return 0;
    }
    let page = u32::from_be_bytes(wal[8..12].try_into().unwrap()) as usize;
    wal[32..].chunks(24 + page).filter(|f| f.len() >= 8 && f[4..8] != [0, 0, 0, 0]).count()
}

#[test]
fn a_single_transaction_for_all_devices() {
    let r = rig();
    let p = r.cfg.db_path(FOLDER);
    r.append(DEV_A, 1..=2);
    r.append(DEV_B, 1..=2);
    let mut a = batch(DEV_A, [3]);
    a.checkpoint = Some(ckpt_after(3, 1, 1));
    r.ds.append(a);
    let conn = rusqlite::Connection::open(&p).unwrap();
    let _: (i64, i64, i64) =
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?))).unwrap();
    assert_eq!(wal_commits(&p), 0);
    r.ds.commit_now().unwrap();
    assert_eq!(wal_commits(&p), 1, "one transaction for both devices and the checkpoint");
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3]);
    assert_eq!(seqs(&r.db_records(DEV_B)), vec![1, 2]);
}

#[test]
fn the_committer_never_holds_the_board_while_it_writes() {
    let r = rig();
    r.append(DEV_A, 1..=5);
    // Another connection holds the write lock: the commit waits in SQLite.
    let blocker = rusqlite::Connection::open(r.cfg.db_path(FOLDER)).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let ds = r.ds.clone();
    let committing = std::thread::spawn(move || ds.commit_now());
    std::thread::sleep(Duration::from_millis(300));
    assert!(!committing.is_finished(), "the commit should be waiting for the write lock");
    // Meanwhile everything that takes only the board goes through at once.
    let sub = Collect::new(1000);
    let t0 = Instant::now();
    for s in 6..=50 {
        r.append(DEV_A, [s]);
    }
    r.ds.publish(StatePublish {
        device: dev(DEV_A),
        version: 1,
        full: true,
        variables: vec![],
        status: None,
        script_states: vec![],
    });
    let id = r.ds.listen(&ListenRequest { state: true, ..Default::default() }, Box::new(sub.clone()));
    let h = r.ds.health();
    let took = t0.elapsed();
    assert!(took < Duration::from_millis(200), "board calls took {took:?} during a commit");
    assert!(id.is_some());
    assert_eq!(h.devices[0].last_seq, 50);
    assert_eq!(records_of(&sub.take()), (1..=50).collect::<Vec<_>>());
    blocker.execute_batch("ROLLBACK").unwrap();
    committing.join().unwrap().unwrap();
    // The commit took what it had copied (1..=5); the rest follows.
    assert_eq!(seqs(&r.db_records(DEV_A)), (1..=5).collect::<Vec<_>>());
    r.ds.commit_now().unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)), (1..=50).collect::<Vec<_>>());
}

#[test]
fn a_failing_commit_keeps_the_data_and_raises_an_alert() {
    let r = rig();
    r.append(DEV_A, 1..=3);
    let blocker = rusqlite::Connection::open(r.cfg.db_path(FOLDER)).unwrap();
    blocker.busy_timeout(Duration::from_secs(5)).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(r.ds.commit_now().is_err()); // waits the busy timeout (5 s)
    let h = r.ds.health();
    assert_eq!(h.alerts.len(), 1, "{h:?}");
    assert_eq!(h.devices[0].uncommitted, 3);
    blocker.execute_batch("ROLLBACK").unwrap();
    r.ds.commit_now().unwrap();
    assert!(r.ds.health().alerts.is_empty());
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3]);
}

#[test]
fn the_window_covers_two_commits() {
    let r = rig();
    let interval = r.cfg.commit_interval;
    for s in 1..=4 {
        r.append(DEV_A, [s]);
        r.ds.commit_now().unwrap();
        if s < 4 {
            r.clock.advance(interval);
        }
    }
    // Committed at 0, 60, 120 and 180 s: the window (120 s) still has 2..4.
    assert_eq!(r.ds.held(&dev(DEV_A)), (vec![2, 3, 4], vec![]));
    let (start, backlog) = r.ds.snapshot(&ListenRequest::default());
    let st = start_of(&[start], DEV_A);
    assert_eq!((st.first_seq_held, st.last_seq, st.committed_seq, st.covered), (2, 4, 4, false));
    assert_eq!(records_of(&backlog), vec![2, 3, 4]);
    // From 1 on (the database's highest when the client read it), covered.
    let req = ListenRequest { after: [(dev(DEV_A), 1)].into(), ..Default::default() };
    let (start, backlog) = r.ds.snapshot(&req);
    assert!(start_of(&[start], DEV_A).covered);
    assert_eq!(records_of(&backlog), vec![2, 3, 4]);
    // A client that read the database's highest seq just before a commit
    // finds the rest on the board after two more commits.
    r.append(DEV_A, [5]);
    r.clock.advance(interval);
    r.ds.commit_now().unwrap();
    let req = ListenRequest { after: [(dev(DEV_A), 2)].into(), ..Default::default() };
    let (start, backlog) = r.ds.snapshot(&req);
    assert!(start_of(&[start], DEV_A).covered);
    assert_eq!(records_of(&backlog), vec![3, 4, 5]);
}

#[test]
fn listen_start_snapshot_backlog_then_live() {
    let r = rig();
    r.append(DEV_A, 1..=3);
    r.ds.commit_now().unwrap();
    r.append(DEV_A, 4..=5);
    r.append(DEV_B, 1..=1);
    let var = |name: &str, v: f64| {
        use chibio_api::vars::{Owner, VarEntry, VarKind, VarMeta, VarName, VarType};
        VarEntry {
            meta: VarMeta {
                name: VarName::new(name).unwrap(),
                kind: VarKind::Bidirectional,
                ty: VarType::Float,
                unit: None,
                min: None,
                max: None,
                default: Value::Float(0.0),
                writable: true,
                record: false,
                persist: false,
                role: None,
                owner: Owner::Script("a".into()),
                controlled_by: None,
                description: None,
                label: None,
                group: None,
                advanced: false,
                choices: Vec::new(),
                step: None,
                precision: None,
                plot: None,
                overview: false,
            },
            value: Value::Float(v),
            updated: None,
        }
    };
    r.ds.publish(StatePublish {
        device: dev(DEV_A),
        version: 1,
        full: true,
        variables: vec![var("a.x", 1.0), var("a.y", 2.0)],
        status: None,
        script_states: vec![],
    });
    r.ds.publish(StatePublish {
        device: dev(DEV_A),
        version: 2,
        full: false,
        variables: vec![var("a.y", 3.0)],
        status: None,
        script_states: vec![("s".into(), serde_json::Map::new())],
    });
    let sub = Collect::new(1000);
    let req = ListenRequest { devices: Some(vec![dev(DEV_A)]), after: [(dev(DEV_A), 2)].into(), state: true };
    r.ds.listen(&req, Box::new(sub.clone())).unwrap();
    let items = sub.take();
    let StreamItem::Start { incarnation, devices } = &items[0] else { panic!() };
    assert_eq!(*incarnation, r.ds.incarnation());
    assert_eq!(
        devices,
        &vec![DeviceStart {
            device: dev(DEV_A),
            first_seq_held: 1,
            last_seq: 5,
            committed_seq: 3,
            connected: true,
            covered: true
        }]
    );
    // The merged state: latest value wins.
    let StreamItem::State(s) = &items[1] else { panic!("{:?}", items[1]) };
    assert!(s.full);
    assert_eq!(s.version, 2);
    let vals: Vec<(String, Value)> =
        s.variables.iter().map(|v| (v.meta.name.as_str().to_string(), v.value.clone())).collect();
    assert_eq!(vals, vec![("a.x".into(), Value::Float(1.0)), ("a.y".into(), Value::Float(3.0))]);
    assert_eq!(s.script_states.len(), 1);
    // The backlog above `after`, then nothing of B (not asked for).
    assert_eq!(records_of(&items[2..]), vec![3, 4, 5]);
    assert_eq!(items.len(), 3);

    // Live: records, then their commit; B's are filtered out.
    r.append(DEV_A, [5, 6]); // 5 is a duplicate: dropped, not sent again
    r.append(DEV_B, [2]);
    r.ds.commit_now().unwrap();
    let items = sub.take();
    assert_eq!(records_of(&items), vec![6]);
    assert_eq!(items.last(), Some(&StreamItem::Committed { device: dev(DEV_A), committed_seq: 6 }));
    // Connection and Gone.
    r.ds.set_connected(&dev(DEV_A), false);
    assert_eq!(sub.take(), vec![StreamItem::Connection { device: dev(DEV_A), connected: false }]);
    let mut health: chibio_api::control::SystemHealth = system_health();
    health.reactors = vec![];
    let entry = |d: &str| chibio_api::control::ReactorEntry {
        device_id: dev(d),
        slot: None,
        name: None,
        hal_state: chibio_api::hal::DeviceState::Ready,
        process: chibio_api::control::ProcessState::Stopped,
        socket: String::new(),
        run_state: None,
    };
    r.ds.publish_system(chibio_store_read::SystemPublish { health: health.clone(), reactors: vec![entry(DEV_A)] });
    assert!(matches!(&sub.take()[..], [StreamItem::System(_)]));
    r.ds.publish_system(chibio_store_read::SystemPublish { health, reactors: vec![] });
    let items = sub.take();
    assert_eq!(items[0], StreamItem::Gone { device: dev(DEV_A) });
    // A client that kept the highest seq it got starts after it: no duplicates.
    let req = ListenRequest { devices: Some(vec![dev(DEV_A)]), after: [(dev(DEV_A), 6)].into(), state: false };
    let (_, backlog) = r.ds.snapshot(&req);
    assert!(records_of(&backlog).is_empty());
}

fn system_health() -> chibio_api::control::SystemHealth {
    chibio_api::control::SystemHealth {
        hal_process: chibio_api::control::ProcessState::Stopped,
        hal: None,
        hal_info: None,
        reactors: vec![],
        time: chibio_api::time::TimeStatus {
            trust: chibio_api::time::ClockTrust::Synced,
            now: EpochMs(0),
            unconfirmed_since: None,
            newest_commit_wall: None,
            ntp_synchronized: true,
            last_confirmation: None,
        },
        experiment: None,
        supervisor_uptime_s: 1.0,
        version: "test".into(),
    }
}

#[test]
fn a_slow_subscriber_is_dropped_and_catches_up_with_a_new_listen() {
    let r = rig();
    r.append(DEV_A, 1..=3);
    // Takes 3 items: Start and the backlog (one item), then one live item.
    let sub = Collect::new(3);
    let id = r.ds.listen(&ListenRequest::default(), Box::new(sub.clone()));
    assert!(id.is_some());
    r.append(DEV_A, [4]);
    r.append(DEV_A, [5]); // full: dropped
    assert_eq!(r.ds.health().subscribers, 0);
    r.append(DEV_A, [6]);
    let got = sub.take();
    let last = *records_of(&got).last().unwrap();
    assert_eq!(last, 4);
    // It listens again from what it has, and makes progress.
    let sub2 = Collect::new(100);
    let req = ListenRequest { after: [(dev(DEV_A), last)].into(), ..Default::default() };
    r.ds.listen(&req, Box::new(sub2.clone())).unwrap();
    assert_eq!(records_of(&sub2.take()), vec![5, 6]);

    // A subscriber that cannot even take its opening is not registered.
    let tiny = Collect::new(1);
    assert!(r.ds.listen(&ListenRequest::default(), Box::new(tiny.clone())).is_none());
    assert_eq!(tiny.take().len(), 1);
    assert_eq!(r.ds.health().subscribers, 1);
}

#[test]
fn items_stay_below_the_message_limit() {
    let r = rig();
    let big = "x".repeat(1000);
    let records: Vec<Record> =
        (1..=200).map(|s| sample(s, &[("a.s", Value::String(big.clone()))])).collect();
    r.ds.append(AppendBatch { device: dev(DEV_A), folder: FOLDER.into(), records, checkpoint: None });
    let (_, backlog) = r.ds.snapshot(&ListenRequest::default());
    assert!(backlog.len() > 1, "split");
    for i in &backlog {
        assert!(encoded_len(i) < MAX_ITEM_BYTES, "{} bytes", encoded_len(i));
    }
    assert_eq!(records_of(&backlog), (1..=200).collect::<Vec<_>>());
}

#[test]
fn forced_commits_join_and_leave() {
    let r = rig();
    let rc = run_config();
    // A join that fails (a run configuration that doesn't match its hash)
    // leaves nothing behind.
    let mut bad = rc.clone();
    bad.scripts[0].sha256 = chibio_store_read::sha256_hex(b"other");
    let fc = |records: Vec<Record>, ck, run_config| ForcedCommit {
        device: dev(DEV_A),
        folder: FOLDER.into(),
        records,
        checkpoint: ck,
        run_config,
        now: EpochMs(5),
    };
    assert!(r.ds.commit(fc(vec![sample(1, &[])], Some(ckpt_after(1, 1, 1)), Some(bad))).is_err());
    assert_eq!(r.ds.held(&dev(DEV_A)), (vec![], vec![]));
    assert_eq!(r.ds.open(&dev(DEV_A), FOLDER).unwrap().last_seq, 0);
    // The join: committed at once, with what else is held.
    r.append(DEV_B, 1..=2);
    let rep = r.ds.commit(fc(vec![sample(1, &[]), sample(2, &[])], Some(ckpt_after(2, 1, 1)), Some(rc.clone()))).unwrap();
    assert_eq!((rep.last_seq, rep.checkpoint_seq), (2, Some(2)));
    assert_eq!(seqs(&r.db_records(DEV_B)), vec![1, 2]);
    let l = r.ds.open(&dev(DEV_A), FOLDER).unwrap();
    assert_eq!((l.last_seq, l.run_config, l.checkpoint.unwrap().written_at), (2, Some(rc), EpochMs(5)));
    // Appends, then a leave whose checkpoint is ahead of what arrived: it
    // fails, and its records stay for the next commit.
    r.append(DEV_A, [3]);
    assert!(r.ds.commit(fc(vec![sample(4, &[])], Some(ckpt_after(9, 1, 1)), None)).is_err());
    assert_eq!(r.ds.held(&dev(DEV_A)).1, vec![3, 4]);
    r.ds.commit_now().unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3, 4]);
    // `open` commits what is held first and reports the highest seen.
    r.append(DEV_A, [5]);
    assert_eq!(r.ds.open(&dev(DEV_A), FOLDER).unwrap().last_seq, 5);
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3, 4, 5]);
    // Another experiment's requests are refused.
    assert!(r.ds.open(&dev(DEV_A), "other").is_err());
    assert!(r.ds.open_experiment("other").is_err());
    assert!(r.ds.open_experiment("../x").is_err());
}

#[test]
fn close_commits_and_stops_taking_records() {
    let r = rig();
    r.append(DEV_A, 1..=2);
    r.ds.close_experiment(FOLDER).unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2]);
    r.append(DEV_A, [3]);
    assert_eq!(r.ds.health().experiment, None);
    assert_eq!(r.ds.held(&dev(DEV_A)), (vec![], vec![]));
    // Reopening continues after the database.
    r.ds.open_experiment(FOLDER).unwrap();
    r.append(DEV_A, [3]);
    r.ds.commit_now().unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3]);
}

#[test]
fn the_committer_commits_every_interval_on_virtual_time() {
    let r = rig();
    r.ds.spawn_committer().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while r.clock.participant_count() == 0 {
        assert!(Instant::now() < deadline, "the committer did not start");
        std::thread::sleep(Duration::from_millis(1));
    }
    r.append(DEV_A, 1..=3);
    r.clock.advance(Duration::from_secs(59));
    assert!(r.db_records(DEV_A).is_empty());
    r.clock.advance(Duration::from_secs(1));
    assert_eq!(seqs(&r.db_records(DEV_A)), vec![1, 2, 3]);
    r.append(DEV_A, [4]);
    r.clock.advance(Duration::from_secs(60));
    assert_eq!(seqs(&r.db_records(DEV_A)).len(), 4);
    // Clean shutdown commits what is left.
    r.append(DEV_A, [5]);
    r.ds.shutdown().unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)).len(), 5);
}

#[test]
fn history_merges_the_database_with_records_held() {
    let r = rig();
    r.append(DEV_A, 1..=3);
    r.ds.commit_now().unwrap();
    r.append(DEV_A, [5, 6]); // 4 lost
    let (_, backlog) = r.ds.snapshot(&ListenRequest::default());
    let recent: Vec<Record> = backlog
        .into_iter()
        .flat_map(|i| match i {
            StreamItem::Records { records, .. } => records,
            _ => vec![],
        })
        .collect();
    let q = chibio_api::control::HistoryQuery {
        names: vec!["a.x".into()],
        from_t_exp: Some(0.0),
        to_t_exp: Some(100.0),
        max_points: 100,
    };
    let h = chibio_store_read::history_with(&db_path(&r.cfg.data_root.join("experiments").join(FOLDER)), &dev(DEV_A), &q, &recent).unwrap();
    let n: u32 = h.series[0].points.iter().map(|p| p.n).sum();
    assert_eq!(n, 5, "1..3 from the database, 5 and 6 from memory");
    assert_eq!(h.last_seq, 6);
}

#[test]
fn catching_up_across_a_commit() {
    let r = rig();
    r.append(DEV_A, 1..=3);
    r.ds.commit_now().unwrap();
    r.append(DEV_A, 4..=5);
    // The client reads the database first (up to 3)...
    let from_db = r.db_records(DEV_A);
    let db_last = DbReader::open(&r.cfg.db_path(FOLDER)).unwrap().last_seq(&dev(DEV_A)).unwrap();
    // ...a commit lands in between, and more records arrive...
    r.ds.commit_now().unwrap();
    r.append(DEV_A, [6]);
    // ...then it listens above what it read: nothing lost, nothing doubled.
    let sub = Collect::new(100);
    let req = ListenRequest { after: [(dev(DEV_A), db_last)].into(), ..Default::default() };
    r.ds.listen(&req, Box::new(sub.clone())).unwrap();
    let items = sub.take();
    assert!(start_of(&items, DEV_A).covered);
    let mut all = seqs(&from_db);
    all.extend(records_of(&items));
    assert_eq!(all, (1..=6).collect::<Vec<_>>());
}
