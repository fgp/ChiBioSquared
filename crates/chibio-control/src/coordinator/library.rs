//! The configuration checks (docs/controlscripts.md, "describe, needs and
//! the script library"): `validate_config`, and the checks `join` runs
//! before it attaches anything. They load scripts only (top level, no side
//! effects): nothing is attached, no hardware is touched, and they work in
//! every reactor state. The library itself is served by the supervisor
//! ([`crate::library`]).

use std::collections::BTreeMap;

use chibio_api::control::{ConfigCheck, ConfigIssue, ControlError, RunConfig};

use super::Inner;
use crate::runtime::ScriptInfo;
use crate::library::error_text;
use crate::storage::db::ScriptRow;

/// What `check_config` found: the report, plus what `join` needs to go on.
pub(crate) struct Checked {
    pub check: ConfigCheck,
    /// The resolved sources (complete only if there were no load errors).
    pub sources: Vec<ScriptRow>,
    /// The first error that stops loading (a script that does not read or
    /// compile, a bad path), as `join` reports it.
    load_error: Option<ControlError>,
}

impl Checked {
    /// The error `join` refuses with, if the configuration has errors.
    pub fn refusal(&self) -> Option<ControlError> {
        if let Some(e) = &self.load_error {
            return Some(e.clone());
        }
        let msgs: Vec<&str> = self.check.errors.iter().map(|e| e.message.as_str()).collect();
        (!msgs.is_empty()).then(|| ControlError::InvalidArgument {
            message: msgs.join("; "),
        })
    }
}

/// `a`, `a and b`, `a, b and c`.
fn and_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [a] => a.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

impl Inner {
    /// The checks of `join` and `validate_config`:
    ///
    /// Errors (a join is refused):
    /// * no scripts; a name used twice; a script that cannot be read or does
    ///   not load (syntax, top-level rules, invalid name);
    /// * a script's `needs([...])` that is not in the set (the cycle without
    ///   the OD calibration).
    ///
    /// Warnings:
    /// * two scripts own the same resource (LED, UV, stirrer, ...), so only
    ///   one of them can be switched on at a time. Not reported for a script
    ///   and one it `needs`: those take their turns by design (the OD
    ///   calibration and the cycle share the stirrer).
    ///
    /// Ownership is enforced at each activation, not here.
    pub(crate) fn check_config(&self, config: &RunConfig) -> Checked {
        let mut check = ConfigCheck::default();
        let mut load_error: Option<ControlError> = None;
        let mut fail = |check: &mut ConfigCheck, script: Option<&str>, e: ControlError| {
            check.errors.push(ConfigIssue {
                script: script.map(String::from),
                message: error_text(&e),
            });
            load_error.get_or_insert(e);
        };
        if config.scripts.is_empty() {
            check.errors.push(ConfigIssue {
                script: None,
                message: "no scripts selected: choose at least one".into(),
            });
        }
        let names: Vec<String> = config.scripts.iter().map(|s| s.name.clone()).collect();
        let mut sources = Vec::new();
        let mut infos: Vec<ScriptInfo> = Vec::new();
        for (k, spec) in config.scripts.iter().enumerate() {
            if names[..k].contains(&spec.name) {
                fail(
                    &mut check,
                    Some(&spec.name),
                    ControlError::Script {
                        script: spec.name.clone(),
                        message: "attached twice".into(),
                    },
                );
                continue;
            }
            let row = match self.resolve_source(spec) {
                Ok(r) => r,
                Err(e) => {
                    fail(&mut check, Some(&spec.name), e);
                    continue;
                }
            };
            let others: Vec<String> = names.iter().filter(|n| **n != spec.name).cloned().collect();
            match self.host.inspect(&spec.name, &row.source, &others) {
                Ok(info) => infos.push(info),
                Err(e) => fail(&mut check, Some(&spec.name), e),
            }
            sources.push(row);
        }
        let by_name: BTreeMap<&str, &ScriptInfo> = infos.iter().map(|i| (i.name.as_str(), i)).collect();
        let title = |i: &ScriptInfo| i.decl.title.clone().unwrap_or_else(|| i.name.clone());
        for i in &infos {
            for need in &i.decl.needs {
                if !by_name.contains_key(need.as_str()) {
                    check.errors.push(ConfigIssue {
                        script: Some(i.name.clone()),
                        message: format!(
                            "{} needs the script `{need}`, which is not selected",
                            title(i)
                        ),
                    });
                }
            }
        }
        // Resources owned by more than one script, grouped by the set of owners.
        let related = |a: &ScriptInfo, b: &ScriptInfo| {
            a.decl.needs.contains(&b.name) || b.decl.needs.contains(&a.name)
        };
        let mut groups: BTreeMap<Vec<String>, Vec<String>> = BTreeMap::new();
        let mut resources: BTreeMap<&str, Vec<&ScriptInfo>> = BTreeMap::new();
        for i in &infos {
            for r in &i.decl.owns {
                resources.entry(r.as_str()).or_default().push(i);
            }
        }
        for (res, owners) in resources {
            // Owners that clash with another owner they do not `need`.
            let clashing: Vec<&ScriptInfo> = owners
                .iter()
                .copied()
                .filter(|a| owners.iter().any(|b| a.name != b.name && !related(a, b)))
                .collect();
            if clashing.len() > 1 {
                let key: Vec<String> = clashing.iter().map(|i| i.name.clone()).collect();
                groups.entry(key).or_default().push(res.to_string());
            }
        }
        for (owners, res) in groups {
            let verb = if owners.len() == 2 { "both control" } else { "all control" };
            check.warnings.push(ConfigIssue {
                script: None,
                message: format!(
                    "{} {verb} {}: only one of them can be switched on at a time",
                    and_list(&owners),
                    res.join(", ")
                ),
            });
        }
        Checked { check, sources, load_error }
    }
}
