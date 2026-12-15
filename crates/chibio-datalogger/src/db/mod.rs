//! The write side of the experiment database (docs/design.md, "The
//! experiment database"), without the control runtime: the datalogger, the
//! reactor (until it sends to the datalogger) and the supervisor use it.
//!
//! One shared database `experiments/<folder>/experiment.sqlite` per
//! experiment ([`db_path`]):
//!
//! | Handle | Process | Writes |
//! |---|---|---|
//! | [`SupervisorDb`] | supervisor | creates the file; the `experiment` row, `devices.name`; the durability tick |
//! | [`ExperimentDb`] | the datalogger | the device rows of every device in one transaction: device registration, run config, scripts, records, segments, checkpoints |
//! | [`ReactorDb`] | one reactor process per device (until WP5) | the same rows of its own device |
//! | [`DbReader`] | anyone | nothing (read-only connection, `chibio-store-read`) |
//!
//! # Durability
//! Every read-write connection uses `journal_mode=WAL`, `synchronous=NORMAL`
//! and `wal_autocheckpoint=0`: a commit appends to the WAL without an fsync.
//! It is atomic and survives the crash of any process, but not a power loss.
//! [`SupervisorDb::tick`] (every `wal_checkpoint_interval`, 15 min) runs
//! `PRAGMA wal_checkpoint(PASSIVE)`, which fsyncs the WAL, copies the
//! committed pages into the database file and fsyncs it: the experiment's one
//! durability sync. A reactor calls [`ReactorDb::checkpoint_wal`] itself after
//! its forced commits and every `wal_checkpoint_interval`,
//! in case the supervisor's tick is missing. The WAL file's size is no signal
//! for that: it never shrinks after a reset (only TRUNCATE shrinks it).
//!
//! # Transactions
//! A writer prepares everything (JSON, validation) before `BEGIN IMMEDIATE`,
//! so the write lock is held for the inserts only (milliseconds). Other
//! writers wait up to [`BUSY_TIMEOUT`]. A failed commit is rolled back and
//! leaves the handle's in-memory state as before: the caller keeps its
//! buffer and retries the same [`Commit`] later.

pub mod schema;

mod convert;
mod reactor;
mod supervisor;
#[cfg(test)]
mod crash_tests;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod read_tests;
#[cfg(test)]
mod history_tests;
#[cfg(test)]
mod checkpoint_tests;

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

pub use convert::{sanitize_record, validate_record};
// The read side lives in `chibio-store-read` (docs/design.md, "Readers").
pub use chibio_store_read::{
    BUSY_TIMEOUT, DbError, DbReader, DeviceInfo, ExperimentMeta, Result, RunConfig, ScriptFile, ScriptRow, SegmentInfo, VType,
    json_err,
};
pub use chibio_store_read::{CheckpointData, StoredCheckpoint, decode_checkpoint, encode_checkpoint};
pub use chibio_store_read::{CommitReport, Loaded, LoadedCheckpoint};
pub use reactor::{Commit, ExperimentDb, ReactorDb};
pub use supervisor::{SupervisorDb, TRUNCATE_ATTEMPTS, TRUNCATE_PAUSE, TickReport};
use chibio_store_read::{check_header, wal_bytes};

/// File name of the experiment database inside the experiment folder.
pub const DB_FILE: &str = "experiment.sqlite";

/// Live WAL size ([`TickReport::wal_live_bytes`]) above which the supervisor's
/// durability tick raises an alert: something (a reader that never ended its
/// transaction) keeps the WAL from being reset.
pub const WAL_ALERT_BYTES: u64 = 64 << 20;

/// WAL size above which the crash test checkpoints the WAL itself (the
/// coordinator uses a time interval instead).
pub const WAL_LIMIT_BYTES: u64 = 4 << 20;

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
