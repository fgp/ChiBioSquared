//! The writers of the device rows: [`ExperimentDb`] (any number of devices,
//! one transaction for all of them: the datalogger's committer) and
//! [`ReactorDb`] (one device: the reactor process until it sends to the
//! datalogger). They write a device's registration, run configuration,
//! records (with sample values and segments) and checkpoint together, and
//! load them for a resume.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use chibio_api::data::{Record, RecordBody, RecordsLost, RecordsLostReason};
use chibio_api::ids::DeviceId;
use chibio_clock::EpochMs;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use super::convert::{event_data, kind_code, validate_record, value_sql};
use chibio_store_read::{
    CheckpointData, CommitReport, Loaded, LoadedCheckpoint, RunConfig, SegmentInfo, dev_of, encode_checkpoint,
    last_seq, load_run_config, read_checkpoint, read_records, read_segments,
};
use super::{DbError, Result, TickReport, VType, open_rw, wal_bytes, wal_checkpoint};

/// One atomic commit of a device. Everything is optional; an empty commit
/// does nothing.
#[derive(Clone, Copy, Debug)]
pub struct Commit<'a> {
    /// Wall time of the commit: `written_at` of the checkpoint, and
    /// `joined_at` of the device if it registers with this commit and there
    /// is no `run_config`.
    pub now: EpochMs,
    /// Only at the first start; refused if the device already has one.
    pub run_config: Option<&'a RunConfig>,
    /// New records in `seq` order, normally continuing after the database's
    /// `last_seq`. A record at or below what the database already has is a
    /// duplicate and dropped (with a log line); a record above the next
    /// expected `seq` opens a gap, which is marked with a `records_lost`
    /// event first (reason `unknown`) unless the record is itself the marker
    /// of that gap.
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

    fn is_empty(&self) -> bool {
        self.records.is_empty() && self.checkpoint.is_none() && self.run_config.is_none()
    }
}

/// What the writer knows of a device's rows.
#[derive(Clone, Copy, Debug, Default)]
struct DeviceRow {
    dev: Option<i64>,
    joined: bool,
    has_run_config: bool,
    last_seq: u64,
}

/// A commit of one device, validated and serialised before the
/// transaction.
struct Prepared<'c> {
    device: &'c DeviceId,
    now: EpochMs,
    joined_at: EpochMs,
    run_config: Option<&'c RunConfig>,
    records: Vec<Cow<'c, Record>>,
    events: Vec<(Option<&'c str>, Option<String>)>,
    checkpoint: Option<(Vec<u8>, u64)>,
    new_last_seq: u64,
}

/// A read-write connection for the device rows of any number of devices.
/// Single owner: one writer per device at a time (the datalogger, or the
/// reactor process before it sends to the datalogger) is the caller's rule,
/// not checked here.
pub struct ExperimentDb {
    conn: Connection,
    path: PathBuf,
    devices: HashMap<DeviceId, DeviceRow>,
    vars: HashMap<(String, VType), i64>,
}

impl ExperimentDb {
    /// Opens the experiment database. Never creates the file (the supervisor
    /// does) and refuses other schema versions.
    pub fn open(path: &Path) -> Result<ExperimentDb> {
        Ok(ExperimentDb { conn: open_rw(path)?, path: path.to_path_buf(), devices: HashMap::new(), vars: HashMap::new() })
    }

    /// Reads a device's counters (cheap; once per device and handle).
    fn row(&mut self, device: &DeviceId) -> Result<DeviceRow> {
        if let Some(r) = self.devices.get(device) {
            return Ok(*r);
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut row = DeviceRow { dev: dev_of(&tx, device)?, ..DeviceRow::default() };
        if let Some(dev) = row.dev {
            row.joined = tx.query_row("SELECT joined_at IS NOT NULL FROM devices WHERE dev = ?1", [dev], |r| r.get(0))?;
            row.has_run_config =
                tx.query_row("SELECT count(*) FROM run_config WHERE dev = ?1", [dev], |r| r.get::<_, i64>(0))? > 0;
            row.last_seq = last_seq(&tx, dev)?;
        }
        tx.commit()?;
        // A device that has not joined may still get its row from the
        // supervisor (a name): look again next time.
        if row.joined {
            self.devices.insert(device.clone(), row);
        }
        Ok(row)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The device has started in this experiment (has committed once).
    pub fn joined(&mut self, device: &DeviceId) -> Result<bool> {
        Ok(self.row(device)?.joined)
    }

    /// The highest `seq` the database accounts for (see [`Loaded::last_seq`]).
    pub fn last_seq(&mut self, device: &DeviceId) -> Result<u64> {
        Ok(self.row(device)?.last_seq)
    }

    /// [`last_seq`](Self::last_seq) of every device that has records, in one
    /// read snapshot.
    pub fn last_seqs(&self) -> Result<BTreeMap<DeviceId, u64>> {
        let tx = self.conn.unchecked_transaction()?;
        let devs: Vec<(String, i64)> = tx
            .prepare("SELECT device_id, dev FROM devices ORDER BY dev")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let mut out = BTreeMap::new();
        for (id, dev) in devs {
            let seq = last_seq(&tx, dev)?;
            if seq > 0 {
                let id = DeviceId::new(&id).map_err(|e| DbError::Invalid(format!("device id {id:?}: {e}")))?;
                out.insert(id, seq);
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// Loads the state of `device` for a resume, in one read snapshot. A
    /// checkpoint that does not decode is [`DbError::BadCheckpoint`] (do not
    /// resume).
    pub fn load(&self, device: &DeviceId) -> Result<Loaded> {
        let tx = self.conn.unchecked_transaction()?;
        let Some(dev) = dev_of(&tx, device)? else {
            return Ok(Loaded { joined_at: None, run_config: None, checkpoint: None, last_seq: 0, segments: Vec::new() });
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

    /// Records of `device` with `seq > after`, at most `limit`.
    pub fn records(&self, device: &DeviceId, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => read_records(&self.conn, dev, after, limit),
            None => Ok(Vec::new()),
        }
    }

    pub fn segments(&self, device: &DeviceId) -> Result<Vec<SegmentInfo>> {
        match dev_of(&self.conn, device)? {
            Some(dev) => read_segments(&self.conn, dev),
            None => Ok(Vec::new()),
        }
    }

    /// Validates and serialises one device's commit (no lock taken).
    fn prepare<'c>(&mut self, device: &'c DeviceId, c: &Commit<'c>) -> Result<Prepared<'c>> {
        let row = self.row(device)?;
        let (records, new_last_seq) = plan_records(device, row.last_seq, c.records)?;
        if c.run_config.is_some() && row.has_run_config {
            return Err(DbError::Invalid(format!("{device}: the run configuration is written only once")));
        }
        if let Some(rc) = c.run_config {
            // The reactor checked the files against these hashes; a
            // configuration naming another file or hash than the copy
            // recorded at creation is a bug or a mix-up of experiments.
            let mut st = self.conn.prepare_cached("SELECT sha256 FROM scripts WHERE path = ?1")?;
            for s in &rc.scripts {
                let recorded: Option<String> = st.query_row([&s.path], |r| r.get(0)).optional()?;
                if recorded.as_deref() != Some(s.sha256.as_str()) {
                    return Err(DbError::Invalid(format!(
                        "script {}: {} with SHA-256 {} is not in the experiment's copy of the library",
                        s.name, s.path, s.sha256
                    )));
                }
            }
        }
        let checkpoint = match c.checkpoint {
            Some(ck) if ck.run.last_flushed_seq > new_last_seq => {
                return Err(DbError::Invalid(format!(
                    "{device}: the checkpoint follows record {}, but the database has only up to {new_last_seq}",
                    ck.run.last_flushed_seq
                )));
            }
            Some(ck) => Some((encode_checkpoint(ck)?, ck.run.last_flushed_seq)),
            None => None,
        };
        let mut events = Vec::with_capacity(records.len());
        for r in &records {
            events.push(match r {
                Cow::Borrowed(r) => event_data(&r.body)?,
                // A marker made here: its event name is a constant.
                Cow::Owned(r) => {
                    let (_, data) = event_data(&r.body)?;
                    (Some(chibio_api::data::events::RECORDS_LOST), data)
                }
            });
        }
        Ok(Prepared {
            device,
            now: c.now,
            joined_at: c.run_config.map(|rc| rc.first_start).unwrap_or(c.now),
            run_config: c.run_config,
            records,
            events,
            checkpoint,
            new_last_seq,
        })
    }

    /// Commits the records, run configurations and checkpoints of several
    /// devices in one transaction (at most one entry per device). On any
    /// error nothing is written and this handle is unchanged: retry the same
    /// commits later ([`DbError::is_busy`] for a lock timeout). Returns one
    /// report per entry.
    pub fn commit_all(&mut self, commits: &[(&DeviceId, Commit<'_>)]) -> Result<Vec<CommitReport>> {
        // Validate and serialise before taking the lock.
        let mut prepared = Vec::with_capacity(commits.len());
        for (device, c) in commits {
            if prepared.iter().any(|p: &Prepared<'_>| p.device == *device) {
                return Err(DbError::Invalid(format!("{device}: two commits in one transaction")));
            }
            if !c.is_empty() {
                prepared.push(self.prepare(device, c)?);
            }
        }
        if prepared.is_empty() {
            return commits.iter().map(|(d, _)| Ok(CommitReport { last_seq: self.last_seq(d)?, checkpoint_seq: None })).collect();
        }
        let mut new_vars: Vec<((String, VType), i64)> = Vec::new();
        let mut written: Vec<(i64, Option<u64>)> = Vec::with_capacity(prepared.len());
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for p in &prepared {
            let row = self.devices.get(p.device).copied().unwrap_or_default();
            // Device registration (the join list).
            let dev = match (row.dev, row.joined) {
                (Some(dev), true) => dev,
                _ => tx.query_row(
                    "INSERT INTO devices (device_id, joined_at) VALUES (?1, ?2)
                     ON CONFLICT (device_id) DO UPDATE SET joined_at = coalesce(joined_at, excluded.joined_at)
                     RETURNING dev",
                    params![p.device.as_str(), p.joined_at.0],
                    |r| r.get(0),
                )?,
            };
            if let Some(rc) = p.run_config {
                tx.execute("INSERT INTO run_config (dev, first_start) VALUES (?1, ?2)", params![dev, rc.first_start.0])?;
                let mut st = tx.prepare_cached(
                    "INSERT INTO run_scripts (dev, name, path) VALUES (?1, ?2, ?3)",
                )?;
                for s in &rc.scripts {
                    st.execute(params![dev, s.name, s.path])?;
                }
            }
            insert_records(&tx, dev, &p.records, &p.events, &self.vars, &mut new_vars)?;
            let mut checkpoint_seq = None;
            if let Some((blob, seq)) = &p.checkpoint {
                // One row per device, overwritten in place.
                tx.execute(
                    "INSERT INTO checkpoints (dev, written_at, last_record_seq, data) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (dev) DO UPDATE SET written_at = excluded.written_at,
                       last_record_seq = excluded.last_record_seq, data = excluded.data",
                    params![dev, p.now.0, *seq as i64, blob],
                )?;
                checkpoint_seq = Some(*seq);
            }
            written.push((dev, checkpoint_seq));
        }
        tx.commit()?;
        // Committed: update the in-memory state.
        for (p, (dev, _)) in prepared.iter().zip(&written) {
            let row = self.devices.entry(p.device.clone()).or_default();
            row.dev = Some(*dev);
            row.joined = true;
            row.has_run_config |= p.run_config.is_some();
            row.last_seq = p.new_last_seq;
        }
        self.vars.extend(new_vars);
        commits
            .iter()
            .map(|(d, _)| {
                let checkpoint_seq =
                    prepared.iter().zip(&written).find(|(p, _)| p.device == *d).and_then(|(_, (_, ck))| *ck);
                Ok(CommitReport { last_seq: self.last_seq(d)?, checkpoint_seq })
            })
            .collect()
    }

    /// Size of the WAL file in bytes.
    pub fn wal_bytes(&self) -> u64 {
        wal_bytes(&self.path)
    }

    /// `wal_checkpoint(PASSIVE)`: makes the commits durable (docs/design.md,
    /// "Writes and durability").
    pub fn checkpoint_wal(&self) -> Result<TickReport> {
        wal_checkpoint(&self.conn, "PASSIVE")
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

/// The reactor process's handle: [`ExperimentDb`] for one device. Single
/// owner (the coordinator's writer); a second process for the same device
/// is prevented by the reactor pid lock, not here.
pub struct ReactorDb {
    db: ExperimentDb,
    device: DeviceId,
}

impl ReactorDb {
    /// Opens the experiment database for `device`. Never creates the file
    /// (the supervisor does) and refuses other schema versions.
    pub fn open(path: &Path, device: &DeviceId) -> Result<ReactorDb> {
        let mut db = ExperimentDb::open(path)?;
        db.row(device)?;
        Ok(ReactorDb { db, device: device.clone() })
    }

    pub fn path(&self) -> &Path {
        self.db.path()
    }

    pub fn device_id(&self) -> &DeviceId {
        &self.device
    }

    /// The device has started in this experiment (has committed once).
    pub fn joined(&self) -> bool {
        self.db.devices.get(&self.device).is_some_and(|r| r.joined)
    }

    /// The highest `seq` the database accounts for (see [`Loaded::last_seq`]).
    pub fn last_seq(&self) -> u64 {
        self.db.devices.get(&self.device).map_or(0, |r| r.last_seq)
    }

    pub fn next_seq(&self) -> u64 {
        self.last_seq() + 1
    }

    /// See [`ExperimentDb::load`].
    pub fn load(&self) -> Result<Loaded> {
        self.db.load(&self.device)
    }

    /// Records with `seq > after`, at most `limit`.
    pub fn records(&self, after: u64, limit: Option<usize>) -> Result<Vec<Record>> {
        self.db.records(&self.device, after, limit)
    }

    pub fn segments(&self) -> Result<Vec<SegmentInfo>> {
        self.db.segments(&self.device)
    }

    /// Commits records, run config and checkpoint in one transaction. On any
    /// error nothing is written and this handle is unchanged: retry the same
    /// commit later ([`DbError::is_busy`] for a lock timeout).
    pub fn commit(&mut self, c: &Commit<'_>) -> Result<CommitReport> {
        let device = self.device.clone();
        let mut reports = self.db.commit_all(&[(&device, *c)])?;
        Ok(reports.pop().expect("one report per commit"))
    }

    /// Size of the WAL file in bytes.
    pub fn wal_bytes(&self) -> u64 {
        self.db.wal_bytes()
    }

    /// Checkpoints the WAL itself (`PASSIVE`), when the supervisor's tick is
    /// missing.
    pub fn checkpoint_wal(&self) -> Result<TickReport> {
        self.db.checkpoint_wal()
    }

    /// The connection, for tests and ad-hoc queries.
    pub fn connection(&self) -> &Connection {
        self.db.connection()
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
