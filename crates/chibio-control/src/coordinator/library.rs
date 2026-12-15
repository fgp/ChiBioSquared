//! The configuration checks (docs/controlscripts.md, "describe, needs and
//! the script library"): `validate_config`, and the checks `join` runs
//! before it attaches anything. They load scripts only (top level, no side
//! effects): nothing is attached, no hardware is touched, and they work in
//! every reactor state. The analysis is `chibio-script`'s
//! ([`chibio_script::check`]); the library itself is served by the
//! supervisor ([`chibio_script::library`]).
//!
//! The scripts are read from the experiment's copy of the library
//! (`<experiment>/scripts/`, made at its creation) and checked against the
//! SHA-256 its database recorded then, read here from the database
//! (read-only): the join request names paths only, so nothing between the
//! client and the reactor has to carry hashes, and a client cannot vouch for
//! a file it never read. A missing or altered file refuses the join.

use std::collections::BTreeMap;

use chibio_api::control::{ControlError, ControlResult, RunConfig, ScriptSpec};
use chibio_script::check;

use super::{Inner, io_error};
use crate::storage::db::ScriptRow;

/// What `check_config` found: the report, plus what `join` needs to go on:
/// each script's row of the run configuration and its source.
pub(crate) type Checked = check::Checked<ScriptRow>;

impl Inner {
    /// The checks of `join` and `validate_config`
    /// ([`chibio_script::check::check_config`]), on the scripts of the
    /// experiment's copy of the library. `folder` is the current experiment.
    /// An error means the check itself failed (the database could not be
    /// read).
    pub(crate) fn check_config(&self, folder: &str, config: &RunConfig) -> ControlResult<Checked> {
        let hashes = self.exps.script_hashes(folder).map_err(io_error)?;
        Ok(check::check_config(
            config,
            |spec| self.resolve_source(folder, &hashes, spec),
            |name, src, others| self.host.inspect(name, src, others),
        ))
    }

    /// Reads one script from the experiment's copy of the library and checks
    /// it against the SHA-256 recorded at the copy (`hashes`, path → hash,
    /// from the database). A path the database does not list is not a file
    /// of the copy (a typo, or a script added to the library later).
    /// Returns what the run configuration records of it, and its source.
    pub(crate) fn resolve_source(
        &self,
        folder: &str,
        hashes: &BTreeMap<String, String>,
        spec: &ScriptSpec,
    ) -> ControlResult<(ScriptRow, String)> {
        let fail = |message: String| ControlError::Script { script: spec.name.clone(), message };
        let sha256 = hashes.get(&spec.path).ok_or_else(|| {
            fail(format!(
                "{} is not a script of this experiment's copy of the library \
                 (scripts added to the library after the experiment was created are not in it)",
                spec.path
            ))
        })?;
        let source = chibio_store_read::read_script(&self.exps.layout().scripts_dir(folder), &spec.path, sha256)
            .map_err(fail)?;
        Ok((ScriptRow { name: spec.name.clone(), path: spec.path.clone(), sha256: sha256.clone() }, source))
    }
}
