//! System defaults of script settings (design.md 7.13): one value per
//! variable name (`chemostat.flow`), kept in `<root>/state/script_defaults.json`
//! and set in each reactor at its first start in an experiment, as a user's
//! writes ([`crate::lifecycle`]). Only `input` and `bidirectional` exports of
//! a library script may have one.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chibio_api::control::{ControlError, ControlResult};
use chibio_api::safety::{MAX_SETPOINT_C, MIN_SETPOINT_C};
use chibio_api::vars::{VarKind, VarMeta, VarName, VarRole, VarType, Value};
use chibio_script::library::ScriptLibrary;

use crate::storage::{Io, StorageError};

/// The defaults, by variable name.
pub type Defaults = BTreeMap<VarName, Value>;

/// `<data_root>/state/script_defaults.json`.
pub fn path(data_root: &Path) -> PathBuf {
    data_root.join("state").join("script_defaults.json")
}

/// The file of the defaults; reads and writes are serialised.
pub struct DefaultsFile {
    path: PathBuf,
    io: Io,
    lock: Mutex<()>,
}

fn internal(e: impl std::fmt::Display) -> ControlError {
    ControlError::Internal { message: e.to_string() }
}

impl DefaultsFile {
    pub fn new(data_root: &Path) -> DefaultsFile {
        DefaultsFile { path: path(data_root), io: Io::new(), lock: Mutex::new(()) }
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read(&self) -> ControlResult<Defaults> {
        match crate::storage::io::read_json::<Defaults>(&self.path) {
            Ok(d) => Ok(d),
            Err(StorageError::NotFound(_)) => Ok(Defaults::new()),
            Err(e) => Err(internal(e)),
        }
    }

    /// Every default (a missing file: none).
    pub fn all(&self) -> ControlResult<Defaults> {
        let _g = self.guard();
        self.read()
    }

    /// `get_default`.
    pub fn get(&self, name: &VarName) -> ControlResult<Option<Value>> {
        Ok(self.all()?.remove(name))
    }

    /// `set_default`: `Some` is checked against the library ([`check`]) and
    /// stored as the variable's type; `None` removes the entry (always
    /// allowed).
    pub fn set(&self, library: &ScriptLibrary, name: VarName, value: Option<Value>) -> ControlResult<()> {
        let value = match value {
            Some(v) => Some(check(library, &name, v).map_err(|message| ControlError::InvalidArgument { message })?),
            None => None,
        };
        let _g = self.guard();
        let mut all = self.read()?;
        let changed = match value {
            Some(v) => all.insert(name, v.clone()).as_ref() != Some(&v),
            None => all.remove(&name).is_some(),
        };
        if changed {
            if let Some(dir) = self.path.parent() {
                self.io.create_dir_all(dir).map_err(internal)?;
            }
            let bytes = crate::storage::io::to_json_pretty(&self.path, &all).map_err(internal)?;
            self.io.write_atomic(&self.path, &bytes).map_err(internal)?;
        }
        Ok(())
    }
}

/// Checks a default for `name` against the library: some script of the
/// name's namespace declares it, every such declaration is an `input` or
/// `bidirectional` export, and the value fits each as a write would (type,
/// `choices`, range, the set-point cap). The value as stored (an int for
/// a float variable becomes a float), or why not.
pub fn check(library: &ScriptLibrary, name: &VarName, value: Value) -> Result<Value, String> {
    let script = name.namespace();
    let infos: Vec<_> = library
        .list()
        .into_iter()
        .filter(|e| e.name == script)
        .filter_map(|e| library.info(&e.path).ok())
        .filter(|i| i.error.is_none())
        .collect();
    if infos.is_empty() {
        return Err(format!("{name}: there is no script {script} in the library"));
    }
    let decls: Vec<&VarMeta> = infos.iter().flat_map(|i| i.exports.iter()).filter(|m| &m.name == name).collect();
    if decls.is_empty() {
        return Err(format!("{name}: the script {script} declares no such variable"));
    }
    let mut out = value;
    for m in decls {
        if !matches!(m.kind, VarKind::Input | VarKind::Bidirectional) {
            return Err(format!("{name} is not a setting (only inputs and bidirectional variables have defaults)"));
        }
        out = fits(m, out)?;
    }
    Ok(out)
}

/// `value` coerced as a write to `meta` would be (the reactor's store), or
/// why it does not fit.
fn fits(meta: &VarMeta, value: Value) -> Result<Value, String> {
    let name = &meta.name;
    let v = match (meta.ty, value) {
        (VarType::Float, Value::Float(x)) => Value::Float(x),
        (VarType::Float, Value::Int(i)) => Value::Float(i as f64),
        (VarType::Int, Value::Int(i)) => Value::Int(i),
        (VarType::Int, Value::Float(x)) if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.0e15 => Value::Int(x as i64),
        (VarType::Bool, v @ Value::Bool(_)) => v,
        (VarType::String, v @ Value::String(_)) => v,
        (ty, got) => return Err(format!("{name} is a {ty:?}, not a {:?}", got.var_type()).to_lowercase()),
    };
    if let Value::Float(x) = v {
        if !x.is_finite() {
            return Err(format!("{name}: non-finite value {x}"));
        }
    }
    if !meta.choices.is_empty() && !meta.choices.contains(&v) {
        return Err(format!("{name} {}", chibio_api::vars::choices_text(&meta.choices)));
    }
    let (mut lo, mut hi) = (meta.min, meta.max);
    if meta.role == Some(VarRole::TemperatureSetpoint) {
        lo = Some(lo.unwrap_or(MIN_SETPOINT_C).clamp(MIN_SETPOINT_C, MAX_SETPOINT_C));
        hi = Some(hi.unwrap_or(MAX_SETPOINT_C).clamp(MIN_SETPOINT_C, MAX_SETPOINT_C));
    }
    if let Some(x) = v.as_f64() {
        if lo.is_some_and(|m| x < m) || hi.is_some_and(|m| x > m) {
            return Err(format!(
                "{name} = {x} is out of range: {}",
                chibio_api::vars::range_text(lo, hi, meta.unit.as_deref())
            ));
        }
    }
    Ok(v)
}

/// The defaults of the scripts named `scripts` (by namespace).
pub fn for_scripts<'a>(all: &'a Defaults, scripts: &[String]) -> Vec<(&'a VarName, &'a Value)> {
    all.iter().filter(|(n, _)| scripts.iter().any(|s| s == n.namespace())).collect()
}
