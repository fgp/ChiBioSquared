//! The checks of a reactor's set of scripts (docs/controlscripts.md,
//! "describe, needs and the script library"; docs/design.md
//! 7.4, `validate_config`): pure script analysis. They load scripts' top
//! levels only (no side effects): nothing is attached, no hardware is
//! touched. Where the sources come from (the library, an experiment's copy
//! checked against its hashes) is the caller's.

use std::collections::BTreeMap;

use chibio_api::control::{ConfigCheck, ConfigIssue, ControlError, ControlResult, RunConfig, ScriptSpec};
use chibio_api::vars::VarKind;

use crate::engine::EventSpec;
use crate::inspect::ScriptInfo;
use crate::library::error_text;

/// What [`check_config`] found: the report, plus what a join needs to go on.
pub struct Checked<T> {
    pub check: ConfigCheck,
    /// The resolved scripts with their sources (complete only if there were
    /// no load errors).
    pub sources: Vec<(T, String)>,
    /// The first error that stops loading (a script that does not read or
    /// compile, a bad path), as a join reports it.
    pub load_error: Option<ControlError>,
}

impl<T> Checked<T> {
    /// The error a join refuses with, if the configuration has errors.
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

/// The checks of `join` and `validate_config`. `resolve` reads one script
/// of the configuration (its source, and what the caller wants to keep of
/// it); `inspect` loads a script's top level (`name`, source, the other
/// scripts' names).
///
/// Errors (a join is refused):
/// * no scripts; a name used twice; a script that cannot be read (as
///   `resolve` says) or does not load (syntax, top-level rules, invalid name);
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
pub fn check_config<T>(
    config: &RunConfig,
    mut resolve: impl FnMut(&ScriptSpec) -> ControlResult<(T, String)>,
    inspect: impl Fn(&str, &str, &[String]) -> ControlResult<ScriptInfo>,
) -> Checked<T> {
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
        let (resolved, source) = match resolve(spec) {
            Ok(r) => r,
            Err(e) => {
                fail(&mut check, Some(&spec.name), e);
                continue;
            }
        };
        let others: Vec<String> = names.iter().filter(|n| **n != spec.name).cloned().collect();
        match inspect(&spec.name, &source, &others) {
            Ok(info) => infos.push(info),
            Err(e) => fail(&mut check, Some(&spec.name), e),
        }
        sources.push((resolved, source));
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
                let what = if condition_only { "declare_condition" } else { "declare_event, declare_condition or a declare_variable of type \"event\"" };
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
    Checked { check, sources, load_error }
}
