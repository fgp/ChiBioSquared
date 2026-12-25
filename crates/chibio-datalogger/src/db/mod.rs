//! The write side of the experiment database (docs/design.md, "The
//! experiment database"), without the control runtime: the datalogger and
//! the supervisor use it.
//!
//! One shared database `experiments/<folder>/experiment.sqlite` per
//! experiment ([`db_path`]):
//!
//! | Handle | Process | Writes |
//! |---|---|---|
//! | [`ManagerDb`] | the manager | creates the file; the `experiment` row (with the experiment's id), `members`, the ending mark, the end, `devices.name` |
//! | [`ExperimentDb`] | the datalogger | the device rows of every device in one transaction: device registration, `state`, `state_commits`, events, history rows; the `time_base` rows (a boot's row when it opens the experiment in a boot without one, the first included) and the `real` of the current boot's row (anchoring) |
//! | [`DbReader`] | anyone | nothing (read-only connection, `chibio-store-read`) |
//!
//! # Durability
//! Every read-write connection uses `journal_mode=WAL`, `synchronous=NORMAL`
//! and `wal_autocheckpoint=0`: a commit appends to the WAL without an fsync.
//! It is atomic and survives the crash of any process, but not a power loss.
//! `PRAGMA wal_checkpoint(PASSIVE)` fsyncs the WAL, copies the committed
//! pages into the database file and fsyncs it: the WAL checkpoints are the
//! datalogger's (design.md 6.10); the manager runs one after its own rare
//! writes that must be durable (the ending mark, the end). The WAL file's size is no signal
//! for that: it never shrinks after a reset (only TRUNCATE shrinks it).
//!
//! # Transactions
//! A writer prepares everything (JSON, validation) before `BEGIN IMMEDIATE`,
//! so the write lock is held for the inserts only (milliseconds). Other
//! writers wait up to [`BUSY_TIMEOUT`]. A failed commit is rolled back and
//! leaves the handle's in-memory state as before; the caller decides what
//! to do (the datalogger never tries it again: docs/design.md 7.3).

pub mod schema;

mod convert;
mod manager;
#[cfg(test)]
pub(crate) mod tests;
mod writer;

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

// The read side lives in `chibio-store-read` (docs/design.md, "Readers").
pub use chibio_store_read::{
    BUSY_TIMEOUT, DbError, DbReader, DeviceInfo, ExperimentMeta, Member, Result, ScriptFile, TimeBase,
    TimeBaseRow, VType, json_err,
};
pub use writer::{DeviceWrite, ExperimentDb, Row, RowBody, RowTimes, StateCommit};
pub use manager::{ManagerDb, TRUNCATE_ATTEMPTS, TRUNCATE_PAUSE, TickReport, script_columns};
use chibio_store_read::{check_header, wal_bytes};

/// File name of the experiment database inside the experiment folder.
pub const DB_FILE: &str = "experiment.sqlite";

/// Live WAL size ([`TickReport::wal_live_bytes`]) above which the
/// datalogger's periodic WAL checkpoint raises an alert (logged): something
/// (a reader that never ended its transaction) keeps the WAL from being
/// reset, and it grows until the disk is full.
pub const WAL_ALERT_BYTES: u64 = 64 << 20;

/// `experiments/<folder>/experiment.sqlite`.
pub fn db_path(experiment_dir: &Path) -> PathBuf {
    experiment_dir.join(DB_FILE)
}

/// Opens an existing database read-write (never creates it) and sets the
/// connection pragmas. Checks `application_id` and that the version is
/// [`schema::SCHEMA_VERSION`].
pub fn open_rw(path: &Path) -> Result<Connection> {
    if !path.exists() {
        return Err(DbError::NotFound(path.to_path_buf()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    check_header(&conn, path)?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(DbError::Invalid(format!("{}: cannot switch to WAL (journal_mode {mode})", path.display())));
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "wal_autocheckpoint", 0)?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(conn)
}

/// `PRAGMA wal_checkpoint(<mode>)`.
pub fn wal_checkpoint(conn: &Connection, mode: &str) -> Result<TickReport> {
    let (busy, log, ckpt): (i64, i64, i64) =
        conn.query_row(&format!("PRAGMA wal_checkpoint({mode})"), [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
    Ok(TickReport { busy: busy != 0, wal_frames: log, checkpointed: ckpt })
}
