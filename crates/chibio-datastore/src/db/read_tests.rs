//! Tests of the filtered and backward record queries (docs/design.md, "Records").

use chibio_api::control::RecordFilter;
use chibio_api::data::{Record, RecordBody};
use chibio_api::vars::Value;
use chibio_clock::EpochMs;

use super::tests::{DEV_A, DEV_B, dev, new_db, now, rec, run_config, sample};
use super::*;

fn filter(kinds: &[&str], events: &[&str], sources: &[&str]) -> RecordFilter {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
    RecordFilter { kinds: v(kinds), events: v(events), sources: v(sources) }
}

/// A mixed stream of 60 records: samples of two sources, events of three
/// names, clock records.
fn mixed_stream() -> Vec<Record> {
    (1..=60u64)
        .map(|seq| match seq % 10 {
            3 => {
                let name = ["script_failed", "slot_changed", "script_log"][(seq / 10 % 3) as usize];
                let mut r = rec(seq, RecordBody::Event { event: name.into(), data: serde_json::json!({"n": seq}) });
                r.source = if name == "script_log" { "cycle".into() } else { "runtime".into() };
                r
            }
            7 if seq % 20 == 7 => rec(seq, RecordBody::ClockUnresolved {}),
            9 if seq == 29 => {
                rec(seq, RecordBody::ClockConfirmed { gap_s: 1.5, true_resume_wall: EpochMs(1_796_800_000_000) })
            }
            _ => {
                let mut r =
                    sample(seq, &[("cycle.od", Value::Float(seq as f64)), ("cycle.on", Value::Bool(seq % 2 == 0))]);
                if seq % 4 == 0 {
                    r.source = "manual".into();
                }
                r
            }
        })
        .collect()
}

#[test]
fn filtered_and_backward_record_queries() {
    let tmp = tempfile::tempdir().unwrap();
    let (p, _s) = new_db(tmp.path());
    let mut w = ReactorDb::open(&p, &dev(DEV_A)).unwrap();
    let all = mixed_stream();
    w.commit(&Commit { run_config: Some(&run_config()), records: &all, ..Commit::at(now()) }).unwrap();
    // Another device's records never show up.
    let mut w2 = ReactorDb::open(&p, &dev(DEV_B)).unwrap();
    w2.commit(&Commit { records: &[sample(1, &[("cycle.od", Value::Float(-1.0))])], ..Commit::at(now()) }).unwrap();
    let r = DbReader::open(&p).unwrap();
    let a = dev(DEV_A);
    let none = filter(&[], &[], &[]);

    // The model: the filter applied to the whole stream.
    let model = |f: &RecordFilter, after: u64, before: Option<u64>, limit: usize| -> Vec<Record> {
        let mut v: Vec<Record> = all
            .iter()
            .filter(|x| f.matches(x) && x.seq > after && before.is_none_or(|b| x.seq < b))
            .cloned()
            .collect();
        if before.is_some() {
            v.reverse();
        }
        v.truncate(limit);
        v
    };
    let filters = [
        none.clone(),
        filter(&["event"], &[], &[]),
        filter(&[], &["script_failed"], &[]),
        filter(&[], &["script_failed", "slot_changed"], &["runtime"]),
        filter(&["sample"], &[], &["manual"]),
        filter(&["clock_confirmed", "clock_unresolved"], &[], &[]),
        filter(&["sample", "event"], &["script_log"], &[]),
        filter(&["event"], &[], &["nobody"]),
    ];
    for f in &filters {
        for (after, before, limit) in
            [(0, None, 1000), (0, None, 3), (20, None, 4), (0, Some(u64::MAX), 5), (0, Some(30), 1000), (0, Some(1), 5)]
        {
            let got = r.query_records(&a, after, before, f, limit).unwrap();
            assert_eq!(got, model(f, after, before, limit), "{f:?} after {after} before {before:?} limit {limit}");
        }
    }
    // Backward paging by the oldest seq of each page visits every match once, newest first.
    let f = filter(&["event"], &[], &[]);
    let mut seen = Vec::new();
    let mut before = u64::MAX;
    loop {
        let page = r.query_records(&a, 0, Some(before), &f, 4).unwrap();
        let Some(last) = page.last() else { break };
        before = last.seq;
        seen.extend(page.iter().map(|x| x.seq));
    }
    let mut expect: Vec<u64> = all.iter().filter(|x| f.matches(x)).map(|x| x.seq).collect();
    expect.reverse();
    assert_eq!(seen, expect);
    // Sample values come back with their types.
    let page = r.query_records(&a, 0, Some(u64::MAX), &filter(&["sample"], &[], &[]), 2).unwrap();
    assert!(matches!(&page[0].body, RecordBody::Sample { values } if values.len() == 2));
    // An unknown kind is refused; an unknown device has nothing.
    assert!(matches!(r.query_records(&a, 0, None, &filter(&["bogus"], &[], &[]), 5), Err(DbError::Invalid(_))));
    assert!(r.query_records(&dev("nobody"), 0, Some(10), &none, 5).unwrap().is_empty());
}
