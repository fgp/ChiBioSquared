//! Read-only access ([`DbReader`]) and the queries shared with the writers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chibio_api::control::RecordFilter;
use chibio_api::data::Record;
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension, params};

use super::convert::{KIND_SAMPLE, RECORD_COLUMNS, RecordRow, VType, kind_of_name, value_from};
use super::{DbError, Result, json_err, open_ro};

/// The `experiment` row.
#[derive(Clone, Debug, PartialEq)]
pub struct ExperimentMeta {
    /// Folder name (`<created>_<sanitised name>[-n]`).
    pub folder: String,
    /// The name as the user typed it.
    pub name: String,
    pub created: EpochMs,
    pub created_clock: ClockTrust,
    pub ended: Option<EpochMs>,
    /// Free-text notes.
    pub notes: String,
    /// The scripts offered first when a reactor is added.
    pub default_config: Option<chibio_api::control::RunConfig>,
}

/// A `devices` row.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub device_id: DeviceId,
    /// Readable name (UI and CSV only).
    pub name: Option<String>,
    /// First start in the experiment; `None` = named but never started.
    pub joined_at: Option<EpochMs>,
}

/// A script snapshot.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScriptRow {
    pub name: String,
    /// Where it was copied from (information only).
    pub origin: String,
    /// Lowercase hex SHA-256 of `source`.
    pub sha256: String,
    pub source: String,
}

impl ScriptRow {
    pub fn new(name: impl Into<String>, origin: impl Into<String>, source: impl Into<String>) -> ScriptRow {
        let source = source.into();
        ScriptRow { name: name.into(), origin: origin.into(), sha256: crate::sha256_hex(source.as_bytes()), source }
    }
}

/// The run configuration of a device in the experiment, written once at the
/// join.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RunConfig {
    pub first_start: EpochMs,
    pub scripts: Vec<ScriptRow>,
}


/// A segment of a device's stream with its clock correction state
/// (docs/design.md, "Experiment time and segments").
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SegmentInfo {
    pub segment: u32,
    /// The segment's records were written with an unconfirmed clock.
    pub tentative: bool,
    /// Correction from its `clock_confirmed` record.
    pub gap_s: Option<f64>,
    pub true_resume_wall: Option<EpochMs>,
    /// Marked `clock_unresolved`.
    pub unresolved: bool,
}

/// `dev` of a device, if it has a row.
pub fn dev_of(conn: &Connection, device: &DeviceId) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT dev FROM devices WHERE device_id = ?1", [device.as_str()], |r| r.get(0))
        .optional()?)
}

/// The highest `seq` the database accounts for (0 = none): the newest
/// record's `seq`, or, if that is a `records_lost` marker, the end of its gap
/// (the marker's `seq` is the *first* missing one). The next record of the
/// stream gets a higher `seq`.
pub fn last_seq(conn: &Connection, dev: i64) -> Result<u64> {
    let row: Option<(i64, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT seq, event, data FROM records WHERE dev = ?1 ORDER BY seq DESC LIMIT 1",
            [dev],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((seq, event, data)) = row else { return Ok(0) };
    let seq = seq as u64;
    if event.as_deref() != Some(chibio_api::data::events::RECORDS_LOST) {
        return Ok(seq);
    }
    // A marker whose data does not parse covers only itself.
    let to = data
        .and_then(|d| serde_json::from_str::<chibio_api::data::RecordsLost>(&d).ok())
        .map_or(seq, |g| g.to);
    Ok(seq.max(to))
}

/// Records of `dev` with `seq > after`, in `seq` order, at most `limit`.
pub fn read_records(conn: &Connection, dev: i64, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
    let limit = limit.map(|l| l as i64).unwrap_or(-1);
    let mut st = conn.prepare_cached(&format!(
        "SELECT {RECORD_COLUMNS} FROM records WHERE dev = ?1 AND seq > ?2 ORDER BY seq LIMIT ?3"
    ))?;
    let rows: Vec<RecordRow> = st.query_map(params![dev, after as i64, limit], RecordRow::from_row)?.collect::<std::result::Result<_, _>>()?;
    let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
        return Ok(Vec::new());
    };
    let mut values = sample_values(conn, dev, first.seq, last.seq)?;
    rows.into_iter()
        .map(|r| {
            let v = values.remove(&r.seq);
            r.into_record(v)
        })
        .collect()
}

/// Records of `dev` that pass `filter`: with `before` `Some(b)` the ones with
/// `seq < b`, newest first; else those with `seq > after`, oldest first; at
/// most `limit` either way. A scan with a filter walks the primary key (the
/// `records_event` index serves `events` filters), stopping at `limit`
/// matches.
pub fn query_records(
    conn: &Connection,
    dev: i64,
    after: u64,
    before: Option<u64>,
    filter: &RecordFilter,
    limit: usize,
) -> Result<Vec<Record>> {
    if before.is_none() && filter.is_empty() {
        return read_records(conn, dev, after, Some(limit));
    }
    filter.validate().map_err(DbError::Invalid)?;
    let mut sql = format!(
        "SELECT {RECORD_COLUMNS} FROM records WHERE dev = ?1 AND seq {} ?2",
        if before.is_some() { "<" } else { ">" }
    );
    let bound = before.unwrap_or(after);
    let mut args: Vec<SqlValue> = vec![dev.into(), (bound.min(i64::MAX as u64) as i64).into()];
    let mut add_list = |col: &str, items: Vec<SqlValue>| {
        if items.is_empty() {
            return;
        }
        let first = args.len() + 1;
        let marks: Vec<String> = (first..first + items.len()).map(|n| format!("?{n}")).collect();
        sql.push_str(&format!(" AND {col} IN ({})", marks.join(",")));
        args.extend(items);
    };
    add_list("kind", filter.kinds.iter().map(|k| kind_of_name(k).into()).collect());
    add_list("event", filter.events.iter().map(|e| e.clone().into()).collect());
    add_list("source", filter.sources.iter().map(|s| s.clone().into()).collect());
    sql.push_str(if before.is_some() { " ORDER BY seq DESC" } else { " ORDER BY seq" });
    sql.push_str(&format!(" LIMIT {limit}"));
    let mut st = conn.prepare_cached(&sql)?;
    let rows: Vec<RecordRow> =
        st.query_map(rusqlite::params_from_iter(args), RecordRow::from_row)?.collect::<std::result::Result<_, _>>()?;
    drop(st);
    let mut vst = conn.prepare_cached(
        "SELECT v.name, v.type, sv.value FROM sample_values sv JOIN variables v ON v.var = sv.var
         WHERE sv.dev = ?1 AND sv.seq = ?2",
    )?;
    rows.into_iter()
        .map(|r| {
            let values = if r.kind == KIND_SAMPLE {
                let mut m = BTreeMap::new();
                let mut q = vst.query(params![dev, r.seq])?;
                while let Some(x) = q.next()? {
                    let t: String = x.get(1)?;
                    m.insert(x.get::<_, String>(0)?, value_from(VType::parse(&t)?, x.get_ref(2)?)?);
                }
                Some(m)
            } else {
                None
            };
            r.into_record(values)
        })
        .collect()
}

/// Sample values of `dev` for `seq` in `[from, to]`, by `seq`.
fn sample_values(conn: &Connection, dev: i64, from: i64, to: i64) -> Result<BTreeMap<i64, BTreeMap<String, Value>>> {
    let mut st = conn.prepare_cached(
        "SELECT sv.seq, v.name, v.type, sv.value FROM sample_values sv JOIN variables v ON v.var = sv.var
         WHERE sv.dev = ?1 AND sv.seq BETWEEN ?2 AND ?3",
    )?;
    let mut out: BTreeMap<i64, BTreeMap<String, Value>> = BTreeMap::new();
    let mut rows = st.query(params![dev, from, to])?;
    while let Some(r) = rows.next()? {
        let seq: i64 = r.get(0)?;
        let name: String = r.get(1)?;
        let t: String = r.get(2)?;
        let v = value_from(VType::parse(&t)?, r.get_ref(3)?)?;
        out.entry(seq).or_default().insert(name, v);
    }
    Ok(out)
}

pub fn read_segments(conn: &Connection, dev: i64) -> Result<Vec<SegmentInfo>> {
    let mut st = conn.prepare_cached(
        "SELECT segment, tentative, gap_s, true_resume_wall, unresolved FROM segments WHERE dev = ?1 ORDER BY segment",
    )?;
    let v = st
        .query_map([dev], |r| {
            Ok(SegmentInfo {
                segment: r.get::<_, i64>(0)? as u32,
                tentative: r.get(1)?,
                gap_s: r.get(2)?,
                true_resume_wall: r.get::<_, Option<i64>>(3)?.map(EpochMs),
                unresolved: r.get(4)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(v)
}

/// A read-only connection to an experiment database. Safe to use while
/// writers run, from any process; each call sees a committed snapshot.
pub struct DbReader {
    conn: Connection,
    path: PathBuf,
}

impl DbReader {
    pub fn open(path: &Path) -> Result<DbReader> {
        let conn = open_ro(path)?;
        Ok(DbReader { conn, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn experiment(&self) -> Result<ExperimentMeta> {
        read_experiment(&self.conn)
    }

    pub fn devices(&self) -> Result<Vec<DeviceInfo>> {
        read_devices(&self.conn)
    }

    /// Records of `device` with `seq > after`, at most `limit`. Empty for an
    /// unknown device.
    pub fn records(&self, device: &DeviceId, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => read_records(&self.conn, dev, after, limit),
            None => Ok(Vec::new()),
        }
    }

    /// Records of `device` that pass `filter` (see [`query_records`]):
    /// backward (`before` = `Some(b)`: `seq < b`, newest first) or forward
    /// (`seq > after`), at most `limit`.
    pub fn query_records(
        &self,
        device: &DeviceId,
        after: u64,
        before: Option<u64>,
        filter: &RecordFilter,
        limit: usize,
    ) -> Result<Vec<Record>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => query_records(&self.conn, dev, after, before, filter, limit),
            None => Ok(Vec::new()),
        }
    }

    /// The newest `n` records of `device`, in `seq` order.
    pub fn tail(&self, device: &DeviceId, n: usize) -> Result<Vec<Record>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => {
                let last = last_seq(&self.conn, dev)?;
                read_records(&self.conn, dev, last.saturating_sub(n as u64), None)
            }
            None => Ok(Vec::new()),
        }
    }

    pub fn last_seq(&self, device: &DeviceId) -> Result<u64> {
        match dev_of(&self.conn, device)? {
            Some(dev) => last_seq(&self.conn, dev),
            None => Ok(0),
        }
    }

    pub fn segments(&self, device: &DeviceId) -> Result<Vec<SegmentInfo>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => read_segments(&self.conn, dev),
            None => Ok(Vec::new()),
        }
    }

    pub fn run_config(&self, device: &DeviceId) -> Result<Option<RunConfig>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => load_run_config(&self.conn, dev),
            None => Ok(None),
        }
    }

    /// Newest `last_commit_wall` over every device's checkpoints.
    pub fn newest_commit_wall(&self) -> Result<Option<EpochMs>> {
        crate::checkpoint::newest_commit_wall(&self.conn)
    }

    /// The controller checkpoint of `device` (decoded; `None` if it has
    /// none). [`DbError::BadCheckpoint`] if it does not decode.
    pub fn checkpoint(&self, device: &DeviceId) -> Result<Option<crate::StoredCheckpoint>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => crate::checkpoint::read_checkpoint(&self.conn, dev),
            None => Ok(None),
        }
    }

    /// The connection, for ad-hoc queries (export, tests).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Reads the `experiment` row.
pub fn read_experiment(conn: &Connection) -> Result<ExperimentMeta> {
    let row = conn
        .query_row(
            "SELECT folder, name, created, created_clock, ended, notes, default_config FROM experiment WHERE id = 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| DbError::Invalid("the experiment row is missing".into()))?;
    let created_clock: ClockTrust =
        serde_json::from_value(serde_json::Value::String(row.3)).map_err(json_err("created_clock"))?;
    let default_config = row.6.map(|s| serde_json::from_str(&s)).transpose().map_err(json_err("default_config"))?;
    Ok(ExperimentMeta {
        folder: row.0,
        name: row.1,
        created: EpochMs(row.2),
        created_clock,
        ended: row.4.map(EpochMs),
        notes: row.5,
        default_config,
    })
}

pub fn read_devices(conn: &Connection) -> Result<Vec<DeviceInfo>> {
    let mut st = conn.prepare_cached(
        "SELECT device_id, name, joined_at FROM devices ORDER BY joined_at IS NULL, joined_at, dev",
    )?;
    let rows: Vec<(String, Option<String>, Option<i64>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<std::result::Result<_, _>>()?;
    rows.into_iter()
        .map(|(d, name, j)| {
            Ok(DeviceInfo {
                device_id: DeviceId::new(d).map_err(|e| DbError::Invalid(format!("device_id: {e}")))?,
                name,
                joined_at: j.map(EpochMs),
            })
        })
        .collect()
}

pub fn load_run_config(conn: &Connection, dev: i64) -> Result<Option<RunConfig>> {
    let Some(first_start): Option<i64> =
        conn.query_row("SELECT first_start FROM run_config WHERE dev = ?1", [dev], |r| r.get(0)).optional()?
    else {
        return Ok(None);
    };
    let mut st = conn.prepare_cached("SELECT name, origin, sha256, source FROM scripts WHERE dev = ?1 ORDER BY name")?;
    let scripts: Vec<ScriptRow> = st
        .query_map([dev], |r| Ok(ScriptRow { name: r.get(0)?, origin: r.get(1)?, sha256: r.get(2)?, source: r.get(3)? }))?
        .collect::<std::result::Result<_, _>>()?;
    for s in &scripts {
        if crate::sha256_hex(s.source.as_bytes()) != s.sha256 {
            return Err(DbError::Invalid(format!("script {}: stored source does not match its sha256", s.name)));
        }
    }
    Ok(Some(RunConfig { first_start: EpochMs(first_start), scripts }))
}
