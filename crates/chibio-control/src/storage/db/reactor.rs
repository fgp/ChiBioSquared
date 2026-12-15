//! The reactor process's handle: its device registration, run
//! configuration, records (with sample values and segments) and checkpoints,
//! committed together; loading for resume.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chibio_api::data::{Record, RecordBody, RecordsLost, RecordsLostReason};
use chibio_api::ids::DeviceId;
use chibio_clock::EpochMs;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};

use super::convert::{event_data, kind_code, validate_record, value_sql};
use chibio_store_read::{
    CheckpointData, RunConfig, SegmentInfo, dev_of, encode_checkpoint, last_seq, load_run_config, read_checkpoint,
    read_records, read_segments,
};
use super::{DbError, Result, TickReport, VType, open_rw, wal_bytes, wal_checkpoint};

/// A checkpoint as loaded.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedCheckpoint {
    pub written_at: EpochMs,
    /// Every record with `seq ≤ last_record_seq` was committed with it.
    pub last_record_seq: u64,
    pub data: CheckpointData,
}

/// Everything a reactor needs to resume.
#[derive(Clone, Debug, PartialEq)]
pub struct Loaded {
    /// `None`: the device never started in this experiment.
    pub joined_at: Option<EpochMs>,
    pub run_config: Option<RunConfig>,
    /// `None`: no checkpoint (the device has not joined; a run cannot be
    /// resumed without one).
    pub checkpoint: Option<LoadedCheckpoint>,
    /// Highest record `seq` the database accounts for (0 = none; a
    /// `records_lost` marker accounts for its whole gap): the next record
    /// gets a higher one.
    pub last_seq: u64,
    pub segments: Vec<SegmentInfo>,
}

/// One atomic commit of a reactor. Everything is optional; an empty commit
/// does nothing.
#[derive(Clone, Copy, Debug)]
pub struct Commit<'a> {
    /// Wall time of the commit: `written_at` of the checkpoint, and
    /// `joined_at` of the device if it registers with this commit and there
    /// is no `run_config`.
    pub now: EpochMs,
    /// Only at the first start; refused if the device already has one.
    pub run_config: Option<&'a RunConfig>,
    /// New records in `seq` order, normally continuing at
    /// [`ReactorDb::next_seq`]. A record at or below what the database
    /// already has is a duplicate and dropped (with a log line); a record
    /// above the next expected `seq` opens a gap, which is marked with a
    /// `records_lost` event first (reason `unknown`) unless the record is
    /// itself the marker of that gap.
    pub records: &'a [Record],
    /// A checkpoint. Its `run.last_flushed_seq` becomes the row's
    /// `last_record_seq`: the last record produced before it. It must not be
    /// above what the database has after this commit.
    pub checkpoint: Option<&'a CheckpointData>,
}

impl<'a> Commit<'a> {
    /// An empty commit at `now`; set the fields to fill it.
    pub fn at(now: EpochMs) -> Commit<'a> {
        Commit { now, run_config: None, records: &[], checkpoint: None }
    }
}

/// Result of [`ReactorDb::commit`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommitReport {
    pub last_seq: u64,
    /// `Some(last_record_seq)` of the checkpoint if this commit wrote one
    /// (there is one row per device, overwritten: no sequence of its own).
    pub checkpoint_seq: Option<u64>,
}

/// The reactor process's read-write connection, for one device. Single
/// owner (the coordinator's writer); a second process for the same device
/// is prevented by the reactor pid lock, not here.
pub struct ReactorDb {
    conn: Connection,
    path: PathBuf,
    device: DeviceId,
    dev: Option<i64>,
    joined: bool,
    has_run_config: bool,
    last_seq: u64,
    vars: HashMap<(String, VType), i64>,
}

impl ReactorDb {
    /// Opens the experiment database for `device`. Never creates the file
    /// (the supervisor does) and refuses other schema versions.
    pub fn open(path: &Path, device: &DeviceId) -> Result<ReactorDb> {
        let conn = open_rw(path)?;
        let mut db = ReactorDb {
            conn,
            path: path.to_path_buf(),
            device: device.clone(),
            dev: None,
            joined: false,
            has_run_config: false,
            last_seq: 0,
            vars: HashMap::new(),
        };
        db.refresh()?;
        Ok(db)
    }

    /// Re-reads the device's counters (after open; cheap).
    fn refresh(&mut self) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        self.dev = dev_of(&tx, &self.device)?;
        if let Some(dev) = self.dev {
            self.joined = tx
                .query_row("SELECT joined_at IS NOT NULL FROM devices WHERE dev = ?1", [dev], |r| r.get(0))?;
            self.has_run_config =
                tx.query_row("SELECT count(*) FROM run_config WHERE dev = ?1", [dev], |r| r.get::<_, i64>(0))? > 0;
            self.last_seq = last_seq(&tx, dev)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn device_id(&self) -> &DeviceId {
        &self.device
    }

    /// The device has started in this experiment (has committed once).
    pub fn joined(&self) -> bool {
        self.joined
    }

    /// The highest `seq` the database accounts for (see [`Loaded::last_seq`]).
    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn next_seq(&self) -> u64 {
        self.last_seq + 1
    }

    /// Loads the state for a resume, in one read snapshot. A checkpoint that
    /// does not decode is [`DbError::BadCheckpoint`] (do not resume).
    pub fn load(&self) -> Result<Loaded> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(dev) = dev_of(&tx, &self.device)? else {
            return Ok(Loaded {
                joined_at: None,
                run_config: None,
                checkpoint: None,
                last_seq: 0,
                segments: Vec::new(),
            });
        };
        let joined_at: Option<i64> =
            tx.query_row("SELECT joined_at FROM devices WHERE dev = ?1", [dev], |r| r.get(0))?;
        let run_config = load_run_config(&tx, dev)?;
        // One row per device; an undecodable one is an error (no older one
        // to fall back to): the run must not resume from guesses.
        let checkpoint = read_checkpoint(&tx, dev)?.map(|c| LoadedCheckpoint {
            written_at: c.written_at,
            last_record_seq: c.last_record_seq,
            data: c.data,
        });
        let loaded = Loaded {
            joined_at: joined_at.map(EpochMs),
            run_config,
            checkpoint,
            last_seq: last_seq(&tx, dev)?,
            segments: read_segments(&tx, dev)?,
        };
        tx.commit()?;
        Ok(loaded)
    }

    /// Records with `seq > after`, at most `limit`.
    pub fn records(&self, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
        match self.dev {
            Some(dev) => read_records(&self.conn, dev, after, limit),
            None => Ok(Vec::new()),
        }
    }

    pub fn segments(&self) -> Result<Vec<SegmentInfo>> {
        match self.dev {
            Some(dev) => read_segments(&self.conn, dev),
            None => Ok(Vec::new()),
        }
    }

    /// Commits records, run config and checkpoint in one transaction. On any
    /// error nothing is written and this handle is unchanged: retry the same
    /// commit later ([`DbError::is_busy`] for a lock timeout).
    pub fn commit(&mut self, c: &Commit<'_>) -> Result<CommitReport> {
        if c.records.is_empty() && c.checkpoint.is_none() && c.run_config.is_none() {
            return Ok(CommitReport { last_seq: self.last_seq, checkpoint_seq: None });
        }
        // Validate and serialise before taking the lock.
        let (records, new_last_seq) = plan_records(&self.device, self.last_seq, c.records)?;
        if c.run_config.is_some() && self.has_run_config {
            return Err(DbError::Invalid("the run configuration is written only once".into()));
        }
        let run_config = match c.run_config {
            Some(rc) => {
                for s in &rc.scripts {
                    if crate::storage::sha256_hex(s.source.as_bytes()) != s.sha256 {
                        return Err(DbError::Invalid(format!("script {}: sha256 does not match its source", s.name)));
                    }
                }
                Some(rc)
            }
            None => None,
        };
        let checkpoint = match c.checkpoint {
            Some(ck) if ck.run.last_flushed_seq > new_last_seq => {
                return Err(DbError::Invalid(format!(
                    "the checkpoint follows record {}, but the database has only up to {new_last_seq}",
                    ck.run.last_flushed_seq
                )));
            }
            Some(ck) => Some((encode_checkpoint(ck)?, ck.run.last_flushed_seq)),
            None => None,
        };
        let mut events = Vec::with_capacity(records.len());
        for r in &records {
            events.push(event_data(&r.body)?);
        }
        let joined_at = c.run_config.map(|rc| rc.first_start).unwrap_or(c.now);

        let mut new_vars: Vec<((String, VType), i64)> = Vec::new();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Device registration (the join list).
        let dev = match (self.dev, self.joined) {
            (Some(dev), true) => dev,
            _ => tx.query_row(
                "INSERT INTO devices (device_id, joined_at) VALUES (?1, ?2)
                 ON CONFLICT (device_id) DO UPDATE SET joined_at = coalesce(joined_at, excluded.joined_at)
                 RETURNING dev",
                params![self.device.as_str(), joined_at.0],
                |r| r.get(0),
            )?,
        };
        if let Some(rc) = &run_config {
            tx.execute("INSERT INTO run_config (dev, first_start) VALUES (?1, ?2)", params![dev, rc.first_start.0])?;
            let mut st = tx.prepare_cached(
                "INSERT INTO scripts (dev, name, origin, sha256, source) VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for s in &rc.scripts {
                st.execute(params![dev, s.name, s.origin, s.sha256, s.source])?;
            }
        }
        insert_records(&tx, dev, &records, &events, &self.vars, &mut new_vars)?;
        let mut checkpoint_seq = None;
        if let Some((blob, seq)) = &checkpoint {
            // One row per device, overwritten in place.
            tx.execute(
                "INSERT INTO checkpoints (dev, written_at, last_record_seq, data) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (dev) DO UPDATE SET written_at = excluded.written_at,
                   last_record_seq = excluded.last_record_seq, data = excluded.data",
                params![dev, c.now.0, *seq as i64, blob],
            )?;
            checkpoint_seq = Some(*seq);
        }
        tx.commit()?;
        // Committed: update the in-memory state.
        self.dev = Some(dev);
        self.joined = true;
        self.has_run_config |= run_config.is_some();
        self.last_seq = new_last_seq;
        self.vars.extend(new_vars);
        Ok(CommitReport { last_seq: new_last_seq, checkpoint_seq })
    }

    /// Size of the WAL file in bytes.
    pub fn wal_bytes(&self) -> u64 {
        wal_bytes(&self.path)
    }

    /// Checkpoints the WAL itself (`PASSIVE`), when the supervisor's tick is
    /// missing.
    pub fn checkpoint_wal(&self) -> Result<TickReport> {
        wal_checkpoint(&self.conn, "PASSIVE")
    }

    /// The connection, for tests and ad-hoc queries.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// The records a commit writes after the database's `last_seq`: duplicates
/// (at or below what is already accounted for, also within the batch)
/// dropped with a log line, every gap preceded by its `records_lost` marker
/// (unless the record is that marker), each record validated. Returns them
/// and the new `last_seq`.
fn plan_records<'r>(device: &DeviceId, last_seq: u64, records: &'r [Record]) -> Result<(Vec<Cow<'r, Record>>, u64)> {
    let mut out = Vec::with_capacity(records.len());
    let mut covered = last_seq;
    let mut dropped = 0usize;
    for r in records {
        if r.seq <= covered {
            dropped += 1;
            continue;
        }
        validate_record(r)?;
        if r.seq > covered + 1 {
            let gap = RecordsLost { from: covered + 1, to: r.seq - 1, reason: RecordsLostReason::Unknown };
            tracing::warn!("{device}: records {}..={} are missing; marking the gap", gap.from, gap.to);
            out.push(Cow::Owned(gap.marker(r)));
        }
        covered = RecordsLost::covered_by(r);
        out.push(Cow::Borrowed(r));
    }
    if dropped > 0 {
        tracing::warn!("{device}: dropped {dropped} records already in the database (duplicates; it has up to seq {last_seq})");
    }
    Ok((out, covered))
}

fn insert_records(
    tx: &Transaction<'_>,
    dev: i64,
    records: &[Cow<'_, Record>],
    events: &[(Option<&str>, Option<String>)],
    known: &HashMap<(String, VType), i64>,
    new_vars: &mut Vec<((String, VType), i64)>,
) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut ins = tx.prepare_cached(
        "INSERT INTO records (dev, seq, kind, t_wall, t_exp, t_tentative, segment, slot, source, event, data)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
    )?;
    let mut ins_val = tx.prepare_cached("INSERT INTO sample_values (dev, seq, var, value) VALUES (?1, ?2, ?3, ?4)")?;
    let mut seg_seen: BTreeSet<(u32, bool)> = BTreeSet::new();
    for (r, (event, data)) in records.iter().zip(events) {
        ins.execute(params![
            dev,
            r.seq as i64,
            kind_code(&r.body),
            r.t_wall.0,
            r.t_exp,
            r.t_tentative,
            r.segment as i64,
            r.slot.map(|s| s.to_string()),
            r.source,
            event,
            data,
        ])?;
        match &r.body {
            RecordBody::Sample { values } => {
                for (name, v) in values {
                    let var = var_id(tx, name, VType::of(v), known, new_vars)?;
                    ins_val.execute(params![dev, r.seq as i64, var, value_sql(v)])?;
                }
            }
            RecordBody::ClockConfirmed { gap_s, true_resume_wall } => {
                tx.execute(
                    "INSERT INTO segments (dev, segment, tentative, gap_s, true_resume_wall) VALUES (?1, ?2, 1, ?3, ?4)
                     ON CONFLICT (dev, segment) DO UPDATE SET tentative = 1, gap_s = excluded.gap_s,
                       true_resume_wall = excluded.true_resume_wall",
                    params![dev, r.segment as i64, gap_s, true_resume_wall.0],
                )?;
                continue;
            }
            RecordBody::ClockUnresolved {} => {
                tx.execute(
                    "INSERT INTO segments (dev, segment, tentative, unresolved) VALUES (?1, ?2, 1, 1)
                     ON CONFLICT (dev, segment) DO UPDATE SET tentative = 1, unresolved = 1",
                    params![dev, r.segment as i64],
                )?;
                continue;
            }
            RecordBody::Event { .. } => {}
        }
        if seg_seen.insert((r.segment, r.t_tentative)) {
            tx.execute(
                "INSERT INTO segments (dev, segment, tentative) VALUES (?1, ?2, ?3)
                 ON CONFLICT (dev, segment) DO UPDATE SET tentative = max(tentative, excluded.tentative)
                 WHERE excluded.tentative > tentative",
                params![dev, r.segment as i64, r.t_tentative],
            )?;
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
