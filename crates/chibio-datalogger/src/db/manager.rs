//! The manager's handle (design.md 7.12, 7.11): creation and integrity check,
//! experiment metadata, members (with their scripts and joins), the ending
//! mark and the end, readable names.

use std::path::{Path, PathBuf};

use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_clock::EpochMs;
use rusqlite::{Connection, params};

use chibio_store_read::{
    Member, TimeBaseRow, insert_time_base, max_stored_exp, read_devices, read_experiment, read_members, read_time_base,
};

use super::{DbError, DeviceInfo, ExperimentMeta, Result, ScriptFile, json_err, open_rw, schema, wal_bytes, wal_checkpoint};

/// Attempts of the truncating checkpoint at the end of an experiment and at
/// shutdown before it settles for a passive one.
pub const TRUNCATE_ATTEMPTS: u32 = 3;
/// Pause between those attempts.
pub const TRUNCATE_PAUSE: std::time::Duration = std::time::Duration::from_millis(500);

/// Result of a WAL checkpoint (`PRAGMA wal_checkpoint`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TickReport {
    /// A blocking checkpoint mode could not complete (never for PASSIVE).
    pub busy: bool,
    /// Frames in the WAL.
    pub wal_frames: i64,
    /// Frames copied into the database (< `wal_frames` if a reader still
    /// needs older pages; the rest goes at the next tick).
    pub checkpointed: i64,
}

impl TickReport {
    /// Approximate size of the part of the WAL in use (frames x frame size,
    /// at the page size of new databases). The WAL *file* never shrinks
    /// after a reset, so this is the signal for a reader that holds it up.
    pub fn wal_live_bytes(&self) -> u64 {
        self.wal_frames.max(0) as u64 * (u64::from(super::schema::PAGE_SIZE) + 24)
    }
}

fn clock_str(c: ClockTrust) -> Result<String> {
    match serde_json::to_value(c).map_err(json_err("created_clock"))? {
        serde_json::Value::String(s) => Ok(s),
        v => Err(DbError::Invalid(format!("created_clock serialises as {v}"))),
    }
}

fn insert_member(conn: &Connection, m: &Member) -> Result<()> {
    let scripts = serde_json::to_string(&m.scripts).map_err(json_err("members.scripts"))?;
    match conn.execute(
        "INSERT INTO members (device_id, scripts, added_at, joined_at) VALUES (?1, ?2, ?3, ?4)",
        params![m.device.as_str(), scripts, m.added_at.0, m.joined_at.map(|t| t.0)],
    ) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(e, _)) if e.code == rusqlite::ErrorCode::ConstraintViolation => {
            Err(DbError::Invalid(format!("{} is a member already", m.device)))
        }
        Err(e) => Err(e.into()),
    }
}

fn fsync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|f| f.sync_all())
        .map_err(|source| DbError::Io { path: dir.to_path_buf(), source })
}

/// The manager's read-write connection (short single-row transactions).
pub struct ManagerDb {
    conn: Connection,
    path: PathBuf,
}

impl ManagerDb {
    /// Creates the database with the current schema, the experiment row and
    /// the experiment's copy of the script library (`scripts`: the files the
    /// caller has already copied and synced into `<experiment>/scripts/`).
    /// Atomic: built as `<path>.tmp` (rollback journal, `synchronous=FULL`),
    /// renamed into place, then switched to WAL. Fails if `path` exists; the
    /// parent directory must exist. `start` is the first `time_base` row
    /// (segment 0, `exp` 0, the creation in boot time and real time).
    pub fn create(
        path: &Path,
        meta: &ExperimentMeta,
        start: &TimeBaseRow,
        scripts: &[ScriptFile],
        members: &[Member],
    ) -> Result<ManagerDb> {
        if start.segment != 0 || start.exp != 0.0 || start.real.is_none() {
            return Err(DbError::Invalid(format!("the first time base row must be segment 0 at 0 s with a real time: {start:?}")));
        }
        if path.exists() {
            return Err(DbError::AlreadyExists(path.to_path_buf()));
        }
        let mut tmp = path.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        for suffix in ["", "-journal"] {
            let mut p = tmp.as_os_str().to_owned();
            p.push(suffix);
            let _ = std::fs::remove_file(PathBuf::from(p));
        }
        {
            let mut conn = Connection::open(&tmp)?;
            conn.pragma_update(None, "page_size", schema::PAGE_SIZE)?;
            conn.pragma_update(None, "synchronous", "FULL")?;
            let tx = conn.transaction()?;
            tx.execute_batch(schema::SCHEMA)?;
            tx.execute(
                "INSERT INTO experiment (id, folder, name, created, created_clock, ended) VALUES (1, ?1, ?2, ?3, ?4, ?5)",
                params![meta.folder, meta.name, meta.created.0, clock_str(meta.created_clock)?, meta.ended.map(|e| e.0)],
            )?;
            insert_time_base(&tx, start)?;
            {
                let mut st = tx.prepare("INSERT INTO scripts (path, sha256, info, error) VALUES (?1, ?2, ?3, ?4)")?;
                for s in scripts {
                    let (info, error) = match &s.info {
                        Ok(i) => (Some(serde_json::to_string(i).map_err(json_err("scripts.info"))?), None),
                        Err(e) => (None, Some(e.as_str())),
                    };
                    st.execute(params![s.path, s.sha256, info, error])?;
                }
            }
            for m in members {
                insert_member(&tx, m)?;
            }
            if let Some(c) = &meta.default_config {
                let json = serde_json::to_string(c).map_err(json_err("default_config"))?;
                tx.execute("UPDATE experiment SET default_config = ?1 WHERE id = 1", [json])?;
            }
            tx.pragma_update(None, "application_id", schema::APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", schema::SCHEMA_VERSION)?;
            tx.commit()?;
            conn.close().map_err(|(_, e)| e)?;
        }
        std::fs::rename(&tmp, path).map_err(|source| DbError::Io { path: path.to_path_buf(), source })?;
        if let Some(dir) = path.parent() {
            fsync_dir(dir)?;
        }
        ManagerDb::open(path)
    }

    /// Opens an existing database and runs `PRAGMA quick_check` (a failure
    /// means no reactor may resume from it; the file is left as it is).
    pub fn open(path: &Path) -> Result<ManagerDb> {
        let conn = open_rw(path)?;
        let problems: Vec<String> = {
            let mut st = conn.prepare("PRAGMA quick_check")?;
            st.query_map([], |r| r.get(0))?.collect::<std::result::Result<_, _>>()?
        };
        if problems != ["ok"] {
            return Err(DbError::Corrupt { path: path.to_path_buf(), detail: problems.join("; ") });
        }
        Ok(ManagerDb { conn, path: path.to_path_buf() })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn experiment(&self) -> Result<ExperimentMeta> {
        read_experiment(&self.conn)
    }

    /// Sets the experiment's free-text notes (replacing them). Allowed
    /// after the experiment ended.
    pub fn set_notes(&self, notes: &str) -> Result<()> {
        self.conn.execute("UPDATE experiment SET notes = ?1 WHERE id = 1", [notes])?;
        Ok(())
    }

    /// Devices, joined ones first in join order, then named-only ones.
    pub fn devices(&self) -> Result<Vec<DeviceInfo>> {
        read_devices(&self.conn)
    }

    /// Sets or clears a readable name. A device that has not joined gets a
    /// row with `joined_at` NULL.
    pub fn set_name(&self, device: &DeviceId, name: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO devices (device_id, name, joined_at) VALUES (?1, ?2, NULL)
             ON CONFLICT (device_id) DO UPDATE SET name = excluded.name",
            params![device.as_str(), name],
        )?;
        Ok(())
    }

    /// The members, in the order added.
    pub fn members(&self) -> Result<Vec<Member>> {
        read_members(&self.conn)
    }

    /// Adds a member; `AlreadyExists`-like `Invalid` if the device is one
    /// already (no leave, no second row).
    pub fn add_member(&self, m: &Member) -> Result<()> {
        insert_member(&self.conn, m)
    }

    /// Replaces the scripts of member `device` (its run configuration:
    /// `add_script`, docs/datasink.md 2). `Invalid` for a device that is
    /// no member.
    pub fn set_member_scripts(&self, device: &DeviceId, scripts: &[chibio_api::control::ScriptRow]) -> Result<()> {
        let json = serde_json::to_string(scripts).map_err(json_err("members.scripts"))?;
        let n = self.conn.execute("UPDATE members SET scripts = ?2 WHERE device_id = ?1", params![device.as_str(), json])?;
        if n == 0 {
            return Err(DbError::Invalid(format!("{device} is not a member")));
        }
        Ok(())
    }

    /// Records that the first start of member `device` joined
    /// (docs/datasink.md 5.3: after `run` and the datalogger's `flush`
    /// with sync), durably; an earlier time is kept. `Invalid` for a
    /// device that is no member.
    pub fn set_joined(&self, device: &DeviceId, at: EpochMs) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE members SET joined_at = coalesce(joined_at, ?2) WHERE device_id = ?1",
            params![device.as_str(), at.0],
        )?;
        if n == 0 {
            return Err(DbError::Invalid(format!("{device} is not a member")));
        }
        self.tick()?;
        Ok(())
    }

    /// Writes the "ending" mark (idempotent: an earlier mark is kept) and
    /// makes it durable at once.
    pub fn set_ending(&self, at: EpochMs) -> Result<ExperimentMeta> {
        self.conn.execute("UPDATE experiment SET ending = coalesce(ending, ?1) WHERE id = 1", [at.0])?;
        self.tick()?;
        self.experiment()
    }

    /// Marks the experiment ended (idempotent: an earlier end time is kept)
    /// and makes it durable at once.
    pub fn end(&self, at: EpochMs) -> Result<ExperimentMeta> {
        self.conn.execute("UPDATE experiment SET ended = coalesce(ended, ?1) WHERE id = 1", [at.0])?;
        self.tick()?;
        self.experiment()
    }

    /// The durability tick: `PRAGMA wal_checkpoint(PASSIVE)` — fsync of the
    /// WAL, copy into the database, fsync of the database. Never waits for
    /// writers or readers.
    pub fn tick(&self) -> Result<TickReport> {
        wal_checkpoint(&self.conn, "PASSIVE")
    }

    /// At the end of an experiment and at a clean shutdown: checkpoint and
    /// truncate the WAL to zero bytes. A busy result (a writer or a reader is
    /// still in the way; each attempt waits up to the busy timeout) is
    /// tolerated and retried [`TRUNCATE_ATTEMPTS`] times; if it stays busy the
    /// result is that of a PASSIVE checkpoint (everything committed is
    /// durable, the WAL is just not emptied) with `busy` set, and the next
    /// writer or tick can still reset it.
    pub fn shutdown_tick(&self) -> Result<TickReport> {
        self.truncate_wal(TRUNCATE_ATTEMPTS, TRUNCATE_PAUSE)
    }

    /// [`shutdown_tick`](Self::shutdown_tick) with explicit retry settings.
    pub fn truncate_wal(&self, attempts: u32, pause: std::time::Duration) -> Result<TickReport> {
        let attempts = attempts.max(1);
        for i in 0..attempts {
            match wal_checkpoint(&self.conn, "TRUNCATE") {
                Ok(r) if !r.busy => return Ok(r),
                Ok(_) => {}
                Err(e) if e.is_busy() => {}
                Err(e) => return Err(e),
            }
            if i + 1 < attempts {
                std::thread::sleep(pause);
            }
        }
        tracing::warn!("{}: the WAL could not be truncated ({attempts} attempts): a reader or writer is still active", self.path.display());
        let mut r = self.tick()?;
        r.busy = true;
        Ok(r)
    }

    pub fn wal_bytes(&self) -> u64 {
        wal_bytes(&self.path)
    }

    /// The `time_base` row of boot `boot_id`, written first if the
    /// experiment has none for it (the first resume of a boot; docs/design.md,
    /// "Experiment time and the time base"): the next segment, at the
    /// highest experiment time stored so far (records and stored states of
    /// every device; at least the last row's), `boot` 0 (the boot's
    /// instant: the device is taken to have rebooted right after its last
    /// stored time), `real` unknown. One transaction. Returns the row and
    /// whether it is new.
    pub fn boot_row(&self, boot_id: &str) -> Result<(TimeBaseRow, bool)> {
        let tx = rusqlite::Transaction::new_unchecked(&self.conn, rusqlite::TransactionBehavior::Immediate)?;
        let tb = read_time_base(&tx)?;
        if let Some(r) = tb.of_boot(boot_id) {
            let r = r.clone();
            tx.commit()?;
            return Ok((r, false));
        }
        let last = tb.last().ok_or_else(|| DbError::Invalid("the experiment has no time base".into()))?;
        let exp = max_stored_exp(&tx)?.map_or(last.exp, |m| m.max(last.exp));
        let row = TimeBaseRow { segment: last.segment + 1, exp, boot: 0.0, real: None, boot_id: boot_id.to_string() };
        insert_time_base(&tx, &row)?;
        tx.commit()?;
        Ok((row, true))
    }

    /// The experiment's `time_base` table.
    pub fn time_base(&self) -> Result<chibio_store_read::TimeBase> {
        read_time_base(&self.conn)
    }

    /// The connection, for ad-hoc queries (export, tests).
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}
