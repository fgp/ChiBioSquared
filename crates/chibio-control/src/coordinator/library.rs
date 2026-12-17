//! The checks of `join` (design.md 6.3, 7.4): each script is read from the
//! experiment's copy of the library (`<experiment>/scripts/<path>`),
//! checked against the SHA-256 the join names, and the set is analysed
//! ([`chibio_script::check`]) and compiled. They load scripts only (top
//! level, no side effects): nothing is attached and no hardware is touched.

use std::path::Path;

use chibio_api::control::{ControlError, ControlResult, JoinRequest, RunConfig, ScriptRow, ScriptSpec};
use chibio_script::check;

use super::Inner;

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
}
