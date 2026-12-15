//! The **real** variable declarations: the standard variables of the reactor
//! process (`chibio_control::adapters::vars`) and the declarations of the
//! standard scripts in `scripts/std/`, obtained by loading the scripts with
//! the real `ScriptHost`. The fake reactor of the other tests is built from
//! these, so the fakes cannot drift from the scripts.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use chibio_api::control::RunConfig;
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, VarKind, VarMeta};
use chibio_clock::{Clock, EpochMs, VirtualClock};
use chibio_control::adapters::HealthRegistry;
use chibio_control::adapters::vars::{DeviceFacts, declare_standard, standard_vars};
use chibio_control::runtime::{RuntimeEnv, ScriptHost};
use chibio_control::store::Store;

use super::repo_root;

/// Every script of the standard library: `(name, library path)`.
pub const STD_SCRIPTS: &[(&str, &str)] = &[
    ("thermostat", "std/thermostat.rhai"),
    ("chemostat", "std/chemostat.rhai"),
    ("od", "std/od.rhai"),
    ("turbidostat", "std/turbidostat.rhai"),
];

/// A script host without hardware (it only validates).
pub fn host() -> ScriptHost {
    let clock: Arc<dyn Clock> = VirtualClock::new(EpochMs(1_800_000_000_000));
    let safety = SafetyConfig::default();
    let store = Store::new(clock.clone());
    declare_standard(
        &store,
        &safety,
        &DeviceFacts { id: "dev".into(), slot: "M0".into(), led_version: 1, boot_epoch: 1 },
    )
    .expect("standard variables");
    ScriptHost::new(RuntimeEnv::new(store, clock, HealthRegistry::new()))
}

/// The source of a library script (`std/od.rhai`).
pub fn library_source(path: &str) -> String {
    let p: PathBuf = repo_root().join("scripts").join(path);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// The source of a script of a run configuration.
pub fn source_of(spec: &chibio_api::control::ScriptSpec) -> String {
    library_source(&spec.path)
}

/// What one script declared.
#[derive(Clone, Debug)]
pub struct Decl {
    /// Exports and options, owner `script:<name>`.
    pub vars: Vec<VarMeta>,
    /// Owned raw namespaces.
    pub owns: Vec<String>,
}

/// Loads the scripts of `config` with the real host: the same validation as
/// `ReactorControl::configure` (syntax, top-level rules, ownership conflicts).
pub fn validate(config: &RunConfig) -> Result<BTreeMap<String, Decl>, chibio_api::control::ControlError> {
    let pairs: Vec<(String, String)> = config.scripts.iter().map(|s| (s.name.clone(), source_of(s))).collect();
    let infos = host().validate(&pairs)?;
    Ok(infos.into_iter().map(|i| (i.name, Decl { vars: i.decl.vars, owns: i.decl.owns })).collect())
}

/// A run configuration of library scripts by name.
pub fn config_of(names: &[&str]) -> RunConfig {
    let scripts = names
        .iter()
        .map(|n| {
            let path = STD_SCRIPTS.iter().find(|(s, _)| s == n).unwrap_or_else(|| panic!("no std script {n}")).1;
            chibio_api::control::ScriptSpec {
                name: n.to_string(),
                path: path.to_string(),
            }
        })
        .collect();
    RunConfig { scripts }
}

/// The declarations of the std scripts.
pub fn all_decls() -> &'static BTreeMap<String, Decl> {
    static D: OnceLock<BTreeMap<String, Decl>> = OnceLock::new();
    D.get_or_init(|| {
        let names: Vec<&str> = STD_SCRIPTS.iter().map(|(n, _)| *n).collect();
        validate(&config_of(&names)).unwrap_or_else(|e| panic!("the standard scripts do not load: {e}"))
    })
}

/// The standard (non-script) variables of a reactor process.
pub fn standard() -> Vec<VarMeta> {
    standard_vars(
        &SafetyConfig::default(),
        &DeviceFacts { id: "dev".into(), slot: "M0".into(), led_version: 2, boot_epoch: 1 },
    )
}

/// All metas of a reactor with the given scripts loaded: standard variables
/// (raw resources owned by the scripts that `own` them) plus the scripts'
/// exports and options. Setpoint maxima are capped like the store does.
pub fn metas(config: &RunConfig) -> Result<Vec<VarMeta>, chibio_api::control::ControlError> {
    let decls = validate(config)?;
    let cap = chibio_api::safety::MAX_SETPOINT_C;
    let mut out = standard();
    for m in &mut out {
        if matches!(m.kind, VarKind::Raw | VarKind::RawConfig) {
            let ns = m.name.group().unwrap_or("").to_string();
            if let Some((script, _)) = decls.iter().find(|(_, d)| d.owns.contains(&ns)) {
                m.owner = Owner::Script(script.clone());
            }
        }
    }
    for spec in &config.scripts {
        for mut m in decls[&spec.name].vars.clone() {
            if m.role.is_some() {
                m.max = Some(m.max.map_or(cap, |x| x.min(cap)));
            }
            out.push(m);
        }
    }
    Ok(out)
}
