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
    /// Folder name (`<created>_<sanitised name>[-n]`).
    pub folder: String,
    /// The name as the user typed it.
    pub name: String,
    pub created: EpochMs,
    pub created_clock: ClockTrust,
    /// The "ending" mark (proposal 6.2).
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
    /// First start in the experiment; `None` = named but never started.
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

/// A script of a device's run configuration: its name and the file of the
/// experiment's copy it runs. No source text: the database never holds
/// scripts, and these rows travel over the command queue (user,
/// 2026-12-15); the reactor reads the file and checks it against `sha256`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScriptRow {
    pub name: String,
    /// Path under `<experiment>/scripts/`.
    pub path: String,
    /// Lowercase hex SHA-256 of the file (the one recorded at the copy).
    pub sha256: String,
}

/// The run configuration of a device in the experiment: its
/// `run/config/<script>` keys (path and SHA-256), set at the first start.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RunConfig {
    pub scripts: Vec<ScriptRow>,
}

/// `<experiment>/scripts`: the experiment's copy of the script library.
pub fn scripts_dir(experiment_dir: &Path) -> PathBuf {
    experiment_dir.join("scripts")
}

/// Reads a script of the experiment's copy (`path` under `scripts_dir`) and
/// checks it against the SHA-256 recorded at the copy. A path that leaves
/// the folder, a missing file or another hash is an error: the copy is never
/// changed after the experiment was created, so any of these means it was
/// tampered with or damaged, and nothing may run from it.
pub fn read_script(scripts_dir: &Path, path: &str, sha256: &str) -> std::result::Result<String, String> {
    let rel = Path::new(path);
    if path.is_empty() || rel.is_absolute() || rel.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
        return Err(format!("script path {path:?} must be relative, without '..'"));
    }
    let full = scripts_dir.join(rel);
    let source = std::fs::read_to_string(&full).map_err(|e| format!("reading {}: {e}", full.display()))?;
    let found = crate::sha256_hex(source.as_bytes());
    if found != sha256 {
        return Err(format!(
            "{} is not the file copied when the experiment was created (SHA-256 {found}, recorded {sha256})",
            full.display()
        ));
    }
    Ok(source)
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
        // NULL: the variable was removed there (fill forward stops).
        if r.get_ref(3)? == rusqlite::types::ValueRef::Null {
            continue;
        }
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

    /// The files of the experiment's copy of the script library, with the
    /// hashes and declarations recorded at the copy.
    pub fn experiment_scripts(&self) -> Result<Vec<ScriptFile>> {
        experiment_scripts(&self.conn)
    }

    /// Path → SHA-256 of the experiment's copy of the script library.
    pub fn experiment_script_hashes(&self) -> Result<BTreeMap<String, String>> {
        experiment_script_hashes(&self.conn)
    }

    /// Newest `last_commit_wall` over every device's checkpoints.
    pub fn newest_commit_wall(&self) -> Result<Option<EpochMs>> {
        crate::state::newest_commit_wall(&self.conn)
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
            "SELECT folder, name, created, created_clock, ended, notes, default_config, ending FROM experiment WHERE id = 1",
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
        ending: row.7.map(EpochMs),
        ended: row.4.map(EpochMs),
        notes: row.5,
        default_config,
    })
}

/// A `members` row (proposal 6.2): a device chosen for the experiment
/// with the scripts of its first start.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub device: DeviceId,
    pub scripts: Vec<chibio_api::control::ScriptRow>,
    pub activate: Vec<String>,
    pub added_at: EpochMs,
}

/// The `members` rows, in the order added.
pub fn read_members(conn: &Connection) -> Result<Vec<Member>> {
    let mut st = conn.prepare_cached("SELECT device_id, scripts, activate, added_at FROM members ORDER BY rowid")?;
    let rows: Vec<(String, String, String, i64)> =
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<std::result::Result<_, _>>()?;
    rows.into_iter()
        .map(|(d, scripts, activate, at)| {
            Ok(Member {
                device: DeviceId::new(d).map_err(|e| DbError::Invalid(format!("members.device_id: {e}")))?,
                scripts: serde_json::from_str(&scripts).map_err(json_err("members.scripts"))?,
                activate: serde_json::from_str(&activate).map_err(json_err("members.activate"))?,
                added_at: EpochMs(at),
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

pub fn load_run_config(conn: &Connection, dev: i64) -> Result<Option<RunConfig>> {
    let mut scripts = Vec::new();
    for e in crate::state::read_state(conn, dev)? {
        let Some(name) = e.key.strip_prefix("run/config/") else { continue };
        let field = |k: &str| match &e.value {
            chibio_api::stream::PlainValue::Map(m) => match m.get(k) {
                Some(chibio_api::stream::PlainValue::String(s)) => Some(s.clone()),
                _ => None,
            },
            _ => None,
        };
        if let (Some(path), Some(sha256)) = (field("path"), field("sha256")) {
            scripts.push(ScriptRow { name: name.to_string(), path, sha256 });
        }
    }
    Ok((!scripts.is_empty()).then_some(RunConfig { scripts }))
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
