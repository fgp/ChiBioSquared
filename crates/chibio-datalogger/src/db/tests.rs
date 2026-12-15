//! Unit tests of `storage::db` (one process). The multi-process crash tests
//! are in `crash_tests`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chibio_api::data::{Record, RecordBody, RunCheckpoint, SCHEMA_VERSION, ScriptStateFile, VarsFile};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::Connection;

use super::*;

pub(crate) const DEV_A: &str = "49163623021729157794";
pub(crate) const DEV_B: &str = "12296622731729157794";

pub(crate) fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

pub(crate) fn meta() -> ExperimentMeta {
    ExperimentMeta {
        folder: "2026-12-09T08-00-00_test".into(),
        name: "test".into(),
        created: EpochMs(1_796_800_000_000),
        created_clock: ClockTrust::UserConfirmed,
        ended: None,
        notes: String::new(),
        default_config: None,
    }
}

/// The source of the one script of the tests' experiment copy.
pub(crate) const CYCLE_SOURCE: &str = "fn cycle() {}";

/// The experiment's copy of the library in the tests (only recorded: the
/// database never reads the files).
pub(crate) fn script_files() -> Vec<ScriptFile> {
    let info = chibio_api::control::ScriptInfo {
        title: "Cycle".into(),
        description: "The test cycle".into(),
        standard: false,
        needs: vec!["od".into()],
        owns: vec!["stir".into()],
        exports: Vec::new(),
        error: None,
    };
    vec![
        ScriptFile { path: "std/cycle.rhai".into(), sha256: chibio_store_read::sha256_hex(CYCLE_SOURCE.as_bytes()), info: Ok(info) },
        ScriptFile {
            path: "std/broken.rhai".into(),
            sha256: chibio_store_read::sha256_hex(b"let x = ;"),
            info: Err("syntax error (line 1)".into()),
        },
    ]
}

/// A database as the supervisor creates it, with [`script_files`].
pub(crate) fn create_db(p: &Path) -> SupervisorDb {
    SupervisorDb::create(p, &meta(), &script_files()).unwrap()
}

pub(crate) fn new_db(dir: &Path) -> (PathBuf, SupervisorDb) {
    let p = db_path(dir);
    let s = create_db(&p);
    (p, s)
}

pub(crate) fn rec(seq: u64, body: RecordBody) -> Record {
    Record {
        seq,
        body,
        source: "cycle".into(),
        slot: Some(Slot::M0),
        t_wall: EpochMs(1_796_800_000_000 + seq as i64 * 1000),
        t_exp: seq as f64 * 1.5,
        t_tentative: false,
        segment: 0,
    }
}

pub(crate) fn sample(seq: u64, values: &[(&str, Value)]) -> Record {
    rec(seq, RecordBody::Sample { values: values.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() })
}

pub(crate) fn ckpt(last_commit_wall: i64, marker: i64) -> CheckpointData {
    CheckpointData {
        run: RunCheckpoint {
            schema: SCHEMA_VERSION,
            active: vec![],
            last_runs: BTreeMap::new(),
            elapsed_s: marker as f64,
            last_commit_wall: EpochMs(last_commit_wall),
            boot: None,
            segment: 0,
            segment_tentative: false,
            unresolved_segments: vec![],
            last_flushed_seq: 0,
            timers: BTreeMap::new(),
        },
        vars: VarsFile { schema: SCHEMA_VERSION, values: BTreeMap::new(), saved: BTreeMap::new(), other: BTreeMap::new() },
        script_state: [(
            "cycle".to_string(),
            ScriptStateFile {
                schema: SCHEMA_VERSION,
                script: "cycle".into(),
                state: serde_json::from_value(serde_json::json!({"n": marker})).unwrap(),
            },
        )]
        .into(),
    }
}

/// [`ckpt`] taken after record `seq` (its `last_flushed_seq`).
pub(crate) fn ckpt_after(seq: u64, last_commit_wall: i64, marker: i64) -> CheckpointData {
    let mut c = ckpt(last_commit_wall, marker);
    c.run.last_flushed_seq = seq;
    c
}

pub(crate) fn run_config() -> RunConfig {
    RunConfig {
        first_start: EpochMs(1_796_800_001_000),
        scripts: vec![ScriptRow { name: "cycle".into(), path: "std/cycle.rhai".into(), sha256: script_files()[0].sha256.clone() }],
    }
}

pub(crate) fn now() -> EpochMs {
    EpochMs(1_796_800_100_000)
}

#[test]
fn create_open_and_header() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    assert_eq!(s.experiment().unwrap(), meta());
    let c = s.connection();
    let mode: String = c.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    assert_eq!(mode, "wal");
    let ps: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
    assert_eq!(ps, schema::PAGE_SIZE as i64);
    assert!(!tmp.path().join("experiment.sqlite.tmp").exists());
    assert!(matches!(SupervisorDb::create(&p, &meta(), &[]), Err(DbError::AlreadyExists(_))));
    // The copy of the library as recorded at the creation, declarations and
    // load errors included, by path.
    let r = DbReader::open(&p).unwrap();
    let mut expected = script_files();
    expected.reverse();
    assert_eq!(r.experiment_scripts().unwrap(), expected);
    let hashes = r.experiment_script_hashes().unwrap();
    assert_eq!(hashes["std/cycle.rhai"], expected[1].sha256);
    assert_eq!(hashes.len(), 2);
    drop(s);
    let s = SupervisorDb::open(&p).unwrap();
    assert_eq!(s.experiment().unwrap().name, "test");
    assert!(matches!(ReactorDb::open(&tmp.path().join("nope.sqlite"), &dev(DEV_A)), Err(DbError::NotFound(_))));
}

#[test]
fn create_replaces_leftovers_of_an_interrupted_create() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(tmp.path().join("experiment.sqlite.tmp"), b"half-written").unwrap();
    std::fs::write(tmp.path().join("experiment.sqlite.tmp-journal"), b"junk").unwrap();
    let (_, s) = new_db(tmp.path());
    assert_eq!(s.experiment().unwrap(), meta());
    assert!(!tmp.path().join("experiment.sqlite.tmp").exists());
    assert!(!tmp.path().join("experiment.sqlite.tmp-journal").exists());
}

#[test]
fn foreign_and_unknown_versions_are_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let other = tmp.path().join("other.sqlite");
    Connection::open(&other).unwrap().execute_batch("CREATE TABLE t (x)").unwrap();
    assert!(matches!(SupervisorDb::open(&other), Err(DbError::NotExperimentDb { .. })));
    assert!(matches!(ReactorDb::open(&other, &dev(DEV_A)), Err(DbError::NotExperimentDb { .. })));
    assert!(matches!(DbReader::open(&other), Err(DbError::NotExperimentDb { .. })));

    let (p, s) = new_db(tmp.path());
    s.connection().pragma_update(None, "user_version", schema::SCHEMA_VERSION + 1).unwrap();
    drop(s);
    assert!(matches!(SupervisorDb::open(&p), Err(DbError::UnsupportedVersion { .. })));
    assert!(matches!(ReactorDb::open(&p, &dev(DEV_A)), Err(DbError::UnsupportedVersion { .. })));
}

#[test]
fn reactor_round_trip_and_resume() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    assert!(!r.joined());
    assert_eq!(r.load().unwrap().joined_at, None);
    let mut confirmed = rec(5, RecordBody::ClockConfirmed { gap_s: -2.5, true_resume_wall: EpochMs(1_796_800_000_123) });
    confirmed.source = "ntp".into();
    let mut no_slot = rec(7, RecordBody::Event { event: "device_unavailable".into(), data: serde_json::Value::Null });
    no_slot.slot = None;
    let records = vec![
        sample(1, &[
            ("cycle.od", Value::Float(0.5123456789)),
            ("cycle.flag", Value::Bool(true)),
            ("cycle.n", Value::Int(-7)),
            ("cycle.mode", Value::String("chemostat".into())),
            ("cycle.whole", Value::Float(2.0)),
        ]),
        rec(2, RecordBody::Event { event: "start".into(), data: serde_json::json!({"scripts": {"cycle": "ab"}}) }),
        sample(3, &[]),
        sample(4, &[("cycle.flag", Value::Bool(false)), ("cycle.od", Value::Float(0.6))]),
        confirmed,
        rec(6, RecordBody::ClockUnresolved {}),
        no_slot,
    ];
    let rc = run_config();
    let ck = ckpt_after(7, 1_796_800_002_000, 1);
    let rep = r
        .commit(&Commit { now: now(), run_config: Some(&rc), records: &records, checkpoint: Some(&ck) })
        .unwrap();
    assert_eq!(rep, CommitReport { last_seq: 7, checkpoint_seq: Some(7) });
    assert!(r.joined());
    assert_eq!(r.records(0, None).unwrap(), records);
    assert_eq!(r.records(2, Some(2)).unwrap(), records[2..4].to_vec());

    // Another process (or a restart) sees the same.
    let r2 = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    assert_eq!(r2.next_seq(), 8);
    let l = r2.load().unwrap();
    assert_eq!(l.joined_at, Some(rc.first_start));
    assert_eq!(l.run_config, Some(rc));
    assert_eq!(l.last_seq, 7);
    let c = l.checkpoint.unwrap();
    assert_eq!((c.last_record_seq, c.written_at), (7, now()));
    assert_eq!(c.data, ck);
    let reader = DbReader::open(&p).unwrap();
    assert_eq!(reader.records(&dev(DEV_A), 0, None).unwrap(), records);
    assert_eq!(reader.tail(&dev(DEV_A), 2).unwrap(), records[5..].to_vec());
    assert_eq!(reader.records(&dev(DEV_B), 0, None).unwrap(), vec![]);
    assert_eq!(reader.newest_commit_wall().unwrap(), Some(EpochMs(1_796_800_002_000)));

    // A later commit continues the sequence; the run config cannot be rewritten.
    let mut r2 = r2;
    let more = vec![sample(8, &[("cycle.od", Value::Float(0.7))])];
    assert!(matches!(
        r2.commit(&Commit { now: now(), run_config: Some(&run_config()), records: &more, checkpoint: None }),
        Err(DbError::Invalid(_))
    ));
    r2.commit(&Commit { records: &more, ..Commit::at(now()) }).unwrap();
    assert_eq!(r2.last_seq(), 8);
}

#[test]
fn invalid_records_are_refused_before_writing() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let nan = vec![sample(1, &[("x.y", Value::Float(f64::NAN))])];
    assert!(matches!(r.commit(&Commit { records: &nan, ..Commit::at(now()) }), Err(DbError::Invalid(_))));
    let mut inf = sample(1, &[]);
    inf.t_exp = f64::INFINITY;
    assert!(matches!(r.commit(&Commit { records: &[inf], ..Commit::at(now()) }), Err(DbError::Invalid(_))));
    // A run configuration with a hash or a file the experiment's copy does
    // not have.
    let mut bad_hash = run_config();
    bad_hash.scripts[0].sha256 = chibio_store_read::sha256_hex(b"other");
    let mut bad_path = run_config();
    bad_path.scripts[0].path = "std/other.rhai".into();
    for bad in [bad_hash, bad_path] {
        assert!(matches!(r.commit(&Commit { run_config: Some(&bad), ..Commit::at(now()) }), Err(DbError::Invalid(_))));
    }
    assert_eq!(r.last_seq(), 0);
    assert!(!r.joined());
    let n: i64 = r.connection().query_row("SELECT count(*) FROM devices", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 0);
    // An empty commit writes nothing.
    r.commit(&Commit::at(now())).unwrap();
    assert!(!r.joined());
}

#[test]
fn checkpoint_is_one_row_per_device_overwritten_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut a = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let mut b = ReactorDb::open(&p, &dev(DEV_B)).unwrap();
    for i in 1..=5u64 {
        let recs = vec![sample(i, &[("a.b", Value::Int(i as i64))])];
        let ck = ckpt_after(i, 1_796_800_000_000 + i as i64, i as i64);
        let rep = a
            .commit(&Commit { records: &recs, checkpoint: Some(&ck), ..Commit::at(EpochMs(i as i64)) })
            .unwrap();
        assert_eq!(rep.checkpoint_seq, Some(i));
        if i == 2 {
            b.commit(&Commit { checkpoint: Some(&ckpt(7, 77)), ..Commit::at(EpochMs(9)) }).unwrap();
        }
        let n: i64 = a.connection().query_row("SELECT count(*) FROM checkpoints", [], |x| x.get(0)).unwrap();
        assert_eq!(n, if i >= 2 { 2 } else { 1 }, "one row per device");
    }
    let c = a.load().unwrap().checkpoint.unwrap();
    assert_eq!((c.last_record_seq, c.written_at, c.data.run.elapsed_s), (5, EpochMs(5), 5.0));
    assert_eq!(c.data, ckpt_after(5, 1_796_800_000_005, 5));
    // The other device's row is untouched.
    assert_eq!(b.load().unwrap().checkpoint.unwrap().data.run.elapsed_s, 77.0);
    // The row is a compressed blob, not clear text.
    let (ty, len): (String, i64) = a
        .connection()
        .query_row("SELECT typeof(data), length(data) FROM checkpoints WHERE dev = 1", [], |x| Ok((x.get(0)?, x.get(1)?)))
        .unwrap();
    assert_eq!(ty, "blob");
    assert!(len < serde_json::to_vec(&c.data).unwrap().len() as i64, "compressed");
    // A reopen continues; there is still one row.
    let mut a = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    a.commit(&Commit { checkpoint: Some(&ckpt_after(5, 1, 6)), ..Commit::at(EpochMs(6)) }).unwrap();
    let n: i64 = a
        .connection()
        .query_row("SELECT count(*) FROM checkpoints WHERE dev = 1", [], |x| x.get(0))
        .unwrap();
    assert_eq!(n, 1);
    let c = a.load().unwrap().checkpoint.unwrap();
    assert_eq!((c.last_record_seq, c.data.run.elapsed_s), (5, 6.0));
}

#[test]
fn an_undecodable_checkpoint_is_an_error_not_a_fallback() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    for i in 1..=2u64 {
        r.commit(&Commit {
            records: &[sample(i, &[])],
            checkpoint: Some(&ckpt(1, i as i64)),
            ..Commit::at(now())
        })
        .unwrap();
    }
    let valid_zlib_wrong_json = chibio_store_read::checkpoint::compress_checkpoint_json(b"{\"run\": 1}").unwrap();
    for bad in [&b"not zlib at all"[..], &valid_zlib_wrong_json[..], &[][..]] {
        r.connection().execute("UPDATE checkpoints SET data = ?1", [bad]).unwrap();
        match r.load() {
            Err(DbError::BadCheckpoint(e)) => assert!(!e.is_empty()),
            other => panic!("{other:?}"),
        }
    }
    // A flipped byte in a real blob is caught (zlib checksum or JSON).
    r.commit(&Commit { checkpoint: Some(&ckpt(1, 3)), ..Commit::at(now()) }).unwrap();
    let mut blob: Vec<u8> = r.connection().query_row("SELECT data FROM checkpoints", [], |x| x.get(0)).unwrap();
    let mid = blob.len() / 2;
    blob[mid] ^= 0xff;
    r.connection().execute("UPDATE checkpoints SET data = ?1", [&blob]).unwrap();
    assert!(matches!(r.load(), Err(DbError::BadCheckpoint(_))));
    // A wrong data schema is refused too.
    let mut ck = ckpt(1, 4);
    ck.vars.schema = 99;
    r.commit(&Commit { checkpoint: Some(&ck), ..Commit::at(now()) }).unwrap();
    assert!(matches!(r.load(), Err(DbError::BadCheckpoint(_))));
    // The next good checkpoint overwrites it and resume works again.
    r.commit(&Commit { checkpoint: Some(&ckpt(1, 5)), ..Commit::at(now()) }).unwrap();
    assert_eq!(r.load().unwrap().checkpoint.unwrap().data.run.elapsed_s, 5.0);
}

#[test]
fn devices_names_and_ownership() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    // Named before it joins.
    s.set_name(&dev(DEV_B), Some("R2")).unwrap();
    let mut a = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let mut b = ReactorDb::open(&p, &dev(DEV_B)).unwrap();
    assert!(!b.joined());
    a.commit(&Commit { records: &[sample(1, &[("x.v", Value::Int(1))])], ..Commit::at(EpochMs(10)) }).unwrap();
    b.commit(&Commit { records: &[sample(1, &[("x.v", Value::Int(2))])], ..Commit::at(EpochMs(20)) }).unwrap();
    b.commit(&Commit { records: &[sample(2, &[("x.v", Value::Float(2.5))])], ..Commit::at(EpochMs(30)) }).unwrap();
    s.set_name(&dev(DEV_A), Some("R1")).unwrap();
    let d = s.devices().unwrap();
    assert_eq!(d, vec![
        DeviceInfo { device_id: dev(DEV_A), name: Some("R1".into()), joined_at: Some(EpochMs(10)) },
        DeviceInfo { device_id: dev(DEV_B), name: Some("R2".into()), joined_at: Some(EpochMs(20)) },
    ]);
    s.set_name(&dev(DEV_A), None).unwrap();
    assert_eq!(s.devices().unwrap()[0].name, None);
    // Per-device seq; the same name with two types reads back with each type.
    let rb = DbReader::open(&p).unwrap().records(&dev(DEV_B), 0, None).unwrap();
    assert_eq!(rb.len(), 2);
    assert!(matches!(&rb[1].body, RecordBody::Sample { values } if values["x.v"] == Value::Float(2.5)));
    let ra = a.records(0, None).unwrap();
    assert!(matches!(&ra[0].body, RecordBody::Sample { values } if values["x.v"] == Value::Int(1)));
    let nvars: i64 = s.connection().query_row("SELECT count(*) FROM variables", [], |x| x.get(0)).unwrap();
    assert_eq!(nvars, 2);
}

#[test]
fn segments_and_samples_view() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    s.set_name(&dev(DEV_A), Some("R1")).unwrap();
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let mut recs = Vec::new();
    // Segment 0 trusted; 1 tentative then unresolved; 2 tentative then confirmed (+10 s); 3 tentative, open.
    for (seq, seg, tent) in [(1, 0, false), (2, 1, true), (3, 2, true), (4, 3, true)] {
        let mut x = sample(seq, &[("c.od", Value::Float(seq as f64))]);
        x.segment = seg;
        x.t_tentative = tent;
        recs.push(x);
    }
    let mut unres = rec(5, RecordBody::ClockUnresolved {});
    unres.segment = 1;
    let mut conf = rec(6, RecordBody::ClockConfirmed { gap_s: 10.0, true_resume_wall: EpochMs(5) });
    conf.segment = 2;
    recs.push(unres);
    recs.push(conf);
    r.commit(&Commit { records: &recs, ..Commit::at(now()) }).unwrap();
    let segs = r.segments().unwrap();
    assert_eq!(segs.len(), 4);
    assert_eq!(segs[1], SegmentInfo { segment: 1, tentative: true, gap_s: None, true_resume_wall: None, unresolved: true });
    assert_eq!(segs[2].gap_s, Some(10.0));
    assert!(segs[3].tentative && segs[3].gap_s.is_none());
    assert!(!segs[0].tentative);

    let rows: Vec<(String, i64, i64, f64, i64, f64)> = {
        let c = DbReader::open(&p).unwrap();
        let mut st = c
            .connection()
            .prepare("SELECT reactor, seq, t_wall, t_exp, epoch, value FROM samples WHERE variable = 'c.od' ORDER BY seq")
            .unwrap();
        st.query_map([], |x| Ok((x.get(0)?, x.get(1)?, x.get(2)?, x.get(3)?, x.get(4)?, x.get(5)?)))
            .unwrap()
            .map(|x| x.unwrap())
            .collect()
    };
    let base = 1_796_800_000_000i64;
    assert_eq!(rows, vec![
        ("R1".into(), 1, base + 1000, 1.5, 0, 1.0),
        ("R1".into(), 2, base + 2000, 3.0, 1, 2.0),
        ("R1".into(), 3, base + 3000 + 10_000, 4.5 + 10.0, 0, 3.0),
        ("R1".into(), 4, base + 4000, 6.0, 2, 4.0),
    ]);
}

#[test]
fn busy_commit_fails_cleanly_and_retries() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    r.connection().busy_timeout(std::time::Duration::from_millis(50)).unwrap();
    r.commit(&Commit { records: &[sample(1, &[("a.x", Value::Int(1))])], ..Commit::at(now()) }).unwrap();
    let blocker = Connection::open(&p).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let recs = vec![sample(2, &[("a.new", Value::Int(2))])];
    let ck = ckpt(1, 1);
    let e = r.commit(&Commit { records: &recs, checkpoint: Some(&ck), ..Commit::at(now()) }).unwrap_err();
    assert!(e.is_busy(), "{e}");
    assert_eq!(r.last_seq(), 1);
    blocker.execute_batch("ROLLBACK").unwrap();
    r.commit(&Commit { records: &recs, checkpoint: Some(&ck), ..Commit::at(now()) }).unwrap();
    assert_eq!(r.records(1, None).unwrap(), recs);
}

#[test]
fn failure_inside_the_transaction_rolls_back_everything() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    r.commit(&Commit { records: &[sample(1, &[])], ..Commit::at(now()) }).unwrap();
    // Our checkpoint write fails after the records and a new variable were
    // inserted (a trigger stands in for any error).
    let other = Connection::open(&p).unwrap();
    other
        .execute_batch("CREATE TRIGGER boom BEFORE INSERT ON checkpoints BEGIN SELECT RAISE(ABORT, 'boom'); END;")
        .unwrap();
    let recs = vec![sample(2, &[("new.var", Value::Float(1.0))])];
    let ck = ckpt(1, 1);
    assert!(r.commit(&Commit { records: &recs, checkpoint: Some(&ck), ..Commit::at(now()) }).is_err());
    assert_eq!(r.last_seq(), 1);
    let n: i64 = other.query_row("SELECT count(*) FROM variables", [], |x| x.get(0)).unwrap();
    assert_eq!(n, 0);
    // Remove the trigger; the same commit goes through, and the variable id
    // of the rolled-back attempt is not used from the cache.
    other.execute_batch("DROP TRIGGER boom").unwrap();
    other.execute("INSERT INTO variables (var, name, type) VALUES (1, 'squatter', 'int')", []).unwrap();
    r.commit(&Commit { records: &recs, checkpoint: Some(&ck), ..Commit::at(now()) }).unwrap();
    assert_eq!(DbReader::open(&p).unwrap().records(&dev(DEV_A), 1, None).unwrap(), recs);
}

#[test]
fn supervisor_end_tick_and_truncate() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    for i in 1..=20u64 {
        r.commit(&Commit { records: &[sample(i, &[("a.x", Value::Float(i as f64))])], ..Commit::at(now()) }).unwrap();
    }
    assert!(s.wal_bytes() > 0);
    let t = s.tick().unwrap();
    assert!(!t.busy && t.wal_frames > 0 && t.checkpointed == t.wal_frames, "{t:?}");
    let m = s.end(EpochMs(42)).unwrap();
    assert_eq!(m.ended, Some(EpochMs(42)));
    assert_eq!(s.end(EpochMs(50)).unwrap().ended, Some(EpochMs(42)));
    drop(r);
    s.shutdown_tick().unwrap();
    assert_eq!(s.wal_bytes(), 0);
    let r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    assert_eq!(r.last_seq(), 20);
    assert!(!r.checkpoint_wal().unwrap().busy);
}

#[test]
fn reader_sees_committed_state_while_writer_works() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let reader = DbReader::open(&p).unwrap();
    assert_eq!(reader.last_seq(&dev(DEV_A)).unwrap(), 0);
    for i in 1..=10u64 {
        r.commit(&Commit { records: &[sample(i, &[("a.x", Value::Int(i as i64))])], ..Commit::at(now()) }).unwrap();
        assert_eq!(reader.last_seq(&dev(DEV_A)).unwrap(), i);
    }
    // A reader inside a long read transaction keeps its snapshot.
    let c = reader.connection();
    c.execute_batch("BEGIN").unwrap();
    let before: i64 = c.query_row("SELECT count(*) FROM records", [], |x| x.get(0)).unwrap();
    r.commit(&Commit { records: &[sample(11, &[])], ..Commit::at(now()) }).unwrap();
    let during: i64 = c.query_row("SELECT count(*) FROM records", [], |x| x.get(0)).unwrap();
    assert_eq!(before, during);
    c.execute_batch("COMMIT").unwrap();
    assert_eq!(reader.last_seq(&dev(DEV_A)).unwrap(), 11);
}

#[test]
fn a_new_database_has_the_current_schema() {
    let tmp = tempfile::tempdir().unwrap();
    let (_, s) = new_db(tmp.path());
    assert_eq!(s.experiment().unwrap().notes, "");
    let idx: i64 = s
        .connection()
        .query_row("SELECT count(*) FROM sqlite_master WHERE name = 'records_t_exp'", [], |x| x.get(0))
        .unwrap();
    assert_eq!(idx, 1);
}

#[test]
fn notes_are_set_replaced_and_limited() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    s.set_notes("first\nline two ü").unwrap();
    assert_eq!(DbReader::open(&p).unwrap().experiment().unwrap().notes, "first\nline two ü");
    s.set_notes("").unwrap();
    assert_eq!(s.experiment().unwrap().notes, "");
    // The limit is in bytes: exactly the limit is accepted, one more is not.
    let max = "x".repeat(schema::MAX_NOTES_BYTES);
    s.set_notes(&max).unwrap();
    let err = s.set_notes(&format!("{max}y")).unwrap_err();
    assert!(matches!(err, DbError::Invalid(_)), "{err}");
    assert_eq!(s.experiment().unwrap().notes.len(), schema::MAX_NOTES_BYTES);
    let multibyte = "ü".repeat(schema::MAX_NOTES_BYTES / 2 + 1);
    assert!(s.set_notes(&multibyte).is_err());
}

/// Gaps in `seq` are accepted and marked; duplicates are dropped; a
/// checkpoint cannot be ahead of the records (docs/proposal-data-collector.md,
/// 3.3).
#[test]
fn gaps_are_marked_and_duplicates_dropped() {
    use chibio_api::data::{RecordsLost, RecordsLostReason, SOURCE_DATALOGGER, events};
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut r = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let first = vec![sample(1, &[]), sample(2, &[])];
    r.commit(&Commit { run_config: Some(&run_config()), records: &first, ..Commit::at(now()) }).unwrap();
    // 3 and 4 are missing; 2 is a duplicate, and so is the second 6.
    let mut later = sample(5, &[("a.b", Value::Int(5))]);
    later.t_exp = 99.0;
    let batch = vec![sample(2, &[]), later.clone(), sample(6, &[]), sample(6, &[])];
    let rep = r.commit(&Commit { records: &batch, ..Commit::at(now()) }).unwrap();
    assert_eq!(rep.last_seq, 6);
    let stored = r.records(0, None).unwrap();
    assert_eq!(stored.iter().map(|x| x.seq).collect::<Vec<_>>(), vec![1, 2, 3, 5, 6]);
    let marker = &stored[2];
    assert_eq!(RecordsLost::of(marker), Some(RecordsLost { from: 3, to: 4, reason: RecordsLostReason::Unknown }));
    assert_eq!(marker.source, SOURCE_DATALOGGER);
    assert!(matches!(&marker.body, RecordBody::Event { event, .. } if event == events::RECORDS_LOST));
    assert_eq!(marker.t_exp, later.t_exp, "the marker takes the times of the record after the gap");
    assert_eq!(stored[3], later);

    // A marker sent by the datalogger is taken as it is, and accounts for its
    // whole gap, also after a reopen.
    let lost = RecordsLost { from: 7, to: 9, reason: RecordsLostReason::DataloggerRestart };
    let m = lost.marker(&sample(10, &[]));
    r.commit(&Commit { records: std::slice::from_ref(&m), ..Commit::at(now()) }).unwrap();
    assert_eq!(r.last_seq(), 9);
    let r2 = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    assert_eq!((r2.last_seq(), r2.load().unwrap().last_seq), (9, 9));
    assert_eq!(DbReader::open(&p).unwrap().last_seq(&dev(DEV_A)).unwrap(), 9);
    let mut r = r2;
    // 8 is inside the marked gap: a duplicate.
    r.commit(&Commit { records: &[sample(8, &[]), sample(10, &[])], ..Commit::at(now()) }).unwrap();
    let seqs: Vec<u64> = r.records(0, None).unwrap().iter().map(|x| x.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3, 5, 6, 7, 10]);

    // A checkpoint ahead of the records is refused.
    assert!(matches!(
        r.commit(&Commit { checkpoint: Some(&ckpt_after(11, 1, 1)), ..Commit::at(now()) }),
        Err(DbError::Invalid(_))
    ));
    let rep = r.commit(&Commit { checkpoint: Some(&ckpt_after(10, 1, 1)), ..Commit::at(now()) }).unwrap();
    assert_eq!(rep.checkpoint_seq, Some(10));
}
