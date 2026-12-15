//! Variable history for the API (docs/design.md, "Variable history and live
//! updates"): [`chibio_store_read::history_with`], with its errors as
//! [`ControlError`]s.

use std::path::Path;

use chibio_api::control::{ControlError, ControlResult, HistoryQuery, HistoryRange};
use chibio_api::ids::DeviceId;
use chibio_store_read::DbError;

pub(crate) fn err(e: DbError) -> ControlError {
    match e {
        DbError::Invalid(message) => ControlError::InvalidArgument { message },
        DbError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        DbError::Timeout(d) => ControlError::Timeout { message: format!("history query timed out after {d:?}") },
        e => ControlError::Io { message: e.to_string() },
    }
}

/// Answers from the database alone (an ended experiment).
pub fn from_db(db_path: &Path, device: &DeviceId, query: &HistoryQuery) -> ControlResult<HistoryRange> {
    chibio_store_read::history_with(db_path, device, query, &[]).map_err(err)
}
