//! The script library: the manager's `scripts()` (each script's path and
//! declarations, parsed on the call; docs/proposal-rpc-redesign.md 6.3).
//! The web answers `GET /reactors/{id}/library` in the shape the set-up
//! page has always read.

use chibio_api::control::ControlResult;
use chibio_api::vars::VarMeta;
use serde::Serialize;

use crate::backend::Backend;

/// One script of the library as `GET /reactors/{id}/library` answers it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LibraryScript {
    pub name: String,
    pub path: String,
    pub title: String,
    pub description: String,
    pub standard: bool,
    pub needs: Vec<String>,
    pub owns: Vec<String>,
    pub exports: Vec<VarMeta>,
    pub error: Option<String>,
}

/// The library with every script's declarations, the system scripts first.
pub async fn listing(backend: &Backend) -> ControlResult<Vec<LibraryScript>> {
    let scripts = backend.sup().await?.scripts().await?;
    Ok(scripts
        .into_iter()
        .map(|s| LibraryScript {
            name: s.name,
            path: s.path,
            title: s.info.title,
            description: s.info.description,
            standard: s.info.standard,
            needs: s.info.needs,
            owns: s.info.owns,
            exports: s.info.exports,
            error: s.info.error,
        })
        .collect())
}
