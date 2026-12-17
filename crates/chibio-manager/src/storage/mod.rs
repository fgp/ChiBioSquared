//! Persistent storage layer (docs/design.md, "Experiments and data").
//!
//! The manager's (it lived in the reactor's crate before the datalogger
//! took over the database writes). A pure library: no scripts, no runtime,
//! no threads. The manager's lifecycle decides *what* is stored and *when*;
//! this module knows *how*.
//!
//! | Module | Content |
//! |---|---|
//! | [`db`] | the experiment database `experiment.sqlite` (re-exported from `chibio-datalogger` and `chibio-store-read`) |
//! | [`experiment`] | `ExperimentStore`: experiment folders and metadata (in the database), the current-experiment pointer (JSON), the durability tick |
//! | [`io`] | `Io`: atomic file writes (the pointer, CSV exports), with crash injection for tests |
//! | [`layout`] | `Layout`: paths under the data root |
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

pub use db::DbError;
pub use experiment::{CurrentExperiment, ExperimentStore, Listed, NewExperiment};
pub use export::export_csv;
pub use io::Io;
pub use layout::Layout;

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
