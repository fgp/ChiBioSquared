//! The configuration checks (docs/controlscripts.md, "describe, needs and
//! the script library"): `validate_config`, and the checks `join` runs
//! before it attaches anything. They load scripts only (top level, no side
//! effects): nothing is attached, no hardware is touched, and they work in
//! every reactor state. The library itself is served by the supervisor
//! ([`crate::library`]).
//!
//! The scripts are read from the experiment's copy of the library
//! (`<experiment>/scripts/`, made at its creation) and checked against the
//! SHA-256 its database recorded then, read here from the database
//! (read-only): the join request names paths only, so nothing between the
//! client and the reactor has to carry hashes, and a client cannot vouch for
//! a file it never read. A missing or altered file refuses the join.

use std::collections::BTreeMap;

use chibio_api::control::{ConfigCheck, ConfigIssue, ControlError, ControlResult, RunConfig, ScriptSpec};
use chibio_api::vars::VarKind;

use super::{Inner, io_error};
use crate::runtime::{EventSpec, ScriptInfo};
use crate::library::error_text;
use crate::storage::db::ScriptRow;

/// A script of a configuration, read and checked.
pub(crate) struct Resolved {
    /// What the run configuration records of it.
    pub row: ScriptRow,
    pub source: String,
}

/// What `check_config` found: the report, plus what `join` needs to go on.
pub(crate) struct Checked {
    pub check: ConfigCheck,
    /// The resolved scripts (complete only if there were no load errors).
    pub sources: Vec<Resolved>,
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
    /// `folder` is the current experiment: the scripts are read from its
    /// copy of the library. An error means the check itself failed (the
    /// database could not be read).
    ///
    /// Errors (a join is refused):
    /// * no scripts; a name used twice; a script that cannot be read, is not
    ///   the file copied at the creation (missing from the database, another
    ///   hash) or does not load (syntax, top-level rules, invalid name);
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
    pub(crate) fn check_config(&self, folder: &str, config: &RunConfig) -> ControlResult<Checked> {
        let hashes = self.exps.script_hashes(folder).map_err(io_error)?;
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
            let resolved = match self.resolve_source(folder, &hashes, spec) {
                Ok(r) => r,
                Err(e) => {
                    fail(&mut check, Some(&spec.name), e);
                    continue;
                }
            };
            let others: Vec<String> = names.iter().filter(|n| **n != spec.name).cloned().collect();
            match self.host.inspect(&spec.name, &resolved.source, &others) {
                Ok(info) => infos.push(info),
                Err(e) => fail(&mut check, Some(&spec.name), e),
            }
            sources.push(resolved);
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
        // Subscriptions to events that their script does not declare (a typo:
        // the handler would never run). Scripts that are not in the set are
        // allowed: their events just never occur.
        let declares = |i: &ScriptInfo, name: &str, condition_only: bool| {
            // `failed` and `stopped` are the runtime's own (docs/controlscripts.md, "Event sources").
            !condition_only && ["failed", "stopped"].contains(&name)
                || i.decl.conditions.iter().any(|n| n == name)
                || !condition_only
                    && (i.decl.declared_events.iter().any(|n| n == name)
                        || i.decl.vars.iter().any(|v| {
                            v.kind == VarKind::Event && v.name.as_str() == format!("{}.{name}", i.name)
                        }))
        };
        for i in &infos {
            for (spec, h) in &i.decl.events {
                let EventSpec::Event(full) = spec else { continue };
                let (event, condition_only, how) = match full.rsplit_once(':') {
                    None => (full.as_str(), false, "event"),
                    Some((e, "expired")) => (e, true, "expired"),
                    Some(_) => continue, // updated(..), released(..): checked elsewhere
                };
                let Some((src, name)) = event.split_once('.') else { continue };
                let Some(owner) = by_name.get(src) else { continue };
                if !declares(owner, name, condition_only) {
                    let what = if condition_only { "declare_condition" } else { "declare_event, declare_condition or an exported event" };
                    check.errors.push(ConfigIssue {
                        script: Some(i.name.clone()),
                        message: format!(
                            "{}: on({how}(\"{event}\"), \"{h}\"): {src} does not declare `{name}` ({what})",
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
        Ok(Checked { check, sources, load_error })
    }

    /// Reads one script from the experiment's copy of the library and checks
    /// it against the SHA-256 recorded at the copy (`hashes`, path → hash,
    /// from the database). A path the database does not list is not a file
    /// of the copy (a typo, or a script added to the library later).
    pub(crate) fn resolve_source(
        &self,
        folder: &str,
        hashes: &BTreeMap<String, String>,
        spec: &ScriptSpec,
    ) -> ControlResult<Resolved> {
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
        Ok(Resolved {
            row: ScriptRow { name: spec.name.clone(), path: spec.path.clone(), sha256: sha256.clone() },
            source,
        })
    }
}
