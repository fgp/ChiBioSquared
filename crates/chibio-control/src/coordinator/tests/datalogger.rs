//! The send queue and the state publisher against a datalogger that is
//! slow, unreachable or restarts ([`FlakyLink`] around the rig's in-process
//! datalogger). The round trip over real sockets is in `tests/rpc.rs`.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use chibio_api::control::ControlResult;
use chibio_cq::services::datalogger::SendFailure;
use chibio_store_read::{AppendBatch, CommitReport, ForcedCommit, Loaded, StatePublish};

use super::*;
use crate::coordinator::sink::BUSY_RETRY;

/// The rig's datalogger behind a switch: while `busy`, one-way sends fail
/// as on a full send buffer. Logs what reached the datalogger, in order.
struct FlakyLink {
    ds: Mutex<Arc<Datalogger>>,
    busy: AtomicBool,
    log: Mutex<Vec<String>>,
    publishes: Mutex<Vec<StatePublish>>,
}

impl FlakyLink {
    fn new(ds: Arc<Datalogger>) -> Arc<FlakyLink> {
        Arc::new(FlakyLink {
            ds: Mutex::new(ds),
            busy: AtomicBool::new(false),
            log: Mutex::default(),
            publishes: Mutex::default(),
        })
    }
    fn ds(&self) -> Arc<Datalogger> {
        self.ds.lock().unwrap().clone()
    }
    fn local(&self) -> LocalDatalogger {
        LocalDatalogger(self.ds())
    }
    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl DataloggerLink for FlakyLink {
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        if self.busy.load(Ordering::SeqCst) {
            return Err(SendFailure::Busy);
        }
        let seqs: Vec<u64> = batch.records.iter().map(|r| r.seq).collect();
        self.log.lock().unwrap().push(format!("append {seqs:?}"));
        self.local().append(batch)
    }
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        if self.busy.load(Ordering::SeqCst) {
            return Err(SendFailure::Busy);
        }
        self.publishes.lock().unwrap().push(state.clone());
        self.local().publish(state)
    }
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        self.log.lock().unwrap().push("open".into());
        self.local().open(device, folder)
    }
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        self.log.lock().unwrap().push(format!("commit {}", commit.records.len()));
        self.local().commit(commit)
    }
    fn barrier(&self) -> ControlResult<()> {
        Ok(())
    }
    fn instance_id(&self) -> Option<u64> {
        Some(self.ds().incarnation())
    }
}

fn flaky_run(rig: &Rig) -> (Arc<Coordinator>, Arc<FlakyLink>) {
    let link = FlakyLink::new(rig.ds.clone());
    let c = Coordinator::new(rig.config(), rig.clock.clone(), rig.hal.clone(), rig.trust.clone(), link.clone()).unwrap();
    c.join_current().unwrap();
    rig.settle();
    rig.start(&c, &[("probe", PROBE)]);
    (c, link)
}

fn wait_real(what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The join is one forced commit with its records inline; afterwards
/// records go as `append`s, and a forced commit waits for the ones still
/// queued: it never overtakes them.
#[test]
fn a_forced_commit_never_overtakes_queued_records() {
    let rig = Rig::new();
    let (c, link) = flaky_run(&rig);
    let log = link.log();
    assert_eq!(log[0], "open");
    assert!(log.iter().any(|l| l.starts_with("commit ") && l != "commit 0"), "the join's records go inline: {log:?}");
    rig.run_for(125.0);
    c.sync_data().unwrap();

    // The datalogger stalls; records pile up in the queue.
    link.busy.store(true, Ordering::SeqCst);
    let sink = &c.inner.sink;
    let first = sink.event("test", "queued", serde_json::json!({ "n": 1 })).unwrap();
    let last = sink.event("test", "queued", serde_json::json!({ "n": 2 })).unwrap();
    let before = link.log().len();
    // A leave: its forced commit has to wait for the queue.
    let leaver = std::thread::spawn({
        let c = c.clone();
        move || c.leave_experiment()
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(link.log().len(), before, "nothing overtook the stalled appends");
    link.busy.store(false, Ordering::SeqCst);
    leaver.join().unwrap().unwrap();
    let log = link.log()[before..].to_vec();
    let append = log
        .iter()
        .position(|l| l.starts_with("append") && l.contains(&format!("{first}")))
        .unwrap_or_else(|| panic!("{log:?}"));
    let commit = log.iter().position(|l| l.starts_with("commit")).expect("a forced commit");
    assert!(append < commit, "{log:?}");
    assert_eq!(log[commit], "commit 0", "the queued records went before, not with the commit");
    let recs = db_records(&rig);
    assert_eq!(events(&recs, "queued").len(), 2);
    let (cp_seq, _, run) = db_checkpoints(&rig).pop().unwrap();
    assert!(cp_seq >= last && run.last_flushed_seq >= last);
    assert_gaps_marked(&recs);
}

/// A datalogger that cannot take a batch: kept and retried, then dropped
/// after `BUSY_RETRY`; the datalogger marks the gap, and the alert goes once
/// records arrive again.
#[test]
fn a_busy_datalogger_costs_a_marked_gap_not_a_stall() {
    let rig = Rig::new();
    let (c, link) = flaky_run(&rig);
    rig.run_for(61.0);
    c.sync_data().unwrap();
    link.busy.store(true, Ordering::SeqCst);
    let sink = &c.inner.sink;
    let lost = sink.event("test", "lost", serde_json::json!({})).unwrap();
    // Recording never waits for the datalogger.
    let t0 = Instant::now();
    // One batch (fewer than `BATCH_RECORDS`).
    for _ in 0..20 {
        sink.event("test", "lost", serde_json::json!({}));
    }
    assert!(t0.elapsed() < Duration::from_secs(1));
    // Still kept within the retry time: delivered when the datalogger is back.
    std::thread::sleep(BUSY_RETRY / 5);
    assert!(sink.last_flushed_seq() < lost);
    wait_real("the batch to be dropped", || {
        c.status().unwrap().alerts.iter().any(|a| a.starts_with("data not delivered"))
    });
    assert!(t0.elapsed() >= BUSY_RETRY);
    // The sender may have taken the first record alone before the others
    // were queued: their batch is retried after the first was dropped.
    std::thread::sleep(BUSY_RETRY + Duration::from_secs(1));
    link.busy.store(false, Ordering::SeqCst);
    let kept = sink.event("test", "kept", serde_json::json!({})).unwrap();
    c.sync_data().unwrap();
    assert!(c.status().unwrap().alerts.iter().all(|a| !a.starts_with("data not delivered")));
    let recs = db_records(&rig);
    assert!(events(&recs, "lost").is_empty(), "the stalled records were dropped");
    assert_eq!(events(&recs, "kept").len(), 1);
    assert_gaps_marked(&recs);
    let marker = recs.iter().find(|r| r.seq == lost).expect("a records_lost marker at the gap");
    assert!(matches!(&marker.body, RecordBody::Event { event, .. } if event == "records_lost"), "{marker:?}");
    assert!(recs.iter().any(|r| r.seq == kept));
}

/// The datalogger restarts: what it held is lost (the next records show the
/// gap), and the state publisher sends the whole state again.
#[test]
fn after_a_datalogger_restart_the_state_is_sent_whole_and_the_gap_marked() {
    let rig = Rig::new();
    let (c, link) = flaky_run(&rig);
    rig.run_for(61.0);
    c.sync_data().unwrap();
    rig.ds.commit_now().unwrap();
    wait_real("the first publish", || link.publishes.lock().unwrap().iter().any(|p| p.full));
    wait_real("a delta", || link.publishes.lock().unwrap().iter().any(|p| !p.full));

    // Records the old datalogger holds but never commits.
    let lost = c.inner.sink.event("test", "lost", serde_json::json!({})).unwrap();
    c.sync_data().unwrap();
    // The restart: a new instance on the same data, the experiment open.
    let ds2 = Datalogger::new(rig.clock.clone(), DataloggerConfig::new(rig.dir.path()));
    ds2.open_experiment(&rig.exp.folder).unwrap();
    let n = link.publishes.lock().unwrap().len();
    *link.ds.lock().unwrap() = ds2.clone();
    wait_real("the whole state", || link.publishes.lock().unwrap()[n..].iter().any(|p| p.full && p.status.is_some()));
    let full = link.publishes.lock().unwrap()[n..].iter().find(|p| p.full).unwrap().clone();
    assert!(full.variables.iter().any(|v| v.meta.name.as_str() == "probe.n"));
    assert!(full.script_states.iter().any(|(n, _)| n == "probe"));

    rig.run_for(61.0);
    c.sync_data().unwrap();
    ds2.commit_now().unwrap();
    let recs = DbReaderFor(&rig).records();
    assert!(events(&recs, "lost").is_empty());
    assert_gaps_marked(&recs);
    assert!(recs.iter().any(|r| r.seq == lost && matches!(&r.body, RecordBody::Event { event, .. } if event == "records_lost")));
    assert!(recs.last().unwrap().seq > lost);
    drop(c);
}

/// The database of the rig, read without committing through `rig.ds` (the
/// old instance after a restart).
struct DbReaderFor<'a>(&'a Rig);

impl DbReaderFor<'_> {
    fn records(&self) -> Vec<Record> {
        crate::storage::db::DbReader::open(&self.0.exps.db_path(&self.0.exp.folder))
            .unwrap()
            .records(&self.0.id, 0, None)
            .unwrap()
    }
}

/// The datalogger is not reachable when the reactor starts: the run is
/// loaded once it is, and resumes.
#[test]
fn the_run_is_loaded_once_the_datalogger_answers() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(61.0);
    rig.shutdown(c);

    rig.ds.close_experiment(&rig.exp.folder).unwrap();
    let c = Coordinator::new(rig.config(), rig.clock.clone(), rig.hal.clone(), rig.trust.clone(), rig.link()).unwrap();
    c.join_current().unwrap();
    rig.run_for(5.0);
    assert!(!running(&c));
    assert!(matches!(c.join(rig.scripts(&[("probe", PROBE)])), Err(chibio_api::control::ControlError::InvalidState { .. })));
    rig.ds.open_experiment(&rig.exp.folder).unwrap();
    rig.run_for(5.0);
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "resume").len(), 1);
    assert_gaps_marked(&recs);
}
