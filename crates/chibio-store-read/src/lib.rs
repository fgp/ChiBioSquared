//! Read-only access to experiment databases (`experiment.sqlite`,
//! docs/design.md, "Experiments and data").
//!
//! The read code that the CSV export and the reactor's record queries use,
//! in a crate of its own, so that it can be used without linking the control
//! runtime (docs/design.md, "Readers"). The write side
//! (`SupervisorDb`, `ReactorDb`, the schema) is in `chibio-datalogger`'s
//! `db` module. The datalogger's protocol types are here ([`datalogger`]), so
//! that its clients need not link it.
//!
//! | Item | Content |
//! |---|---|
//! | [`DbReader`] | a read-only connection: experiment row, devices, records (filtered, forward or backward), segments, run configuration |
//! | [`corrections`] | [`ClockCorrections`]: applying `clock_confirmed` / `clock_unresolved` |
//! | [`checkpoint`] | the stored controller checkpoint (compressed JSON, one row per device): [`read_checkpoint`] |
//! | [`history`] | [`history_range`]: downsampled min/max/mean per bucket over a `t_exp` range; [`history_with`]: the same plus records held in memory |
//! | [`datalogger`] | the datalogger's protocol types: [`AppendBatch`], [`StreamItem`], [`Loaded`], ... |
//!
//! # Reader rules (docs/design.md, "Readers")
//! A reader must never hold up the writers or let the WAL grow: every query
//! is materialised before the next starts (no transaction stays open between
//! statements, nothing is streamed from a cursor), long queries run in bounded
//! chunks, each statement has a time limit ([`history::ReadLimits`]), and the
//! `user_version` is checked at open (any other version is refused:
//! [`DbError::UnsupportedVersion`]). The `-shm` file of a WAL database
//! must be writable: the reader needs write access to the experiment folder.

pub mod checkpoint;
pub mod corrections;
mod convert;
pub mod datalogger;
pub mod history;
mod read;
pub mod scripts;

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};

pub use convert::{
    KIND_CLOCK_CONFIRMED, KIND_CLOCK_UNRESOLVED, KIND_EVENT, KIND_SAMPLE, RECORD_COLUMNS, RecordRow, VType, kind_of_name,
    value_from,
};
pub use checkpoint::{CheckpointData, StoredCheckpoint, decode_checkpoint, encode_checkpoint, read_checkpoint};
pub use corrections::{ClockCorrections, CorrectedTime, TimeState};
pub use datalogger::{
    AppendBatch, CommitReport, DataloggerHealth, DeviceHealth, DeviceStart, ForcedCommit, ListenRequest, Loaded,
    LoadedCheckpoint, ScriptStateMap, StatePublish, StreamItem, SystemPublish,
};
pub use scripts::{ScriptText, experiment_script_texts, hash_mismatch_header, script_text};
pub use history::{
    Buckets, HistoryRange, RangePoint, RangeSeries, ReadLimits, history_buckets, history_buckets_with, history_range, history_range_with,
    history_with, last_sample_t_exp,
};
pub use read::{
    DbReader, DeviceInfo, ExperimentMeta, RunConfig, ScriptFile, ScriptRow, SegmentInfo, dev_of, last_seq, load_run_config,
    query_records, read_devices, read_experiment, read_records, read_script, experiment_scripts, experiment_script_hashes, read_segments, scripts_dir,
};

/// `PRAGMA application_id` of an experiment database: `'CHIB'`.
pub const APPLICATION_ID: i32 = 0x4348_4942;

/// The schema version (`PRAGMA user_version`) this build writes and reads; any
/// other version is refused.
pub const SCHEMA_VERSION: i32 = 4;

/// How long a connection waits for a lock before the call fails with a busy
/// error (writers retry at the next flush, readers report it).
pub const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Errors of the database layer.
#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("{what}: {source}")]
    Json { what: String, source: serde_json::Error },
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{}: not an experiment database (application_id {found:#x})", path.display())]
    NotExperimentDb { path: PathBuf, found: i32 },
    #[error("{}: schema version {found} is not supported by this build (this build uses {})", path.display(), SCHEMA_VERSION)]
    UnsupportedVersion { path: PathBuf, found: i32 },
    #[error("{}: integrity check failed: {detail}", path.display())]
    Corrupt { path: PathBuf, detail: String },
    #[error("already exists: {}", .0.display())]
    AlreadyExists(PathBuf),
    #[error("not found: {}", .0.display())]
    NotFound(PathBuf),
    /// Bad argument or inconsistent content.
    #[error("{0}")]
    Invalid(String),
    /// The stored checkpoint does not decode; the run must not resume.
    #[error("the stored checkpoint is not valid: {0}")]
    BadCheckpoint(String),
    /// A statement exceeded its time limit and was interrupted
    /// ([`history::ReadLimits::statement_timeout`]).
    #[error("query timed out after {0:?}")]
    Timeout(Duration),
}

impl DbError {
    /// The write lock could not be taken within [`BUSY_TIMEOUT`] (or the
    /// database was locked): retry later.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            DbError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        )
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

pub fn json_err(what: impl Into<String>) -> impl FnOnce(serde_json::Error) -> DbError {
    let what = what.into();
    move |source| DbError::Json { what, source }
}

/// Opens an existing database read-only. Checks `application_id` and that
/// the version is [`SCHEMA_VERSION`].
pub fn open_ro(path: &Path) -> Result<Connection> {
    if !path.exists() {
        return Err(DbError::NotFound(path.to_path_buf()));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_URI,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    check_header(&conn, path)?;
    Ok(conn)
}

/// Checks `application_id` and `user_version` (equal to [`SCHEMA_VERSION`])
/// of an open connection.
pub fn check_header(conn: &Connection, path: &Path) -> Result<()> {
    let app: i32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    if app != APPLICATION_ID {
        return Err(DbError::NotExperimentDb { path: path.to_path_buf(), found: app });
    }
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        return Err(DbError::UnsupportedVersion { path: path.to_path_buf(), found: version });
    }
    Ok(())
}

/// Size of the WAL file (0 if absent).
pub fn wal_bytes(path: &Path) -> u64 {
    let mut p = path.as_os_str().to_owned();
    p.push("-wal");
    std::fs::metadata(PathBuf::from(p)).map(|m| m.len()).unwrap_or(0)
}

/// Lowercase hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest;
    hex::encode(sha2::Sha256::digest(bytes))
}
