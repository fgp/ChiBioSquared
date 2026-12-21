//! The datalogger over the command queue (design.md 7.7, docs/datasink.md
//! 5): the owners' [`DataSink`]s, `serve`, the subscriptions, and the
//! `chibio-datalogger` binary.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use chibio_api::clock::EpochMs;
use chibio_api::data::{CurrentExperimentFile, SCHEMA_VERSION};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{Entry, EventRecord, KeyKind, ListenRequest, Meta, PlainValue, StreamItem};
use chibio_api::time::ClockTrust;
use chibio_clock::{Clock, SystemClock};
use chibio_cq::Server;
use chibio_cq::services::datalogger::{
    self as wire, DataSink, DataSinkOptions, DataloggerClient, DataloggerListen, Reconnects, SinkStats, socket_path,
};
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

    /// Owner `owner` of `DEV` (its own reconnect counter: one process).
    fn owner(&self, owner: &str) -> Owner {
        Owner::new(self.sock(), &format!("reactor-{DEV}"), owner, Reconnects::new())
    }

    fn reader(&self) -> DbReader {
        DbReader::open(&self.cfg.db_path(FOLDER)).unwrap()
    }

    fn stored(&self) -> BTreeMap<String, PlainValue> {
        stored_in(&self.cfg, DEV)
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

/// The stored state of device `d`.
fn stored_in(cfg: &DataloggerConfig, d: &str) -> BTreeMap<String, PlainValue> {
    DbReader::open(&cfg.db_path(FOLDER)).unwrap().state(&dev(d)).unwrap().into_iter().filter_map(|e| Some((e.key, e.value?))).collect()
}

fn event(name: &str) -> EventRecord {
    EventRecord::immediate("test", name, serde_json::json!({})).stamped(now_us())
}

/// The source stamp of now (boot time, µs).
fn now_us() -> u64 {
    (SystemClock.boot_ns() / 1000) as u64
}

/// A value with metadata, stamped now.
fn val(key: &str, v: impl Into<PlainValue>) -> Entry {
    let mut e = Entry::set(key, v).stamped(now_us());
    e.meta = Some(Meta::new(KeyKind::Output { persist: true }));
    e
}

type Cmd = Box<dyn FnOnce(&DataSink) + Send>;

/// An owner: a [`DataSink`] on a thread of its own with a timer loop, the
/// way a reactor's threads run theirs (docs/datasink.md 4).
struct Owner {
    tx: mpsc::Sender<Option<Cmd>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Owner {
    fn new(path: PathBuf, base: &str, owner: &str, reconnects: Arc<Reconnects>) -> Owner {
        let (tx, rx) = mpsc::channel::<Option<Cmd>>();
        let mut opts = DataSinkOptions::new(path, base, owner);
        opts.retry_interval = Duration::from_millis(20);
        opts.reconnects = reconnects;
        let wake = std::sync::Mutex::new(tx.clone());
        opts.waker = Some(Arc::new(move || {
            let _ = wake.lock().unwrap().send(Some(Box::new(|s: &DataSink| s.pump())));
        }));
        let thread = std::thread::spawn(move || {
            type Timers = Rc<RefCell<Vec<(Instant, Box<dyn FnOnce()>)>>>;
            let timers: Timers = Rc::default();
            let t2 = timers.clone();
            let sink = DataSink::new(opts, move |d, f| t2.borrow_mut().push((Instant::now() + d, f)));
            loop {
                let next = timers.borrow().iter().map(|t| t.0).min();
                let wait = next.map_or(Duration::from_millis(50), |n| n.saturating_duration_since(Instant::now()));
                match rx.recv_timeout(wait) {
                    Ok(Some(cmd)) => cmd(&sink),
                    Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let now = Instant::now();
                let due: Vec<_> = {
                    let mut t = timers.borrow_mut();
                    let (due, keep) = std::mem::take(&mut *t).into_iter().partition(|x| x.0 <= now);
                    *t = keep;
                    due
                };
                for (_, f) in due {
                    f();
                }
            }
            sink.close();
        });
        Owner { tx, thread: Some(thread) }
    }

    /// Runs `f` on the owner's thread and returns its result.
    fn run<T: Send + 'static>(&self, f: impl FnOnce(&DataSink) -> T + Send + 'static) -> T {
        let (rtx, rrx) = mpsc::channel();
        self.tx.send(Some(Box::new(move |s| rtx.send(f(s)).unwrap()))).unwrap();
        rrx.recv().unwrap()
    }

    /// A step: values, events, a checkpoint stamped now.
    fn step(&self, entries: Vec<Entry>, events: Vec<EventRecord>) {
        self.run(move |s| s.report(entries, events, Some(now_us())));
    }

    fn stats(&self) -> SinkStats {
        self.run(|s| s.stats())
    }

    /// Waits until everything reported went out.
    fn settle(&self) {
        wait_until("the sink to send everything", || {
            let s = self.stats();
            s.connected && !s.blocked && s.pending == 0 && s.unsent_events == 0 && !s.checkpoint_owed
        });
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.tx.send(None);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Two owners of a device: their values, events and checkpoints land in the
/// database once the manager said "record" (docs/datasink.md 5.2); before,
/// nothing; after "stop recording", nothing new.
#[test]
fn two_owners_values_events_and_checkpoints_land_in_the_database() {
    let rig = Rig::new();
    let a = rig.owner("adapters");
    let s = rig.owner("script:s");
    a.step(vec![val("hw.id", "x")], vec![event("before")]);
    a.settle();
    rig.client().flush(false).unwrap();
    assert!(rig.stored().is_empty(), "not recorded yet");
    rig.client().record(&dev(DEV)).unwrap();
    s.step(vec![val("var/s.x", 1i64)], vec![event("ran")]);
    s.step(vec![val("var/s.x", 2i64)], vec![]);
    a.step(vec![val("var/hw.t", 30.0)], vec![event("stop")]);
    s.settle();
    a.settle();
    rig.client().flush(true).unwrap();
    let st = rig.stored();
    assert_eq!(st.keys().cloned().collect::<Vec<_>>(), vec!["var/hw.t", "var/s.x"], "nothing sent before record: {st:?}");
    assert_eq!(st["var/s.x"], PlainValue::Int(2));
    let mut names: Vec<String> = rig.events(DEV).into_iter().map(|e| e.0).collect();
    names.sort();
    assert_eq!(names, vec!["ran", "stop"]);
    rig.client().stop_recording(&dev(DEV)).unwrap();
    s.step(vec![val("var/s.x", 3i64)], vec![]);
    s.settle();
    rig.client().flush(false).unwrap();
    assert_eq!(rig.stored()["var/s.x"], PlainValue::Int(2));
}

/// Full states larger than the socket buffers go out over several retries
/// (the EAGAIN back-off); a subscription's snapshot larger than its buffer
/// is sent with retries.
#[test]
fn a_full_state_larger_than_the_buffers_is_delivered_and_so_is_a_snapshot() {
    let rig = Rig::new();
    rig.client().record(&dev(DEV)).unwrap();
    let big = "y".repeat(1500);
    // 12 owners of ~150 KB each, ~1.8 MB in all: above the sinks' send
    // buffers and the datalogger's. (One owner's 1.8 MB would take minutes:
    // the back-off reaches 4 s after eight retries, 32 KiB each.)
    let owners: Vec<Owner> = (0..12).map(|n| rig.owner(&format!("script:s{n}"))).collect();
    let t0 = Instant::now();
    for (n, o) in owners.iter().enumerate() {
        let full: Vec<Entry> = (0..100).map(|i| val(&format!("script/s{n}/f{i}"), big.clone())).collect();
        o.step(full, vec![]);
    }
    assert!(t0.elapsed() < Duration::from_secs(1), "never blocks");
    for o in &owners {
        o.settle();
    }
    rig.client().flush(false).unwrap();
    assert_eq!(rig.stored().len(), 1200);
    let mut l = DataloggerListen::connect(wire::ext_socket_path(&rig.sock_dir()), "manager-test", ListenRequest::default()).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let mut n = 0;
    let until = Instant::now() + WAIT;
    while n < 1200 {
        assert!(Instant::now() < until);
        if let Some(StreamItem::Values { device: Some(_), entries }) = l.next(Duration::from_secs(1)).unwrap() {
            n += entries.len();
        }
    }
}

/// Soak finding (WP13b3): an owner killed right after a checkpoint, while
/// the last periodic commit is long ago. The end of its connection commits
/// its last checkpoint at once; what it sent after it is dropped.
#[test]
fn the_end_of_a_crashed_owners_connection_commits_its_last_checkpoint_at_once() {
    let rig = Rig::with(|c| c.commit_interval = Duration::from_secs(600));
    rig.client().record(&dev(DEV)).unwrap();
    let o = rig.owner("script:s");
    o.step(vec![val("var/s.x", 1i64)], vec![]);
    o.settle();
    rig.client().flush(false).unwrap();
    o.step(vec![val("var/s.x", 2i64)], vec![]);
    o.run(|s| s.update(val("var/s.x", 3i64)));
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.stored()["var/s.x"], PlainValue::Int(1), "not committed before the connection ends");
    drop(o);
    wait_until("the last checkpoint committed at the connection's end", || {
        rig.stored().get("var/s.x") == Some(&PlainValue::Int(2))
    });
}

#[test]
fn flush_answers_with_an_owner_that_keeps_sending() {
    let rig = Rig::new();
    rig.client().record(&dev(DEV)).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let sock = rig.sock();
    let stop2 = stop.clone();
    let t = std::thread::spawn(move || {
        let o = Owner::new(sock, &format!("reactor-{DEV}"), "script:s", Reconnects::new());
        let mut i = 0i64;
        while !stop2.load(Ordering::Relaxed) {
            o.step(vec![val("var/s.i", i)], vec![event("tick")]);
            i += 1;
        }
    });
    std::thread::sleep(Duration::from_millis(100));
    for sync in [false, true] {
        let t0 = Instant::now();
        rig.client().flush(sync).unwrap();
        // It answers at all (a busy machine makes it slow: 5 s was too tight).
        assert!(t0.elapsed() < Duration::from_secs(30), "flush took {:?}", t0.elapsed());
    }
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
}

/// The supervisor's sink (`supervisor/watch`, the system state): never
/// blocks while the datalogger is down; once it is up, the state and the
/// events arrive at the sink's retry, without checkpoints.
#[test]
fn the_supervisor_never_blocks_and_its_state_arrives_once_the_datalogger_is_up() {
    let mut rig = Rig::new();
    let path = rig.sock();
    rig.server.take().unwrap().shutdown();
    let s = DataSink::new(DataSinkOptions::new(&path, "supervisor", "watch"), chibio_cq::timers::schedule);
    let full = || vec![Entry::set("system/process/hal", "running".to_string()), Entry::set("hal/healthy", true)];
    let t0 = Instant::now();
    for _ in 0..50 {
        s.report(full(), Vec::new(), None);
        chibio_cq::timers::run_due();
    }
    assert!(t0.elapsed() < Duration::from_secs(2));
    assert!(!s.connected());
    rig.start();
    s.event(event("fault"));
    let until = Instant::now() + WAIT;
    while !s.connected() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(20));
        chibio_cq::timers::run_due();
    }
    let mut l = DataloggerListen::connect(wire::ext_socket_path(&rig.sock_dir()), "m", ListenRequest::default()).unwrap();
    let mut sys = BTreeMap::new();
    let until = Instant::now() + WAIT;
    while !sys.contains_key("hal/healthy") {
        assert!(Instant::now() < until);
        if let Some(StreamItem::Values { device: None, entries }) = l.next(Duration::from_secs(1)).unwrap() {
            sys.extend(entries.into_iter().map(|e| (e.key, e.value)));
        }
    }
    rig.client().flush(false).unwrap();
    assert_eq!(rig.events("system").iter().filter(|e| e.0 == "fault").count(), 1, "committed with an experiment open");
}

/// A datalogger restart: the owners reconnect (the one that sends first,
/// the others by the wake of their process's reconnect counter) and send
/// their full state; the recorded set comes from the database; the stored
/// state is every owner's last checkpointed state; `flush` never waits
/// for an owner.
#[test]
fn after_a_datalogger_restart_the_owners_full_states_are_stored() {
    let mut rig = Rig::new();
    rig.client().record(&dev(DEV)).unwrap();
    let rc = Reconnects::new();
    let owners: Vec<Owner> = ["adapters", "coordinator", "script:s"]
        .iter()
        .map(|o| Owner::new(rig.sock(), &format!("reactor-{DEV}"), o, rc.clone()))
        .collect();
    for (i, o) in owners.iter().enumerate() {
        o.step(vec![val(&format!("var/o{i}.v"), 1i64)], vec![]);
        o.settle();
    }
    rig.client().flush(false).unwrap();
    rig.crash();
    rig.client().flush(false).unwrap();
    owners[2].step(vec![val("var/o2.v", 2i64)], vec![]);
    for o in &owners {
        o.settle();
    }
    let t0 = Instant::now();
    rig.client().flush(true).unwrap();
    assert!(t0.elapsed() < Duration::from_secs(5));
    let st = rig.stored();
    assert_eq!(
        (st["var/o0.v"].clone(), st["var/o1.v"].clone(), st["var/o2.v"].clone()),
        (PlainValue::Int(1), PlainValue::Int(1), PlainValue::Int(2))
    );
    // The new datalogger stores them without being told again.
    owners[0].step(vec![val("var/o0.v", 5i64)], vec![]);
    owners[0].settle();
    rig.client().flush(false).unwrap();
    assert_eq!(rig.stored()["var/o0.v"], PlainValue::Int(5));
}

struct Proc(std::process::Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn_binary(tmp: &Path, cfg: &DataloggerConfig) -> Proc {
    spawn_binary_with(tmp, cfg, 3600)
}

/// The binary with a commit interval of `interval` s.
fn spawn_binary_with(tmp: &Path, cfg: &DataloggerConfig, interval: u64) -> Proc {
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_chibio-datalogger"))
        .arg("--socket-dir")
        .arg(tmp.join("sock"))
        .arg("--data-root")
        .arg(&cfg.data_root)
        .args(["--commit-interval", &interval.to_string()])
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

/// The binary restarted after a kill resumes the current experiment with
/// its recorded devices before the owners reconnect (review G3); a SIGTERM
/// stop marks a clean stop; an ended experiment is never reopened.
#[test]
fn the_binary_resumes_the_current_experiment_with_its_recorded_devices() {
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock_dir = tmp.path().join("sock");
    let client = DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m");
    wait_until("the binary to serve", || client.health().is_ok());
    client.record(&dev(DEV)).unwrap();
    let o = Owner::new(socket_path(&sock_dir), &format!("reactor-{DEV}"), "coordinator", Reconnects::new());
    o.step(vec![val("var/c.x", 1i64)], vec![event("a"), event("b")]);
    o.settle();
    client.flush(false).unwrap();
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGKILL) }, 0);
    wait_exit(&mut proc);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    wait_until("the binary to serve", || client.health().is_ok());
    o.step(vec![val("var/c.x", 2i64)], vec![event("c")]);
    o.settle();
    client.flush(true).unwrap();
    assert_eq!(stored_in(&cfg, DEV)["var/c.x"], PlainValue::Int(2), "stored without a new record");
    drop(o);
    // SAFETY: as above.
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

/// The stop under load: eight reactors keep sending while the binary gets
/// SIGTERM, then their connections end. Every checkpointed value and event
/// is stored, the binary exits soon after the last connection ended, with
/// the clean-stop mark.
#[test]
fn a_stop_under_load_from_eight_reactors_loses_nothing_and_ends_in_time() {
    const N: i64 = 100;
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let mut proc = spawn_binary(tmp.path(), &cfg);
    let sock_dir = tmp.path().join("sock");
    let client = DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m");
    wait_until("the binary to serve", || client.health().is_ok());
    let devices: Vec<String> = (0..8).map(|i| format!("4916362302172915{i:04}")).collect();
    for d in &devices {
        client.record(&dev(d)).unwrap();
    }
    let halfway = Arc::new(std::sync::Barrier::new(devices.len() + 1));
    let threads: Vec<_> = devices
        .iter()
        .map(|d| {
            let (d, path) = (d.clone(), socket_path(&sock_dir));
            let halfway = halfway.clone();
            std::thread::spawn(move || {
                let o = Owner::new(path, &format!("reactor-{d}"), "coordinator", Reconnects::new());
                for i in 0..N {
                    if i == N / 2 {
                        o.settle();
                        halfway.wait();
                    }
                    o.step(vec![val("var/s.i", i)], vec![event(&format!("e{i}"))]);
                    std::thread::sleep(Duration::from_millis(2));
                }
                o.settle();
            })
        })
        .collect();
    halfway.wait();
    // SAFETY: plain kill(2) of our child.
    assert_eq!(unsafe { libc::kill(proc.0.id() as libc::pid_t, libc::SIGTERM) }, 0);
    let t0 = Instant::now();
    for t in threads {
        t.join().unwrap();
    }
    assert!(wait_exit(&mut proc).success());
    assert!(t0.elapsed() < Duration::from_secs(15), "exited {:?} after the streams ended", t0.elapsed());
    let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
    let marks: i64 = c.query_row("SELECT count(*) FROM clean_stop", [], |r| r.get(0)).unwrap();
    assert_eq!(marks, 1, "every stream ended: the clean-stop mark");
    for d in &devices {
        assert_eq!(stored_in(&cfg, d)["var/s.i"], PlainValue::Int(N - 1), "{d}");
        let n: i64 = c
            .query_row(
                "SELECT count(*) FROM records r JOIN devices v ON v.dev = r.dev
                 WHERE v.device_id = ?1 AND r.kind = 1 AND r.event GLOB 'e[0-9]*'",
                [d],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, N, "{d}: every event stored");
    }
}

/// The resident memory of process `pid` (kB), from `/proc`.
fn rss_kb(pid: u32) -> Option<u64> {
    let st = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    st.lines().find_map(|l| l.strip_prefix("VmRSS:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

/// A small deterministic generator for the chaos.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Stress (docs/datasink.md 4, 5; by hand): 16 owners on 4 devices, each
/// a sink on its own thread, against the binary while it is killed and
/// restarted at random points, stopped (SIGSTOP) for up to 3 s, and its
/// database locked by another writer (failed commits). After the chaos:
/// the stored state of every device is each owner's last value; per
/// variable the history rows grow in time and value; per owner the stored
/// events keep their order; the recorded set survived every restart; the
/// binary never panicked and its memory stayed bounded.
/// `STRESS_SECS` (default 60), `STRESS_SEED` (default: the time).
#[test]
#[ignore = "stress run, by hand"]
fn stress_owners_against_a_killed_stalled_and_locked_binary() {
    use std::sync::Mutex;
    let secs: u64 = std::env::var("STRESS_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(60);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    set_pointer(&cfg);
    let sock_dir = tmp.path().join("sock");
    let client = DataloggerClient::new(wire::ext_socket_path(&sock_dir), "m");
    let proc = Arc::new(Mutex::new(spawn_binary_with(tmp.path(), &cfg, 1)));
    wait_until("the binary to serve", || client.health().is_ok());
    let devices: Vec<String> = (0..4).map(|i| format!("4916362302172915{i:04}")).collect();
    for d in &devices {
        client.record(&dev(d)).unwrap();
    }
    let owners = ["adapters", "coordinator", "script:a", "script:b"];
    let stop = Arc::new(AtomicBool::new(false));
    let threads: Vec<_> = devices
        .iter()
        .flat_map(|d| {
            let rc = Reconnects::new();
            owners.iter().map(move |o| (d.clone(), o.to_string(), rc.clone()))
        })
        .map(|(d, o, rc)| {
            let (path, stop) = (socket_path(&sock_dir), stop.clone());
            std::thread::spawn(move || {
                let own = Owner::new(path, &format!("reactor-{d}"), &o, rc);
                let var = format!("var/{}.v", o.replace("script:", "").replace("coordinator", "c").replace("adapters", "hw"));
                let mut rec = Meta::new(KeyKind::Output { persist: true });
                rec.record = true;
                let mut i = 0i64;
                let mut longest = Duration::ZERO;
                while !stop.load(Ordering::Relaxed) {
                    i += 1;
                    let mut e = val(&var, i);
                    e.meta = Some(rec.clone());
                    let mut es = vec![e, val(&format!("status/{o}"), i)];
                    if i % 50 == 0 {
                        // Now and then a large value.
                        es.push(val(&format!("script/{o}/big"), "z".repeat(3000 + i as usize % 1000)));
                    }
                    let ev = (i % 5 == 0).then(|| EventRecord::immediate(o.clone(), "n", serde_json::json!({ "n": i })).stamped(now_us()));
                    let t0 = Instant::now();
                    own.step(es, ev.into_iter().collect());
                    longest = longest.max(t0.elapsed());
                    std::thread::sleep(Duration::from_millis(3 + (i as u64 % 7)));
                }
                // Settle: the last values are the owner's state.
                let until = Instant::now() + Duration::from_secs(60);
                loop {
                    let s = own.stats();
                    if s.connected && !s.blocked && s.pending == 0 && s.unsent_events == 0 && !s.checkpoint_owed {
                        break;
                    }
                    assert!(Instant::now() < until, "{d}/{o} did not settle: {s:?}");
                    own.run(|s| s.pump());
                    std::thread::sleep(Duration::from_millis(20));
                }
                let st = own.stats();
                (d, o, var, i, longest, st)
            })
        })
        .collect();
    // The chaos.
    let seed = std::env::var("STRESS_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| now_us() | 1);
    eprintln!("seed {seed}");
    let mut rng = Rng(seed);
    let end = Instant::now() + Duration::from_secs(secs);
    let (mut kills, mut stops, mut locks, mut max_rss) = (0, 0, 0, 0u64);
    while Instant::now() < end {
        std::thread::sleep(Duration::from_millis(100 + rng.below(1500)));
        let pid = proc.lock().unwrap().0.id();
        if let Some(r) = rss_kb(pid) {
            max_rss = max_rss.max(r);
        }
        match rng.below(10) {
            0..=2 => {
                kills += 1;
                let mut p = proc.lock().unwrap();
                // SAFETY: plain kill(2) of our child.
                unsafe { libc::kill(p.0.id() as libc::pid_t, libc::SIGKILL) };
                let st = wait_exit(&mut p);
                assert!(st.code().is_none(), "killed, not exited: {st:?}");
                *p = spawn_binary_with(tmp.path(), &cfg, 1);
            }
            3..=5 => {
                stops += 1;
                // SAFETY: as above.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
                std::thread::sleep(Duration::from_millis(200 + rng.below(2800)));
                // SAFETY: as above.
                unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
            }
            6..=7 => {
                locks += 1;
                let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
                c.busy_timeout(Duration::from_secs(5)).unwrap();
                c.execute_batch("BEGIN IMMEDIATE").unwrap();
                std::thread::sleep(Duration::from_millis(500 + rng.below(3000)));
                c.execute_batch("ROLLBACK").unwrap();
            }
            _ => {}
        }
        if let Some(ex) = proc.lock().unwrap().0.try_wait().unwrap() {
            panic!("the binary exited by itself: {ex:?}");
        }
    }
    stop.store(true, Ordering::Relaxed);
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    wait_until("the binary to serve", || client.health().is_ok());
    client.flush(true).unwrap();
    let pid = proc.lock().unwrap().0.id();
    let rss_end = rss_kb(pid).unwrap_or(0);
    max_rss = max_rss.max(rss_end);
    let c = rusqlite::Connection::open(cfg.db_path(FOLDER)).unwrap();
    let mut longest = Duration::ZERO;
    let (mut dropped, mut lost_rows) = (0u64, 0i64);
    for (d, o, var, last, l, st) in &results {
        longest = longest.max(*l);
        dropped += st.dropped_values_total + st.dropped_events_total;
        let s = stored_in(&cfg, d);
        assert_eq!(s.get(var), Some(&PlainValue::Int(*last)), "{d}/{o}: the last value stored");
        assert_eq!(s.get(&format!("status/{o}")), Some(&PlainValue::Int(*last)), "{d}/{o}");
        // History of the variable: time and value grow with seq.
        let name = var.strip_prefix("var/").unwrap();
        let rows: Vec<(f64, f64)> = c
            .prepare(
                "SELECT r.t_exp, sv.value FROM sample_values sv JOIN variables v ON v.var = sv.var
                 JOIN records r ON r.dev = sv.dev AND r.seq = sv.seq JOIN devices x ON x.dev = sv.dev
                 WHERE x.device_id = ?1 AND v.name = ?2 ORDER BY sv.seq",
            )
            .unwrap()
            .query_map([d.as_str(), name], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert!(!rows.is_empty(), "{d}/{o}: history rows");
        for w in rows.windows(2) {
            assert!(w[0].0 <= w[1].0 && w[0].1 <= w[1].1, "{d}/{o}: history out of order: {w:?}");
        }
        // Events of the owner: in order.
        let ns: Vec<i64> = c
            .prepare(
                "SELECT json_extract(r.data, '$.n') FROM records r JOIN devices x ON x.dev = r.dev
                 WHERE x.device_id = ?1 AND r.kind = 1 AND r.source = ?2 ORDER BY r.seq",
            )
            .unwrap()
            .query_map([d.as_str(), o.as_str()], |r| r.get(0))
            .unwrap()
            .map(|x| x.unwrap())
            .collect();
        assert!(ns.windows(2).all(|w| w[0] < w[1]), "{d}/{o}: events out of order");
        let lost: i64 = c
            .query_row(
                "SELECT count(*) FROM records r JOIN devices x ON x.dev = r.dev WHERE x.device_id = ?1 AND r.event = 'records_lost'",
                [d.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        lost_rows = lost_rows.max(lost);
        eprintln!("{d}/{o}: last {last}, {} history rows, {} events, sink {st:?}", rows.len(), ns.len());
    }
    eprintln!(
        "{secs} s: kills {kills}, stops {stops}, locks {locks}; longest owner call {longest:?}; sinks dropped {dropped}; \
         records_lost events per device at most {lost_rows}; datalogger RSS max {max_rss} kB, at the end {rss_end} kB"
    );
    assert!(longest < Duration::from_millis(100), "an owner call took {longest:?}");
    assert!(max_rss < 200_000, "the datalogger's memory: {max_rss} kB");
    // SAFETY: as above.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    assert!(wait_exit(&mut proc.lock().unwrap()).success());
}
