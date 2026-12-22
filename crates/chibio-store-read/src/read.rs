//! Read-only access ([`DbReader`]) and the queries shared with the writers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chibio_api::control::{RecordFilter, ScriptInfo};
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
    /// The experiment's id (random, drawn at the creation; design.md 7.2).
    pub id: chibio_api::ids::ExperimentId,
    /// Folder name (`<created>_<sanitised name>[-n]`).
    pub folder: String,
    /// The name as the user typed it.
    pub name: String,
    pub created: EpochMs,
    pub created_clock: ClockTrust,
    /// The "ending" mark (design.md 7.12).
    pub ending: Option<EpochMs>,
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
    /// When the datalogger first stored data of it; `None`: named only
    /// (a confirmed join is [`Member::joined_at`]).
    pub joined_at: Option<EpochMs>,
}

/// A file of the experiment's copy of the script library
/// (`<experiment>/scripts/`), as recorded when the experiment was created
/// (table `scripts`).
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptFile {
    /// Path under `<experiment>/scripts/` (`std/thermostat.rhai`).
    pub path: String,
    /// Lowercase hex SHA-256 of the file as copied.
    pub sha256: String,
    /// Its declarations, loaded from the copy at the creation; the error
    /// message if it did not load ([`ScriptInfo::error`] is then `None`
    /// here: the error is the `Err`).
    pub info: std::result::Result<ScriptInfo, String>,
}

/// `<experiment>/scripts`: the experiment's copy of the script library.
pub fn scripts_dir(experiment_dir: &Path) -> PathBuf {
    experiment_dir.join("scripts")
}



/// `dev` of a device, if it has a row.
pub fn dev_of(conn: &Connection, device: &DeviceId) -> Result<Option<i64>> {
    Ok(conn
        .query_row("SELECT dev FROM devices WHERE device_id = ?1", [device.as_str()], |r| r.get(0))
        .optional()?)
}

/// The highest `seq` of `dev`'s records (0 = none).
pub fn last_seq(conn: &Connection, dev: i64) -> Result<u64> {
    let seq: Option<i64> =
        conn.query_row("SELECT seq FROM records WHERE dev = ?1 ORDER BY seq DESC LIMIT 1", [dev], |r| r.get(0)).optional()?;
    Ok(seq.map_or(0, |s| s as u64))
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
    let tb = crate::timebase::read_time_base(conn)?;
    rows.into_iter()
        .map(|r| {
            let v = values.remove(&r.seq);
            r.into_record(v, &tb)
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
    let tb = crate::timebase::read_time_base(conn)?;
    rows.into_iter()
        .map(|r| {
            let values = if r.kind == KIND_SAMPLE {
                let mut m = BTreeMap::new();
                let mut q = vst.query(params![dev, r.seq])?;
                while let Some(x) = q.next()? {
                    // NULL: the variable was removed there (as in `sample_values`).
                    if x.get_ref(2)? == rusqlite::types::ValueRef::Null {
                        continue;
                    }
                    let t: String = x.get(1)?;
                    m.insert(x.get::<_, String>(0)?, value_from(VType::parse(&t)?, x.get_ref(2)?)?);
                }
                Some(m)
            } else {
                None
            };
            r.into_record(values, &tb)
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
        // NULL: the variable was removed there (fill forward stops).
        if r.get_ref(3)? == rusqlite::types::ValueRef::Null {
            continue;
        }
        let v = value_from(VType::parse(&t)?, r.get_ref(3)?)?;
        out.entry(seq).or_default().insert(name, v);
    }
    Ok(out)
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

    /// The members, in the order added.
    pub fn members(&self) -> Result<Vec<Member>> {
        read_members(&self.conn)
    }

    /// Records of `device` with `seq > after`, at most `limit`. Empty for an
    /// unknown device.
    pub fn records(&self, device: &DeviceId, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => read_records(&self.conn, dev, after, limit),
            None => Ok(Vec::new()),
        }
    }

    /// The variables each history row of `device` removed (a NULL value:
    /// filling forward stops there), by the row's `seq`. [`Self::records`]
    /// leaves them out of the rows' values.
    pub fn removed_values(&self, device: &DeviceId) -> Result<BTreeMap<u64, Vec<String>>> {
        let Some(dev) = dev_of(&self.conn, device)? else { return Ok(BTreeMap::new()) };
        let mut st = self.conn.prepare_cached(
            "SELECT sv.seq, v.name FROM sample_values sv JOIN variables v ON v.var = sv.var
             WHERE sv.dev = ?1 AND sv.value IS NULL",
        )?;
        let mut out: BTreeMap<u64, Vec<String>> = BTreeMap::new();
        let mut rows = st.query([dev])?;
        while let Some(r) = rows.next()? {
            out.entry(r.get::<_, i64>(0)? as u64).or_default().push(r.get(1)?);
        }
        Ok(out)
    }

    /// The history rows of `device` with `seq <= upto`, in the history
    /// reader's order: `t_exp`, ties by `seq` (owners stamp their own rows,
    /// so `seq` order is not time order, docs/datasink.md G7; rows without
    /// a `t_exp` first, by `seq`, as SQLite orders NULL). The rows after
    /// the row `after` in that order (0: from the first), at most `limit`,
    /// each with the variables it set to null (they are not in its values).
    /// Keyset paging on `records_t_exp` (the reader rules, design.md 7.11):
    /// a cursor is the last row's `seq`, its `t_exp` looked up here, so the
    /// key is exact. Empty for an unknown device.
    pub fn samples_by_time(&self, device: &DeviceId, after: u64, upto: u64, limit: usize) -> Result<Vec<(Record, Vec<String>)>> {
        let Some(dev) = dev_of(&self.conn, device)? else { return Ok(Vec::new()) };
        let (upto, lim) = (upto.min(i64::MAX as u64) as i64, limit.min(i64::MAX as usize) as i64);
        // `None`: still in the rows without a `t_exp`.
        let after_t: Option<f64> = if after == 0 {
            None
        } else {
            self.conn
                .query_row("SELECT t_exp FROM records WHERE dev = ?1 AND seq = ?2", params![dev, after as i64], |r| {
                    r.get::<_, Option<f64>>(0)
                })
                .optional()?
                .ok_or_else(|| DbError::Invalid(format!("no record {after} of {}", device.as_str())))?
        };
        let query = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Result<Vec<RecordRow>> {
            let mut st = self.conn.prepare_cached(&format!("SELECT {RECORD_COLUMNS} FROM records WHERE dev = ?1 AND kind = {KIND_SAMPLE} AND {sql}"))?;
            Ok(st.query_map(args, RecordRow::from_row)?.collect::<std::result::Result<_, _>>()?)
        };
        let mut rows = match after_t {
            None => query("t_exp IS NULL AND seq > ?2 AND seq <= ?3 ORDER BY seq LIMIT ?4", params![dev, after as i64, upto, lim])?,
            Some(t) => query(
                "(t_exp, seq) > (?2, ?3) AND seq <= ?4 ORDER BY t_exp, seq LIMIT ?5",
                params![dev, t, after as i64, upto, lim],
            )?,
        };
        if after_t.is_none() && rows.len() < limit {
            let rest = (limit - rows.len()) as i64;
            rows.extend(query("t_exp IS NOT NULL AND seq <= ?2 ORDER BY t_exp, seq LIMIT ?3", params![dev, upto, rest])?);
        }
        // Their values, one primary-key probe per row (the rows' `seq` are
        // not a range).
        let mut vst = self.conn.prepare_cached(
            "SELECT v.name, v.type, sv.value FROM sample_values sv JOIN variables v ON v.var = sv.var
             WHERE sv.dev = ?1 AND sv.seq = ?2",
        )?;
        let tb = crate::timebase::read_time_base(&self.conn)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let (mut values, mut nulls) = (BTreeMap::new(), Vec::new());
            let mut q = vst.query(params![dev, r.seq])?;
            while let Some(x) = q.next()? {
                let name: String = x.get(0)?;
                if x.get_ref(2)? == rusqlite::types::ValueRef::Null {
                    nulls.push(name);
                    continue;
                }
                let t: String = x.get(1)?;
                values.insert(name, value_from(VType::parse(&t)?, x.get_ref(2)?)?);
            }
            out.push((r.into_record(Some(values), &tb)?, nulls));
        }
        Ok(out)
    }

    /// The names of the variables that have a value in a history row of
    /// `device` with `seq <= upto`, sorted (the CSV export's columns). One
    /// index probe per variable of the experiment.
    pub fn sample_names(&self, device: &DeviceId, upto: u64) -> Result<Vec<String>> {
        let Some(dev) = dev_of(&self.conn, device)? else { return Ok(Vec::new()) };
        let mut st = self.conn.prepare_cached(
            "SELECT DISTINCT v.name FROM variables v WHERE EXISTS (
               SELECT 1 FROM sample_values sv
               WHERE sv.dev = ?1 AND sv.var = v.var AND sv.seq <= ?2 AND sv.value IS NOT NULL)
             ORDER BY v.name",
        )?;
        let names = st.query_map(params![dev, upto as i64], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?;
        Ok(names)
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

    /// The files of the experiment's copy of the script library, with the
    /// hashes and declarations recorded at the copy.
    pub fn experiment_scripts(&self) -> Result<Vec<ScriptFile>> {
        experiment_scripts(&self.conn)
    }

    /// Path → SHA-256 of the experiment's copy of the script library.
    pub fn experiment_script_hashes(&self) -> Result<BTreeMap<String, String>> {
        experiment_script_hashes(&self.conn)
    }

    /// The experiment's `time_base` table.
    pub fn time_base(&self) -> Result<crate::TimeBase> {
        crate::timebase::read_time_base(&self.conn)
    }

    /// The stored state of `device` (empty if it has none).
    pub fn state(&self, device: &DeviceId) -> Result<Vec<crate::StoredEntry>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => crate::state::read_state(&self.conn, dev),
            None => Ok(Vec::new()),
        }
    }

    /// The `state_commits` row of `device`.
    pub fn state_commit(&self, device: &DeviceId) -> Result<Option<crate::StoredCommit>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => crate::state::read_state_commit(&self.conn, dev),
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
            "SELECT folder, name, created, created_clock, ended, notes, default_config, ending, experiment_id FROM experiment WHERE id = 1",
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
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, String>(8)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| DbError::Invalid("the experiment row is missing".into()))?;
    let created_clock: ClockTrust =
        serde_json::from_value(serde_json::Value::String(row.3)).map_err(json_err("created_clock"))?;
    let default_config = row.6.map(|s| serde_json::from_str(&s)).transpose().map_err(json_err("default_config"))?;
    let id = row.8.parse().map_err(|e| DbError::Invalid(format!("experiment id {:?}: {e}", row.8)))?;
    Ok(ExperimentMeta {
        id,
        folder: row.0,
        name: row.1,
        created: EpochMs(row.2),
        created_clock,
        ending: row.7.map(EpochMs),
        ended: row.4.map(EpochMs),
        notes: row.5,
        default_config,
    })
}

/// A `members` row (design.md 7.4): a device chosen for the experiment,
/// its scripts and its join, the manager's own record (docs/datasink.md 2,
/// 5.3).
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub device: DeviceId,
    /// Its scripts: those of its first start and the ones `add_script`
    /// added. A resume joins with them.
    pub scripts: Vec<chibio_api::control::ScriptRow>,
    pub added_at: EpochMs,
    /// When the manager confirmed its first start's join (`run`, then the
    /// datalogger's `flush` with sync); `None`: not joined yet.
    pub joined_at: Option<EpochMs>,
}

/// The `members` rows, in the order added.
pub fn read_members(conn: &Connection) -> Result<Vec<Member>> {
    let mut st = conn.prepare_cached("SELECT device_id, scripts, added_at, joined_at FROM members ORDER BY rowid")?;
    let rows: Vec<(String, String, i64, Option<i64>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?;
    rows.into_iter()
        .map(|(d, scripts, at, joined)| {
            Ok(Member {
                device: DeviceId::new(d).map_err(|e| DbError::Invalid(format!("members.device_id: {e}")))?,
                scripts: serde_json::from_str(&scripts).map_err(json_err("members.scripts"))?,
                added_at: EpochMs(at),
                joined_at: joined.map(EpochMs),
            })
        })
        .collect()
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

/// The experiment's copy of the script library as recorded at its
/// creation, with each file's declarations, by path.
pub fn experiment_scripts(conn: &Connection) -> Result<Vec<ScriptFile>> {
    let mut st = conn.prepare_cached("SELECT path, sha256, info, error FROM scripts ORDER BY path")?;
    let rows: Vec<(String, String, Option<String>, Option<String>)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?;
    rows.into_iter()
        .map(|(path, sha256, info, error)| {
            let info = match (info, error) {
                (Some(json), _) => Ok(serde_json::from_str(&json).map_err(json_err("scripts.info"))?),
                (None, e) => Err(e.unwrap_or_default()),
            };
            Ok(ScriptFile { path, sha256, info })
        })
        .collect()
}

/// The hashes of the experiment's copy of the script library (path →
/// SHA-256), without the declarations: what a reactor checks a file
/// against.
pub fn experiment_script_hashes(conn: &Connection) -> Result<BTreeMap<String, String>> {
    let mut st = conn.prepare_cached("SELECT path, sha256 FROM scripts")?;
    let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}
