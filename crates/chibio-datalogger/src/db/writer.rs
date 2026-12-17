//! [`ExperimentDb`]: the datalogger's writer of the device rows (proposal
//! 5.1, "At each commit"): every device of one commit in one transaction;
//! its `state` rows, `state_commits` row, events and history rows.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use chibio_api::ids::DeviceId;
use chibio_api::stream::{Meta, PlainValue};
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::convert::value_sql;
use super::{DbError, Result, TickReport, VType, open_rw, wal_bytes, wal_checkpoint};
use chibio_store_read::json_err;

/// When and where an item was read by the datalogger, and its run context.
#[derive(Clone, Debug, PartialEq)]
pub struct RowTimes {
    pub t_wall: EpochMs,
    pub t_mono: i64,
    pub boot_id: String,
    pub t_exp: Option<f64>,
    pub t_tentative: bool,
    pub segment: Option<u32>,
    pub slot: Option<String>,
}

/// One `records` row to write.
#[derive(Clone, Debug, PartialEq)]
pub enum RowBody {
    /// An event (`kind` 1).
    Event { source: String, event: String, data: serde_json::Value },
    /// A history row (`kind` 0): the record variables a checkpoint
    /// changed; `None` where the key was removed.
    History { values: Vec<(String, Option<Value>)> },
}

/// A numbered row.
#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub seq: u64,
    pub times: RowTimes,
    pub body: RowBody,
}

/// The `state_commits` row of a device.
#[derive(Clone, Debug, PartialEq)]
pub struct StateCommit {
    pub seq: u64,
    pub t_wall: EpochMs,
    pub t_mono: i64,
    pub boot_id: String,
    pub t_exp: Option<f64>,
    pub t_tentative: bool,
}

/// One device's part of a commit.
#[derive(Clone, Debug)]
pub struct DeviceWrite {
    pub device: DeviceId,
    /// Delete all of the device's `state` rows first.
    pub replace_all: bool,
    /// Keys to write (value, metadata).
    pub upserts: Vec<(String, PlainValue, Option<Meta>)>,
    /// Keys to delete.
    pub deletes: Vec<String>,
    /// Rows in `seq` order.
    pub rows: Vec<Row>,
    /// The `state_commits` row, if the state is written.
    pub commit: Option<StateCommit>,
}

/// The datalogger's read-write connection. Single owner.
pub struct ExperimentDb {
    conn: Connection,
    path: PathBuf,
    devs: HashMap<DeviceId, i64>,
    vars: HashMap<(String, VType), i64>,
    /// `PRAGMA synchronous` as the last commit's transaction saw it, for
    /// the tests (2 = FULL, 1 = NORMAL).
    #[cfg(test)]
    pub(crate) synchronous_at_commit: i64,
}

/// The SQL value of a state value: scalars as themselves, arrays and maps
/// as JSON text.
fn state_value_sql(v: &PlainValue) -> Result<ToSqlOutput<'_>> {
    Ok(match v {
        PlainValue::Bool(b) => ToSqlOutput::Borrowed(ValueRef::Integer(*b as i64)),
        PlainValue::Int(i) => ToSqlOutput::Borrowed(ValueRef::Integer(*i)),
        PlainValue::Float(f) => ToSqlOutput::Borrowed(ValueRef::Real(*f)),
        PlainValue::String(s) => ToSqlOutput::Borrowed(ValueRef::Text(s.as_bytes())),
        v => ToSqlOutput::Owned(rusqlite::types::Value::Text(
            serde_json::to_string(&v.to_json()).map_err(json_err("state value"))?,
        )),
    })
}

impl ExperimentDb {
    /// Opens the experiment database. Never creates the file (the
    /// supervisor does) and refuses other schema versions.
    pub fn open(path: &Path) -> Result<ExperimentDb> {
        Ok(ExperimentDb {
            conn: open_rw(path)?,
            path: path.to_path_buf(),
            devs: HashMap::new(),
            vars: HashMap::new(),
            #[cfg(test)]
            synchronous_at_commit: -1,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The experiment's end, if it has one.
    pub fn ended(&self) -> Result<Option<EpochMs>> {
        let e: Option<i64> = self.conn.query_row("SELECT ended FROM experiment WHERE id = 1", [], |r| r.get(0)).optional()?.flatten();
        Ok(e.map(EpochMs))
    }

    /// The highest `seq` per device with rows, and its last commit's wall
    /// time (`state_commits`), in one read snapshot.
    pub fn last_seqs(&self) -> Result<BTreeMap<DeviceId, (u64, Option<EpochMs>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(String, Option<i64>, Option<i64>)> = tx
            .prepare(
                "SELECT d.device_id, (SELECT max(seq) FROM records r WHERE r.dev = d.dev),
                        (SELECT t_wall FROM state_commits c WHERE c.dev = d.dev)
                 FROM devices d ORDER BY d.dev",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        tx.commit()?;
        let mut out = BTreeMap::new();
        for (id, seq, at) in rows {
            if seq.is_none() && at.is_none() {
                continue;
            }
            let id = DeviceId::new(&id).map_err(|e| DbError::Invalid(format!("device id {id:?}: {e}")))?;
            out.insert(id, (seq.unwrap_or(0) as u64, at.map(EpochMs)));
        }
        Ok(out)
    }

    /// Per device, the experiment time and segment of its newest record
    /// that has one: a marker the datalogger adds after an unclean stop
    /// carries them, so experiment time never goes back in the stream.
    pub fn last_exp_times(&self) -> Result<BTreeMap<DeviceId, (f64, Option<u32>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(String, f64, Option<i64>)> = tx
            .prepare(
                "SELECT d.device_id, r.t_exp, r.segment FROM devices d
                 JOIN records r ON r.dev = d.dev AND r.seq = (
                   SELECT max(seq) FROM records x WHERE x.dev = d.dev AND x.t_exp IS NOT NULL)",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<std::result::Result<_, _>>()?;
        tx.commit()?;
        let mut out = BTreeMap::new();
        for (id, t, seg) in rows {
            let id = DeviceId::new(&id).map_err(|e| DbError::Invalid(format!("device id {id:?}: {e}")))?;
            out.insert(id, (t, seg.and_then(|s| u32::try_from(s).ok())));
        }
        Ok(out)
    }

    fn dev(tx: &Transaction<'_>, devs: &mut HashMap<DeviceId, i64>, device: &DeviceId, now: EpochMs) -> Result<i64> {
        if let Some(d) = devs.get(device) {
            return Ok(*d);
        }
        let d: i64 = tx.query_row(
            "INSERT INTO devices (device_id, joined_at) VALUES (?1, ?2)
             ON CONFLICT (device_id) DO UPDATE SET joined_at = coalesce(joined_at, excluded.joined_at)
             RETURNING dev",
            params![device.as_str(), now.0],
            |r| r.get(0),
        )?;
        Ok(d)
    }

    /// Writes `writes` in one transaction; with `sync` under
    /// `synchronous=FULL` (the WAL synced at the commit). On error nothing
    /// is written.
    pub fn commit(&mut self, writes: &[DeviceWrite], now: EpochMs, sync: bool) -> Result<()> {
        if writes.is_empty() {
            return Ok(());
        }
        if sync {
            self.conn.pragma_update(None, "synchronous", "FULL")?;
        }
        let r = self.commit_inner(writes, now);
        if sync {
            if let Err(e) = self.conn.pragma_update(None, "synchronous", "NORMAL") {
                tracing::warn!("resetting synchronous=NORMAL: {e}");
            }
        }
        r
    }

    fn commit_inner(&mut self, writes: &[DeviceWrite], now: EpochMs) -> Result<()> {
        let mut new_devs = Vec::new();
        let mut new_vars = Vec::new();
        let mut devs = self.devs.clone();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for w in writes {
            let dev = Self::dev(&tx, &mut devs, &w.device, now)?;
            new_devs.push((w.device.clone(), dev));
            if w.replace_all {
                tx.execute("DELETE FROM state WHERE dev = ?1", [dev])?;
            }
            {
                let mut up = tx.prepare_cached(
                    "INSERT INTO state (dev, key, value, meta) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (dev, key) DO UPDATE SET value = excluded.value, meta = excluded.meta",
                )?;
                for (key, value, meta) in &w.upserts {
                    let meta = match meta {
                        Some(m) => Some(serde_json::to_string(m).map_err(json_err("meta"))?),
                        None => None,
                    };
                    up.execute(params![dev, key, state_value_sql(value)?, meta])?;
                }
                let mut del = tx.prepare_cached("DELETE FROM state WHERE dev = ?1 AND key = ?2")?;
                for key in &w.deletes {
                    del.execute(params![dev, key])?;
                }
            }
            insert_rows(&tx, dev, &w.rows, &self.vars, &mut new_vars)?;
            if let Some(c) = &w.commit {
                tx.execute(
                    "INSERT INTO state_commits (dev, seq, t_wall, t_mono, boot_id, t_exp, t_tentative, written_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (dev) DO UPDATE SET seq = excluded.seq, t_wall = excluded.t_wall,
                       t_mono = excluded.t_mono, boot_id = excluded.boot_id, t_exp = excluded.t_exp,
                       t_tentative = excluded.t_tentative, written_at = excluded.written_at",
                    params![dev, c.seq as i64, c.t_wall.0, c.t_mono, c.boot_id, c.t_exp, c.t_tentative, now.0],
                )?;
            }
        }
        #[cfg(test)]
        {
            self.synchronous_at_commit = tx.pragma_query_value(None, "synchronous", |r| r.get(0))?;
        }
        tx.commit()?;
        self.devs.extend(new_devs);
        self.vars.extend(new_vars);
        Ok(())
    }

    /// Rewrites the tentative wall times of boot `boot_id` from a trusted
    /// wall clock: `wall` at monotonic `mono` (ns). Clears their flag.
    pub fn correct_tentative(&self, boot_id: &str, wall: EpochMs, mono: i64) -> Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let n = tx.execute(
            "UPDATE records SET t_wall = ?1 - (?2 - t_mono) / 1000000, t_tentative = 0
             WHERE t_tentative AND boot_id = ?3",
            params![wall.0, mono, boot_id],
        )?;
        tx.execute(
            "UPDATE state_commits SET t_wall = ?1 - (?2 - t_mono) / 1000000, t_tentative = 0
             WHERE t_tentative AND boot_id = ?3",
            params![wall.0, mono, boot_id],
        )?;
        tx.commit()?;
        Ok(n)
    }

    /// Size of the WAL file in bytes.
    pub fn wal_bytes(&self) -> u64 {
        wal_bytes(&self.path)
    }

    /// `wal_checkpoint(PASSIVE)`.
    pub fn checkpoint_wal(&self) -> Result<TickReport> {
        wal_checkpoint(&self.conn, "PASSIVE")
    }

    /// `wal_checkpoint(TRUNCATE)` (at `close_experiment`). A reader in the
    /// way is no error: it is logged.
    pub fn truncate_wal(&self) -> Result<TickReport> {
        let r = wal_checkpoint(&self.conn, "TRUNCATE")?;
        if r.busy {
            tracing::info!("{}: TRUNCATE WAL checkpoint found a reader; the next checkpoint finishes it", self.path.display());
        }
        Ok(r)
    }

    /// Writes the clean-stop mark (proposal 5.3).
    pub fn mark_clean_stop(&self, at: EpochMs) -> Result<()> {
        self.conn.execute("INSERT OR REPLACE INTO clean_stop (id, at) VALUES (1, ?1)", [at.0])?;
        Ok(())
    }

    /// Removes the clean-stop mark and returns when it was written (`None`:
    /// there was none).
    pub fn take_clean_stop(&self) -> Result<Option<EpochMs>> {
        let at: Option<i64> = self.conn.query_row("SELECT at FROM clean_stop WHERE id = 1", [], |r| r.get(0)).optional()?;
        if at.is_some() {
            self.conn.execute("DELETE FROM clean_stop", [])?;
        }
        Ok(at.map(EpochMs))
    }

    /// The connection, for tests and ad-hoc queries.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

fn insert_rows(
    tx: &Transaction<'_>,
    dev: i64,
    rows: &[Row],
    known: &HashMap<(String, VType), i64>,
    new_vars: &mut Vec<((String, VType), i64)>,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut ins = tx.prepare_cached(
        "INSERT INTO records (dev, seq, kind, t_wall, t_mono, boot_id, t_exp, t_tentative, segment, slot, source, event, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
    )?;
    let mut ins_val = tx.prepare_cached("INSERT INTO sample_values (dev, seq, var, value) VALUES (?1, ?2, ?3, ?4)")?;
    let mut seg = tx.prepare_cached(
        "INSERT INTO segments (dev, segment, tentative) VALUES (?1, ?2, ?3)
         ON CONFLICT (dev, segment) DO UPDATE SET tentative = max(tentative, excluded.tentative)
         WHERE excluded.tentative > tentative",
    )?;
    for r in rows {
        let t = &r.times;
        let t_exp = t.t_exp.filter(|x| x.is_finite());
        let (kind, source, event, data) = match &r.body {
            RowBody::Event { source, event, data } => (
                1,
                source.as_str(),
                Some(event.as_str()),
                if data.is_null() { None } else { Some(serde_json::to_string(data).map_err(json_err("event data"))?) },
            ),
            RowBody::History { .. } => (0, "reactor", None, None),
        };
        ins.execute(params![
            dev,
            r.seq as i64,
            kind,
            t.t_wall.0,
            t.t_mono,
            t.boot_id,
            t_exp,
            t.t_tentative,
            t.segment.map(i64::from),
            t.slot,
            source,
            event,
            data,
        ])?;
        if let Some(s) = t.segment {
            seg.execute(params![dev, i64::from(s), t.t_tentative])?;
        }
        if let RowBody::History { values } = &r.body {
            for (name, v) in values {
                // A removed variable: its last type, or float.
                let ty = v.as_ref().map_or(VType::Float, VType::of);
                let var = match v {
                    Some(_) => var_id(tx, name, ty, known, new_vars)?,
                    None => match tx
                        .query_row("SELECT var FROM variables WHERE name = ?1 ORDER BY var DESC LIMIT 1", [name], |r| r.get(0))
                        .optional()?
                    {
                        Some(v) => v,
                        None => var_id(tx, name, ty, known, new_vars)?,
                    },
                };
                match v {
                    Some(v) => ins_val.execute(params![dev, r.seq as i64, var, value_sql(v)])?,
                    None => ins_val.execute(params![dev, r.seq as i64, var, rusqlite::types::Null])?,
                };
            }
        }
    }
    Ok(())
}

/// The `var` of `(name, type)`, inserting it if new. New ids go to
/// `new_vars` and into the cache only after the commit.
fn var_id(
    tx: &Transaction<'_>,
    name: &str,
    t: VType,
    known: &HashMap<(String, VType), i64>,
    new_vars: &mut Vec<((String, VType), i64)>,
) -> Result<i64> {
    let key = (name.to_string(), t);
    if let Some(v) = known.get(&key) {
        return Ok(*v);
    }
    if let Some((_, v)) = new_vars.iter().find(|(k, _)| *k == key) {
        return Ok(*v);
    }
    tx.execute(
        "INSERT INTO variables (name, type) VALUES (?1, ?2) ON CONFLICT (name, type) DO NOTHING",
        params![name, t.as_str()],
    )?;
    let v: i64 = tx.query_row("SELECT var FROM variables WHERE name = ?1 AND type = ?2", params![name, t.as_str()], |r| {
        r.get(0)
    })?;
    new_vars.push((key, v));
    Ok(v)
}
