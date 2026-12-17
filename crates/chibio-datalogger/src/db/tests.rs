//! Unit tests of `storage::db` (one process). The multi-process crash tests
//! are in `crash_tests`.

use std::path::{Path, PathBuf};

use chibio_api::data::RecordBody;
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
        ending: None,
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
pub(crate) fn create_db(p: &Path) -> ManagerDb {
    ManagerDb::create(p, &meta(), &script_files(), &[]).unwrap()
}

pub(crate) fn new_db(dir: &Path) -> (PathBuf, ManagerDb) {
    let p = db_path(dir);
    let s = create_db(&p);
    (p, s)
}

/// A history row `seq` with `values`.
pub(crate) fn hist(seq: u64, values: &[(&str, Option<Value>)]) -> Row {
    Row {
        seq,
        times: RowTimes {
            t_wall: EpochMs(1_796_800_000_000 + seq as i64 * 1000),
            t_mono: seq as i64 * 1_000_000_000,
            boot_id: "boot".into(),
            t_exp: Some(seq as f64 * 1.5),
            t_tentative: false,
            segment: Some(0),
            slot: Some(Slot::M0.to_string()),
        },
        body: RowBody::History { values: values.iter().map(|(k, v)| (k.to_string(), v.clone())).collect() },
    }
}

/// Writes `rows` of `device`.
pub(crate) fn write(db: &mut ExperimentDb, device: &str, rows: Vec<Row>, at: EpochMs) {
    let w = DeviceWrite { device: dev(device), replace_all: false, upserts: vec![], deletes: vec![], rows, commit: None };
    db.commit(&[w], at, false).unwrap();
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
    assert!(matches!(ManagerDb::create(&p, &meta(), &[], &[]), Err(DbError::AlreadyExists(_))));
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
    let s = ManagerDb::open(&p).unwrap();
    assert_eq!(s.experiment().unwrap().name, "test");
    assert!(matches!(ExperimentDb::open(&tmp.path().join("nope.sqlite")), Err(DbError::NotFound(_))));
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
    assert!(matches!(ManagerDb::open(&other), Err(DbError::NotExperimentDb { .. })));
    assert!(matches!(ExperimentDb::open(&other), Err(DbError::NotExperimentDb { .. })));
    assert!(matches!(DbReader::open(&other), Err(DbError::NotExperimentDb { .. })));

    let (p, s) = new_db(tmp.path());
    s.connection().pragma_update(None, "user_version", schema::SCHEMA_VERSION + 1).unwrap();
    drop(s);
    assert!(matches!(ManagerDb::open(&p), Err(DbError::UnsupportedVersion { .. })));
    assert!(matches!(ExperimentDb::open(&p), Err(DbError::UnsupportedVersion { .. })));
}

#[test]
fn devices_names_and_ownership() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    // Named before it joins.
    s.set_name(&dev(DEV_B), Some("R2")).unwrap();
    let mut w = ExperimentDb::open(&p).unwrap();
    write(&mut w, DEV_A, vec![hist(1, &[("x.v", Some(Value::Int(1)))])], EpochMs(10));
    write(&mut w, DEV_B, vec![hist(1, &[("x.v", Some(Value::Int(2)))])], EpochMs(20));
    write(&mut w, DEV_B, vec![hist(2, &[("x.v", Some(Value::Float(2.5)))])], EpochMs(30));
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
    let ra = DbReader::open(&p).unwrap().records(&dev(DEV_A), 0, None).unwrap();
    assert!(matches!(&ra[0].body, RecordBody::Sample { values } if values["x.v"] == Value::Int(1)));
    let nvars: i64 = s.connection().query_row("SELECT count(*) FROM variables", [], |x| x.get(0)).unwrap();
    assert_eq!(nvars, 2);
}

#[test]
fn supervisor_end_tick_and_truncate() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    let mut r = ExperimentDb::open(&p).unwrap();
    for i in 1..=20u64 {
        write(&mut r, DEV_A, vec![hist(i, &[("a.x", Some(Value::Float(i as f64)))])], now());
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
    let r = ExperimentDb::open(&p).unwrap();
    assert_eq!(r.last_seqs().unwrap()[&dev(DEV_A)].0, 20);
    assert!(!r.checkpoint_wal().unwrap().busy);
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
fn notes_are_set_and_replaced() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, s) = new_db(tmp.path());
    s.set_notes("first\nline two ü").unwrap();
    assert_eq!(DbReader::open(&p).unwrap().experiment().unwrap().notes, "first\nline two ü");
    s.set_notes("").unwrap();
    assert_eq!(s.experiment().unwrap().notes, "");
}

/// A sync commit runs under `synchronous=FULL` (the WAL synced at the
/// commit), the others under NORMAL (proposal 13, WP13b1).
#[test]
fn a_sync_commit_runs_with_synchronous_full() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut w = ExperimentDb::open(&p).unwrap();
    let row = |seq| DeviceWrite { device: dev(DEV_A), replace_all: false, upserts: vec![], deletes: vec![], rows: vec![hist(seq, &[("x.v", Some(Value::Int(1)))])], commit: None };
    w.commit(&[row(1)], now(), false).unwrap();
    assert_eq!(w.synchronous_at_commit, 1, "NORMAL");
    w.commit(&[row(2)], now(), true).unwrap();
    assert_eq!(w.synchronous_at_commit, 2, "FULL");
    w.commit(&[row(3)], now(), false).unwrap();
    assert_eq!(w.synchronous_at_commit, 1, "NORMAL again");
}
