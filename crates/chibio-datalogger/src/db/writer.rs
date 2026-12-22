//! [`ExperimentDb`]: the datalogger's writer of the device rows (design.md
//! 7.3): every device of one commit in one transaction;
//! its `state` rows, `state_commits` row, events and history rows; and the
//! experiment's time base: the only writer of its rows (design.md 8.1).

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use chibio_api::ids::{DeviceId, ExperimentId};
use chibio_api::stream::{Meta, PlainValue};
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::convert::value_sql;
use super::{DbError, Result, TickReport, VType, open_rw, wal_bytes, wal_checkpoint};
use chibio_store_read::json_err;

/// When (experiment time of its source stamp) and where an item happened.
#[derive(Clone, Debug, PartialEq)]
pub struct RowTimes {
    pub t_exp: Option<f64>,
    pub slot: Option<String>,
    /// The experiment the item was tagged with (stored rows: the open
    /// one's; for the live stream only, not a column).
    pub experiment: Option<chibio_api::ids::ExperimentId>,
}

/// One `records` row to write.
#[derive(Clone, Debug, PartialEq)]
pub enum RowBody {
    /// An event (`kind` 1).
    Event { source: String, event: String, data: serde_json::Value },
    /// A history row (`kind` 0): the record variables of a checkpoint;
    /// `None` where it is null (a gap).
    History { values: Vec<(String, Option<Value>)> },
}

/// A row: numbered (from 1) if it is stored; 0 for one the board only
/// relays.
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
    pub t_exp: Option<f64>,
}

/// One device's part of a commit.
#[derive(Clone, Debug)]
pub struct DeviceWrite {
    pub device: DeviceId,
    /// Keys to write (value, `None`: null; metadata). Rows are only ever
    /// overwritten.
    pub upserts: Vec<(String, Option<PlainValue>, Option<Meta>)>,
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

    /// The highest `seq` per device with rows, and its last commit's
    /// experiment time (`state_commits`), in one read snapshot.
    pub fn last_seqs(&self) -> Result<BTreeMap<DeviceId, (u64, Option<f64>)>> {
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(String, Option<i64>, Option<f64>)> = tx
            .prepare(
                "SELECT d.device_id, (SELECT max(seq) FROM records r WHERE r.dev = d.dev),
                        (SELECT t_exp FROM state_commits c WHERE c.dev = d.dev)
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
            out.insert(id, (seq.unwrap_or(0) as u64, at));
        }
        Ok(out)
    }

    /// The experiment's id (written by the manager at the creation).
    pub fn experiment_id(&self) -> Result<ExperimentId> {
        let id: String = self.conn.query_row("SELECT experiment_id FROM experiment WHERE id = 1", [], |r| r.get(0))?;
        id.parse().map_err(|e| DbError::Invalid(format!("experiment id {id:?}: {e}")))
    }

    /// The `time_base` row of boot `boot_id`, written first if the
    /// experiment has none for it (design.md 8.1), in one transaction;
    /// `boot_now` is this boot's time (s), `wall_now` the real time now.
    /// With no row at all, the first: segment 0 at experiment time 0, the
    /// creation (`experiment.created`, a trusted time: creating needs one)
    /// projected back into this boot's time. Else the next segment, at the
    /// highest experiment time stored so far (records and stored states of
    /// every device; at least the last row's), `boot` 0 (the device is
    /// taken to have rebooted right after its last stored time), `real`
    /// unknown. Returns the row and whether it is new.
    pub fn boot_row(&self, boot_id: &str, boot_now: f64, wall_now: EpochMs) -> Result<(chibio_store_read::TimeBaseRow, bool)> {
        use chibio_store_read::{TimeBaseRow, insert_time_base, max_stored_exp, read_time_base};
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let tb = read_time_base(&tx)?;
        if let Some(r) = tb.of_boot(boot_id) {
            let r = r.clone();
            tx.commit()?;
            return Ok((r, false));
        }
        let row = match tb.last() {
            None => {
                let created: i64 = tx.query_row("SELECT created FROM experiment WHERE id = 1", [], |r| r.get(0))?;
                let ago_s = (wall_now.0 - created) as f64 / 1000.0;
                TimeBaseRow { segment: 0, exp: 0.0, boot: boot_now - ago_s, real: Some(EpochMs(created)), boot_id: boot_id.to_string() }
            }
            Some(last) => {
                let exp = max_stored_exp(&tx)?.map_or(last.exp, |m| m.max(last.exp));
                TimeBaseRow { segment: last.segment + 1, exp, boot: 0.0, real: None, boot_id: boot_id.to_string() }
            }
        };
        insert_time_base(&tx, &row)?;
        tx.commit()?;
        Ok((row, true))
    }

    /// Per device, the experiment time of its newest record that has one:
    /// a marker the datalogger adds after an unclean stop carries it, so
    /// experiment time never goes back in the stream.
    pub fn last_exp_times(&self) -> Result<BTreeMap<DeviceId, f64>> {
        let tx = self.conn.unchecked_transaction()?;
        let rows: Vec<(String, f64)> = tx
            .prepare(
                "SELECT d.device_id, r.t_exp FROM devices d
                 JOIN records r ON r.dev = d.dev AND r.seq = (
                   SELECT max(seq) FROM records x WHERE x.dev = d.dev AND x.t_exp IS NOT NULL)",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        tx.commit()?;
        let mut out = BTreeMap::new();
        for (id, t) in rows {
            let id = DeviceId::new(&id).map_err(|e| DbError::Invalid(format!("device id {id:?}: {e}")))?;
            out.insert(id, t);
        }
        Ok(out)
    }

    /// The experiment's `time_base` table.
    pub fn time_base(&self) -> Result<chibio_store_read::TimeBase> {
        chibio_store_read::read_time_base(&self.conn)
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
                    match value {
                        Some(v) => up.execute(params![dev, key, state_value_sql(v)?, meta])?,
                        None => up.execute(params![dev, key, rusqlite::types::Null, meta])?,
                    };
                }
            }
            insert_rows(&tx, dev, &w.rows, &self.vars, &mut new_vars)?;
            if let Some(c) = &w.commit {
                tx.execute(
                    "INSERT INTO state_commits (dev, seq, t_exp) VALUES (?1, ?2, ?3)
                     ON CONFLICT (dev) DO UPDATE SET seq = excluded.seq, t_exp = excluded.t_exp",
                    params![dev, c.seq as i64, c.t_exp.filter(|x| x.is_finite())],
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

    /// Anchors the time base row `segment` (the current boot's) at real
    /// time `real` (the last anchor wins).
    pub fn anchor(&self, segment: u32, real: EpochMs) -> Result<()> {
        chibio_store_read::anchor_time_base(&self.conn, segment, real)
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

    /// Writes the clean-stop mark (design.md 7.7).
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
        "INSERT INTO records (dev, seq, kind, t_exp, slot, source, event, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    let mut ins_val = tx.prepare_cached("INSERT INTO sample_values (dev, seq, var, value) VALUES (?1, ?2, ?3, ?4)")?;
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
            t_exp,
            t.slot,
            source,
            event,
            data,
        ])?;
        if let RowBody::History { values } = &r.body {
            for (name, v) in values {
                // A null: the variable's last type, or float.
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
