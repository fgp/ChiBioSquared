//! The script library as the supervisor serves it (docs/rpc-methods.md,
//! supervisor `library` and `script_info`; docs/controlscripts.md,
//! "describe, needs and the script library").
//!
//! `library` lists the files only (paths, names, modification times), so its
//! answer stays small; `script_info` loads one file's top level (no side
//! effects, nothing attached, no hardware) on a script host of its own and
//! caches the result per file, keyed by the file's size and modification
//! time: compiling a script costs a noticeable fraction of a second on the
//! BeagleBone, and the web asks for every script whenever it shows the
//! library.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use chibio_api::control::{ControlError, ControlResult, LibraryEntry, RunConfig, ScriptInfo};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::is_identifier;
use chibio_clock::{EpochMs, SystemClock};

use crate::adapters::HealthRegistry;
use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::runtime::{RuntimeEnv, ScriptHost};
use crate::store::Store;

/// Deepest directory level scanned below the library root (`std/custom/`).
pub const MAX_DEPTH: usize = 3;

/// The `.rhai` files below `root` (at most [`MAX_DEPTH`] levels, hidden
/// entries skipped), sorted by path: `(full path, path under root)`.
pub fn walk(root: &Path) -> Vec<(PathBuf, PathBuf)> {
    let mut out = Vec::new();
    walk_in(root, Path::new(""), 1, &mut out);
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
    len: u64,
    mtime: Option<SystemTime>,
    /// The other scripts' names it may refer to (adding a file can make a
    /// script that failed load).
    others: Vec<String>,
}

/// See the module docs. Shared by the supervisor's servers; cheap to call
/// concurrently (the cache lock is not held while compiling).
pub struct ScriptLibrary {
    root: PathBuf,
    host: ScriptHost,
    cache: Mutex<HashMap<String, (Key, ScriptInfo)>>,
    /// Compilations done (tests: the cache works).
    compiled: std::sync::atomic::AtomicU64,
}

impl ScriptLibrary {
    /// The library under `root` (`<data-root>/scripts`).
    pub fn new(root: impl Into<PathBuf>) -> ControlResult<Arc<ScriptLibrary>> {
        // A host without hardware: loading a script's top level only
        // declares; the standard variables are there so that a script that
        // refers to them loads as it would in a reactor.
        let clock = SystemClock::shared();
        let store = Store::new(clock.clone());
        let facts = DeviceFacts { id: String::new(), slot: String::new(), led_version: 1, boot_epoch: 0 };
        declare_standard(&store, &SafetyConfig::default(), &facts)?;
        let host = ScriptHost::new(RuntimeEnv::new(store, clock, HealthRegistry::new()));
        Ok(Arc::new(ScriptLibrary {
            root: root.into(),
            host,
            cache: Mutex::new(HashMap::new()),
            compiled: Default::default(),
        }))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `library`: the standard set first (in the order of
    /// [`RunConfig::standard`]), then by path.
    pub fn list(&self) -> Vec<LibraryEntry> {
        let order: Vec<String> = RunConfig::standard().scripts.into_iter().map(|s| s.name).collect();
        let mut out: Vec<LibraryEntry> = walk(&self.root)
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

    /// `script_info`: one file's declarations. A file that does not load
    /// answers with [`ScriptInfo::error`] set; `NotFound` for a path that is
    /// not a library script, `InvalidArgument` for one that leaves the
    /// library.
    pub fn info(&self, path: &str) -> ControlResult<ScriptInfo> {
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
        let full = self.root.join(rel);
        let meta = std::fs::metadata(&full).map_err(|_| not_found())?;
        if !meta.is_file() {
            return Err(not_found());
        }
        let name = stem(rel);
        // Every file's stem is a namespace the others may refer to.
        let mut others: Vec<String> = walk(&self.root)
            .iter()
            .map(|(_, r)| stem(r))
            .filter(|s| is_identifier(s) && *s != name)
            .collect();
        others.sort();
        others.dedup();
        let key = Key { len: meta.len(), mtime: meta.modified().ok(), others };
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
            exports: Vec::new(),
            error: None,
        };
        let loaded = std::fs::read_to_string(full)
            .map_err(|e| format!("reading {}: {e}", full.display()))
            .and_then(|src| self.host.inspect(name, &src, others).map_err(|e| error_text(&e)));
        match loaded {
            Ok(i) => {
                let d = i.decl;
                info.title = d.title.unwrap_or_else(|| name.to_string());
                info.description = d.description.unwrap_or_default();
                info.standard = d.standard;
                info.needs = d.needs;
                info.owns = d.owns;
                info.exports = d.vars;
            }
            Err(e) => info.error = Some(e),
        }
        info
    }
}

/// A describer for [`ExperimentStore::create_experiment`](crate::storage::ExperimentStore::create_experiment)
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
        exports: Vec::new(),
        error: Some("not described (test)".into()),
    }
}

/// The message of a load error as the UI shows it.
pub(crate) fn error_text(e: &ControlError) -> String {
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
        ScriptLibrary::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts")).unwrap()
    }

    #[test]
    fn the_library_lists_every_script_with_its_declarations() {
        let lib = std_library();
        let entries = lib.list();
        let names: Vec<&str> = entries.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence", "legacy_control"],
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
            for m in &i.exports {
                assert!(m.label.is_some() && m.group.is_some(), "{}: label/group missing", m.name);
            }
        }
        let var = |s: &str, v: &str| {
            let n = format!("{s}.{v}");
            get(s).exports.iter().find(|m| m.name.as_str() == n).unwrap().clone()
        };
        let led = var("legacy_control", "light_led");
        assert_eq!(led.ty, VarType::String);
        assert!(led.choices.contains(&Value::from("LEDD")));
        assert!(var("od", "window").advanced);
        assert!(!var("od", "true_od").advanced);
        assert_eq!(var("thermostat", "target").unit.as_deref(), Some("°C"));
        assert!(var("chemostat", "pump1_rate").writable);
        // Every string setting of the standard scripts with a fixed vocabulary has choices.
        for (_, i) in &infos {
            for m in i.exports.iter().filter(|m| m.writable && m.ty == VarType::String) {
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
        let lib = ScriptLibrary::new(dir.path()).unwrap();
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
    fn script_info_is_cached_until_the_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.rhai");
        std::fs::write(&file, "describe(#{ title: \"One\" });\n").unwrap();
        let lib = ScriptLibrary::new(dir.path()).unwrap();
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
}
