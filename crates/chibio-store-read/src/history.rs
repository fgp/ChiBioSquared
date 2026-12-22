//! Long-range history: min/max/mean per bucket over a `t_exp` range, read
//! straight from the experiment database (docs/design.md, "Readers",
//! "Variable history and live updates").
//!
//! [`history_range`] follows the reader rules: it reads in bounded chunks,
//! each chunk is materialised and its read transaction ended before the next
//! statement (no cursor is held, so the WAL can always be reset), every
//! statement has a time limit ([`ReadLimits::statement_timeout`], enforced by
//! interrupting the statement), and the schema version is checked at open.
//! The range is found with the index `records_t_exp (dev, t_exp)`.
//!
//! **Filling forward.** History rows hold only the record variables a
//! checkpoint changed (design.md 6.10), so a variable keeps its
//! value until its next row: the value before the range starts the series,
//! and every bucket up to the device's newest record without a value of
//! its own gets the carried one (`n = 0`). A NULL value (the key was
//! removed) stops the carry.
//!
//! The database lags the datalogger by up to one commit interval (60 s):
//! [`history_page`] adds the history rows the manager holds in memory.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::mpsc;
use std::time::Duration;

use chibio_api::control::{HistoryCursor, HistoryPage, HistoryQuery};
use chibio_api::stream::HistoryItem;
use chibio_api::ids::DeviceId;
use chibio_api::vars::Value;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OptionalExtension, params, params_from_iter};
pub use chibio_api::control::{HistoryRange, RangePoint, RangeSeries};

use crate::timebase::{TimeBase, read_time_base};
use crate::{DbError, Result, dev_of, last_seq, open_ro};

/// Most points per series a caller may ask for.
pub const MAX_POINTS: usize = chibio_api::control::HISTORY_MAX_POINTS as usize;
/// Most variable names per query.
pub const MAX_NAMES: usize = chibio_api::control::HISTORY_MAX_NAMES;

/// Limits of a long read.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadLimits {
    /// Time limit per statement; a slower one is interrupted
    /// ([`DbError::Timeout`]).
    pub statement_timeout: Duration,
    /// How long a statement waits for a lock (readers rarely wait).
    pub busy_timeout: Duration,
    /// Records per chunk (each chunk is one short read).
    pub chunk_records: usize,
}

impl Default for ReadLimits {
    fn default() -> Self {
        ReadLimits { statement_timeout: Duration::from_secs(5), busy_timeout: Duration::from_secs(2), chunk_records: 2000 }
    }
}

/// Runs `f` (which must materialise its result) on `conn` with a time limit:
/// a watchdog thread interrupts the statement when the limit passes.
pub fn guarded<T>(conn: &Connection, limit: Duration, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let handle = conn.get_interrupt_handle();
    let (stop, rx) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        if rx.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Timeout) {
            handle.interrupt();
        }
    });
    let r = f();
    let _ = stop.send(());
    let _ = watchdog.join();
    match r {
        Err(DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _))) if e.code == ErrorCode::OperationInterrupted => {
            Err(DbError::Timeout(limit))
        }
        r => r,
    }
}

#[derive(Default)]
pub struct Acc {
    min: f64,
    max: f64,
    sum: f64,
    sum_t: f64,
    n: u32,
    /// The value at the bucket's latest time (`None`: removed there).
    last: Option<f64>,
    last_t: f64,
}

impl Acc {
    pub fn add(&mut self, v: f64, t: f64) {
        if self.n == 0 {
            self.min = v;
            self.max = v;
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.sum += v;
        self.sum_t += t;
        self.n += 1;
        if self.n == 1 || t >= self.last_t {
            self.last = Some(v);
            self.last_t = t;
        }
    }

    /// The variable was removed at `t`.
    pub fn add_null(&mut self, t: f64) {
        if self.n == 0 || t >= self.last_t {
            self.last = None;
            self.last_t = t;
        }
    }
}

/// The accumulator of a history query: `max_points` equal buckets over
/// `[from, to]` for each of `names`. Filled from the database
/// ([`history_buckets`]) and from the history rows in memory.
pub struct Buckets {
    names: Vec<String>,
    from: f64,
    to: f64,
    bucket_s: f64,
    max_points: usize,
    acc: Vec<BTreeMap<usize, Acc>>,
    /// Per series, the value before the range (filled forward) and its
    /// time.
    start: Vec<Option<f64>>,
    start_t: Vec<Option<f64>>,
    /// Fill forward up to this time (the newest record).
    fill_until: Option<f64>,
}

impl Buckets {
    /// Validates the query (`DbError::Invalid`).
    pub fn new(names: &[String], from_t_exp: f64, to_t_exp: f64, max_points: usize) -> Result<Buckets> {
        let invalid = |m: String| Err(DbError::Invalid(m));
        if !(from_t_exp.is_finite() && to_t_exp.is_finite() && from_t_exp < to_t_exp) {
            return invalid(format!("the range [{from_t_exp}, {to_t_exp}] is empty or not finite"));
        }
        if !(1..=MAX_POINTS).contains(&max_points) {
            return invalid(format!("max_points {max_points} is not in 1..={MAX_POINTS}"));
        }
        if names.len() > MAX_NAMES {
            return invalid(format!("{} names; at most {MAX_NAMES}", names.len()));
        }
        Ok(Buckets {
            names: names.to_vec(),
            from: from_t_exp,
            to: to_t_exp,
            bucket_s: (to_t_exp - from_t_exp) / max_points as f64,
            max_points,
            acc: names.iter().map(|_| BTreeMap::new()).collect(),
            start: names.iter().map(|_| None).collect(),
            start_t: names.iter().map(|_| None).collect(),
            fill_until: None,
        })
    }

    /// The index of `name` among the requested names.
    pub fn series_of(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n == name)
    }

    /// Adds one sample (time `t`) to series `series`; times outside the range
    /// are ignored.
    pub fn add(&mut self, series: usize, v: f64, t: f64) {
        if t < self.from || t > self.to {
            return;
        }
        let idx = (((t - self.from) / self.bucket_s).floor() as usize).min(self.max_points - 1);
        self.acc[series].entry(idx).or_default().add(v, t);
    }

    /// The variable of `series` was removed at `t` (a NULL history value).
    pub fn add_null(&mut self, series: usize, t: f64) {
        if t < self.from || t > self.to {
            return;
        }
        let idx = (((t - self.from) / self.bucket_s).floor() as usize).min(self.max_points - 1);
        self.acc[series].entry(idx).or_default().add_null(t);
    }

    /// The value of `series` before the range (filled forward into it):
    /// the row at `t`, unless one set before is later. Rows of a higher
    /// `seq` come later, so a tie goes to the later call (`t_exp` order,
    /// ties by `seq`).
    pub fn set_start(&mut self, series: usize, t: f64, v: Option<f64>) {
        if self.start_t[series].is_none_or(|s| t >= s) {
            self.start[series] = v;
            self.start_t[series] = Some(t);
        }
    }

    /// Fill forward up to `t` (the newest record's time).
    pub fn fill_until(&mut self, t: f64) {
        self.fill_until = Some(self.fill_until.map_or(t, |u| u.max(t)));
    }

    /// The finished series; `last_seq` goes into the result.
    pub fn finish(self, last_seq: u64) -> HistoryRange {
        let (from, bucket_s, max_points) = (self.from, self.bucket_s, self.max_points);
        let any_last = self.acc.iter().filter_map(|b| b.keys().next_back().copied()).max();
        let until = match self.fill_until {
            Some(t) if t >= from => Some((((t - from) / bucket_s).floor() as usize).min(max_points - 1)),
            Some(_) => None,
            None => any_last,
        };
        let until = match (until, any_last) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let series = self
            .names
            .into_iter()
            .zip(self.acc)
            .zip(self.start)
            .map(|((name, mut buckets), start)| {
                let mut points = Vec::new();
                let mut carry = start;
                for idx in 0..=until.unwrap_or(0) {
                    if until.is_none() {
                        break;
                    }
                    match buckets.remove(&idx) {
                        Some(a) => {
                            if a.n > 0 {
                                points.push(RangePoint {
                                    t_exp: a.sum_t / a.n as f64,
                                    t_real: None,
                                    min: a.min,
                                    max: a.max,
                                    mean: a.sum / a.n as f64,
                                    n: a.n,
                                });
                            }
                            carry = a.last;
                        }
                        None => {
                            if let Some(v) = carry {
                                points.push(RangePoint {
                                    t_exp: from + (idx as f64 + 0.5) * bucket_s,
                                    t_real: None,
                                    min: v,
                                    max: v,
                                    mean: v,
                                    n: 0,
                                });
                            }
                        }
                    }
                }
                RangeSeries { name, points }
            })
            .collect();
        HistoryRange { from_t_exp: self.from, to_t_exp: self.to, bucket_s: self.bucket_s, series, last_seq }
    }
}

/// Downsampled history of `names` for `device` between `from_t_exp` and
/// `to_t_exp` (`t_exp`, seconds), at most `max_points` points per
/// variable: the range is cut into `max_points` equal buckets, and each
/// non-empty one gives min, max and mean. Numeric values (float, int, bool as
/// 0/1) only. An unknown device
/// or variable gives empty series. `last_seq` of the result is the highest
/// `seq` in the database. [`ReadLimits::default`] applies.
pub fn history_range(
    db_path: &Path,
    device: &DeviceId,
    names: &[String],
    from_t_exp: f64,
    to_t_exp: f64,
    max_points: usize,
) -> Result<HistoryRange> {
    let mut b = Buckets::new(names, from_t_exp, to_t_exp, max_points)?;
    let last = history_buckets(db_path, device, &mut b, &ReadLimits::default())?;
    let mut r = b.finish(last);
    fill_real(&mut r, &time_base_of(db_path)?);
    Ok(r)
}

/// The newest `t_exp` (raw) of a sample record of `device`, `None` without
/// samples. For "up to now" defaults.
pub fn last_sample_t_exp(db_path: &Path, device: &DeviceId) -> Result<Option<f64>> {
    let conn = open_ro(db_path)?;
    let limits = ReadLimits::default();
    conn.busy_timeout(limits.busy_timeout)?;
    let Some(dev) = guarded(&conn, limits.statement_timeout, || dev_of(&conn, device))? else {
        return Ok(None);
    };
    guarded(&conn, limits.statement_timeout, || {
        Ok(conn
            .query_row("SELECT MAX(t_exp) FROM records WHERE dev = ?1 AND kind = 0", params![dev], |r| {
                r.get::<_, Option<f64>>(0)
            })?)
    })
}

/// Adds the committed samples of `device` to `buckets`. Returns the highest
/// `seq` in the database (0 for an unknown device).
pub fn history_buckets(db_path: &Path, device: &DeviceId, buckets: &mut Buckets, limits: &ReadLimits) -> Result<u64> {
    history_buckets_upto(db_path, device, buckets, limits, None)
}

/// [`history_buckets`] counting no row above `max_seq` (a paged query's
/// first `last_seq`). Records above the database's highest `seq` at the
/// start are never counted here (the caller adds them from memory).
fn history_buckets_upto(
    db_path: &Path,
    device: &DeviceId,
    buckets: &mut Buckets,
    limits: &ReadLimits,
    max_seq: Option<u64>,
) -> Result<u64> {
    let names = buckets.names.clone();
    let (from_t_exp, to_t_exp) = (buckets.from, buckets.to);
    let conn = open_ro(db_path)?;
    conn.busy_timeout(limits.busy_timeout)?;
    let lim = limits.statement_timeout;
    let Some(dev) = guarded(&conn, lim, || dev_of(&conn, device))? else {
        return Ok(0);
    };
    let db_last_seq = guarded(&conn, lim, || last_seq(&conn, dev))?;
    let db_last_seq = max_seq.map_or(db_last_seq, |m| m.min(db_last_seq));
    if names.is_empty() {
        return Ok(db_last_seq);
    }
    let names = &names[..];
    // The variables: (var id) -> series index. Strings are not numeric.
    let vars: HashMap<i64, usize> = guarded(&conn, lim, || {
        let marks = vec!["?"; names.len()].join(",");
        let mut st = conn.prepare(&format!("SELECT var, name, type FROM variables WHERE name IN ({marks})"))?;
        let rows = st
            .query_map(params_from_iter(names.iter()), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    })?
    .into_iter()
    .filter(|(_, _, t)| t != "string")
    .filter_map(|(var, name, _)| names.iter().position(|n| *n == name).map(|i| (var, i)))
    .collect();
    if vars.is_empty() {
        return Ok(db_last_seq);
    }
    let (lo, hi) = (from_t_exp, to_t_exp);

    // Filling forward: each variable's value before the range, and the
    // newest record's time in it.
    for (&var, &series) in &vars {
        let v: Option<(f64, Option<f64>)> = guarded(&conn, lim, || {
            let r = conn
                .query_row(
                    "SELECT sv.value, r.t_exp FROM sample_values sv JOIN records r ON r.dev = sv.dev AND r.seq = sv.seq
                     WHERE sv.dev = ?1 AND sv.var = ?2 AND r.t_exp < ?3 AND r.seq <= ?4
                     ORDER BY r.t_exp DESC, r.seq DESC LIMIT 1",
                    params![dev, var, lo, db_last_seq as i64],
                    |r| {
                        let v = match r.get_ref(0)? {
                            ValueRef::Integer(i) => Some(i as f64),
                            ValueRef::Real(f) => Some(f),
                            _ => None,
                        };
                        Ok((r.get(1)?, v))
                    },
                )
                .optional()?;
            Ok(r)
        })?;
        if let Some((t, v)) = v {
            buckets.set_start(series, t, v);
        }
    }
    let newest: Option<f64> = guarded(&conn, lim, || {
        Ok(conn.query_row(
            "SELECT max(t_exp) FROM records WHERE dev = ?1 AND t_exp <= ?2 AND seq <= ?3",
            params![dev, hi, db_last_seq as i64],
            |r| r.get(0),
        )?)
    })?;
    if let Some(t) = newest {
        buckets.fill_until(t);
    }
    let var_list = vars.keys().map(i64::to_string).collect::<Vec<_>>().join(",");
    let values_sql = format!(
        "SELECT seq, var, value FROM sample_values WHERE dev = ?1 AND seq BETWEEN ?2 AND ?3 AND var IN ({var_list})"
    );
    let chunk = limits.chunk_records.max(1) as i64;
    let (mut cur_t, mut cur_seq) = (lo, 0i64);
    loop {
        // One chunk of sample records in raw `t_exp` order (keyset paging on
        // the index), materialised; the transaction ends with the statement.
        let recs: Vec<(i64, f64)> = guarded(&conn, lim, || {
            let mut st = conn.prepare_cached(
                "SELECT seq, t_exp FROM records
                 WHERE dev = ?1 AND kind = 0 AND (t_exp, seq) > (?2, ?3) AND t_exp <= ?4
                 AND seq <= ?6
                 ORDER BY t_exp, seq LIMIT ?5",
            )?;
            let rows = st
                .query_map(params![dev, cur_t, cur_seq, hi, chunk, db_last_seq as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })?;
        let Some(&(last_seq_in_chunk, last_t)) = recs.last() else { break };
        let (min_seq, max_seq) = recs.iter().fold((i64::MAX, i64::MIN), |(a, b), r| (a.min(r.0), b.max(r.0)));
        let by_seq: HashMap<i64, f64> = recs.iter().map(|r| (r.0, r.1)).collect();
        // Their values, in a second short read.
        let values: Vec<(i64, i64, Option<f64>)> = guarded(&conn, lim, || {
            let mut st = conn.prepare(&values_sql)?;
            let mut rows = st.query(params![dev, min_seq, max_seq])?;
            let mut v = Vec::new();
            while let Some(r) = rows.next()? {
                let x = match r.get_ref(2)? {
                    ValueRef::Integer(i) => Some(i as f64),
                    ValueRef::Real(f) => Some(f),
                    ValueRef::Null => None,
                    _ => continue,
                };
                v.push((r.get(0)?, r.get(1)?, x));
            }
            Ok(v)
        })?;
        for (seq, var, x) in values {
            let (Some(&t), Some(&series)) = (by_seq.get(&seq), vars.get(&var)) else {
                continue;
            };
            match x {
                Some(x) => buckets.add(series, x, t),
                None => buckets.add_null(series, t),
            }
        }
        if (recs.len() as i64) < chunk {
            break;
        }
        (cur_t, cur_seq) = (last_t, last_seq_in_chunk);
    }
    Ok(db_last_seq)
}

/// The range and buckets of `query`; `newest` is the end of the recorded data
/// (the default of `to_t_exp`).
fn query_buckets(query: &HistoryQuery, newest: Option<f64>) -> Result<Buckets> {
    let from = query.from_t_exp.unwrap_or(0.0);
    let to = query.to_t_exp.unwrap_or_else(|| newest.filter(|t| *t > from).unwrap_or(from + 1.0));
    Buckets::new(&query.names, from, to, query.max_points as usize)
}

/// Variable history of `device` for `query` from the database alone.
pub fn history_with(db_path: &Path, device: &DeviceId, query: &HistoryQuery) -> Result<HistoryRange> {
    let newest = match query.to_t_exp {
        Some(_) => None,
        None => last_sample_t_exp(db_path, device)?,
    };
    let mut b = query_buckets(query, newest)?;
    let last = history_buckets(db_path, device, &mut b, &ReadLimits::default())?;
    let mut r = b.finish(last);
    fill_real(&mut r, &time_base_of(db_path)?);
    Ok(r)
}

/// The experiment's time base (empty without a database).
fn time_base_of(db_path: &Path) -> Result<TimeBase> {
    if !db_path.exists() {
        return Ok(TimeBase::default());
    }
    let conn = open_ro(db_path)?;
    read_time_base(&conn)
}

/// Sets the real time of every point from the experiment's time base.
pub fn fill_real(range: &mut HistoryRange, time_base: &TimeBase) {
    for s in &mut range.series {
        for p in &mut s.points {
            p.t_real = time_base.real_of(p.t_exp);
        }
    }
}

/// Numeric view of a value: ints and floats, booleans as 0/1 (as in the
/// database); strings are not plotted.
pub fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        v => v.as_f64(),
    }
}

/// One page of the manager's paged `history` (design.md 7.8): the buckets
/// `[cursor.bucket, …)` of the query's grid, at most `page_points` points
/// summed over the series, from the database (rows up to the grid's
/// `last_seq`) and `recent`, the history rows held in memory that may not
/// be committed yet (any order; those at or below the database's highest
/// `seq` are skipped, so a commit in between neither loses nor doubles a
/// value). The first page (`cursor` `None`) fixes the grid (the query's
/// range, `to` defaulting to the newest row) and `last_seq` (the newest row,
/// committed or not); every later page uses them. Filled forward.
/// `db_path` `None`: no database (rows in memory only).
pub fn history_page(
    db_path: &Path,
    device: &DeviceId,
    query: &HistoryQuery,
    cursor: Option<&HistoryCursor>,
    recent: &[HistoryItem],
    page_points: u32,
) -> Result<HistoryPage> {
    let newest_db = if db_path.exists() { last_sample_t_exp(db_path, device)? } else { None };
    let db_last = if db_path.exists() {
        let conn = open_ro(db_path)?;
        match dev_of(&conn, device)? {
            Some(dev) => last_seq(&conn, dev)?,
            None => 0,
        }
    } else {
        0
    };
    // Only the rows in memory that the pages count (newer than the
    // database's): older ones are committed, or another experiment's.
    let newest_mem = recent
        .iter()
        .filter(|h| h.seq.is_some_and(|s| s > db_last))
        .filter_map(|h| h.t_exp)
        .fold(None, |a: Option<f64>, t| Some(a.map_or(t, |a| a.max(t))));
    let newest = match (newest_db, newest_mem) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let grid = match cursor {
        Some(c) => c.clone(),
        None => {
            let b = query_buckets(query, newest)?;
            let mem_last = recent.iter().filter_map(|h| h.seq).max().unwrap_or(0);
            HistoryCursor {
                from_t_exp: b.from,
                to_t_exp: b.to,
                max_points: b.max_points as u32,
                last_seq: db_last.max(mem_last),
                bucket: 0,
            }
        }
    };
    let n = grid.max_points.max(1);
    let bucket_s = (grid.to_t_exp - grid.from_t_exp) / n as f64;
    let per = (page_points / query.names.len().max(1) as u32).max(1);
    let b0 = grid.bucket.min(n);
    let b1 = (b0 + per).min(n);
    let page_from = grid.from_t_exp + b0 as f64 * bucket_s;
    let page_to = if b1 == n { grid.to_t_exp } else { grid.from_t_exp + b1 as f64 * bucket_s };
    let mut range = if b0 >= n || query.names.is_empty() {
        HistoryRange {
            from_t_exp: grid.from_t_exp,
            to_t_exp: grid.to_t_exp,
            bucket_s,
            series: query.names.iter().map(|name| RangeSeries { name: name.clone(), points: Vec::new() }).collect(),
            last_seq: grid.last_seq,
        }
    } else {
        let mut b = Buckets::new(&query.names, page_from, page_to, (b1 - b0) as usize)?;
        let db_last = if db_path.exists() {
            history_buckets_upto(db_path, device, &mut b, &ReadLimits::default(), Some(grid.last_seq))?
        } else {
            0
        };
        // The last value before the page among the rows in memory, in
        // `t_exp` order, ties by `seq`, carries into it unless the
        // database's is later (a row in memory can be earlier in `t_exp`
        // than a committed one: owners stamp their own rows).
        let mut before: Vec<Option<(f64, u64, Option<f64>)>> = vec![None; query.names.len()];
        // (Rows only relayed have no `seq`: not stored, not counted.)
        for h in recent.iter() {
            let Some(seq) = h.seq.filter(|s| *s > db_last && *s <= grid.last_seq) else { continue };
            let (Some(t), Some(i)) = (h.t_exp, b.series_of(h.var.as_str())) else { continue };
            if t < page_from {
                if before[i].is_none_or(|(bt, bs, _)| (t, seq) >= (bt, bs)) {
                    before[i] = Some((t, seq, h.value.as_ref().and_then(numeric)));
                }
                continue;
            }
            match h.value.as_ref() {
                Some(v) => {
                    if let Some(x) = numeric(v) {
                        b.add(i, x, t);
                    }
                }
                None => b.add_null(i, t),
            }
        }
        for (i, v) in before.into_iter().enumerate() {
            if let Some((t, _, v)) = v {
                b.set_start(i, t, v);
            }
        }
        if let Some(t) = newest {
            b.fill_until(t.min(page_to));
        }
        b.finish(grid.last_seq)
    };
    range.from_t_exp = grid.from_t_exp;
    range.to_t_exp = grid.to_t_exp;
    range.bucket_s = bucket_s;
    fill_real(&mut range, &time_base_of(db_path)?);
    let next = (b1 < n).then_some(HistoryCursor { bucket: b1, ..grid });
    Ok(HistoryPage { range, next })
}

#[cfg(test)]
mod page_tests {
    use super::*;
    use chibio_api::vars::VarName;

    fn row(seq: u64, t: f64, var: &str, v: Option<f64>) -> HistoryItem {
        HistoryItem {
            device: DeviceId::new("M0-test").unwrap(),
            seq: Some(seq),
            t_exp: Some(t),
            t_real: None,
            slot: None,
            var: VarName::new(var).unwrap(),
            value: v.map(Value::Float),
            experiment: None,
        }
    }

    fn all_pages(recent: &[HistoryItem], q: &HistoryQuery, page_points: u32) -> (Vec<Vec<(f64, f64)>>, usize) {
        let dev = DeviceId::new("M0-test").unwrap();
        let none = Path::new("/nonexistent/chibio.db");
        let mut page = history_page(none, &dev, q, None, recent, page_points).unwrap();
        let mut pages = 1;
        let mut out: Vec<Vec<(f64, f64)>> =
            page.range.series.iter().map(|s| s.points.iter().map(|p| (p.t_exp, p.mean)).collect()).collect();
        while let Some(c) = page.next.clone() {
            // A row arriving between pages (newer than the grid's last_seq)
            // is left out of every later page.
            let mut more = recent.to_vec();
            more.push(row(1000, 5.0, "p.a", Some(1e6)));
            page = history_page(none, &dev, q, Some(&c), &more, page_points).unwrap();
            pages += 1;
            for (o, s) in out.iter_mut().zip(&page.range.series) {
                o.extend(s.points.iter().map(|p| (p.t_exp, p.mean)));
            }
        }
        (out, pages)
    }

    /// Paging (many small pages) gives the points of one big page, fills
    /// forward across page boundaries, and keeps the first page's last_seq.
    #[test]
    fn pages_join_up_to_the_single_page() {
        let mut recent = Vec::new();
        for i in 0..20u64 {
            recent.push(row(i + 1, i as f64 * 5.0, "p.a", Some(i as f64)));
        }
        // `b` set once, early: filled forward to the newest row.
        recent.push(row(100, 1.0, "p.b", Some(7.0)));
        let q = HistoryQuery { names: vec!["p.a".into(), "p.b".into()], from_t_exp: Some(0.0), to_t_exp: None, max_points: 50 };
        let (one, n1) = all_pages(&recent, &q, 5000);
        let (paged, n2) = all_pages(&recent, &q, 6);
        assert_eq!(n1, 1);
        assert!(n2 > 5, "{n2} pages");
        // (The same points; fill-forward times differ in rounding only.)
        assert_eq!(one.iter().map(Vec::len).collect::<Vec<_>>(), paged.iter().map(Vec::len).collect::<Vec<_>>());
        for (x, y) in one.iter().flatten().zip(paged.iter().flatten()) {
            assert!((x.0 - y.0).abs() < 1e-9 && x.1 == y.1, "{x:?} != {y:?}");
        }
        assert!(one[0].iter().all(|(_, m)| *m < 1e6), "a row past last_seq leaked in");
        let b = &paged[1];
        assert!(b.len() > 40, "b filled forward: {} points", b.len());
        assert!(b.iter().all(|(_, m)| *m == 7.0));
    }

    /// The value carried into a range is the last before it in `t_exp`
    /// order, ties by `seq`, whatever order the rows come in; a later
    /// start (the database's) is not replaced by an earlier one.
    #[test]
    fn the_carried_value_is_the_last_in_time_order() {
        let q = HistoryQuery { names: vec!["p.a".into()], from_t_exp: Some(10.0), to_t_exp: Some(20.0), max_points: 10 };
        // Two rows at the same time before the range, the higher seq
        // first; an earlier row with the highest seq (a late one); a row
        // in the range sets the end of the data.
        let recent = [row(3, 5.0, "p.a", Some(2.0)), row(2, 5.0, "p.a", Some(1.0)), row(4, 4.0, "p.a", Some(9.0)), row(5, 15.0, "p.a", Some(3.0))];
        let (out, _) = all_pages(&recent, &q, 5000);
        assert_eq!(out[0].first().map(|p| p.1), Some(2.0), "{out:?}");
        // The database's start at 6 s stays against a later call at 5 s.
        let mut b = Buckets::new(&q.names, 10.0, 20.0, 10).unwrap();
        b.set_start(0, 6.0, Some(1.0));
        b.set_start(0, 5.0, Some(2.0));
        b.fill_until(12.0);
        assert_eq!(b.finish(0).series[0].points[0].mean, 1.0);
    }
}
