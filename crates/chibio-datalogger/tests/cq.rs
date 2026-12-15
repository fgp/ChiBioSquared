//! The datalogger over the command queue, over real sockets in temp dirs:
//! the clients of `chibio_cq::services::datalogger` against
//! `chibio_datalogger::serve`, and the `chibio-datalogger` binary.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::clock::EpochMs;
use chibio_api::control::ControlError;
use chibio_api::data::{CurrentExperimentFile, Record, RecordBody, RecordsLost, RecordsLostReason, SCHEMA_VERSION};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::SystemClock;
use chibio_cq::services::datalogger::{
    DataloggerListen, ReactorDatalogger, SendFailure, SupervisorDatalogger, socket_path,
};
use chibio_cq::{Server, ServerBuilder};
use chibio_datalogger::db::SupervisorDb;
use chibio_datalogger::{Datalogger, DataloggerConfig, serve};
use chibio_store_read::{
    AppendBatch, DbReader, DeviceStart, ExperimentMeta, ForcedCommit, ListenRequest, StatePublish, StreamItem,
};

const FOLDER: &str = "2026-12-09T08-00-00_test";
const DEV_A: &str = "49163623021729157794";
const DEV_B: &str = "12296622731729157794";
const WAIT: Duration = Duration::from_secs(10);

fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

fn meta() -> ExperimentMeta {
    ExperimentMeta {
        folder: FOLDER.into(),
        name: "test".into(),
        created: EpochMs(1_796_800_000_000),
        created_clock: ClockTrust::UserConfirmed,
        ended: None,
        notes: String::new(),
        default_config: None,
    }
}

fn sample(seq: u64) -> Record {
    Record {
        seq,
        body: RecordBody::Sample { values: [("a.x".to_string(), Value::Float(seq as f64))].into_iter().collect() },
        source: "cycle".into(),
        slot: Some(Slot::M0),
        t_wall: EpochMs(1_796_800_000_000 + seq as i64 * 1000),
        t_exp: seq as f64 * 1.5,
        t_tentative: false,
        segment: 0,
    }
}

fn batch(d: &str, seqs: impl IntoIterator<Item = u64>) -> AppendBatch {
    AppendBatch { device: dev(d), folder: FOLDER.into(), records: seqs.into_iter().map(sample).collect(), checkpoint: None }
}

fn state(d: &str, version: u64, full: bool) -> StatePublish {
    let mut m = serde_json::Map::new();
    m.insert("n".into(), serde_json::json!(version));
    StatePublish { device: dev(d), version, full, variables: vec![], status: None, script_states: vec![("cycle".into(), m)] }
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A data root with one experiment database.
fn data_root(dir: &Path) -> DataloggerConfig {
    let cfg = DataloggerConfig::new(dir.join("data"));
    let p = cfg.db_path(FOLDER);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    drop(SupervisorDb::create(&p, &meta(), &[]).unwrap());
    cfg
}

struct Rig {
    tmp: tempfile::TempDir,
    cfg: DataloggerConfig,
    ds: Arc<Datalogger>,
    server: Option<Server>,
    builder: fn(ServerBuilder) -> ServerBuilder,
}

fn rig() -> Rig {
    rig_with(|b| b)
}

fn rig_with(builder: fn(ServerBuilder) -> ServerBuilder) -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    let ds = Datalogger::new(SystemClock::shared(), cfg.clone());
    let mut r = Rig { tmp, cfg, ds, server: None, builder };
    r.start();
    r
}

impl Rig {
    fn sock_dir(&self) -> PathBuf {
        self.tmp.path().join("sock")
    }

    fn sock(&self) -> PathBuf {
        socket_path(&self.sock_dir())
    }

    /// Opens the experiment and serves the current datalogger.
    fn start(&mut self) {
        self.ds.open_experiment(FOLDER).unwrap();
        let b = (self.builder)(serve::server_builder(&self.sock_dir()));
        self.server = Some(serve::serve(b, self.ds.clone()).unwrap());
    }

    /// The datalogger crashes (nothing held is committed) and a new one
    /// starts on the same data and sockets.
    fn crash(&mut self) {
        self.server.take().unwrap().shutdown();
        self.ds = Datalogger::new(SystemClock::shared(), self.cfg.clone());
    }

    fn reactor(&self) -> ReactorDatalogger {
        ReactorDatalogger::new(self.sock(), "reactor-test")
    }

    fn supervisor(&self) -> SupervisorDatalogger {
        SupervisorDatalogger::new(self.sock(), "supervisor-test")
    }

    fn listen(&self, request: ListenRequest) -> DataloggerListen {
        DataloggerListen::connect(self.sock(), "web-test", request).unwrap()
    }

    fn last_seq(&self, d: &str) -> u64 {
        self.ds.health().devices.iter().find(|h| h.device == dev(d)).map_or(0, |h| h.last_seq)
    }

    fn wait_last_seq(&self, d: &str, seq: u64) {
        wait_until(&format!("{d} at seq {seq}"), || self.last_seq(d) >= seq);
    }

    fn db_records(&self, d: &str) -> Vec<Record> {
        DbReader::open(&self.cfg.db_path(FOLDER)).unwrap().records(&dev(d), 0, None).unwrap()
    }
}

fn seqs(recs: &[Record]) -> Vec<u64> {
    recs.iter().map(|r| r.seq).collect()
}

/// The next item, or a panic after `WAIT`.
fn next(l: &mut DataloggerListen) -> StreamItem {
    l.next(WAIT).unwrap().expect("no item in time")
}

/// Items until `pred` matches one (returned last), or a panic.
fn until(l: &mut DataloggerListen, pred: impl Fn(&StreamItem) -> bool) -> Vec<StreamItem> {
    let mut out = Vec::new();
    loop {
        let i = next(l);
        let done = pred(&i);
        out.push(i);
        if done {
            return out;
        }
    }
}

fn records_of(items: &[StreamItem]) -> Vec<u64> {
    items
        .iter()
        .flat_map(|i| match i {
            StreamItem::Records { records, .. } => seqs(records),
            _ => vec![],
        })
        .collect()
}

#[test]
fn appends_and_a_forced_commit_land_in_the_database() {
    let r = rig();
    let reactor = r.reactor();
    reactor.append(&batch(DEV_A, 1..=5)).unwrap();
    reactor.append(&batch(DEV_A, 6..=10)).unwrap();
    reactor.publish(&state(DEV_A, 1, true)).unwrap();
    r.wait_last_seq(DEV_A, 10);
    // One-way: nothing is in the database before a commit.
    assert!(r.db_records(DEV_A).is_empty());
    r.ds.commit_now().unwrap();
    assert_eq!(seqs(&r.db_records(DEV_A)), (1..=10).collect::<Vec<_>>());
    assert_eq!(r.db_records(DEV_A)[3], sample(4));

    // A forced commit is in the database when it is answered, with what
    // was appended before it.
    reactor.append(&batch(DEV_A, 11..=12)).unwrap();
    let fc = ForcedCommit {
        device: dev(DEV_A),
        folder: FOLDER.into(),
        records: (13..=14).map(sample).collect(),
        checkpoint: None,
        run_config: None,
        now: EpochMs(1_796_800_100_000),
    };
    let rep = reactor.commit(fc).unwrap();
    assert_eq!(rep.last_seq, 14);
    assert_eq!(seqs(&r.db_records(DEV_A)), (1..=14).collect::<Vec<_>>());

    // `open` at a resume: the highest seq seen.
    let loaded = reactor.open(&dev(DEV_A), FOLDER).unwrap();
    assert_eq!(loaded.last_seq, 14);
    // Errors arrive as the domain's.
    let e = reactor.open(&dev(DEV_A), "2026-01-01T00-00-00_other").unwrap_err();
    assert!(matches!(e, ControlError::InvalidState { .. }), "{e:?}");
}

#[test]
fn health_and_experiments_from_the_supervisor() {
    let r = rig();
    let sup = r.supervisor();
    // Kept: dropping the client would close this thread's connection, and
    // the device would be stale.
    let reactor = r.reactor();
    reactor.append(&batch(DEV_B, 1..=3)).unwrap();
    r.wait_last_seq(DEV_B, 3);
    let h = sup.health().unwrap();
    assert_eq!(h.incarnation, r.ds.incarnation());
    assert_eq!(h.experiment.as_deref(), Some(FOLDER));
    let d = h.devices.iter().find(|d| d.device == dev(DEV_B)).unwrap();
    assert_eq!((d.last_seq, d.committed_seq, d.uncommitted, d.connected), (3, 0, 3, true));

    // close commits; open again takes records again.
    sup.close_experiment(FOLDER).unwrap();
    assert_eq!(sup.health().unwrap().experiment, None);
    assert_eq!(seqs(&r.db_records(DEV_B)), vec![1, 2, 3]);
    sup.open_experiment(FOLDER).unwrap();
    assert_eq!(sup.health().unwrap().experiment.as_deref(), Some(FOLDER));
    let e = sup.open_experiment("2026-01-01T00-00-00_other").unwrap_err();
    assert!(matches!(e, ControlError::InvalidState { .. }), "{e:?}");
    let e = sup.open_experiment("../x").unwrap_err();
    assert!(matches!(e, ControlError::InvalidArgument { .. }), "{e:?}");
}

#[test]
fn listen_gets_start_state_backlog_then_live_items_in_order() {
    let r = rig();
    let reactor = r.reactor();
    reactor.append(&batch(DEV_A, 1..=3)).unwrap();
    r.wait_last_seq(DEV_A, 3);
    r.ds.commit_now().unwrap();
    reactor.append(&batch(DEV_A, 4..=5)).unwrap();
    reactor.publish(&state(DEV_A, 7, true)).unwrap();
    wait_until("the state", || r.ds.health().devices.len() == 1 && r.last_seq(DEV_A) == 5);
    // Published after the append on the same connection: on the board once
    // the append is.
    let mut l = r.listen(ListenRequest { devices: None, after: BTreeMap::from([(dev(DEV_A), 1)]), state: true });
    let StreamItem::Start { incarnation, devices } = next(&mut l) else { panic!("no Start first") };
    assert_eq!(incarnation, r.ds.incarnation());
    assert_eq!(
        devices,
        vec![DeviceStart { device: dev(DEV_A), first_seq_held: 1, last_seq: 5, committed_seq: 3, connected: true, covered: true }]
    );
    let StreamItem::State(s) = next(&mut l) else { panic!("no state snapshot second") };
    assert!(s.full);
    assert_eq!(s.version, 7);
    assert_eq!(s.script_states, state(DEV_A, 7, true).script_states);
    let backlog = until(&mut l, |i| records_of(std::slice::from_ref(i)).last() == Some(&5));
    assert_eq!(records_of(&backlog), vec![2, 3, 4, 5]);

    // Live, in the order they happened.
    reactor.append(&batch(DEV_A, 6..=6)).unwrap();
    reactor.publish(&state(DEV_A, 8, false)).unwrap();
    let live = until(&mut l, |i| matches!(i, StreamItem::State(_)));
    assert_eq!(records_of(&live), vec![6]);
    r.ds.commit_now().unwrap();
    let c = until(&mut l, |i| matches!(i, StreamItem::Committed { .. }));
    assert_eq!(c.last(), Some(&StreamItem::Committed { device: dev(DEV_A), committed_seq: 6 }));
}

#[test]
fn a_reactors_disconnect_reaches_a_listener() {
    let r = rig();
    let mut l = r.listen(ListenRequest::default());
    assert!(matches!(next(&mut l), StreamItem::Start { .. }));
    // Two sender threads, two connections: the device is stale only when
    // both are gone.
    let (go_a, wait_a) = std::sync::mpsc::channel::<()>();
    let reactor = r.reactor();
    let a = {
        let reactor = reactor.clone();
        std::thread::spawn(move || {
            reactor.append(&batch(DEV_A, 1..=1)).unwrap();
            wait_a.recv().unwrap();
        })
    };
    let up = until(&mut l, |i| matches!(i, StreamItem::Records { .. }));
    assert!(up.contains(&StreamItem::Connection { device: dev(DEV_A), connected: true }), "{up:?}");
    {
        let reactor = reactor.clone();
        std::thread::spawn(move || reactor.publish(&state(DEV_A, 1, true)).unwrap()).join().unwrap();
    }
    // The publishing thread's connection closed (its state isn't
    // subscribed to here); the appending one is open: nothing comes.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(l.next(Duration::from_millis(100)).unwrap(), None);
    assert!(r.ds.health().devices[0].connected);

    go_a.send(()).unwrap();
    a.join().unwrap();
    assert_eq!(next(&mut l), StreamItem::Connection { device: dev(DEV_A), connected: false });
    assert!(!r.ds.health().devices[0].connected);

    // And back.
    std::thread::spawn(move || reactor.append(&batch(DEV_A, 2..=2)).unwrap()).join().unwrap();
    assert_eq!(next(&mut l), StreamItem::Connection { device: dev(DEV_A), connected: true });
}

#[test]
fn a_slow_listener_is_dropped_and_catches_up_without_duplicates() {
    const N: u64 = 3000;
    let r = rig_with(|b| b.stream_buffer(16 * 1024));
    let mut l = r.listen(ListenRequest::default());
    wait_until("the subscription", || r.ds.health().subscribers == 1);
    let reactor = r.reactor();
    let mut seq = 1;
    while seq <= N {
        let hi = (seq + 49).min(N);
        match reactor.append(&batch(DEV_A, seq..=hi)) {
            Ok(()) => seq = hi + 1,
            Err(SendFailure::Busy) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("{e}"),
        }
    }
    r.wait_last_seq(DEV_A, N);
    // The listener read nothing: dropped.
    wait_until("the slow subscriber dropped", || r.ds.health().subscribers == 0);
    let first = records_of(&drain(&mut l));
    assert!(!first.is_empty() && (first.len() as u64) < N, "got {} records", first.len());
    let mut all = first;

    // Listen again from what it has, as often as it takes: a backlog larger
    // than the buffer closes the subscription again, but every attempt gets
    // further (proposal 6.1, "No livelock at the start"), and nothing comes
    // twice.
    let mut attempts = 0;
    while *all.last().unwrap() < N {
        attempts += 1;
        assert!(attempts < 100, "no progress");
        let last = *all.last().unwrap();
        let mut l = r.listen(ListenRequest { devices: None, after: BTreeMap::from([(dev(DEV_A), last)]), state: false });
        let StreamItem::Start { devices, .. } = next(&mut l) else { panic!("no Start") };
        assert!(devices[0].covered);
        assert_eq!(devices[0].last_seq, N);
        let mut got = Vec::new();
        loop {
            match l.next(Duration::from_millis(200)) {
                Ok(Some(i)) => got.push(i),
                // All of the backlog arrived and the subscription is live.
                Ok(None) => break,
                Err(_) => break,
            }
        }
        let more = records_of(&got);
        assert!(!more.is_empty(), "an attempt without progress");
        all.extend(more);
    }
    assert_eq!(all, (1..=N).collect::<Vec<_>>());
}

/// Every item until the datalogger closes the subscription.
fn drain(l: &mut DataloggerListen) -> Vec<StreamItem> {
    let mut got = Vec::new();
    loop {
        match l.next(WAIT) {
            Ok(Some(i)) => got.push(i),
            Ok(None) => panic!("no end of the subscription"),
            Err(e) => {
                assert!(matches!(e, ControlError::Unavailable { .. }), "{e:?}");
                return got;
            }
        }
    }
}

#[test]
fn a_datalogger_restart_mid_stream_leaves_a_marked_gap() {
    let mut r = rig();
    let reactor = r.reactor();
    reactor.append(&batch(DEV_A, 1..=10)).unwrap();
    r.wait_last_seq(DEV_A, 10);
    r.ds.commit_now().unwrap();
    reactor.append(&batch(DEV_A, 11..=20)).unwrap();
    r.wait_last_seq(DEV_A, 20);
    r.crash();
    // While it is down the reactor's sends fail (and it would drop them).
    assert!(matches!(reactor.append(&batch(DEV_A, 21..=25)), Err(SendFailure::Failed(_))));
    r.start();
    // The same client reconnects at its next send.
    reactor.append(&batch(DEV_A, 26..=30)).unwrap();
    r.wait_last_seq(DEV_A, 30);
    r.ds.commit_now().unwrap();
    let recs = r.db_records(DEV_A);
    assert_eq!(seqs(&recs), [(1..=10).collect::<Vec<_>>(), vec![11], (26..=30).collect()].concat());
    let gap = RecordsLost::of(&recs[10]).expect("a records_lost marker");
    assert_eq!((gap.from, gap.to, gap.reason), (11, 25, RecordsLostReason::DataloggerRestart));
    assert_eq!(recs[11], sample(26));
}

// ---------------------------------------------------------------------
// The binary

struct Proc(std::process::Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_binary(tmp: &Path, cfg: &DataloggerConfig) -> Proc {
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-datalogger"))
        .arg("--socket-dir")
        .arg(tmp.join("sock"))
        .arg("--data-root")
        .arg(&cfg.data_root)
        .args(["--commit-interval", "3600"])
        .env_remove("RUST_LOG")
        .env_remove("CHIBIO_SOCKET_DIR")
        .env_remove("CHIBIO_DATA_DIR")
        .env_remove("CHIBIO_COMMIT_INTERVAL")
        .stdin(std::process::Stdio::null())
        .spawn()
        .unwrap();
    Proc(child)
}

fn wait_exit(p: &mut Proc) -> std::process::ExitStatus {
    let until = Instant::now() + WAIT;
    loop {
        if let Some(s) = p.0.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < until, "the process didn't exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn the_binary_resumes_the_current_experiment_and_commits_on_sigterm() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    let pointer = serve::current_pointer(&cfg.data_root);
    std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    let p = CurrentExperimentFile { schema: SCHEMA_VERSION, folder: FOLDER.into(), set_at: EpochMs(1_796_800_000_000) };
    std::fs::write(&pointer, serde_json::to_string(&p).unwrap()).unwrap();

    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock = socket_path(&tmp.path().join("sock"));
    let sup = SupervisorDatalogger::new(&sock, "supervisor-test");
    let mut health = None;
    wait_until("the binary to serve", || {
        health = sup.health().ok();
        health.is_some()
    });
    assert_eq!(health.unwrap().experiment.as_deref(), Some(FOLDER), "the current experiment wasn't resumed");

    // A second one doesn't start: the lock is held.
    let mut second = spawn_binary(tmp.path(), &cfg);
    assert_eq!(wait_exit(&mut second).code(), Some(1));

    let reactor = ReactorDatalogger::new(&sock, "reactor-test");
    reactor.append(&batch(DEV_A, 1..=5)).unwrap();
    wait_until("the records", || {
        sup.health().unwrap().devices.iter().any(|d| d.device == dev(DEV_A) && d.last_seq == 5)
    });
    // The reactor's stream ends (its process exits): the stop doesn't wait.
    drop(reactor);
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let status = wait_exit(&mut proc);
    assert!(status.success(), "{status:?}");
    // The commit interval is an hour: the records are there because of the
    // final commit.
    let recs = DbReader::open(&cfg.db_path(FOLDER)).unwrap().records(&dev(DEV_A), 0, None).unwrap();
    assert_eq!(seqs(&recs), vec![1, 2, 3, 4, 5]);
    assert!(!sock.exists(), "the socket was not removed");
    assert_eq!(clean_stop_marks(&cfg), 1, "every stream ended: the clean-stop mark");
}

fn clean_stop_marks(cfg: &DataloggerConfig) -> i64 {
    let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
    c.query_row("SELECT count(*) FROM clean_stop", [], |r| r.get(0)).unwrap()
}

fn set_pointer(cfg: &DataloggerConfig) {
    let pointer = serve::current_pointer(&cfg.data_root);
    std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    let p = CurrentExperimentFile { schema: SCHEMA_VERSION, folder: FOLDER.into(), set_at: EpochMs(1_796_800_000_000) };
    std::fs::write(&pointer, serde_json::to_string(&p).unwrap()).unwrap();
}

fn wait_serving(sock: &Path) -> SupervisorDatalogger {
    let sup = SupervisorDatalogger::new(sock, "supervisor-test");
    wait_until("the binary to serve", || sup.health().is_ok_and(|h| h.experiment.is_some()));
    sup
}

fn wait_exit_within(p: &mut Proc, bound: Duration) -> (std::process::ExitStatus, Duration) {
    let t0 = Instant::now();
    loop {
        if let Some(s) = p.0.try_wait().unwrap() {
            return (s, t0.elapsed());
        }
        assert!(t0.elapsed() < bound, "the process didn't exit within {bound:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Proposal 5.3, WP13a: the datalogger stopped under load. Eight simulated
/// reactors keep sending through the stop, then send their last records
/// with a `commit` (phase A's last message) and end their streams, as
/// reactors that see the supervisor's pipe close at the same moment do.
/// Nothing that reached the datalogger before the end of its stream is
/// lost, the clean-stop mark is written, and it exits well within the
/// bound; the next start removes the mark.
#[test]
fn stopped_under_load_nothing_that_reached_it_is_lost() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock = socket_path(&tmp.path().join("sock"));
    wait_serving(&sock);

    let ending = Arc::new(AtomicBool::new(false));
    let devices: Vec<String> = (0..8).map(|i| format!("4916362302172915779{i}")).collect();
    let senders: Vec<_> = devices
        .iter()
        .map(|d| {
            let (d, sock, ending) = (d.clone(), sock.clone(), ending.clone());
            std::thread::spawn(move || {
                let reactor = ReactorDatalogger::new(&sock, format!("reactor-{d}"));
                let mut next = 1u64;
                while !ending.load(Ordering::SeqCst) {
                    match reactor.append(&batch(&d, next..next + 5)) {
                        Ok(()) => next += 5,
                        Err(SendFailure::Busy) => {}
                        Err(e) => panic!("{d}: {e}"),
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                // The reactor's last message: its final records in a commit.
                let fc = ForcedCommit {
                    device: dev(&d),
                    folder: FOLDER.into(),
                    records: (next..next + 3).map(sample).collect(),
                    checkpoint: None,
                    run_config: None,
                    now: EpochMs(1_796_800_100_000),
                };
                let rep = reactor.commit(fc).expect("the final commit is answered during the stop");
                assert_eq!(rep.last_seq, next + 2);
                // Dropping the client ends this thread's stream.
                next + 2
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    // The reactors go on for a moment: what they send still reaches it.
    std::thread::sleep(Duration::from_millis(500));
    ending.store(true, Ordering::SeqCst);
    let last: Vec<u64> = senders.into_iter().map(|t| t.join().unwrap()).collect();
    let (status, took) = wait_exit_within(&mut proc, chibio_datalogger::STOP_WAIT + Duration::from_secs(5));
    assert!(status.success(), "{status:?}");
    assert!(took < Duration::from_secs(5), "every stream ended: no wait for the bound ({took:?})");
    let r = DbReader::open(&cfg.db_path(FOLDER)).unwrap();
    for (d, last) in devices.iter().zip(&last) {
        assert!(*last > 20, "{d} sent under load");
        let recs = r.records(&dev(d), 0, None).unwrap();
        assert_eq!(seqs(&recs), (1..=*last).collect::<Vec<_>>(), "{d}: everything that reached it");
    }
    drop(r);
    assert_eq!(clean_stop_marks(&cfg), 1);

    // The next start finds the mark and removes it.
    let mut proc = spawn_binary(tmp.path(), &cfg);
    wait_serving(&sock);
    assert_eq!(clean_stop_marks(&cfg), 0);
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    assert!(wait_exit(&mut proc).success());
}

/// A reactor whose stream doesn't end: the datalogger writes what it got,
/// gives up waiting after 30 s, writes no clean-stop mark and exits.
#[test]
fn a_stream_that_does_not_end_bounds_the_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock = socket_path(&tmp.path().join("sock"));
    let sup = wait_serving(&sock);
    let reactor = ReactorDatalogger::new(&sock, "reactor-test");
    reactor.append(&batch(DEV_A, 1..=5)).unwrap();
    wait_until("the records", || {
        sup.health().unwrap().devices.iter().any(|d| d.device == dev(DEV_A) && d.last_seq == 5)
    });
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    std::thread::sleep(Duration::from_millis(300));
    reactor.append(&batch(DEV_A, 6..=7)).unwrap();
    let (status, took) = wait_exit_within(&mut proc, chibio_datalogger::STOP_WAIT + Duration::from_secs(5));
    assert!(status.success(), "{status:?}");
    assert!(took >= chibio_datalogger::STOP_WAIT - Duration::from_secs(1), "it waited for the stream ({took:?})");
    let recs = DbReader::open(&cfg.db_path(FOLDER)).unwrap().records(&dev(DEV_A), 0, None).unwrap();
    assert_eq!(seqs(&recs), (1..=7).collect::<Vec<_>>());
    assert_eq!(clean_stop_marks(&cfg), 0, "no clean-stop mark");
    drop(reactor);
}

#[test]
fn the_binary_starts_without_an_experiment() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = DataloggerConfig::new(tmp.path().join("data"));
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sup = SupervisorDatalogger::new(socket_path(&tmp.path().join("sock")), "supervisor-test");
    let mut health = None;
    wait_until("the binary to serve", || {
        health = sup.health().ok();
        health.is_some()
    });
    assert_eq!(health.unwrap().experiment, None);
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGINT) }, 0);
    assert!(wait_exit(&mut proc).success());
}
