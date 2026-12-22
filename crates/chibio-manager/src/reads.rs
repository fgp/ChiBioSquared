//! The manager's reads of an experiment database (design.md 7.11, 7.8):
//! `history` (paged, filled forward), `records` (committed and held in the
//! window), `query` (the expert interface). Blocking: called on the
//! blocking pool, and by the offline mode directly.

use std::collections::BTreeMap;
use std::path::Path;

use chibio_api::control::{
    ControlError, ControlResult, HISTORY_PAGE_POINTS, HistoryCursor, HistoryPage, HistoryQuery, QueryResult,
    RecordPage, RecordQuery,
};
use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::DeviceId;
use chibio_api::stream::{self, HistoryItem};

/// Most records per `records` page.
pub const MAX_RECORDS: u32 = 1000;

/// The meaning of a database error for a client.
pub fn db_error(e: chibio_store_read::DbError) -> ControlError {
    use chibio_store_read::DbError;
    match e {
        DbError::Invalid(message) => ControlError::InvalidArgument { message },
        DbError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        DbError::Timeout(d) => ControlError::Timeout { message: format!("the query timed out after {d:?}") },
        e => ControlError::Io { message: e.to_string() },
    }
}

/// One page of `history` (`recent`: the window's history rows of the
/// device, for the current experiment).
pub fn history(
    db: &Path,
    device: &DeviceId,
    query: &HistoryQuery,
    page: Option<&HistoryCursor>,
    recent: &[HistoryItem],
) -> ControlResult<HistoryPage> {
    if query.names.is_empty() {
        return Err(ControlError::InvalidArgument { message: "history: at least one variable name".into() });
    }
    // The first page checks the query's bounds; a cursor comes from the
    // client and is checked here, so it cannot ask for unbounded pages.
    let max = chibio_api::control::HISTORY_MAX_POINTS;
    if let Some(c) = page
        && !(1..=max).contains(&c.max_points)
    {
        return Err(ControlError::InvalidArgument {
            message: format!("history: the cursor's max_points {} is not in 1..={max}", c.max_points),
        });
    }
    chibio_store_read::history_page(db, device, query, page, recent, HISTORY_PAGE_POINTS).map_err(db_error)
}

/// A window item as the database stores it; none for one that is only
/// relayed (no `seq`: never stored).
fn event_record(r: &stream::Record) -> Option<Record> {
    Some(Record {
        seq: r.seq?,
        body: RecordBody::Event { event: r.event.clone(), data: r.data.clone() },
        source: r.source.clone(),
        slot: r.slot,
        t_exp: r.t_exp.unwrap_or(0.0),
        t_real: None,
    })
}

/// The window's stored history rows, one record per `seq`.
fn history_records(rows: &[HistoryItem]) -> Vec<Record> {
    let mut by_seq: BTreeMap<u64, Record> = BTreeMap::new();
    for h in rows {
        let Some(seq) = h.seq else { continue };
        let r = by_seq.entry(seq).or_insert_with(|| Record {
            seq,
            body: RecordBody::Sample { values: BTreeMap::new() },
            // (The samples' source, as in the database.)
            source: "reactor".into(),
            slot: h.slot,
            t_exp: h.t_exp.unwrap_or(0.0),
            t_real: None,
        });
        if let (RecordBody::Sample { values }, Some(v)) = (&mut r.body, &h.value) {
            values.insert(h.var.as_str().to_string(), v.clone());
        }
    }
    by_seq.into_values().collect()
}

/// `records`: the committed records of the database and those the window
/// holds above it, filtered, forward or backward, at most `query.limit`
/// (1..=[`MAX_RECORDS`]).
pub fn records(
    db: &Path,
    device: &DeviceId,
    query: &RecordQuery,
    events: &[stream::Record],
    rows: &[HistoryItem],
) -> ControlResult<RecordPage> {
    if !(1..=MAX_RECORDS).contains(&query.limit) {
        return Err(ControlError::InvalidArgument { message: format!("limit {} is not in 1..={MAX_RECORDS}", query.limit) });
    }
    if query.before_seq.is_some() && query.after_seq != 0 {
        return Err(ControlError::InvalidArgument { message: "after_seq must be 0 with before_seq".into() });
    }
    query.filter.validate().map_err(|message| ControlError::InvalidArgument { message })?;
    let limit = query.limit as usize;
    let (mut out, db_last, time_base) = if db.exists() {
        let r = chibio_store_read::DbReader::open(db).map_err(db_error)?;
        // (`Some(0)`: from the newest.)
        let before = query.before_seq.map(|b| if b == 0 { i64::MAX as u64 } else { b });
        let recs = r.query_records(device, query.after_seq, before, &query.filter, limit).map_err(db_error)?;
        (recs, r.last_seq(device).map_err(db_error)?, r.time_base().map_err(db_error)?)
    } else {
        (Vec::new(), 0, chibio_store_read::TimeBase::default())
    };
    // The window's records have experiment time only (the cq carries no
    // other): their real time from the time base, like the database's.
    let mut mem: Vec<Record> = events
        .iter()
        .filter_map(event_record)
        .chain(history_records(rows))
        .filter(|r| r.seq > db_last)
        .map(|mut r| {
            r.t_real = time_base.real_of(r.t_exp);
            r
        })
        .collect();
    let last_seq = mem.iter().map(|r| r.seq).max().unwrap_or(0).max(db_last);
    mem.retain(|r| query.filter.matches(r));
    match query.before_seq {
        None => mem.retain(|r| r.seq > query.after_seq),
        Some(b) if b > 0 => mem.retain(|r| r.seq < b),
        Some(_) => {}
    }
    out.extend(mem);
    out.sort_by_key(|r| r.seq);
    out.dedup_by_key(|r| r.seq);
    if query.before_seq.is_some() {
        out.reverse();
    }
    out.truncate(limit);
    Ok(RecordPage { records: out, last_seq })
}

fn sql_value(j: &serde_json::Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match j {
        serde_json::Value::Null => V::Null,
        serde_json::Value::Bool(b) => V::Integer(i64::from(*b)),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => V::Integer(i),
            None => V::Real(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => V::Text(s.clone()),
        other => V::Text(other.to_string()),
    }
}

fn json_value(v: rusqlite::types::ValueRef<'_>) -> serde_json::Value {
    use rusqlite::types::ValueRef as V;
    match v {
        V::Null => serde_json::Value::Null,
        V::Integer(i) => i.into(),
        V::Real(f) => serde_json::Number::from_f64(f).map_or(serde_json::Value::Null, serde_json::Value::Number),
        V::Text(t) => String::from_utf8_lossy(t).into_owned().into(),
        V::Blob(b) => b.iter().map(|x| serde_json::Value::from(*x)).collect(),
    }
}

/// `query` (design.md 7.11): runs `sql` as given, read-write, on a connection of its
/// own; no limits and no safeguards.
pub fn query(db: &Path, sql: &str, params: &[serde_json::Value]) -> ControlResult<QueryResult> {
    let io = |e: rusqlite::Error| ControlError::InvalidArgument { message: format!("query: {e}") };
    if !db.exists() {
        return Err(ControlError::NotFound { what: db.display().to_string() });
    }
    let conn = rusqlite::Connection::open(db).map_err(io)?;
    conn.busy_timeout(chibio_store_read::BUSY_TIMEOUT).map_err(io)?;
    let mut st = conn.prepare(sql).map_err(io)?;
    let columns: Vec<String> = st.column_names().into_iter().map(str::to_string).collect();
    let n = columns.len();
    let mut rows = st.query(rusqlite::params_from_iter(params.iter().map(sql_value))).map_err(io)?;
    let mut out = Vec::new();
    while let Some(r) = rows.next().map_err(io)? {
        out.push((0..n).map(|i| r.get_ref(i).map(json_value).unwrap_or(serde_json::Value::Null)).collect());
    }
    Ok(QueryResult { columns, rows: out })
}
