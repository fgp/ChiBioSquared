//! The script library: the manager's `scripts()` (each script's path and
//! declarations, parsed on the call; docs/design.md 7.4).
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

/// The scripts of an experiment's copy of the library (the manager's
/// `experiment_scripts`, without the sources), as [`listing`] has them;
/// the name is the file's stem, as for the library. What
/// `POST /reactors/{id}/scripts` can add during the experiment.
pub async fn experiment_listing(backend: &Backend, folder: &str) -> ControlResult<Vec<LibraryScript>> {
    let files = backend.sup().await?.experiment_scripts(Some(folder.to_string()), false).await?;
    Ok(files
        .into_iter()
        .map(|f| LibraryScript {
            name: std::path::Path::new(&f.path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
            path: f.path,
            title: f.info.title,
            description: f.info.description,
            standard: f.info.standard,
            needs: f.info.needs,
            owns: f.info.owns,
            exports: f.info.exports,
            error: f.info.error,
        })
        .collect())
}
