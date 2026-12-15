//! Tests of the long-range history reader (`chibio_store_read::history_range`,
//! docs/design.md, "Readers") against databases written by the real writers.

use std::time::Duration;

use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::Slot;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use chibio_store_read::{DbError, HistoryRange, ReadLimits, history_range, history_range_with};

use super::tests::{DEV_A, DEV_B, dev, new_db, now, run_config};
use super::*;

fn names(n: &[&str]) -> Vec<String> {
    n.iter().map(|s| s.to_string()).collect()
}

/// A sample with `cycle.od = od` (and a bool and a string) at `t_exp`.
fn s(seq: u64, t_exp: f64, od: f64, segment: u32, tentative: bool) -> Record {
    Record {
        seq,
        body: RecordBody::Sample {
            values: [
                ("cycle.od".to_string(), Value::Float(od)),
                ("cycle.on".to_string(), Value::Bool(seq % 2 == 0)),
                ("cycle.mode".to_string(), Value::String("x".into())),
            ]
            .into(),
        },
        source: "cycle".into(),
        slot: Some(Slot::M0),
        t_wall: EpochMs(1_796_800_000_000 + (t_exp * 1000.0) as i64),
        t_exp,
        t_tentative: tentative,
        segment,
    }
}

fn clock(seq: u64, t_exp: f64, segment: u32, body: RecordBody) -> Record {
    Record {
        seq,
        body,
        source: "runtime".into(),
        slot: None,
        t_wall: EpochMs(1_796_800_000_000 + (t_exp * 1000.0) as i64),
        t_exp,
        t_tentative: false,
        segment,
    }
}

fn write(p: &std::path::Path, device: &str, records: &[Record]) {
    let mut w = ReactorDb::open(p, &dev(device)).unwrap();
    let rc = run_config();
    let first = !w.joined();
    w.commit(&Commit { run_config: first.then_some(&rc), records, ..Commit::at(now()) }).unwrap();
}

fn total_n(h: &HistoryRange, series: usize) -> u32 {
    h.series[series].points.iter().map(|p| p.n).sum()
}

#[test]
fn buckets_hold_min_max_mean_and_the_series_follow_the_request() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    // od = t at t = 0, 1, ..., 99; another device with other values.
    let recs: Vec<Record> = (0..100u64).map(|i| s(i + 1, i as f64, i as f64, 0, false)).collect();
    write(&p, DEV_A, &recs);
    write(&p, DEV_B, &[s(1, 5.0, -1.0, 0, false)]);
    let h = history_range(&p, &dev(DEV_A), &names(&["cycle.od", "nope", "cycle.on", "cycle.mode"]), 0.0, 100.0, 10).unwrap();
    assert_eq!((h.from_t_exp, h.to_t_exp, h.bucket_s, h.last_seq), (0.0, 100.0, 10.0, 100));
    assert_eq!(h.series.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["cycle.od", "nope", "cycle.on", "cycle.mode"]);
    let od = &h.series[0].points;
    assert_eq!(od.len(), 10);
    for (i, pt) in od.iter().enumerate() {
        let lo = (i * 10) as f64;
        assert_eq!((pt.n, pt.min, pt.max), (10, lo, lo + 9.0), "bucket {i}");
        assert!((pt.mean - (lo + 4.5)).abs() < 1e-9 && (pt.t_exp - (lo + 4.5)).abs() < 1e-9);
        assert!(!pt.tentative && !pt.unresolved);
    }
    assert!(h.series[1].points.is_empty(), "unknown variable");
    // Bools are numeric (0/1); strings are not.
    assert_eq!((h.series[2].points[0].min, h.series[2].points[0].max), (0.0, 1.0));
    assert!(h.series[3].points.is_empty(), "string variable");
    // The end of the range is inclusive and falls into the last bucket; a sub-range and a
    // range that holds no data.
    let h = history_range(&p, &dev(DEV_A), &names(&["cycle.od"]), 90.0, 99.0, 3).unwrap();
    assert_eq!(h.series[0].points.iter().map(|p| (p.n, p.min, p.max)).collect::<Vec<_>>(), [(3, 90.0, 92.0), (3, 93.0, 95.0), (4, 96.0, 99.0)]);
    let h = history_range(&p, &dev(DEV_A), &names(&["cycle.od"]), 500.0, 600.0, 10).unwrap();
    assert!(h.series[0].points.is_empty());
    // One bucket for everything.
    let h = history_range(&p, &dev(DEV_A), &names(&["cycle.od"]), -1.0, 1000.0, 1).unwrap();
    assert_eq!((h.series[0].points[0].n, h.series[0].points[0].mean), (100, 49.5));
    // Another device and an unknown one.
    let h = history_range(&p, &dev(DEV_B), &names(&["cycle.od"]), 0.0, 10.0, 1).unwrap();
    assert_eq!((h.series[0].points[0].n, h.series[0].points[0].min), (1, -1.0));
    let h = history_range(&p, &dev("nobody"), &names(&["cycle.od"]), 0.0, 10.0, 1).unwrap();
    assert!(h.series[0].points.is_empty() && h.last_seq == 0);
    // An empty name list is fine.
    assert!(history_range(&p, &dev(DEV_A), &[], 0.0, 10.0, 1).unwrap().series.is_empty());
}

#[test]
fn arguments_are_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let a = dev(DEV_A);
    let n = names(&["cycle.od"]);
    for (from, to, pts) in [(5.0, 5.0, 10), (6.0, 5.0, 10), (f64::NAN, 5.0, 10), (0.0, f64::INFINITY, 10), (0.0, 5.0, 0), (0.0, 5.0, 10_001)] {
        assert!(matches!(history_range(&p, &a, &n, from, to, pts), Err(DbError::Invalid(_))), "{from} {to} {pts}");
    }
    let many: Vec<String> = (0..65).map(|i| format!("v{i}")).collect();
    assert!(matches!(history_range(&p, &a, &many, 0.0, 5.0, 10), Err(DbError::Invalid(_))));
    assert!(matches!(history_range(&p.with_extension("none"), &a, &n, 0.0, 5.0, 10), Err(DbError::NotFound(_))));
}

#[test]
fn another_schema_version_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, sup) = new_db(tmp.path());
    write(&p, DEV_A, &[s(1, 1.0, 1.0, 0, false)]);
    let n = names(&["cycle.od"]);
    let a = dev(DEV_A);
    assert_eq!(history_range(&p, &a, &n, 0.0, 2.0, 1).unwrap().series[0].points[0].n, 1);
    for v in [0, schema::SCHEMA_VERSION + 1] {
        sup.connection().pragma_update(None, "user_version", v).unwrap();
        assert!(matches!(history_range(&p, &a, &n, 0.0, 2.0, 1), Err(DbError::UnsupportedVersion { .. })));
    }
}

#[test]
fn small_chunks_give_the_same_result_and_the_index_serves_the_range() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, sup) = new_db(tmp.path());
    // Several records share a t_exp (the keyset paging must not skip any).
    let recs: Vec<Record> = (0..120u64).map(|i| s(i + 1, (i / 3) as f64, i as f64, 0, false)).collect();
    write(&p, DEV_A, &recs);
    let n = names(&["cycle.od", "cycle.on"]);
    let a = dev(DEV_A);
    let big = history_range(&p, &a, &n, 0.0, 40.0, 8).unwrap();
    assert_eq!(total_n(&big, 0), 120);
    for chunk in [1, 2, 7, 3000] {
        let lim = ReadLimits { chunk_records: chunk, ..ReadLimits::default() };
        assert_eq!(history_range_with(&p, &a, &n, 0.0, 40.0, 8, &lim).unwrap(), big, "chunk {chunk}");
    }
    // The chunk query uses the (dev, t_exp) index.
    let plan: Vec<String> = {
        let mut st = sup
            .connection()
            .prepare(
                "EXPLAIN QUERY PLAN SELECT seq, t_exp, t_tentative, segment FROM records
                 WHERE dev = ?1 AND kind = 0 AND (t_exp, seq) > (?2, ?3) AND t_exp <= ?4 ORDER BY t_exp, seq LIMIT ?5",
            )
            .unwrap();
        st.query_map(rusqlite::params![1, 0.0, 0, 10.0, 100], |r| r.get::<_, String>(3)).unwrap().map(|x| x.unwrap()).collect()
    };
    assert!(plan.iter().any(|l| l.contains("records_t_exp")), "{plan:?}");
}

#[test]
fn clock_corrections_move_samples_and_flag_uncorrected_segments() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let confirmed = RecordBody::ClockConfirmed { gap_s: 1000.0, true_resume_wall: EpochMs(1_796_800_000_000) };
    let mut recs = Vec::new();
    // Segment 0: trusted, t = 0..9.
    recs.extend((0..10u64).map(|i| s(i + 1, i as f64, i as f64, 0, false)));
    // Segment 1: tentative (zero-gap), raw t = 10..19, later confirmed with a gap of +1000 s:
    // its samples are at 1010..1019. Written after the confirmation: trusted, 1020..1022.
    recs.extend((0..10u64).map(|i| s(11 + i, 10.0 + i as f64, 100.0 + i as f64, 1, true)));
    recs.push(clock(21, 19.5, 1, confirmed));
    recs.extend((0..3u64).map(|i| s(22 + i, 1020.0 + i as f64, 200.0 + i as f64, 1, false)));
    // Segment 2: tentative and unresolved (never corrected), raw t = 1030..1033.
    recs.extend((0..4u64).map(|i| s(25 + i, 1030.0 + i as f64, 300.0 + i as f64, 2, true)));
    recs.push(clock(29, 1033.5, 2, RecordBody::ClockUnresolved {}));
    // Segment 3: tentative, not yet confirmed, raw t = 1040..1042.
    recs.extend((0..3u64).map(|i| s(30 + i, 1040.0 + i as f64, 400.0 + i as f64, 3, true)));
    write(&p, DEV_A, &recs);
    let n = names(&["cycle.od"]);
    let a = dev(DEV_A);

    // The raw times of segment 1 (10..19) are no longer in range 10..20: only segment 0's tail.
    let h = history_range(&p, &a, &n, 5.0, 20.0, 3).unwrap();
    let pts = &h.series[0].points;
    assert_eq!(total_n(&h, 0), 5, "{pts:?}");
    assert!(pts.iter().all(|p| p.max < 100.0 && !p.tentative));

    // The corrected samples of segment 1 are found at 1010..1019, not flagged (corrected).
    let h = history_range(&p, &a, &n, 1005.0, 1025.0, 4).unwrap();
    let pts = &h.series[0].points;
    assert_eq!(total_n(&h, 0), 10 + 3, "{pts:?}");
    assert_eq!((pts[0].min, pts[0].max), (100.0, 104.0), "{pts:?}");
    assert!((pts[0].t_exp - 1012.0).abs() < 1e-9);
    assert!(pts.iter().all(|p| !p.tentative && !p.unresolved));

    // Segments 2 and 3 keep their stored times and carry the flags: 2 is unresolved, 3 only tentative.
    let h = history_range(&p, &a, &n, 1028.0, 1045.0, 17).unwrap();
    let pts = &h.series[0].points;
    assert_eq!(total_n(&h, 0), 4 + 3);
    for pt in pts {
        assert!(pt.tentative);
        assert_eq!(pt.unresolved, pt.min >= 300.0 && pt.max < 400.0, "{pt:?}");
    }

    // Everything in one bucket carries every flag that applies.
    let h = history_range(&p, &a, &n, -1.0, 2000.0, 1).unwrap();
    let pt = &h.series[0].points[0];
    assert_eq!(pt.n, 10 + 10 + 3 + 4 + 3);
    assert!(pt.tentative && pt.unresolved);
}

#[test]
fn a_reader_runs_while_a_writer_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, sup) = new_db(tmp.path());
    let batches = 120u64;
    let per = 5u64;
    let wp = p.clone();
    let writer = std::thread::spawn(move || {
        let mut w = ReactorDb::open(&wp, &dev(DEV_A)).unwrap();
        let rc = run_config();
        for b in 0..batches {
            let recs: Vec<Record> =
                (0..per).map(|i| { let k = b * per + i; s(k + 1, k as f64, k as f64, 0, false) }).collect();
            let first = !w.joined();
            w.commit(&Commit { run_config: first.then_some(&rc), records: &recs, ..Commit::at(now()) }).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
    });
    let n = names(&["cycle.od"]);
    let a = dev(DEV_A);
    let lim = ReadLimits { chunk_records: 37, ..ReadLimits::default() };
    let mut last_total = 0;
    let mut reads = 0;
    while !writer.is_finished() || reads < 3 {
        let h = history_range_with(&p, &a, &n, 0.0, 1000.0, 20, &lim).unwrap();
        let total = total_n(&h, 0);
        assert!(total >= last_total, "a later read sees at least what an earlier one saw");
        last_total = total;
        for pt in &h.series[0].points {
            assert!(pt.min <= pt.mean && pt.mean <= pt.max && pt.n > 0);
        }
        reads += 1;
    }
    writer.join().unwrap();
    // Everything is there once the writer is done, and no reader transaction is left over to hold
    // up the WAL: it truncates at once.
    let h = history_range(&p, &a, &n, 0.0, 1000.0, 20).unwrap();
    assert_eq!(total_n(&h, 0) as u64, batches * per);
    assert_eq!(h.last_seq, batches * per);
    let r = sup.shutdown_tick().unwrap();
    assert!(!r.busy, "{r:?}");
    assert_eq!(sup.wal_bytes(), 0);
}

#[test]
fn a_slow_statement_is_interrupted() {
    // The guard enforces the limit by interrupting the statement; test it on a query that never ends.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    let t0 = std::time::Instant::now();
    let r = chibio_store_read::history::guarded(&conn, Duration::from_millis(100), || {
        let n: i64 = conn.query_row(
            "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c",
            [],
            |r| r.get(0),
        )?;
        Ok(n)
    });
    assert!(matches!(r, Err(DbError::Timeout(_))), "{r:?}");
    assert!(t0.elapsed() < Duration::from_secs(5));
    // A fast statement is not touched, and the connection is usable afterwards.
    let n = chibio_store_read::history::guarded(&conn, Duration::from_secs(5), || Ok(conn.query_row("SELECT 7", [], |r| r.get::<_, i64>(0))?))
        .unwrap();
    assert_eq!(n, 7);
}

#[test]
fn truncating_the_wal_tolerates_a_busy_result_and_succeeds_once_the_reader_is_gone() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, sup) = new_db(tmp.path());
    let mut w = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let rc = run_config();
    w.commit(&Commit { run_config: Some(&rc), records: &[s(1, 1.0, 1.0, 0, false)], ..Commit::at(now()) }).unwrap();
    sup.tick().unwrap();
    // A reader that has begun a transaction and not ended it, while more is written.
    let reader = rusqlite::Connection::open_with_flags(&p, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    reader.execute_batch("BEGIN; SELECT count(*) FROM records;").unwrap();
    for i in 2..=20u64 {
        w.commit(&Commit { records: &[s(i, i as f64, 1.0, 0, false)], ..Commit::at(now()) }).unwrap();
    }
    sup.connection().busy_timeout(Duration::from_millis(20)).unwrap();
    let r = sup.truncate_wal(3, Duration::from_millis(5)).unwrap();
    assert!(r.busy, "the retries ran out, the result is tolerated: {r:?}");
    assert!(sup.wal_bytes() > 0);
    assert!(r.wal_live_bytes() > 0);
    // The commits were made durable all the same (a passive checkpoint ran).
    assert_eq!(DbReader::open(&p).unwrap().last_seq(&dev(DEV_A)).unwrap(), 20);
    // Once the reader is gone the next attempt empties the WAL.
    reader.execute_batch("COMMIT").unwrap();
    let r = sup.shutdown_tick().unwrap();
    assert!(!r.busy, "{r:?}");
    assert_eq!(sup.wal_bytes(), 0);
}

/// A flush between the read of the database's highest `seq` and the chunk
/// queries must not make a sample count twice: the reader counts only what
/// is at or below that `seq`, the caller adds the rest from memory.
#[test]
fn records_flushed_between_the_two_reads_are_not_counted() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let first: Vec<Record> = (0..10u64).map(|i| s(i + 1, i as f64, i as f64, 0, false)).collect();
    write(&p, DEV_A, &first);
    let a = dev(DEV_A);
    let mut b = chibio_store_read::Buckets::new(&names(&["cycle.od"]), 0.0, 100.0, 1).unwrap();
    let (db_last, _) = chibio_store_read::history_buckets_with(&p, &a, &mut b, &ReadLimits::default(), &[], || {
        // The reactor flushes ten more records right here.
        let more: Vec<Record> = (10..20u64).map(|i| s(i + 1, i as f64, i as f64, 0, false)).collect();
        write(&p, DEV_A, &more);
    })
    .unwrap();
    let h = b.finish(db_last);
    assert_eq!(db_last, 10);
    assert_eq!(total_n(&h, 0), 10, "the late flush belongs to the memory tail, not to this read");
    // A read after the flush sees all twenty.
    let h = history_range(&p, &a, &names(&["cycle.od"]), 0.0, 100.0, 1).unwrap();
    assert_eq!((h.last_seq, total_n(&h, 0)), (20, 20));
}
