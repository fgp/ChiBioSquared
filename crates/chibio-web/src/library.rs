//! The script library (docs/proposal-rpc-redesign.md, 7.1, "The scripts:
//! paths"): the supervisor lists the scripts as paths (`library`) and gives
//! one script's declarations at a time (`script_info`). The web answers
//! `GET /reactors/{id}/library` with both put together, as before, so the
//! set-up page needs no change.
//!
//! The two calls are behind [`ScriptLibrary`] because the supervisor gains
//! them in the same phase as this crate stops asking the reactors
//! (WP5); tests use their own implementation.

use std::path::Path;

use chibio_api::control::{ControlError, ControlResult, LibraryEntry, LibraryScript, ScriptInfo};
use futures::future::BoxFuture;

/// Where the script library comes from.
pub trait ScriptLibrary: Send + Sync {
    /// The scripts, the system scripts first, as paths under the library root.
    fn library(&self) -> BoxFuture<'_, ControlResult<Vec<LibraryEntry>>>;
    /// One script's declarations.
    fn script_info(&self, path: String) -> BoxFuture<'_, ControlResult<ScriptInfo>>;
}

/// The library and every script's declarations, as one listing (in the
/// order of `library`).
pub async fn listing(lib: &dyn ScriptLibrary) -> ControlResult<Vec<LibraryScript>> {
    let entries = lib.library().await?;
    // One call per script (the supervisor caches each), at most
    // `MAX_FAN_OUT` at a time: the in-flight limit of one guarded
    // connection (`backend`).
    use futures::StreamExt;
    let paths: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    let infos: Vec<_> = futures::stream::iter(paths.into_iter().map(|p| lib.script_info(p)))
        .buffered(crate::backend::MAX_FAN_OUT)
        .collect()
        .await;
    entries
        .into_iter()
        .zip(infos)
        .map(|(e, info)| {
            let i = info?;
            Ok(LibraryScript {
                name: e.name,
                path: e.path,
                title: i.title,
                description: i.description,
                standard: i.standard,
                needs: i.needs,
                owns: i.owns,
                exports: i.exports,
                error: i.error,
            })
        })
        .collect()
}

/// The supervisor's `library` and `script_info`.
///
/// MERGE (WP5): the supervisor's client gains `library() ->
/// Vec<LibraryEntry>` and `script_info(path) -> ScriptInfo`; then the two
/// methods below become `self.backend.sup().await?.library().await` and
/// `….script_info(path).await` (with a `Backend` in place of the socket).
/// Until then they answer `unavailable`.
pub struct FromSupervisor {
    _socket: std::path::PathBuf,
}

impl FromSupervisor {
    pub fn new(supervisor_socket: &Path) -> FromSupervisor {
        FromSupervisor { _socket: supervisor_socket.to_path_buf() }
    }
}

fn pending() -> ControlError {
    ControlError::Unavailable { message: "the supervisor does not serve the script library yet".into() }
}

impl ScriptLibrary for FromSupervisor {
    fn library(&self) -> BoxFuture<'_, ControlResult<Vec<LibraryEntry>>> {
        Box::pin(async { Err(pending()) })
    }

    fn script_info(&self, _path: String) -> BoxFuture<'_, ControlResult<ScriptInfo>> {
        Box::pin(async { Err(pending()) })
    }
}
