//! `chibioctl reactor … records|history|updates`, `experiment history` and
//! `watch` end to end: the binary against a real datalogger served on the
//! command queue, and a test database, without a supervisor (`--data-dir`).

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::time::Duration;

use chibio_api::clock::EpochMs;
use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::SystemClock;
use chibio_cq::Server;
use chibio_cq::services::datalogger::{ReactorDatalogger, socket_path};
use chibio_datalogger::db::SupervisorDb;
use chibio_datalogger::{Datalogger, DataloggerConfig, serve};
use chibio_store_read::{AppendBatch, ExperimentMeta, StatePublish};
use serde_json::Value as Json;

const FOLDER: &str = "2026-12-09T08-00-00_test";
const OLD: &str = "2026-12-01T08-00-00_old";
const DEV: &str = "49163623021729157794";

fn dev() -> DeviceId {
    DeviceId::new(DEV).unwrap()
}

fn sample(seq: u64) -> Record {
    Record {
        seq,
        body: RecordBody::Sample { values: [("od.value".to_string(), Value::Float(seq as f64 / 10.0))].into_iter().collect() },
        source: "od".into(),
        slot: Some(Slot::M0),
        t_wall: EpochMs(1_796_800_000_000 + seq as i64 * 1000),
        t_exp: seq as f64,
        t_tentative: false,
        segment: 0,
    }
}

fn create_db(cfg: &DataloggerConfig, folder: &str) {
    let p = cfg.db_path(folder);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    let meta = ExperimentMeta {
        folder: folder.into(),
        name: "test".into(),
        created: EpochMs(1_796_800_000_000),
        created_clock: ClockTrust::UserConfirmed,
        ended: None,
        notes: String::new(),
        default_config: None,
    };
    drop(SupervisorDb::create(&p, &meta, &[]).unwrap());
}

/// A data root with the current experiment `FOLDER` (and an older one),
/// and a datalogger serving it.
struct Rig {
    tmp: tempfile::TempDir,
    ds: Arc<Datalogger>,
    server: Option<Server>,
    reactor: ReactorDatalogger,
}

impl Rig {
    fn new() -> Rig {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = DataloggerConfig { commit_interval: Duration::from_secs(3600), ..DataloggerConfig::new(tmp.path().join("data")) };
        create_db(&cfg, OLD);
        create_db(&cfg, FOLDER);
        // The supervisor's pointer to the current experiment.
        let store = chibio_control::storage::ExperimentStore::new(
            chibio_control::storage::Layout::new(&cfg.data_root),
            chibio_control::storage::Io::new(),
            SystemClock::shared(),
        );
        store.set_current(FOLDER, EpochMs(1_796_800_000_000)).unwrap();
        let ds = Datalogger::new(SystemClock::shared(), cfg);
        // The old experiment: a few committed records.
        ds.open_experiment(OLD).unwrap();
        let reactor = ReactorDatalogger::new(socket_path(&tmp.path().join("sock")), "test-reactor");
        let mut r = Rig { tmp, ds, server: None, reactor };
        r.server = Some(serve::serve(serve::server_builder(&r.sock_dir()), r.ds.clone()).unwrap());
        r.append(OLD, 1..=3);
        r.ds.close_experiment(OLD).unwrap();
        r.ds.open_experiment(FOLDER).unwrap();
        r
    }

    fn sock_dir(&self) -> PathBuf {
        self.tmp.path().join("sock")
    }

    fn data_dir(&self) -> PathBuf {
        self.tmp.path().join("data")
    }

    fn append(&self, folder: &str, seqs: std::ops::RangeInclusive<u64>) {
        let last = *seqs.end();
        let batch = AppendBatch { device: dev(), folder: folder.into(), records: seqs.map(sample).collect(), checkpoint: None };
        self.reactor.append(&batch).unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while !self.ds.health().devices.iter().any(|d| d.device == dev() && d.last_seq >= last) {
            assert!(std::time::Instant::now() < until, "the datalogger didn't get {last}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_chibioctl"));
        c.arg("--socket-dir").arg(self.sock_dir()).args(args).env_remove("CHIBIO_DATA_DIR").env_remove("CHIBIO_SOCKET_DIR");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    /// Runs a data command with `--data-dir` and `--json`; its stdout.
    fn ok(&self, args: &[&str]) -> String {
        let data = self.data_dir();
        let mut all: Vec<&str> = vec!["--json"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--data-dir", data.to_str().unwrap()]);
        let o = self.run(&all);
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8(o.stdout).unwrap()
    }
}

fn seqs_of_lines(out: &str) -> Vec<u64> {
    out.lines().map(|l| serde_json::from_str::<Json>(l).unwrap()["seq"].as_u64().unwrap()).collect()
}

/// Committed (1..=10) and only in the datalogger (11..=15).
fn rig_with_records() -> Rig {
    let r = Rig::new();
    r.append(FOLDER, 1..=10);
    r.ds.commit_now().unwrap();
    r.append(FOLDER, 11..=15);
    r
}

#[test]
fn records_from_the_database_and_the_datalogger() {
    let r = rig_with_records();
    let all = |extra: &[&str]| {
        let mut a = vec!["reactor", DEV, "records"];
        a.extend_from_slice(extra);
        seqs_of_lines(&r.ok(&a))
    };
    assert_eq!(all(&["--limit", "100"]), (1..=15).collect::<Vec<_>>());
    assert_eq!(all(&["--limit", "4"]), vec![1, 2, 3, 4]);
    assert_eq!(all(&["--after", "8", "--limit", "4"]), vec![9, 10, 11, 12]);
    assert_eq!(all(&["--tail", "--limit", "3"]), vec![13, 14, 15]);
    assert_eq!(all(&["--newest", "--limit", "2"]), vec![15, 14]);
    assert_eq!(all(&["--before", "12", "--limit", "3"]), vec![11, 10, 9]);
    assert_eq!(all(&["--kind", "sample", "--tail", "--limit", "2"]), vec![14, 15]);
    assert!(all(&["--kind", "event"]).is_empty());
    // An ended experiment: its database.
    assert_eq!(all(&["--experiment", OLD]), vec![1, 2, 3]);
    // A bad filter.
    let data = r.data_dir();
    let o = r.run(&["reactor", DEV, "records", "--kind", "nope", "--data-dir", data.to_str().unwrap()]);
    assert!(!o.status.success());
}

#[test]
fn records_without_the_datalogger_are_the_database() {
    let mut r = rig_with_records();
    r.server.take().unwrap().shutdown();
    let data = r.data_dir();
    let o = r.run(&["--json", "reactor", DEV, "records", "--limit", "100", "--data-dir", data.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(seqs_of_lines(&String::from_utf8(o.stdout).unwrap()), (1..=10).collect::<Vec<_>>());
    assert!(String::from_utf8_lossy(&o.stderr).contains("datalogger is not reachable"));
}

#[test]
fn history_and_updates() {
    let r = rig_with_records();
    for cmd in [&["reactor", DEV, "history"][..], &["experiment", "history", DEV][..]] {
        let mut a = cmd.to_vec();
        a.extend_from_slice(&["--names", "od.value", "--from", "0", "--to", "100", "--max-points", "100"]);
        let h: Json = serde_json::from_str(&r.ok(&a)).unwrap();
        assert_eq!(h["last_seq"], 15, "{cmd:?}");
        let n: u64 = h["series"][0]["points"].as_array().unwrap().iter().map(|p| p["n"].as_u64().unwrap()).sum();
        assert_eq!(n, 15, "{cmd:?}");
    }
    let u: Json = serde_json::from_str(&r.ok(&["reactor", DEV, "updates", "--after", "8", "--limit", "5"])).unwrap();
    let seqs: Vec<u64> = u["updates"].as_array().unwrap().iter().map(|x| x["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![9, 10, 11, 12, 13]);
    assert_eq!((u["last_seq"].as_u64(), u["truncated"].as_bool()), (Some(13), Some(false)));
    assert_eq!(u["updates"][0]["value"], 0.9);
}

/// The items of `watch --json` output.
fn items(out: &str) -> Vec<Json> {
    out.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn record_seqs(items: &[Json]) -> Vec<u64> {
    items
        .iter()
        .filter_map(|i| i.get("Records"))
        .flat_map(|r| r["records"].as_array().unwrap().iter().map(|x| x["seq"].as_u64().unwrap()))
        .collect()
}

#[test]
fn watch_once_prints_the_backlog_and_exits() {
    let r = rig_with_records();
    let mut s = serde_json::Map::new();
    s.insert("n".into(), 1.into());
    let state = StatePublish { device: dev(), version: 3, full: true, variables: vec![], status: None, script_states: vec![("od".into(), s)] };
    r.reactor.publish(&state).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let o = r.run(&["--json", "watch", DEV, "--once", "--state"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let got = items(&String::from_utf8(o.stdout).unwrap());
    let start = got[0].get("Start").expect("Start first");
    assert_eq!(start["devices"][0]["last_seq"], 15);
    assert_eq!(got[1]["State"]["version"], 3, "the state before the backlog");
    assert_eq!(record_seqs(&got), (1..=15).collect::<Vec<_>>());
    // Human form.
    let o = r.run(&["watch", "--once"]);
    let text = String::from_utf8(o.stdout).unwrap();
    assert!(text.starts_with("start: incarnation"), "{text}");
    assert!(text.contains(&format!("{DEV} seq 1..=15 committed 10")), "{text}");
}

/// A running `chibioctl`, killed when dropped.
struct Running {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Running {
    fn start(mut c: Command) -> Running {
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = child.stdout.take().unwrap();
        let (tx, lines) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines() {
                if tx.send(l.unwrap()).is_err() {
                    break;
                }
            }
        });
        Running { child, lines }
    }

    /// Lines until `pred` holds for one (included).
    fn until(&self, pred: impl Fn(&str) -> bool) -> Vec<String> {
        let mut out = Vec::new();
        loop {
            let l = self.lines.recv_timeout(Duration::from_secs(10)).expect("no output in time");
            let done = pred(&l);
            out.push(l);
            if done {
                return out;
            }
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_prints_live_items_and_listens_again_after_a_restart() {
    let mut r = rig_with_records();
    let w = Running::start(r.cmd(&["--json", "watch", DEV]));
    let has_seq = |n: u64| move |l: &str| record_seqs(&[serde_json::from_str(l).unwrap()]).contains(&n);
    let first = w.until(has_seq(15));
    assert!(first[0].contains("Start"));
    r.append(FOLDER, 16..=17);
    assert_eq!(record_seqs(&items(&w.until(has_seq(17)).join("\n"))), vec![16, 17]);
    r.ds.commit_now().unwrap();
    assert!(w.until(|l| l.contains("Committed")).last().unwrap().contains("17"));

    // The datalogger restarts: watch listens again after its last record.
    r.server.take().unwrap().shutdown();
    let ds = Datalogger::new(SystemClock::shared(), r.ds.config().clone());
    ds.open_experiment(FOLDER).unwrap();
    r.ds = ds;
    r.server = Some(serve::serve(serve::server_builder(&r.sock_dir()), r.ds.clone()).unwrap());
    let again = w.until(|l| l.contains("Start"));
    assert_eq!(record_seqs(&items(&again.join("\n"))), Vec::<u64>::new());
    r.append(FOLDER, 18..=18);
    let more = items(&w.until(has_seq(18)).join("\n"));
    assert_eq!(record_seqs(&more), vec![18]);
}

#[test]
fn records_follow_prints_new_records() {
    let r = rig_with_records();
    let data = r.data_dir();
    let w = Running::start(r.cmd(&["--json", "reactor", DEV, "records", "--follow", "--limit", "4", "--data-dir", data.to_str().unwrap()]));
    let seq = |l: &str| serde_json::from_str::<Json>(l).unwrap()["seq"].as_u64().unwrap();
    // Every page, then the stream.
    let got: Vec<u64> = w.until(|l| seq(l) == 15).iter().map(|l| seq(l)).collect();
    assert_eq!(got, (1..=15).collect::<Vec<_>>());
    r.append(FOLDER, 16..=18);
    let got: Vec<u64> = w.until(|l| seq(l) == 18).iter().map(|l| seq(l)).collect();
    assert_eq!(got, vec![16, 17, 18]);
}
