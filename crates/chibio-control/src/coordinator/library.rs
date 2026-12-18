//! The checks of `join` (design.md 6.3, 7.4): each script is read from the
//! experiment's copy of the library (`<experiment>/scripts/<path>`),
//! checked against the SHA-256 the join names, and the set is analysed
//! ([`chibio_script::check`]) and compiled. They load scripts only (top
//! level, no side effects): nothing is attached and no hardware is touched.

use std::path::Path;

use chibio_api::control::{ControlError, ControlResult, JoinRequest, RunConfig, ScriptRow, ScriptSpec};
use chibio_script::check;

use super::{Inner, Joined};

impl Inner {
    /// The checks of `join`: each script's row and source, or the error that
    /// refuses the join (a missing file or a hash mismatch: `Script`; a
    /// script that does not compile or a set that does not fit together).
    pub(crate) fn check_join(&self, req: &JoinRequest) -> ControlResult<Vec<(ScriptRow, String)>> {
        for a in &req.activate {
            if !req.scripts.iter().any(|r| &r.name == a) {
                return Err(ControlError::InvalidArgument {
                    message: format!("{a} (to activate) is not a script of the join"),
                });
            }
        }
        let dir = Path::new(&req.experiment.path).join("scripts");
        let config = RunConfig {
            scripts: req.scripts.iter().map(|r| ScriptSpec { name: r.name.clone(), path: r.path.clone() }).collect(),
        };
        let checked = check::check_config(
            &config,
            |spec| {
                let row = req
                    .scripts
                    .iter()
                    .find(|r| r.name == spec.name)
                    .cloned()
                    .expect("the configuration is made from the rows");
                let source = chibio_script::library::read_script(&dir, &row.path, &row.sha256)
                    .map_err(|message| ControlError::Script { script: row.name.clone(), message })?;
                Ok((row, source))
            },
            |name, src, others| self.host.inspect(name, src, others),
        );
        if let Some(e) = checked.refusal() {
            return Err(e);
        }
        Ok(checked.sources)
    }

    /// The checks of `add_script`: the script's file as at the join (from
    /// the experiment's copy, against its SHA-256), and the set of the
    /// running scripts plus this one analysed as at the join (a name
    /// attached already, a missing `needs`, ...). The running scripts'
    /// sources are the host's (checked at their join). The new script's
    /// source, or the error that refuses it.
    pub(super) fn check_add(&self, j: &Joined, row: &ScriptRow) -> ControlResult<String> {
        if j.scripts.iter().any(|r| r.name == row.name) {
            return Err(ControlError::Script {
                script: row.name.clone(),
                message: format!("a script named {} is attached already", row.name),
            });
        }
        let dir = Path::new(&j.experiment.path).join("scripts");
        let running = self.host.sources();
        let mut config = RunConfig {
            scripts: j.scripts.iter().map(|r| ScriptSpec { name: r.name.clone(), path: r.path.clone() }).collect(),
        };
        config.scripts.push(ScriptSpec { name: row.name.clone(), path: row.path.clone() });
        let checked = check::check_config(
            &config,
            |spec| {
                if spec.name == row.name {
                    let source = chibio_script::library::read_script(&dir, &row.path, &row.sha256)
                        .map_err(|message| ControlError::Script { script: row.name.clone(), message })?;
                    return Ok((row.clone(), source));
                }
                let r = j.scripts.iter().find(|r| r.name == spec.name).cloned().expect("made from the rows");
                let source = running.get(&spec.name).cloned().ok_or_else(|| ControlError::Internal {
                    message: format!("script '{}' is not loaded", spec.name),
                })?;
                Ok((r, source))
            },
            |name, src, others| self.host.inspect(name, src, others),
        );
        if let Some(e) = checked.refusal() {
            return Err(e);
        }
        checked
            .sources
            .into_iter()
            .find(|(r, _)| r.name == row.name)
            .map(|(_, s)| s)
            .ok_or_else(|| ControlError::Internal { message: "the new script is missing from the check".into() })
    }
}
