//! The script library and the configuration checks (docs/controlscripts.md,
//! "describe, needs and the script library"):
//! `ReactorControl::library` and `validate_config`, and the checks `join`
//! runs before it attaches anything. All of it loads scripts only (top
//! level, no side effects): nothing is attached, no hardware is touched, and
//! it works in every reactor state.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chibio_api::control::{
    ConfigCheck, ConfigIssue, ControlError, ControlResult, LibraryScript, RunConfig,
};
use chibio_api::vars::{VarKind, is_identifier};

use super::Inner;
use crate::runtime::{EventSpec, ScriptInfo};
use crate::storage::db::ScriptRow;

/// Deepest directory level scanned below the library root (`std/custom/`).
const MAX_DEPTH: usize = 3;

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

fn error_text(e: &ControlError) -> String {
    match e {
        ControlError::Script { message, .. } | ControlError::InvalidArgument { message } => {
            message.clone()
        }
        e => e.to_string(),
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

fn walk(dir: &Path, rel: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = rd.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue;
        }
        let (path, relp) = (e.path(), rel.join(&name));
        match e.file_type() {
            Ok(t) if t.is_dir() && depth < MAX_DEPTH => walk(&path, &relp, depth + 1, out),
            Ok(t) if t.is_file() && path.extension().is_some_and(|x| x == "rhai") => {
                out.push((path, relp))
            }
            _ => {}
        }
    }
}

impl Inner {
    /// `ReactorControl::library`.
    pub(crate) fn library_scripts(&self) -> ControlResult<Vec<LibraryScript>> {
        // The system library first, then the user's; a user file with the
        // path of a system file is listed with an error (it is never used:
        // `library_file` finds the system file).
        let mut files = Vec::new();
        if let Some(sys) = &self.cfg.system_script_dir {
            walk(sys, Path::new(""), 1, &mut files);
        }
        let n_system = files.len();
        walk(&self.cfg.script_dir, Path::new(""), 1, &mut files);
        let system_paths: Vec<PathBuf> = files[..n_system].iter().map(|(_, rel)| rel.clone()).collect();
        let shadowed = |i: usize, rel: &Path| i >= n_system && system_paths.iter().any(|p| p == rel);
        // Every file's stem is a namespace the others may refer to.
        let stems: Vec<String> = files
            .iter()
            .enumerate()
            .filter(|(i, (_, rel))| !shadowed(*i, rel))
            .filter_map(|(_, (_, rel))| rel.file_stem()?.to_str().map(String::from))
            .filter(|s| is_identifier(s))
            .collect();
        let mut out = Vec::new();
        for (i, (full, rel)) in files.iter().enumerate() {
            let name = rel.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string();
            let path = rel.to_string_lossy().replace('\\', "/");
            let mut entry = LibraryScript {
                title: name.clone(),
                name: name.clone(),
                path,
                description: String::new(),
                standard: false,
                needs: Vec::new(),
                owns: Vec::new(),
                exports: Vec::new(),
                error: None,
            };
            if shadowed(i, rel) {
                entry.error = Some(format!(
                    "{} is not used: the system script library has the same path",
                    full.display()
                ));
                out.push(entry);
                continue;
            }
            let loaded = std::fs::read_to_string(full)
                .map_err(|e| format!("reading {}: {e}", full.display()))
                .and_then(|src| {
                    let others: Vec<String> = stems.iter().filter(|s| **s != name).cloned().collect();
                    self.host.inspect(&name, &src, &others).map_err(|e| error_text(&e))
                });
            match loaded {
                Ok(info) => {
                    let d = &info.decl;
                    entry.title = d.title.clone().unwrap_or_else(|| name.clone());
                    entry.description = d.description.clone().unwrap_or_default();
                    entry.standard = d.standard;
                    entry.needs = d.needs.clone();
                    entry.owns = d.owns.clone();
                    entry.exports = info.decl.vars.clone();
                }
                Err(e) => entry.error = Some(e),
            }
            out.push(entry);
        }
        // The standard set in its own order (RunConfig::standard), the rest by path.
        let order: Vec<String> = RunConfig::standard().scripts.into_iter().map(|s| s.name).collect();
        out.sort_by(|a, b| {
            let rank = |s: &LibraryScript| {
                order.iter().position(|n| *n == s.name).map_or((1, 0), |i| (0, i))
            };
            rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path))
        });
        Ok(out)
    }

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
        Checked { check, sources, load_error }
    }
}
