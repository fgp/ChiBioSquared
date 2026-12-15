//! Crash test of the datalogger (docs/proposal-rpc-redesign.md, WP4): a child
//! process runs the datalogger (committer every 20 ms) and takes the records
//! of three simulated reactors from its stdin; the parent plays the
//! reactors, which run on across datalogger restarts (their `seq` keeps
//! counting), kills the child at random with SIGKILL between and during
//! commits, restarts it, and after every kill checks `integrity_check` and:
//! * per device, `seq` is strictly increasing from 1, with gaps only after a
//!   `records_lost` marker (reason `datalogger_restart`: what the killed
//!   datalogger held is lost), and every record has the content its reactor
//!   produced (nothing duplicated: the primary key, and no `seq` twice);
//! * every record the child reported as committed is present;
//! * the checkpoint row is consistent (`last_record_seq` = its
//!   `last_flushed_seq`, not above the records).
//!
//! Sometimes a reactor also "restarts while the datalogger is down": it
//! continues after the database's highest `seq` (proposal-data-collector
//! 3.2, "Both restart").
//!
//! `CHIBIO_DS_CRASH_ITERS` sets the number of kills (default 30).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chibio_api::data::{Record, RecordBody, RecordsLost, RecordsLostReason};
use chibio_api::vars::Value;
use chibio_clock::SystemClock;
use chibio_store_read::{AppendBatch, DbReader};
use rusqlite::{Connection, OpenFlags};

use super::{FOLDER, data_root};
use crate::db::tests::{ckpt_after, dev};
use crate::{Datalogger, DataloggerConfig};

const ENV_CHILD: &str = "CHIBIO_DS_CRASH_CHILD";
const DEVICES: [&str; 3] = ["11111111111111111111", "22222222222222222222", "33333333333333333333"];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The record a reactor produces for `seq`: fully determined by `seq` and
/// the device, so the parent can check the content.
fn expected(device: usize, seq: u64) -> Record {
    let body = if seq % 7 == 0 {
        RecordBody::Event { event: "script_log".into(), data: serde_json::json!({"seq": seq, "dev": device}) }
    } else {
        let mut values = BTreeMap::new();
        values.insert("w.a".to_string(), Value::Float(seq as f64 * 0.5 + device as f64));
        if seq % 3 == 0 {
            values.insert("w.c".to_string(), Value::Bool(seq % 6 == 0));
        }
        RecordBody::Sample { values }
    };
    let mut r = crate::db::tests::rec(seq, body);
    r.segment = (seq / 50) as u32;
    r
}

/// The child: a datalogger fed from stdin (`a <device index> <from> <to>
/// <ck>`), reporting `c <device index> <committed_seq>` on stdout.
fn child(root: &Path) {
    let mut cfg = DataloggerConfig::new(root);
    cfg.commit_interval = Duration::from_millis(20);
    let ds = Datalogger::new(SystemClock::shared(), cfg);
    ds.open_experiment(FOLDER).unwrap();
    ds.spawn_committer().unwrap();
    let reporter = ds.clone();
    std::thread::spawn(move || {
        let mut last: BTreeMap<String, u64> = BTreeMap::new();
        let mut out = std::io::stdout();
        loop {
            for d in reporter.health().devices {
                let i = DEVICES.iter().position(|x| *x == d.device.as_str()).unwrap();
                if last.insert(d.device.to_string(), d.committed_seq) != Some(d.committed_seq) {
                    writeln!(out, "c {i} {}", d.committed_seq).unwrap();
                    out.flush().unwrap();
                }
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    for line in std::io::stdin().lock().lines().map_while(std::result::Result::ok) {
        let f: Vec<u64> = line.split_whitespace().skip(1).map(|x| x.parse().unwrap()).collect();
        let [i, from, to, ck] = f[..] else { panic!("bad line {line:?}") };
        let i = i as usize;
        ds.append(AppendBatch {
            device: dev(DEVICES[i]),
            folder: FOLDER.into(),
            records: (from..=to).map(|s| expected(i, s)).collect(),
            checkpoint: (ck == 1).then(|| ckpt_after(to, to as i64, to as i64)),
        });
    }
}

/// Entry point of the child process (does nothing in a normal test run).
#[test]
#[ignore]
fn crash_child() {
    let Ok(root) = std::env::var(ENV_CHILD) else { return };
    child(Path::new(&root));
}

struct Proc {
    child: Child,
    stdin: ChildStdin,
}

fn spawn(root: &Path, acked: &Arc<Vec<AtomicU64>>) -> Proc {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::crash::crash_child", "--ignored", "--nocapture", "--test-threads=1"])
        .env(ENV_CHILD, root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let stdin = child.stdin.take().unwrap();
    let a = acked.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(std::result::Result::ok) {
            if let Some(rest) = line.strip_prefix("c ") {
                let (i, seq) = rest.split_once(' ').unwrap();
                a[i.parse::<usize>().unwrap()].fetch_max(seq.parse().unwrap(), Ordering::SeqCst);
            }
        }
    });
    Proc { child, stdin }
}

/// Checks the invariants of the module docs; returns per device the
/// highest `seq` accounted for and the number of gap markers.
fn check(db: &Path, acked: &[AtomicU64]) -> Vec<(u64, usize)> {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let ic: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(ic, "ok");
    let reader = DbReader::open(db).unwrap();
    let mut out = Vec::new();
    for (i, d) in DEVICES.iter().enumerate() {
        let acked = acked[i].load(Ordering::SeqCst);
        let recs = reader.records(&dev(d), 0, None).unwrap();
        let mut covered = 0;
        let mut markers = 0;
        for r in &recs {
            assert_eq!(r.seq, covered + 1, "{d}: gap without a records_lost marker before {}", r.seq);
            match RecordsLost::of(r) {
                Some(g) => {
                    assert_eq!((g.from, g.reason), (r.seq, RecordsLostReason::DataloggerRestart), "{d}: {g:?}");
                    markers += 1;
                }
                None => assert_eq!(*r, expected(i, r.seq), "{d}: record {} differs", r.seq),
            }
            covered = RecordsLost::covered_by(r);
        }
        assert!(covered >= acked, "{d}: committed {acked} reported, the database has up to {covered}");
        assert_eq!(reader.last_seq(&dev(d)).unwrap(), covered);
        if let Some(ck) = reader.checkpoint(&dev(d)).unwrap() {
            assert_eq!(ck.data.run.last_flushed_seq, ck.last_record_seq);
            assert!(ck.last_record_seq <= covered, "{d}: checkpoint after {} beyond {covered}", ck.last_record_seq);
        }
        out.push((covered, markers));
    }
    out
}

#[test]
fn datalogger_killed_at_random() {
    let iters: usize = std::env::var("CHIBIO_DS_CRASH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = data_root(tmp.path());
    let db: PathBuf = cfg.db_path(FOLDER);
    let mut rng = Rng(0x5eed_da7a_0000_0001);
    let acked: Arc<Vec<AtomicU64>> = Arc::new(DEVICES.iter().map(|_| AtomicU64::new(0)).collect());
    // The reactors' next seq: they run on across datalogger restarts.
    let next = Mutex::new([1u64; 3]);
    let started = Instant::now();
    let mut proc = spawn(tmp.path(), &acked);
    let mut last = Vec::new();
    for _ in 0..iters {
        let until = Instant::now() + Duration::from_millis(10 + rng.below(80));
        while Instant::now() < until {
            let i = rng.below(3) as usize;
            let n = 1 + rng.below(5);
            let ck = u64::from(rng.below(4) == 0);
            let mut nx = next.lock().unwrap();
            let line = format!("a {i} {} {} {ck}\n", nx[i], nx[i] + n - 1);
            nx[i] += n;
            drop(nx);
            // A write to a dying datalogger fails: those records are lost (a gap).
            let _ = proc.stdin.write_all(line.as_bytes()).and_then(|_| proc.stdin.flush());
            std::thread::sleep(Duration::from_millis(1 + rng.below(3)));
        }
        proc.child.kill().unwrap(); // SIGKILL
        let status = proc.child.wait().unwrap();
        assert!(status.code().is_none(), "the datalogger exited by itself: {status}");
        last = check(&db, &acked);
        // Sometimes a reactor restarted too while the datalogger was down: it
        // continues after the database's highest seq.
        if rng.below(5) == 0 {
            let i = rng.below(3) as usize;
            next.lock().unwrap()[i] = last[i].0 + 1;
        }
        proc = spawn(tmp.path(), &acked);
    }
    drop(proc.stdin);
    proc.child.kill().unwrap();
    proc.child.wait().unwrap();
    let last2 = check(&db, &acked);
    assert!(last2.iter().zip(&last).all(|(a, b)| a.0 >= b.0));
    for (i, d) in DEVICES.iter().enumerate() {
        assert!(acked[i].load(Ordering::SeqCst) > 0, "{d} never committed");
    }
    let markers: usize = last2.iter().map(|(_, m)| m).sum();
    assert!(iters < 10 || markers > 0, "no gap was ever marked in {iters} kills");
    eprintln!(
        "{iters} kills, records up to {:?}, {markers} gap markers, {:.1} s",
        last2.iter().map(|(c, _)| c).collect::<Vec<_>>(),
        started.elapsed().as_secs_f64()
    );
}
