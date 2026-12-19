//! The script library: the manager's `scripts()` (each script's path and
//! declarations, parsed on the call; docs/design.md 7.4).
//! The web answers `GET /reactors/{id}/library` in the shape the set-up
//! page has always read.

use chibio_api::control::ControlResult;
use chibio_api::vars::{Value, VarKind, VarMeta};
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
    pub variables: Vec<VarMeta>,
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
            variables: s.info.variables,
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
            variables: f.info.variables,
            error: f.info.error,
        })
        .collect())
}

/// One row of `GET /defaults`: a setting (an `input` or `bidirectional`
/// export) of a library script and its system default (design.md 7.13).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DefaultRow {
    /// The script's name (the namespace) and its title.
    pub script: String,
    pub title: String,
    /// The variable's metadata (its `default`: the script's own).
    pub meta: VarMeta,
    /// The system default, if one is set.
    pub value: Option<Value>,
}

/// Every setting of the library's scripts, once per variable name (the
/// first script that declares it), with the manager's `get_default`.
pub async fn defaults(backend: &Backend) -> ControlResult<Vec<DefaultRow>> {
    let sup = backend.sup().await?;
    let mut rows: Vec<DefaultRow> = Vec::new();
    for s in sup.scripts().await? {
        for meta in s.info.variables {
            if matches!(meta.kind, VarKind::Input | VarKind::Bidirectional) && !rows.iter().any(|r| r.meta.name == meta.name) {
                rows.push(DefaultRow { script: s.name.clone(), title: s.info.title.clone(), meta, value: None });
            }
        }
    }
    for r in &mut rows {
        r.value = sup.get_default(r.meta.name.clone()).await?;
    }
    Ok(rows)
}
