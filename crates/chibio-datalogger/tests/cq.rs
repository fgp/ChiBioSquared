//! The datalogger over the command queue (design.md 6.10, 7.7): the senders'
//! [`DataStream`], `serve`, the subscriptions, and the `chibio-datalogger`
//! binary.

use std::collections::BTreeMap;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_api::clock::EpochMs;
use chibio_api::data::{CurrentExperimentFile, SCHEMA_VERSION};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{CheckpointArgs, Entry, EventRecord, ListenRequest, PlainValue, StreamItem, keys};
use chibio_api::time::ClockTrust;
use chibio_clock::SystemClock;
use chibio_cq::services::datalogger::{
    self as wire, Batch, DataStream, DataStreamOptions, DataloggerClient, DataloggerListen, RECORDS_LOST, Sent,
    socket_path,
};
use chibio_cq::{Server, sock};
use chibio_datalogger::db::ManagerDb;
use chibio_datalogger::{Datalogger, DataloggerConfig, serve};
use chibio_store_read::{DbReader, ExperimentMeta, TimeBaseRow};

const FOLDER: &str = "2026-12-09T08-00-00_test";
const DEV: &str = "49163623021729157794";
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
        ending: None,
        ended: None,
        notes: String::new(),
        default_config: None,
    }
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn data_root(dir: &Path) -> DataloggerConfig {
    let cfg = DataloggerConfig::new(dir.join("data"));
    let p = cfg.db_path(FOLDER);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    drop(ManagerDb::create(&p, &meta(), &start_row(), &[], &[]).unwrap());
    cfg
}

/// The first `time_base` row of an experiment created now in this boot.
fn start_row() -> TimeBaseRow {
    use chibio_clock::Clock;
    let c = SystemClock;
    TimeBaseRow { segment: 0, exp: 0.0, boot: c.boot_ns() as f64 / 1e9, real: Some(c.wall()), boot_id: c.boot_id() }
}

struct Rig {
    tmp: tempfile::TempDir,
    cfg: DataloggerConfig,
    ds: Arc<Datalogger>,
    server: Option<Server>,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(|_| {})
    }

    /// A rig whose configuration `edit` changes.
    fn with(edit: impl FnOnce(&mut DataloggerConfig)) -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = data_root(tmp.path());
        edit(&mut cfg);
        let ds = Datalogger::new(SystemClock::shared(), cfg.clone());
        let mut r = Rig { tmp, cfg, ds, server: None };
        r.start();
        r
    }

    fn sock_dir(&self) -> PathBuf {
        self.tmp.path().join("sock")
    }

    fn sock(&self) -> PathBuf {
        socket_path(&self.sock_dir())
    }

    fn start(&mut self) {
        self.ds.open_experiment(FOLDER).unwrap();
        self.ds.spawn_committer().unwrap();
        self.server = Some(serve::serve(serve::server_builder(&self.sock_dir()), self.ds.clone()).unwrap());
    }

    /// The datalogger dies (nothing held is committed); a new one starts.
    fn crash(&mut self) {
        self.server.take().unwrap().shutdown();
        self.ds.shutdown_committer();
        self.ds = Datalogger::new(SystemClock::shared(), self.cfg.clone());
        self.start();
    }

    fn client(&self) -> DataloggerClient {
        DataloggerClient::new(wire::ext_socket_path(&self.sock_dir()), "manager-test")
    }

    fn stream(&self, base: &str, checkpoints: bool) -> DataStream {
        let mut o = DataStreamOptions::new(self.sock(), base, checkpoints);
        o.connect_interval = Duration::ZERO;
        DataStream::new(o)
    }

    fn reader(&self) -> DbReader {
        DbReader::open(&self.cfg.db_path(FOLDER)).unwrap()
    }

    fn stored(&self) -> BTreeMap<String, PlainValue> {
        self.reader().state(&dev(DEV)).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    }

    fn events(&self, device: &str) -> Vec<(String, serde_json::Value)> {
        let r = self.reader();
        let mut st = r
            .connection()
            .prepare(
                "SELECT r.event, r.data FROM records r JOIN devices d ON d.dev = r.dev
                 WHERE d.device_id = ?1 AND r.kind = 1 ORDER BY r.seq",
            )
            .unwrap();
        st.query_map([device], |r| {
            let d: Option<String> = r.get(1)?;
            Ok((r.get(0)?, d.map_or(serde_json::Value::Null, |d| serde_json::from_str(&d).unwrap())))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    }
}

/// The keys of a joined reactor.
fn run_keys(v0: u64) -> Vec<Entry> {
    vec![
        Entry::set(keys::RUN_EXPERIMENT, FOLDER.to_string()).at(v0),
        Entry::set(keys::RUN_GENERATION, 1i64).at(v0 + 1),
    ]
}

fn event(name: &str) -> EventRecord {
    EventRecord::immediate("test", name, serde_json::json!({}))
}

fn commit() -> Option<CheckpointArgs> {
    Some(CheckpointArgs { commit: true, sync: false, ..Default::default() })
}

#[test]
fn values_events_and_a_commit_checkpoint_from_two_threads_land_in_the_database() {
    let rig = Rig::new();
    let s = Arc::new(rig.stream(&format!("reactor-{DEV}"), true));
    let full = run_keys(1);
    assert_eq!(s.send("coordinator", Batch::default(), &mut || full.clone()), Sent::Reconnected);
    // The device's state names the experiment before the script's event is
    // read (events are kept only then, design 7.6; without the flush the
    // script's connection may be read first: no order between connections).
    rig.client().flush().unwrap();
    // A script thread's last values, then the coordinator's commit
    // checkpoint: the script's values are read first.
    let s2 = s.clone();
    std::thread::spawn(move || {
        let b = Batch { entries: vec![Entry::set("var/s.x", 1i64).at(10)], events: vec![event("ran")], checkpoint: None };
        assert_eq!(s2.send("s", b, &mut Vec::new), Sent::Reconnected);
        let b = Batch { entries: vec![Entry::set("var/s.x", 2i64).at(11)], events: vec![], checkpoint: Some(CheckpointArgs::default()) };
        assert_eq!(s2.send("s", b, &mut Vec::new), Sent::Live);
    })
    .join()
    .unwrap();
    let b = Batch { entries: vec![], events: vec![event("stop")], checkpoint: commit() };
    assert_eq!(s.send("coordinator", b, &mut || full.clone()), Sent::Live);
    rig.client().flush().unwrap();
    let st = rig.stored();
    assert_eq!(st["var/s.x"], PlainValue::Int(2), "{st:?}");
    // Both events are in, in either order: between connections there is
    // no order (design.md 6.10). "stop" precedes the
    // coordinator's checkpoint on its connection, and the checkpoint's
    // read of the other connections comes after it, so "ran" may be read
    // after "stop".
    let mut names: Vec<String> = rig.events(DEV).into_iter().map(|e| e.0).collect();
    names.sort();
    assert_eq!(names, vec!["ran", "stop"]);
}

#[test]
fn a_full_state_larger_than_the_buffers_is_delivered_and_so_is_a_snapshot() {
    let rig = Rig::new();
    let s = rig.stream(&format!("reactor-{DEV}"), true);
    let big = "y".repeat(1500);
    let mut full = run_keys(1);
    for i in 0..1200u64 {
        full.push(Entry::set(format!("script/s/f{i}"), big.clone()).at(10 + i));
    }
    // ~1.8 MB: above the connection's send buffer and the datalogger's.
    let t0 = Instant::now();
    assert_eq!(s.send("coordinator", Batch::default(), &mut || full.clone()), Sent::Reconnected);
    assert!(t0.elapsed() < WAIT);
    rig.client().flush().unwrap();
    assert_eq!(rig.stored().len(), 1202);
    // A subscription whose snapshot is larger than its buffer: the start is
    // sent with retries while the client reads slowly.
    let mut l = DataloggerListen::connect(wire::ext_socket_path(&rig.sock_dir()), "manager-test", ListenRequest::default()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let mut n = 0;
    let until = Instant::now() + WAIT;
    while n < 1202 {
        assert!(Instant::now() < until);
        if let Some(StreamItem::Values { device: Some(_), entries }) = l.next(Duration::from_secs(1)).unwrap() {
            n += entries.len();
        }
    }
}

/// A raw listener in place of the datalogger: accepts, and reads only
/// when told.
struct Raw {
    _tmp: tempfile::TempDir,
    path: PathBuf,
    fd: std::os::fd::OwnedFd,
}

impl Raw {
    fn new() -> Raw {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("datalogger.sock");
        let fd = sock::bind(&path).unwrap();
        Raw { _tmp: tmp, path, fd }
    }

    fn accept(&self) -> std::os::fd::OwnedFd {
        let until = Instant::now() + WAIT;
        loop {
            if let Some(c) = sock::accept(self.fd.as_fd()).unwrap() {
                return c;
            }
            assert!(Instant::now() < until, "no connection");
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

/// What a connection carried: (command, decoded body as entries/events/checkpoint).
#[derive(Debug, PartialEq)]
enum Msg {
    Hello(String),
    Values(Vec<Entry>),
    Events(Vec<EventRecord>),
    Checkpoint(bool),
}

fn read_all(fd: &std::os::fd::OwnedFd) -> Vec<Msg> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 70_000];
    loop {
        match sock::recv(fd.as_fd(), &mut buf) {
            Ok(0) => return out,
            Ok(n) => match chibio_cq::wire::parse(&buf[..n]).unwrap() {
                chibio_cq::wire::Message::Request(h, body) => {
                    out.push(match h.command {
                        _ if h.kind == chibio_cq::wire::MsgKind::Hello => {
                            let hello: chibio_cq::wire::Hello = chibio_cq::decode(body).unwrap();
                            Msg::Hello(hello.client)
                        }
                        c if c == wire::value::ID => Msg::Values(chibio_cq::decode::<wire::value::Request>(body).unwrap().batch.entries),
                        c if c == wire::event::ID => Msg::Events(chibio_cq::decode::<wire::event::Request>(body).unwrap().batch.records),
                        c if c == wire::checkpoint::ID => Msg::Checkpoint(chibio_cq::decode::<wire::checkpoint::Request>(body).unwrap().commit),
                        c => panic!("command {c}"),
                    });
                }
                m => panic!("{m:?}"),
            },
            Err(_) => return out,
        }
    }
}

#[test]
fn eagain_closes_the_threads_connection_and_the_next_send_reconnects_with_its_full_state() {
    let raw = Raw::new();
    let mut o = DataStreamOptions::new(&raw.path, format!("reactor-{DEV}"), true);
    o.connect_interval = Duration::ZERO;
    let s = DataStream::new(o);
    let full = || vec![Entry::set("var/s.k", 1i64).at(1)];
    assert_eq!(s.send("t1", Batch::default(), &mut full.clone()), Sent::Reconnected);
    let c1 = raw.accept();
    // A removal, then sends until the buffer is full (nobody reads).
    let b = Batch { entries: vec![Entry::remove("var/s.gone").at(2)], ..Batch::default() };
    assert_eq!(s.send("t1", b, &mut full.clone()), Sent::Live);
    let pad = "z".repeat(3000);
    let mut lost_event = None;
    for i in 0..10_000u64 {
        let b = Batch { entries: vec![Entry::set("var/s.pad", pad.clone()).at(3 + i)], events: vec![event(&format!("e{i}"))], checkpoint: None };
        if s.send("t1", b, &mut full.clone()) == Sent::Lost {
            lost_event = Some(format!("e{i}"));
            break;
        }
    }
    let lost_event = lost_event.expect("the buffer never filled");
    assert!(!s.connected());
    // Another thread sends meanwhile on its own connection.
    std::thread::scope(|sc| {
        sc.spawn(|| assert_eq!(s.send("t2", Batch::default(), &mut Vec::new), Sent::Reconnected));
    });
    let c2 = raw.accept();
    // The next send of t1 reconnects: full state, kept removal, kept event,
    // its own update, a checkpoint.
    let b = Batch { events: vec![event("next")], ..Batch::default() };
    assert_eq!(s.send("t1", b, &mut full.clone()), Sent::Reconnected);
    let c3 = raw.accept();
    drop(s);
    let first = read_all(&c1);
    assert!(matches!(&first[0], Msg::Hello(n) if n.ends_with("/t1")));
    assert!(matches!(&read_all(&c2)[0], Msg::Hello(n) if n.ends_with("/t2")));
    let m = read_all(&c3);
    assert!(matches!(&m[0], Msg::Hello(n) if n.ends_with("/t1")));
    let Msg::Values(es) = &m[1] else { panic!("{m:?}") };
    assert_eq!(es[0].key, "var/s.k");
    assert!(es.iter().any(|e| e.key == "var/s.gone" && e.value.is_none() && e.version == 2), "{es:?}");
    let Msg::Events(ev) = &m[2] else { panic!("{m:?}") };
    assert_eq!(ev.iter().map(|e| e.event.as_str()).collect::<Vec<_>>(), vec![lost_event.as_str(), "next"]);
    assert_eq!(m.last(), Some(&Msg::Checkpoint(false)));
}

#[test]
fn a_failed_connect_keeps_the_removals_for_the_next_full_state() {
    let raw = Raw::new();
    let mut o = DataStreamOptions::new(&raw.path, format!("reactor-{DEV}"), true);
    o.connect_interval = Duration::ZERO;
    let s = DataStream::new(o);
    let full = || vec![Entry::set("var/s.k", 1i64).at(1)];
    // The datalogger can't be reached: the removal waits.
    let away = raw.path.with_extension("away");
    std::fs::rename(&raw.path, &away).unwrap();
    let b = Batch { entries: vec![Entry::remove("var/s.gone").at(2)], ..Batch::default() };
    assert_eq!(s.send("t1", b, &mut full.clone()), Sent::NotConnected);
    std::fs::rename(&away, &raw.path).unwrap();
    assert_eq!(s.send("t1", Batch::default(), &mut full.clone()), Sent::Reconnected);
    let c = raw.accept();
    drop(s);
    let m = read_all(&c);
    let Msg::Values(es) = &m[1] else { panic!("{m:?}") };
    assert!(es.iter().any(|e| e.key == "var/s.gone" && e.value.is_none() && e.version == 2), "{es:?}");
}

#[test]
fn events_dropped_beyond_the_cap_are_reported_with_their_count() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    let sock_dir = tmp.path().join("sock");
    let mut o = DataStreamOptions::new(socket_path(&sock_dir), format!("reactor-{DEV}"), true);
    o.connect_interval = Duration::ZERO;
    o.max_unsent_event_bytes = 200;
    let s = DataStream::new(o);
    let full = || run_keys(1);
    // No datalogger: quick failures, events kept up to the cap.
    let t0 = Instant::now();
    for i in 0..20 {
        let b = Batch { events: vec![event(&format!("e{i}"))], ..Batch::default() };
        assert_eq!(s.send("coordinator", b, &mut full.clone()), Sent::NotConnected);
    }
    assert!(t0.elapsed() < Duration::from_secs(2), "the sender blocked");
    let ds = Datalogger::new(SystemClock::shared(), cfg.clone());
    ds.open_experiment(FOLDER).unwrap();
    ds.spawn_committer().unwrap();
    let server = serve::serve(serve::server_builder(&sock_dir), ds.clone()).unwrap();
    assert_eq!(s.send("coordinator", Batch { checkpoint: commit(), ..Batch::default() }, &mut full.clone()), Sent::Reconnected);
    DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m").flush().unwrap();
    let r = DbReader::open(&cfg.db_path(FOLDER)).unwrap();
    let names: Vec<(String, Option<String>)> = r
        .connection()
        .prepare("SELECT event, data FROM records WHERE kind = 1 ORDER BY seq")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(names[0].0, RECORDS_LOST);
    let data: serde_json::Value = serde_json::from_str(names[0].1.as_ref().unwrap()).unwrap();
    let kept = names.len() as u64 - 1;
    assert_eq!(data["count"].as_u64().unwrap() + kept, 20, "{names:?}");
    drop(server);
}

/// Soak finding (WP13b3): a reactor killed right after a checkpoint with
/// changes, while the last periodic commit is long ago. The end of its
/// connections commits its last consistent state at once, without a
/// `flush` and without waiting for the next periodic commit.
#[test]
fn the_end_of_a_crashed_senders_connection_commits_its_last_checkpoint_at_once() {
    let rig = Rig::with(|c| c.commit_interval = Duration::from_secs(600));
    let s = rig.stream(&format!("reactor-{DEV}"), true);
    let full = run_keys(1);
    // The first start's commit checkpoint is committed at once.
    let b = Batch { entries: vec![Entry::set("var/s.x", 1i64).at(10)], checkpoint: commit(), ..Batch::default() };
    assert_eq!(s.send("coordinator", b, &mut || full.clone()), Sent::Reconnected);
    wait_until("the commit checkpoint committed", || rig.stored().get("var/s.x") == Some(&PlainValue::Int(1)));
    // A change and a plain checkpoint: held until the next periodic commit.
    let b = Batch { entries: vec![Entry::set("var/s.x", 2i64).at(11)], checkpoint: Some(CheckpointArgs::default()), ..Batch::default() };
    assert_eq!(s.send("coordinator", b, &mut || full.clone()), Sent::Live);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.stored()["var/s.x"], PlainValue::Int(1), "not committed before the connection ends");
    // The process dies: its connection ends.
    s.disconnect();
    wait_until("the last checkpoint committed at the connection's end", || {
        rig.stored().get("var/s.x") == Some(&PlainValue::Int(2))
    });
}

#[test]
fn flush_answers_with_a_sender_that_keeps_sending() {
    let rig = Rig::new();
    let stop = Arc::new(AtomicBool::new(false));
    let s = Arc::new(rig.stream(&format!("reactor-{DEV}"), true));
    let full = run_keys(1);
    assert_eq!(s.send("coordinator", Batch::default(), &mut || full.clone()), Sent::Reconnected);
    let (s2, stop2) = (s.clone(), stop.clone());
    let t = std::thread::spawn(move || {
        let mut i = 0u64;
        while !stop2.load(Ordering::Relaxed) {
            let b = Batch { entries: vec![Entry::set("var/s.i", i as i64).at(100 + i)], events: vec![event("tick")], checkpoint: Some(CheckpointArgs::default()) };
            s2.send("s", b, &mut Vec::new);
            i += 1;
        }
    });
    std::thread::sleep(Duration::from_millis(100));
    let t0 = Instant::now();
    rig.client().flush().unwrap();
    // It answers at all (a busy machine makes it slow: 5 s was too tight).
    assert!(t0.elapsed() < Duration::from_secs(30), "flush took {:?}", t0.elapsed());
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
}

#[test]
fn the_supervisor_never_blocks_and_its_state_arrives_once_the_datalogger_is_up() {
    let mut rig = Rig::new();
    let path = rig.sock();
    rig.server.take().unwrap().shutdown();
    let mut o = DataStreamOptions::new(&path, "supervisor", false);
    o.connect_interval = Duration::ZERO;
    let s = DataStream::new(o);
    let full = || vec![Entry::set("system/process/hal", "running".to_string()).at(1), Entry::set("hal/healthy", true).at(2)];
    let t0 = Instant::now();
    for _ in 0..50 {
        assert_eq!(s.send("watch", Batch::default(), &mut full.clone()), Sent::NotConnected);
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    rig.start();
    assert_eq!(s.send("watch", Batch { events: vec![event("fault")], ..Batch::default() }, &mut full.clone()), Sent::Reconnected);
    let mut l = DataloggerListen::connect(wire::ext_socket_path(&rig.sock_dir()), "m", ListenRequest::default()).unwrap();
    let mut sys = BTreeMap::new();
    let until = Instant::now() + WAIT;
    while !sys.contains_key("hal/healthy") {
        assert!(Instant::now() < until);
        if let Some(StreamItem::Values { device: None, entries }) = l.next(Duration::from_secs(1)).unwrap() {
            sys.extend(entries.into_iter().map(|e| (e.key, e.value)));
        }
    }
    rig.client().flush().unwrap();
    assert_eq!(rig.events("system").iter().filter(|e| e.0 == "fault").count(), 1, "committed with an experiment open");
}

#[test]
fn a_datalogger_restart_in_the_middle_of_a_full_set_never_stores_a_partial_set() {
    let mut rig = Rig::new();
    let s = rig.stream(&format!("reactor-{DEV}"), true);
    let full = run_keys(1);
    assert_eq!(s.send("coordinator", Batch { checkpoint: commit(), ..Batch::default() }, &mut || full.clone()), Sent::Reconnected);
    rig.client().flush().unwrap();
    rig.crash();
    // A script thread reconnects first with its own keys only.
    let t = rig.stream(&format!("reactor-{DEV}"), true);
    let b = Batch { entries: vec![Entry::set("var/s.x", 1i64).at(50)], ..Batch::default() };
    assert_eq!(t.send("s", b, &mut Vec::new), Sent::Reconnected);
    rig.client().flush().unwrap();
    assert!(!rig.stored().contains_key("var/s.x"), "nothing written before the coordinator's checkpoint");
    // The coordinator's send finds the old connection gone and reconnects.
    let b = Batch { entries: vec![Entry::set("var/c.y", 2i64).at(51)], ..Batch::default() };
    assert_eq!(s.send("coordinator", b, &mut || full.clone()), Sent::Reconnected);
    rig.client().flush().unwrap();
    let st = rig.stored();
    assert!(st.contains_key("var/s.x") && st.contains_key("var/c.y"), "{st:?}");
}

/// `flush` after a datalogger restart (rpc-methods.md, `flush`):
/// it doesn't wait for a device whose coordinator has not
/// checkpointed since the datalogger's start.
#[test]
fn flush_after_a_datalogger_restart_never_waits_for_the_coordinators_checkpoint() {
    let mut rig = Rig::new();
    let s = rig.stream(&format!("reactor-{DEV}"), true);
    let full = run_keys(1);
    assert_eq!(s.send("coordinator", Batch { checkpoint: commit(), ..Batch::default() }, &mut || full.clone()), Sent::Reconnected);
    rig.client().flush().unwrap();
    rig.crash();
    rig.client().flush().unwrap();
    // A script thread reconnects with its own keys: no state yet.
    let t = rig.stream(&format!("reactor-{DEV}"), true);
    let b = Batch { entries: vec![Entry::set("var/s.x", 1i64).at(50)], ..Batch::default() };
    assert_eq!(t.send("s", b, &mut Vec::new), Sent::Reconnected);
    let t0 = Instant::now();
    rig.client().flush().unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5), "flush never waits for a checkpoint");
    // The coordinator reconnects with its full state and a checkpoint.
    let b = Batch { checkpoint: Some(CheckpointArgs::default()), ..Batch::default() };
    assert_eq!(s.send("coordinator", b, &mut || full.clone()), Sent::Reconnected);
    rig.client().flush().unwrap();
}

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
    let until = Instant::now() + Duration::from_secs(40);
    loop {
        if let Some(s) = p.0.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < until, "the process didn't exit");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn set_pointer(cfg: &DataloggerConfig) {
    let pointer = serve::current_pointer(&cfg.data_root);
    std::fs::create_dir_all(pointer.parent().unwrap()).unwrap();
    let p = CurrentExperimentFile { schema: SCHEMA_VERSION, folder: FOLDER.into(), set_at: EpochMs(1_796_800_000_000) };
    std::fs::write(&pointer, serde_json::to_string(&p).unwrap()).unwrap();
}

#[test]
fn the_binary_resumes_the_current_experiment_commits_on_sigterm_and_never_reopens_an_ended_one() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock_dir = tmp.path().join("sock");
    let client = DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m");
    wait_until("the binary to serve", || client.health().is_ok());
    {
        let mut o = DataStreamOptions::new(socket_path(&sock_dir), format!("reactor-{DEV}"), true);
        o.connect_interval = Duration::ZERO;
        let s = DataStream::new(o);
        let b = Batch { events: vec![event("a"), event("b")], checkpoint: commit(), ..Batch::default() };
        assert_eq!(s.send("coordinator", b, &mut || run_keys(1)), Sent::Reconnected);
        client.flush().unwrap();
    }
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    assert!(wait_exit(&mut proc).success());
    let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
    let marks: i64 = c.query_row("SELECT count(*) FROM clean_stop", [], |r| r.get(0)).unwrap();
    assert_eq!(marks, 1, "every stream ended: the clean-stop mark");
    // The experiment ends; a restarted datalogger doesn't reopen it.
    ManagerDb::open(&cfg.db_path(FOLDER)).unwrap().end(EpochMs(1_796_800_100_000)).unwrap();
    let mut proc = spawn_binary(tmp.path(), &cfg);
    wait_until("the binary to serve", || client.health().is_ok());
    assert!(client.open_experiment(FOLDER).is_err());
    // SAFETY: as above.
    unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) };
    assert!(wait_exit(&mut proc).success());
}

/// The stop under load: eight reactors keep
/// sending while the binary gets SIGTERM; each ends with a commit
/// checkpoint during the drain, which the shutdown writer writes (the
/// periodic commit is an hour away), then its connection ends. Nothing is
/// lost, and the binary exits soon after the last stream ended, with the
/// clean-stop mark.
#[test]
fn a_stop_under_load_from_eight_reactors_loses_nothing_and_ends_in_time() {
    const N: u64 = 100;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock_dir = tmp.path().join("sock");
    let client = DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m");
    wait_until("the binary to serve", || client.health().is_ok());
    let devices: Vec<String> = (0..8).map(|i| format!("4916362302172915{i:04}")).collect();
    let stored = |d: &str| -> BTreeMap<String, PlainValue> {
        DbReader::open(&cfg.db_path(FOLDER)).unwrap().state(&dev(d)).unwrap().into_iter().map(|e| (e.key, e.value)).collect()
    };
    let halfway = Arc::new(std::sync::Barrier::new(devices.len() + 1));
    let committed = Arc::new(std::sync::Barrier::new(devices.len() + 1));
    let done = Arc::new(std::sync::Barrier::new(devices.len() + 1));
    let threads: Vec<_> = devices
        .iter()
        .map(|d| {
            let (d, path) = (d.clone(), socket_path(&sock_dir));
            let (halfway, committed, done) = (halfway.clone(), committed.clone(), done.clone());
            std::thread::spawn(move || {
                let mut o = DataStreamOptions::new(path, format!("reactor-{d}"), true);
                o.connect_interval = Duration::ZERO;
                let s = DataStream::new(o);
                let full = || run_keys(1);
                let b = Batch { checkpoint: commit(), ..Batch::default() };
                assert_eq!(s.send("coordinator", b, &mut full.clone()), Sent::Reconnected);
                for i in 0..N {
                    if i == N / 2 {
                        halfway.wait();
                    }
                    let b = Batch {
                        entries: vec![Entry::set("var/s.i", i as i64).at(10 + i)],
                        events: vec![event(&format!("e{i}"))],
                        checkpoint: Some(CheckpointArgs::default()),
                    };
                    assert_eq!(s.send("coordinator", b, &mut full.clone()), Sent::Live, "{d} at {i}");
                    std::thread::sleep(Duration::from_millis(2));
                }
                let b = Batch { events: vec![event("stop")], checkpoint: commit(), ..Batch::default() };
                assert_eq!(s.send("coordinator", b, &mut full.clone()), Sent::Live);
                committed.wait();
                // Ends when the main thread has seen the commit written.
                done.wait();
                s.disconnect();
            })
        })
        .collect();
    halfway.wait();
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    committed.wait();
    for d in &devices {
        wait_until("the drain's commit checkpoint written by the shutdown writer", || {
            stored(d).get("var/s.i") == Some(&PlainValue::Int(N as i64 - 1))
        });
    }
    done.wait();
    let t0 = Instant::now();
    for t in threads {
        t.join().unwrap();
    }
    assert!(wait_exit(&mut proc).success());
    assert!(t0.elapsed() < Duration::from_secs(10), "exited {:?} after the streams ended", t0.elapsed());
    let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
    let marks: i64 = c.query_row("SELECT count(*) FROM clean_stop", [], |r| r.get(0)).unwrap();
    assert_eq!(marks, 1, "every stream ended: the clean-stop mark");
    for d in &devices {
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM records r JOIN devices v ON v.dev = r.dev
                 WHERE v.device_id = ?1 AND r.kind = 1 AND (r.event GLOB 'e[0-9]*' OR r.event = 'stop')",
                [d],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, N as i64 + 1, "{d}: every event stored");
    }
}
