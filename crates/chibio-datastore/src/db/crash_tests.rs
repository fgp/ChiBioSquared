//! Crash tests: several writer processes (three
//! reactors and a supervisor) work on one database; the parent kills them at
//! random with SIGKILL, restarts them, and after every kill checks
//! `integrity_check` and the invariants:
//! * per device, `seq` is strictly increasing from 1, with gaps only after a
//!   `records_lost` marker, and every record the child reported as committed
//!   is present, with exactly the content it wrote;
//! * the newest checkpoint is consistent with its commit
//!   (`last_record_seq` = the `last_flushed_seq` stored inside it), there is
//!   at most one row per device, and its blob decodes;
//! * a device that joined has its run configuration.
//!
//! The children are this test binary itself, started with
//! `CHIBIO_DB_CRASH_CHILD` set and running the ignored test `crash_child`.
//! `CHIBIO_DB_CRASH_ITERS` sets the number of kills (default 50; more for a
//! longer run before a merge or on the device).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::DeviceId;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::{Connection, OpenFlags};

use super::tests::{ckpt, create_db, dev, script_files};
use super::*;

const ENV_ROLE: &str = "CHIBIO_DB_CRASH_CHILD";
const ENV_DB: &str = "CHIBIO_DB_CRASH_DB";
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

/// The record a child writes for `seq`: fully determined by `seq`, so the
/// parent can check the content.
fn expected(seq: u64) -> Record {
    let body = if seq % 7 == 0 {
        RecordBody::Event { event: "script_log".into(), data: serde_json::json!({"seq": seq}) }
    } else {
        let mut values = BTreeMap::new();
        values.insert("w.a".to_string(), Value::Float(seq as f64 * 0.5));
        if seq % 2 == 0 {
            values.insert("w.b".to_string(), Value::Int(seq as i64));
        }
        if seq % 3 == 0 {
            values.insert("w.c".to_string(), Value::Bool(seq % 6 == 0));
        }
        if seq % 5 == 0 {
            values.insert(format!("w.s{}", seq % 4), Value::String(format!("v{seq}")));
        }
        RecordBody::Sample { values }
    };
    let mut r = super::tests::rec(seq, body);
    r.segment = (seq / 50) as u32;
    r
}

fn child_writer(db: &Path, device: &DeviceId, seed: u64) {
    let mut rng = Rng(seed | 1);
    let mut r = ReactorDb::open(db, device).unwrap();
    let loaded = r.load().unwrap();
    // A resume sees a consistent state.
    if let Some(c) = &loaded.checkpoint {
        assert_eq!(c.last_record_seq, c.data.run.last_flushed_seq);
        assert!(c.last_record_seq <= loaded.last_seq);
    }
    assert_eq!(loaded.joined_at.is_some(), loaded.run_config.is_some());
    let rc = RunConfig {
        first_start: EpochMs(1),
        scripts: vec![ScriptRow { name: "w".into(), path: script_files()[0].path.clone(), sha256: script_files()[0].sha256.clone() }],
    };
    let mut out = std::io::stdout();
    loop {
        let n = 1 + rng.below(20);
        let first = r.next_seq();
        let records: Vec<Record> = (first..first + n).map(expected).collect();
        let last = first + n - 1;
        let mut ck = ckpt(last as i64, last as i64);
        ck.run.last_flushed_seq = last;
        let with_ckpt = rng.below(10) < 7;
        let c = Commit {
            now: EpochMs(last as i64),
            run_config: (!r.joined()).then_some(&rc),
            records: &records,
            checkpoint: with_ckpt.then_some(&ck),
        };
        match r.commit(&c) {
            Ok(rep) => {
                assert_eq!(rep.last_seq, last);
                writeln!(out, "ack {last}").unwrap();
                out.flush().unwrap();
            }
            Err(e) if e.is_busy() => {}
            Err(e) => panic!("commit: {e}"),
        }
        if r.wal_bytes() > WAL_LIMIT_BYTES {
            let _ = r.checkpoint_wal();
        }
        // Bursty but bounded: ≈ 100 commits/s per writer keeps the database small.
        std::thread::sleep(Duration::from_millis(5 + rng.below(15)));
    }
}

fn child_supervisor(db: &Path, seed: u64) {
    let mut rng = Rng(seed | 1);
    let s = SupervisorDb::open(db).unwrap();
    loop {
        match rng.below(10) {
            0 => {
                let d = dev(DEVICES[rng.below(3) as usize]);
                s.set_name(&d, Some(&format!("R{}", rng.below(100)))).unwrap();
            }
            1 => {
                let _ = s.shutdown_tick();
            }
            _ => {
                s.tick().unwrap();
            }
        }
        std::thread::sleep(Duration::from_millis(1 + rng.below(10)));
    }
}

/// Entry point of the child processes (does nothing in a normal test run).
#[test]
#[ignore]
fn crash_child() {
    let Ok(role) = std::env::var(ENV_ROLE) else { return };
    let db = PathBuf::from(std::env::var(ENV_DB).unwrap());
    let seed: u64 = std::env::var("CHIBIO_DB_CRASH_SEED").unwrap().parse().unwrap();
    match role.as_str() {
        "supervisor" => child_supervisor(&db, seed),
        d => child_writer(&db, &dev(d), seed),
    }
}

struct Proc {
    role: String,
    child: Child,
    acked: Arc<AtomicU64>,
}

fn spawn(db: &Path, role: &str, seed: u64, acked: Arc<AtomicU64>) -> Proc {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "db::crash_tests::crash_child", "--ignored", "--nocapture", "--test-threads=1"])
        .env(ENV_ROLE, role)
        .env(ENV_DB, db)
        .env("CHIBIO_DB_CRASH_SEED", seed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let a = acked.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(std::result::Result::ok) {
            if let Some(n) = line.strip_prefix("ack ") {
                a.fetch_max(n.parse().unwrap(), Ordering::SeqCst);
            }
        }
    });
    Proc { role: role.to_string(), child, acked }
}

/// Checks the invariants; with `full`, also the content of every record
/// (otherwise of those after `checked[device]`). Returns the records per device.
fn check(db: &Path, procs: &[Proc], full: bool, checked: &mut BTreeMap<String, u64>) -> u64 {
    let c = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    c.busy_timeout(Duration::from_secs(5)).unwrap();
    let ic: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(ic, "ok");
    // Acknowledgements first, then one snapshot for all checks below (writers
    // keep committing): everything acknowledged before it must be in it.
    let acks: Vec<u64> = procs.iter().map(|p| p.acked.load(Ordering::SeqCst)).collect();
    c.execute_batch("BEGIN; SELECT count(*) FROM experiment;").unwrap();
    let reader = DbReader::open(db).unwrap();
    let mut total = 0;
    for (p, &acked) in procs.iter().zip(&acks).filter(|(p, _)| p.role != "supervisor") {
        let d = dev(&p.role);
        let (count, max): (u64, u64) = c
            .query_row(
                "SELECT count(*), coalesce(max(seq), 0) FROM records r JOIN devices d USING (dev) WHERE d.device_id = ?1",
                [d.as_str()],
                |r| Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64)),
            )
            .unwrap();
        // Strictly increasing (the primary key), gaps only with a marker.
        // (Read in the snapshot: the writers keep committing.)
        let rows: Vec<(u64, Option<String>, Option<String>)> = c
            .prepare(
                "SELECT seq, event, data FROM records r JOIN devices d USING (dev) WHERE d.device_id = ?1 ORDER BY seq",
            )
            .unwrap()
            .query_map([d.as_str()], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(rows.len() as u64, count);
        let mut covered = 0;
        for (seq, event, data) in rows {
            assert_eq!(seq, covered + 1, "{}: gap without a records_lost marker before {seq}", p.role);
            covered = match (event.as_deref(), data) {
                (Some(chibio_api::data::events::RECORDS_LOST), Some(data)) => {
                    serde_json::from_str::<chibio_api::data::RecordsLost>(&data).unwrap().to
                }
                _ => seq,
            };
        }
        assert!(max >= acked, "{}: acknowledged {acked}, found {max}", p.role);
        let from = if full { 0 } else { checked.get(&p.role).copied().unwrap_or(0) };
        let recs = reader.records(&d, from, None).unwrap();
        for r in &recs {
            assert_eq!(*r, expected(r.seq), "{}: record {} differs", p.role, r.seq);
        }
        checked.insert(p.role.clone(), max);
        total += max;
        // One checkpoint row per device (all or nothing in its transaction),
        // consistent with its commit, and it decodes.
        let rows: i64 = c
            .query_row(
                "SELECT count(*) FROM checkpoints k JOIN devices d USING (dev) WHERE d.device_id = ?1",
                [d.as_str()],
                |r| r.get(0),
            )
            .unwrap();
        assert!(rows <= 1, "{}: {rows} checkpoint rows", p.role);
        if rows == 1 {
            let devno: i64 = c.query_row("SELECT dev FROM devices WHERE device_id = ?1", [d.as_str()], |r| r.get(0)).unwrap();
            let ck = chibio_store_read::read_checkpoint(&c, devno)
                .unwrap_or_else(|e| panic!("{}: {e}", p.role))
                .unwrap();
            assert_eq!(ck.data.run.last_flushed_seq, ck.last_record_seq);
            assert!(ck.last_record_seq <= max);
        }
        let (joined, rc): (bool, i64) = c
            .query_row(
                "SELECT d.joined_at IS NOT NULL, (SELECT count(*) FROM run_config r WHERE r.dev = d.dev)
                 FROM devices d WHERE d.device_id = ?1",
                [d.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap_or((false, 0));
        assert_eq!(joined, rc == 1, "{}: joined without run_config (or the reverse)", p.role);
        assert!(max == 0 || joined, "{}: records without joining", p.role);
    }
    c.execute_batch("COMMIT").unwrap();
    total
}

#[test]
fn several_writers_killed_at_random() {
    let iters: usize = std::env::var("CHIBIO_DB_CRASH_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(50);
    let tmp = tempfile::tempdir().unwrap();
    let db = db_path(tmp.path());
    drop(create_db(&db));
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let mut roles: Vec<String> = DEVICES.iter().map(|d| d.to_string()).collect();
    roles.push("supervisor".into());
    let mut procs: Vec<Proc> =
        roles.iter().map(|r| spawn(&db, r, rng.next(), Arc::new(AtomicU64::new(0)))).collect();
    let mut checked = BTreeMap::new();
    let started = Instant::now();
    for _ in 0..iters {
        std::thread::sleep(Duration::from_millis(5 + rng.below(40)));
        let i = rng.below(procs.len() as u64) as usize;
        procs[i].child.kill().unwrap(); // SIGKILL
        let status = procs[i].child.wait().unwrap();
        assert!(status.code().is_none(), "{} exited by itself: {status}", procs[i].role);
        check(&db, &procs, false, &mut checked);
        let acked = procs[i].acked.clone();
        let role = procs[i].role.clone();
        procs[i] = spawn(&db, &role, rng.next(), acked);
    }
    for p in &mut procs {
        p.child.kill().unwrap();
        p.child.wait().unwrap();
    }
    let total = check(&db, &procs, true, &mut checked);
    // Every writer made progress across the restarts.
    for p in procs.iter().filter(|p| p.role != "supervisor") {
        assert!(p.acked.load(Ordering::SeqCst) > 0, "{} never committed", p.role);
    }
    // A clean open afterwards recovers the WAL and passes the supervisor's check.
    let s = SupervisorDb::open(&db).unwrap();
    s.shutdown_tick().unwrap();
    eprintln!("{iters} kills, {total} records, {:.1} s", started.elapsed().as_secs_f64());
}
