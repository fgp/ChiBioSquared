//! The script library (docs/rpc-methods.md, `library` and `script_info`;
//! docs/design.md 7.4, `scripts()`; docs/controlscripts.md,
//! "describe, needs and the script library").
//!
//! `library` lists the files only (paths, names, modification times), so its
//! answer stays small; `script_info` loads one file's top level (no side
//! effects, nothing attached, no hardware) with an [`Inspector`] and
//! caches the result per file, keyed by the file's size and modification
//! time: compiling a script costs a noticeable fraction of a second on the
//! BeagleBone, and the web asks for every script whenever it shows the
//! library.
//!
//! The library may have two roots (docs/controlscripts.md, "The library"):
//! the system script directory (the shipped scripts) and the user's. A path
//! is looked up in the system root first; a user file with the path of a
//! system file is not used (it is not listed, and not copied into an
//! experiment).

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use chibio_api::control::{ControlError, ControlResult, LibraryEntry, RunConfig, ScriptInfo, ScriptSpec};
use chibio_api::vars::is_identifier;
use chibio_clock::EpochMs;

use crate::check::{Checked, check_config};
use crate::inspect::Inspector;

/// Deepest directory level scanned below the library root (`std/custom/`).
pub const MAX_DEPTH: usize = 3;

/// The `.rhai` files below `root` (at most [`MAX_DEPTH`] levels, hidden
/// entries skipped), sorted by path: `(full path, path under root)`.
pub fn walk(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    walk_in(root, Path::new(""), 1, &mut out);
    out
}

/// The `.rhai` files below several roots, as [`walk`] finds them, the
/// earlier root winning for a path that is in more than one, sorted by
/// path: `(full path, path under its root)`.
pub fn walk_roots<P: AsRef<Path>>(roots: &[P]) -> Vec<(PathBuf, PathBuf)> {
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    for root in roots {
        for (full, rel) in walk(root.as_ref()) {
            if !out.iter().any(|(_, r)| *r == rel) {
                out.push((full, rel));
            }
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn walk_in(dir: &Path, rel: &Path, depth: usize, out: &mut Vec<(PathBuf, PathBuf)>) {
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
            Ok(t) if t.is_dir() && depth < MAX_DEPTH => walk_in(&path, &relp, depth + 1, out),
            Ok(t) if t.is_file() && path.extension().is_some_and(|x| x == "rhai") => out.push((path, relp)),
            _ => {}
        }
    }
}

fn stem(rel: &Path) -> String {
    rel.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_string()
}

fn rel_string(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

fn mtime_ms(t: SystemTime) -> EpochMs {
    match t.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(d) => EpochMs(d.as_millis() as i64),
        Err(e) => EpochMs(-(e.duration().as_millis() as i64)),
    }
}

/// What a cached [`ScriptInfo`] was computed from: a change of any of it
/// makes the entry stale.
#[derive(Clone, PartialEq, Eq)]
struct Key {
    /// The file the path resolved to (a system file can appear or go).
    full: PathBuf,
    len: u64,
    mtime: Option<SystemTime>,
    /// The other scripts' names it may refer to (adding a file can make a
    /// script that failed load).
    others: Vec<String>,
}

/// See the module docs. Shared by the serving threads; cheap to call
/// concurrently (the cache lock is not held while compiling).
pub struct ScriptLibrary {
    /// The roots, the system library first.
    roots: Vec<PathBuf>,
    inspector: Inspector,
    cache: Mutex<HashMap<String, (Key, ScriptInfo)>>,
    /// Compilations done (tests: the cache works).
    compiled: std::sync::atomic::AtomicU64,
}

impl ScriptLibrary {
    /// The library under `root` (`<data-root>/scripts`).
    pub fn new(root: impl Into<PathBuf>) -> Arc<ScriptLibrary> {
        Self::with_system(None, root.into())
    }

    /// The library of the system scripts under `system` (searched first)
    /// and the user's under `user`.
    pub fn with_system(system: Option<PathBuf>, user: PathBuf) -> Arc<ScriptLibrary> {
        Arc::new(ScriptLibrary {
            roots: system.into_iter().chain([user]).collect(),
            inspector: Inspector::new(),
            cache: Mutex::new(HashMap::new()),
            compiled: Default::default(),
        })
    }

    /// The roots, the system library first (what an experiment's creation
    /// copies).
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The file of a library path: in the first root that has it.
    fn file(&self, rel: &Path) -> Option<(PathBuf, std::fs::Metadata)> {
        self.roots.iter().find_map(|r| {
            let full = r.join(rel);
            std::fs::metadata(&full).ok().filter(|m| m.is_file()).map(|m| (full, m))
        })
    }

    /// `library`: the standard set first (in the order of
    /// [`RunConfig::standard`]), then by path.
    pub fn list(&self) -> Vec<LibraryEntry> {
        let order: Vec<String> = RunConfig::standard().scripts.into_iter().map(|s| s.name).collect();
        let mut out: Vec<LibraryEntry> = walk_roots(&self.roots)
            .into_iter()
            .map(|(full, rel)| LibraryEntry {
                name: stem(&rel),
                path: rel_string(&rel),
                mtime: std::fs::metadata(&full).and_then(|m| m.modified()).map(mtime_ms).unwrap_or(EpochMs(0)),
            })
            .collect();
        let rank = |e: &LibraryEntry| order.iter().position(|n| *n == e.name).map_or((1, 0), |i| (0, i));
        out.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.path.cmp(&b.path)));
        out
    }

    /// The file of library path `path`: `NotFound` for a path that is not a
    /// library script, `InvalidArgument` for one that leaves the library.
    fn resolve(&self, path: &str) -> ControlResult<(PathBuf, std::fs::Metadata)> {
        let rel = Path::new(path);
        if path.is_empty()
            || rel.is_absolute()
            || rel.components().any(|c| !matches!(c, Component::Normal(_)))
            || rel.components().count() > MAX_DEPTH
        {
            return Err(ControlError::InvalidArgument {
                message: format!("library path {path:?} must be relative, without '..', at most {MAX_DEPTH} levels"),
            });
        }
        let not_found = || ControlError::NotFound { what: format!("library script {path}") };
        if rel.extension().is_none_or(|x| x != "rhai") {
            return Err(not_found());
        }
        self.file(rel).ok_or_else(not_found)
    }

    /// `validate_config` against the library (before an experiment exists;
    /// docs/design.md 7.4): the checks of
    /// [`check_config`](crate::check::check_config) on the library's files.
    pub fn check_config(&self, config: &RunConfig) -> Checked<()> {
        let script = |spec: &ScriptSpec, message: String| ControlError::Script { script: spec.name.clone(), message };
        check_config(
            config,
            |spec| {
                let (full, _) = self.resolve(&spec.path).map_err(|e| script(spec, error_text(&e)))?;
                let src = std::fs::read_to_string(&full)
                    .map_err(|e| script(spec, format!("reading {}: {e}", full.display())))?;
                Ok(((), src))
            },
            |name, src, others| self.inspector.inspect(name, src, others),
        )
    }

    /// `script_info`: one file's declarations. A file that does not load
    /// answers with [`ScriptInfo::error`] set; `NotFound` for a path that is
    /// not a library script, `InvalidArgument` for one that leaves the
    /// library.
    pub fn info(&self, path: &str) -> ControlResult<ScriptInfo> {
        let (full, meta) = self.resolve(path)?;
        let name = stem(Path::new(path));
        // Every file's stem is a namespace the others may refer to.
        let mut others: Vec<String> = walk_roots(&self.roots)
            .iter()
            .map(|(_, r)| stem(r))
            .filter(|s| is_identifier(s) && *s != name)
            .collect();
        others.sort();
        others.dedup();
        let key = Key { full: full.clone(), len: meta.len(), mtime: meta.modified().ok(), others };
        if let Some((k, info)) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(path)
            && *k == key
        {
            return Ok(info.clone());
        }
        let info = self.load(&full, &name, &key.others);
        self.compiled.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_string(), (key, info.clone()));
        Ok(info)
    }

    /// The declarations of the script `path` under another library root
    /// (an experiment's copy of the library, when it is made), loaded as
    /// [`info`](Self::info) loads them but not cached: each copy is
    /// described once. `path` is one [`walk`] found under `root`.
    pub fn describe(&self, root: &Path, path: &str) -> ScriptInfo {
        let rel = Path::new(path);
        let name = stem(rel);
        let mut others: Vec<String> =
            walk(root).iter().map(|(_, r)| stem(r)).filter(|s| is_identifier(s) && *s != name).collect();
        others.sort();
        others.dedup();
        self.load(&root.join(rel), &name, &others)
    }

    /// Compilations so far (each cache miss is one).
    pub fn compilations(&self) -> u64 {
        self.compiled.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn load(&self, full: &Path, name: &str, others: &[String]) -> ScriptInfo {
        let mut info = ScriptInfo {
            title: name.to_string(),
            description: String::new(),
            standard: false,
            needs: Vec::new(),
            owns: Vec::new(),
            variables: Vec::new(),
            error: None,
        };
        let loaded = std::fs::read_to_string(full)
            .map_err(|e| format!("reading {}: {e}", full.display()))
            .and_then(|src| self.inspector.inspect(name, &src, others).map_err(|e| error_text(&e)));
        match loaded {
            Ok(i) => {
                let d = i.decl;
                info.title = d.title.unwrap_or_else(|| name.to_string());
                info.description = d.description.unwrap_or_default();
                info.standard = d.standard;
                info.needs = d.needs;
                info.owns = d.owns;
                info.variables = d.vars;
            }
            Err(e) => info.error = Some(e),
        }
        info
    }
}

/// A describer for an experiment's creation (`ExperimentStore::create_experiment`)
/// that loads nothing (each script is recorded as not described): for tests
/// that do not look at the declarations and should not pay for compiling
/// every script of the library.
pub fn undescribed(_root: &Path, _path: &str) -> ScriptInfo {
    ScriptInfo {
        title: String::new(),
        description: String::new(),
        standard: false,
        needs: Vec::new(),
        owns: Vec::new(),
        variables: Vec::new(),
        error: Some("not described (test)".into()),
    }
}

/// Reads a script of the experiment's copy (`path` under `scripts_dir`) and
/// checks it against the SHA-256 recorded at the copy. A path that leaves
/// the folder, a missing file or another hash is an error: the copy is never
/// changed after the experiment was created, so any of these means it was
/// tampered with or damaged, and nothing may run from it.
pub fn read_script(scripts_dir: &Path, path: &str, sha256: &str) -> std::result::Result<String, String> {
    let rel = Path::new(path);
    if path.is_empty() || rel.is_absolute() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return Err(format!("script path {path:?} must be relative, without '..'"));
    }
    let full = scripts_dir.join(rel);
    let source = std::fs::read_to_string(&full).map_err(|e| format!("reading {}: {e}", full.display()))?;
    let found = crate::inspect::sha256_hex(&source);
    if found != sha256 {
        return Err(format!(
            "{} is not the file copied when the experiment was created (SHA-256 {found}, recorded {sha256})",
            full.display()
        ));
    }
    Ok(source)
}

/// The message of a load error as the UI shows it.
pub fn error_text(e: &ControlError) -> String {
    match e {
        ControlError::Script { message, .. } | ControlError::InvalidArgument { message } => message.clone(),
        e => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use chibio_api::vars::{Value, VarType};

    use super::*;

    fn std_library() -> Arc<ScriptLibrary> {
        ScriptLibrary::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts"))
    }

    #[test]
    fn read_script_checks_path_and_hash() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("std")).unwrap();
        std::fs::write(d.path().join("std/a.rhai"), "let x = 1;").unwrap();
        let sha = crate::inspect::sha256_hex("let x = 1;");
        assert_eq!(read_script(d.path(), "std/a.rhai", &sha).unwrap(), "let x = 1;");
        assert!(read_script(d.path(), "std/a.rhai", &"0".repeat(64)).unwrap_err().contains("not the file copied"));
        assert!(read_script(d.path(), "../a.rhai", &sha).unwrap_err().contains("relative"));
        assert!(read_script(d.path(), "std/b.rhai", &sha).unwrap_err().contains("reading"));
    }

    #[test]
    fn the_library_lists_every_script_with_its_declarations() {
        let lib = std_library();
        let entries = lib.list();
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence", "legacy_control", "pump3_manual", "pump4_manual", "stirring_monitor"],
            "standard set first, then by path"
        );
        assert!(entries.iter().all(|e| e.mtime.0 > 0));
        let infos: Vec<(String, ScriptInfo)> =
            entries.iter().map(|e| (e.name.clone(), lib.info(&e.path).unwrap())).collect();
        assert!(infos.iter().all(|(_, i)| i.error.is_none()), "{infos:#?}");
        let std: Vec<&str> = infos.iter().filter(|(_, i)| i.standard).map(|(n, _)| n.as_str()).collect();
        assert_eq!(std, ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence"]);
        let get = |n: &str| &infos.iter().find(|(m, _)| m == n).unwrap().1;
        assert_eq!(entries.iter().find(|e| e.name == "od").unwrap().path, "std/od.rhai");
        assert_eq!(get("od").needs, ["chemostat", "thermostat"]);
        assert_eq!(get("turbidostat").needs, ["chemostat", "od"]);
        assert_eq!(get("thermostat").owns, ["heater"]);
        assert_eq!(get("chemostat").owns, ["stir", "pump1", "pump2"]);
        assert!(get("chemostat").title == "Chemostat" && !get("chemostat").description.is_empty());

        // Every declared variable carries the presentation the UI needs.
        for (_, i) in &infos {
            for m in &i.variables {
                assert!(m.label.is_some() && m.group.is_some(), "{}: label/group missing", m.name);
            }
        }
        let var = |s: &str, v: &str| {
            let n = format!("{s}.{v}");
            get(s).variables.iter().find(|m| m.name.as_str() == n).unwrap().clone()
        };
        let led = var("legacy_control", "light_led");
        assert_eq!(led.ty, VarType::String);
        assert!(led.choices.contains(&Value::from("LEDD")));
        assert!(var("od", "window").advanced);
        assert!(!var("od", "true_od").advanced);
        assert_eq!(var("thermostat", "target").unit.as_deref(), Some("°C"));
        assert!(var("chemostat", "pump1_rate").writable);
        // Every string setting of the standard scripts with a fixed vocabulary has
        // choices. `chemostat.pump1_plan` is free-form (a list of rates one script
        // writes for another), not a setting picked from a vocabulary.
        const FREE_FORM: &[&str] = &["chemostat.pump1_plan"];
        for (_, i) in &infos {
            for m in i.variables.iter().filter(|m| m.writable && m.ty == VarType::String) {
                if FREE_FORM.contains(&m.name.as_str()) {
                    continue;
                }
                assert!(!m.choices.is_empty(), "{} has no choices", m.name);
            }
        }
    }

    #[test]
    fn a_broken_library_file_is_listed_with_its_error() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("sub/ok.rhai"), "own([\"stir\"]);\n").unwrap();
        std::fs::write(dir.path().join("bad.rhai"), "let x = ;").unwrap();
        std::fs::write(dir.path().join("Bad Name.rhai"), "").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "x").unwrap();
        let lib = ScriptLibrary::new(dir.path());
        let entries = lib.list();
        let by: Vec<(&str, &str, bool)> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.path.as_str(), lib.info(&e.path).unwrap().error.is_some()))
            .collect();
        assert_eq!(by, [("Bad Name", "Bad Name.rhai", true), ("bad", "bad.rhai", true), ("ok", "sub/ok.rhai", false)]);
        let ok = lib.info("sub/ok.rhai").unwrap();
        assert_eq!(ok.owns, ["stir"]);
        assert_eq!(ok.title, "ok");
        // Paths outside the library, and files that are not scripts.
        assert!(matches!(lib.info("../x.rhai"), Err(ControlError::InvalidArgument { .. })));
        assert!(matches!(lib.info("/etc/x.rhai"), Err(ControlError::InvalidArgument { .. })));
        assert!(matches!(lib.info("notes.txt"), Err(ControlError::NotFound { .. })));
        assert!(matches!(lib.info("missing.rhai"), Err(ControlError::NotFound { .. })));
    }

    #[test]
    fn the_system_library_comes_first_and_cannot_be_shadowed() {
        let sys = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::create_dir(sys.path().join("std")).unwrap();
        std::fs::write(sys.path().join("std/a.rhai"), "own([\"stir\"]);\n").unwrap();
        std::fs::create_dir(user.path().join("std")).unwrap();
        std::fs::write(user.path().join("std/a.rhai"), "own([\"heater\"]);\n").unwrap();
        std::fs::create_dir(user.path().join("mine")).unwrap();
        std::fs::write(user.path().join("mine/b.rhai"), "own([\"heater\"]);\n").unwrap();
        let lib = ScriptLibrary::with_system(Some(sys.path().to_path_buf()), user.path().to_path_buf());
        let paths: Vec<String> = lib.list().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["mine/b.rhai", "std/a.rhai"], "the user's std/a.rhai is not listed");
        assert_eq!(lib.info("std/a.rhai").unwrap().owns, ["stir"], "the system file wins");
        assert_eq!(lib.info("mine/b.rhai").unwrap().owns, ["heater"]);
        let files: Vec<PathBuf> = walk_roots(lib.roots()).into_iter().map(|(full, _)| full).collect();
        assert_eq!(files, [user.path().join("mine/b.rhai"), sys.path().join("std/a.rhai")]);
    }

    #[test]
    fn script_info_is_cached_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rhai");
        std::fs::write(&file, "describe(#{ title: \"One\" });\n").unwrap();
        let lib = ScriptLibrary::new(dir.path());
        assert_eq!(lib.info("a.rhai").unwrap().title, "One");
        assert_eq!(lib.info("a.rhai").unwrap().title, "One");
        assert_eq!(lib.compilations(), 1, "the second call is served from the cache");

        // Same size, new modification time: compiled again.
        std::fs::write(&file, "describe(#{ title: \"Two\" });\n").unwrap();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options().write(true).open(&file).unwrap().set_modified(later).unwrap();
        assert_eq!(lib.info("a.rhai").unwrap().title, "Two");
        assert_eq!(lib.compilations(), 2);
        let mtime = lib.list()[0].mtime;
        assert_eq!(mtime, mtime_ms(later));

        // A new script the first may refer to invalidates it too.
        std::fs::write(dir.path().join("b.rhai"), "").unwrap();
        lib.info("a.rhai").unwrap();
        assert_eq!(lib.compilations(), 3);
        lib.info("a.rhai").unwrap();
        assert_eq!(lib.compilations(), 3);
    }

    #[test]
    fn a_configuration_is_checked_against_the_library() {
        let lib = std_library();
        let spec = |name: &str, path: &str| ScriptSpec { name: name.into(), path: path.into() };
        let ok = lib.check_config(&RunConfig::standard());
        assert!(ok.check.errors.is_empty() && ok.refusal().is_none(), "{:?}", ok.check);
        assert_eq!(ok.sources.len(), RunConfig::standard().scripts.len());

        let od_alone = RunConfig { scripts: vec![spec("od", "std/od.rhai")] };
        let c = lib.check_config(&od_alone);
        assert!(c.check.errors.iter().any(|e| e.message.contains("needs the script `chemostat`")), "{:?}", c.check);
        assert!(c.load_error.is_none());

        let missing = RunConfig { scripts: vec![spec("x", "std/missing.rhai"), spec("y", "../x.rhai")] };
        let c = lib.check_config(&missing);
        assert_eq!(c.check.errors.len(), 2, "{:?}", c.check);
        assert!(matches!(c.refusal(), Some(ControlError::Script { script, .. }) if script == "x"));
    }
}
