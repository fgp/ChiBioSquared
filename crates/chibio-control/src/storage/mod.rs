//! Persistent storage layer (docs/design.md, "Experiments and data").
//!
//! A pure library: no scripts, no runtime, no threads. The coordinator
//! decides *what* is stored and *when*; this module knows *how*.
//!
//! | Module | Content |
//! |---|---|
//! | [`db`] | the experiment database `experiment.sqlite`: `ManagerDb`, `ReactorDb` (records + checkpoint in one transaction), `DbReader` |
//! | [`experiment`] | `ExperimentStore`: experiment folders and metadata (in the database), the current-experiment pointer (JSON), the durability tick |
//! | [`io`] | `Io`: atomic file writes (the pointer, CSV exports), with crash injection for tests |
//! | [`layout`] | `Layout`: paths under the data root |
//! | [`corrections`] | `ClockCorrections`: applying `clock_confirmed` / `clock_unresolved` |
//! | [`export`] | CSV export |
//! | [`state`] | the saved state of a device in an experiment |
//!

pub mod db;
pub mod experiment;
pub mod export;
pub mod io;
pub mod layout;
pub mod state;
#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

// The clock corrections are applied by the readers (`chibio-store-read`).
pub use chibio_store_read::corrections;
pub use chibio_store_read::{ClockCorrections, CorrectedTime, TimeState};
pub use db::DbError;
pub use experiment::{CurrentExperiment, ExperimentStore, Listed, NewExperiment};
pub use export::export_csv;
pub use io::Io;
pub use layout::Layout;

/// Default data root in production.
pub const DEFAULT_DATA_DIR: &str = "/var/lib/chibiosq";

/// Intervals. The defaults are the decided values (user,
/// 2026-12-09, to cut flash writes: the controller checkpoint rides in the
/// records' commit every minute, the WAL is checkpointed into the database
/// file every 15 minutes).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    /// Data flush interval in seconds (default 60): the reactor's commit of
    /// the pending records, with the controller checkpoint when it is dirty.
    pub flush_interval_s: u64,
    /// Interval of `wal_checkpoint(PASSIVE)` in seconds (default 900): the
    /// supervisor's durability tick, and the reactor's fallback when the
    /// supervisor's tick is missing.
    pub wal_checkpoint_interval_s: u64,
}

impl Default for StorageConfig {
    fn default() -> Self {
        StorageConfig { flush_interval_s: 60, wal_checkpoint_interval_s: 900 }
    }
}

impl StorageConfig {
    pub fn flush_interval(&self) -> Duration {
        Duration::from_secs(self.flush_interval_s)
    }
    pub fn wal_checkpoint_interval(&self) -> Duration {
        Duration::from_secs(self.wal_checkpoint_interval_s)
    }
}

/// Errors of the storage layer.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{}: {source}", path.display())]
    Json { path: PathBuf, source: serde_json::Error },
    /// A crash injected by a test (`Io::crash_after`).
    #[error("injected crash (test)")]
    Injected,
    /// Bad argument or inconsistent content.
    #[error("{0}")]
    Invalid(String),
    #[error("already exists: {}", .0.display())]
    AlreadyExists(PathBuf),
    #[error("not found: {}", .0.display())]
    NotFound(PathBuf),
    /// The experiment database.
    #[error("{0}")]
    Db(DbError),
}

impl From<DbError> for StorageError {
    fn from(e: DbError) -> Self {
        match e {
            DbError::NotFound(p) => StorageError::NotFound(p),
            DbError::AlreadyExists(p) => StorageError::AlreadyExists(p),
            DbError::Invalid(m) => StorageError::Invalid(m),
            e => StorageError::Db(e),
        }
    }
}

pub type Result<T> = std::result::Result<T, StorageError>;

pub(crate) fn io_err(path: &std::path::Path) -> impl FnOnce(std::io::Error) -> StorageError + '_ {
    move |source| StorageError::Io { path: path.to_path_buf(), source }
}

pub use chibio_store_read::sha256_hex;
