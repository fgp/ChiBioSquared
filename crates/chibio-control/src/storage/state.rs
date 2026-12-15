//! The saved state of a device in an experiment, for the API
//! (`ControlService::experiment_state`): its scripts, when they were switched
//! on, and all variables. Read from the experiment database alone, so it works
//! for ended experiments.

use std::collections::BTreeMap;
use std::path::Path;

use chibio_api::control::{
    ControlError, ControlResult, ExperimentScript, ReactorSavedState, RecordFilter, RunConfig, SavedVariable, ScriptRun, ScriptTime,
};
use chibio_api::data::{Record, RecordBody, events};
use chibio_api::ids::DeviceId;
use chibio_api::stream::keys;
use chibio_api::vars::{Value, VarKind, VarMeta, VarName};
use serde::{Deserialize, Serialize};

use super::ClockCorrections;
use super::db::DbReader;
use chibio_store_read::DbError;

use crate::runtime::ScriptInfo;

/// A database error as the API reports it.
fn err(e: DbError) -> ControlError {
    match e {
        DbError::Invalid(message) => ControlError::InvalidArgument { message },
        DbError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        DbError::Timeout(d) => ControlError::Timeout { message: format!("query timed out after {d:?}") },
        e => ControlError::Io { message: e.to_string() },
    }
}

/// What the `joined` event says about each script besides its hash.
#[derive(Serialize, Deserialize)]
struct Described {
    title: Option<String>,
    description: Option<String>,
    vars: Vec<VarMeta>,
}

/// The `info` field of the `joined` event.
pub fn describe(infos: &[ScriptInfo]) -> serde_json::Value {
    let one = |i: &ScriptInfo| Described {
        title: i.decl.title.clone(),
        description: i.decl.description.clone(),
        vars: i.decl.vars.iter().filter(|m| m.kind != VarKind::Event).cloned().collect(),
    };
    infos.iter().map(|i| (i.name.clone(), serde_json::json!(one(i)))).collect::<serde_json::Map<_, _>>().into()
}

/// The saved state of `device`; no scripts if it did not join. The scripts
/// are named by their file in the experiment's copy of the library; their
/// source is not part of the state, which travels over the command queue
/// (scripts never do).
pub fn from_db(db_path: &Path, device: &DeviceId) -> ControlResult<ReactorSavedState> {
    let db = DbReader::open(db_path).map_err(err)?;
    let scripts_dir = chibio_store_read::scripts_dir(db_path.parent().unwrap_or(Path::new(".")));
    let scripts = db.run_config(device).map_err(err)?.map(|c| c.scripts).unwrap_or_default();
    let corrections = ClockCorrections::from_segments(&db.segments(device).map_err(err)?);
    let filter = RecordFilter {
        events: [events::JOINED, events::SCRIPT_ACTIVATED, events::SCRIPT_DEACTIVATED].map(String::from).to_vec(),
        ..Default::default()
    };
    let records = db.query_records(device, 0, None, &filter, usize::MAX >> 1).map_err(err)?;
    let saved_at = db.state_commit(device).map_err(err)?.map(|c| c.written_at);
    let mut values: BTreeMap<VarName, Value> = BTreeMap::new();
    let mut states: BTreeMap<String, serde_json::Map<String, serde_json::Value>> = BTreeMap::new();
    for e in db.state(device).map_err(err)? {
        if let Some(n) = keys::var_name(&e.key) {
            if let (Ok(n), Some(v)) = (VarName::new(n), e.value.as_scalar()) {
                values.insert(n, v);
            }
        } else if let Some((script, field)) = e.key.strip_prefix(keys::SCRIPT).and_then(|r| r.split_once('/')) {
            states.entry(script.to_string()).or_default().insert(field.to_string(), e.value.to_json());
        }
    }
    let mut described = serde_json::Map::new();
    for r in &records {
        if let Some((events::JOINED, data)) = event(r)
            && let Some(info) = data["info"].as_object()
        {
            described = info.clone();
        }
    }
    let mut out: Vec<ExperimentScript> = scripts
        .into_iter()
        .map(|s| {
            let d: Option<Described> = described.remove(&s.name).and_then(|v| serde_json::from_value(v).ok());
            let (title, description, metas) = match d {
                Some(d) => (d.title, d.description, d.vars),
                None => (None, None, Vec::new()),
            };
            ExperimentScript {
                title: title.unwrap_or_else(|| s.name.clone()),
                description: description.unwrap_or_default(),
                runs: runs(&s.name, &records, &corrections),
                variables: take_variables(&s.name, metas, &mut values),
                state: states.remove(&s.name).unwrap_or_default(),
                file: scripts_dir.join(&s.path).display().to_string(),
                name: s.name,
                path: s.path,
                sha256: s.sha256,
            }
        })
        .collect();
    let standard: Vec<String> = RunConfig::standard().scripts.into_iter().map(|s| s.name).collect();
    out.sort_by_key(|s| standard.iter().position(|n| *n == s.name).unwrap_or(standard.len()));
    Ok(ReactorSavedState { device: device.clone(), saved_at, scripts: out, variables: values })
}

/// Moves the variables of `script` out of `values`: the described ones in
/// declaration order, then any others.
fn take_variables(script: &str, metas: Vec<VarMeta>, values: &mut BTreeMap<VarName, Value>) -> Vec<SavedVariable> {
    let mut out = Vec::new();
    for m in metas {
        if let Some(value) = values.remove(&m.name) {
            out.push(SavedVariable { name: m.name.clone(), value, meta: Some(m) });
        }
    }
    let rest: Vec<VarName> = values.keys().filter(|n| n.namespace() == script).cloned().collect();
    for name in rest {
        if let Some(value) = values.remove(&name) {
            out.push(SavedVariable { name, value, meta: None });
        }
    }
    out
}

fn event(r: &Record) -> Option<(&str, &serde_json::Value)> {
    match &r.body {
        RecordBody::Event { event, data } => Some((event, data)),
        _ => None,
    }
}

/// When `script` was switched on and off. A switch-off that was not recorded
/// (a crash right after it) leaves the run open until the next one.
fn runs(script: &str, records: &[Record], corrections: &ClockCorrections) -> Vec<ScriptRun> {
    let mut out: Vec<ScriptRun> = Vec::new();
    for r in records {
        let Some((event, data)) = event(r) else { continue };
        if data["script"].as_str() != Some(script) {
            continue;
        }
        let t = corrections.apply(r);
        let at = ScriptTime { t_wall: t.t_wall, t_exp: t.t_exp, uncertain: t.state.is_tentative() };
        let open = out.last_mut().filter(|x| x.off.is_none());
        match (event, open) {
            (events::SCRIPT_ACTIVATED, None) => out.push(ScriptRun { on: at, off: None, off_by: None }),
            (events::SCRIPT_DEACTIVATED, Some(run)) => {
                run.off = Some(at);
                run.off_by = data["by"].as_str().map(String::from);
            }
            _ => {}
        }
    }
    out
}
