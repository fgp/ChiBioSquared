//! A script's top level alone, to read its declarations (the script library,
//! the configuration checks; docs/controlscripts.md, "describe, needs and
//! the script library"). Loading the top level has no side effects: it only
//! declares.

use std::collections::HashMap;
use std::sync::Arc;

use chibio_api::control::{ControlError, ControlResult};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value, VarMeta};
use chibio_clock::{EpochMs, SystemClock};
use sha2::{Digest, Sha256};

use crate::engine::{Declarations, load, namespaces};
use crate::stdvars::{DeviceFacts, standard_vars};
use crate::{Limits, ScriptEnv, Vars};

/// A loaded (validated) script.
#[derive(Clone, Debug, PartialEq)]
pub struct ScriptInfo {
    pub name: String,
    /// SHA-256 (lowercase hex) of the source.
    pub sha256: String,
    pub decl: Declarations,
}

/// SHA-256 of a script's source, lowercase hex.
pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// The error of a script that does not load.
pub fn script_err(name: &str, e: impl std::fmt::Display) -> ControlError {
    ControlError::Script {
        script: name.to_string(),
        message: e.to_string(),
    }
}

/// Loads one script's top level alone in `env`, without side effects, to
/// read its declarations. `others`: the names of the other scripts it may
/// refer to.
pub fn inspect(env: &Arc<ScriptEnv>, name: &str, src: &str, others: &[String]) -> ControlResult<ScriptInfo> {
    let mut names: Vec<String> = others.to_vec();
    names.push(name.to_string());
    let ns = namespaces(&names);
    let c = load(name, src, env, &ns).map_err(|e| script_err(name, e))?;
    Ok(ScriptInfo {
        name: name.to_string(),
        sha256: sha256_hex(src),
        decl: c.decl.clone(),
    })
}

/// Variables with their defaults, never written: what a script's top level
/// sees outside a reactor.
pub struct MetaVars(HashMap<String, VarMeta>);

impl MetaVars {
    pub fn new(vars: Vec<VarMeta>) -> MetaVars {
        MetaVars(vars.into_iter().map(|m| (m.name.as_str().to_string(), m)).collect())
    }

    /// The standard variables of a reactor with the default safety
    /// configuration.
    pub fn standard() -> MetaVars {
        let facts = DeviceFacts { id: String::new(), slot: String::new(), led_version: 1, boot_epoch: 0 };
        MetaVars::new(standard_vars(&SafetyConfig::default(), &facts))
    }
}

impl Vars for MetaVars {
    fn get_entry(&self, name: &str) -> ControlResult<(Value, Option<EpochMs>)> {
        self.0
            .get(name)
            .map(|m| (m.default.clone(), None))
            .ok_or_else(|| ControlError::UnknownVariable { name: name.to_string() })
    }

    fn check_write(&self, name: &str, _value: Value, _script: &str) -> ControlResult<Value> {
        // (Unreachable: a top level does not write.)
        Err(ControlError::ReadOnly { name: name.to_string(), reason: "not writable here".into() })
    }

    fn owner_of(&self, _ns: &str) -> Option<Owner> {
        // (Unreachable: only timed actions ask, and a top level has none.)
        None
    }
}

/// Loads scripts' top levels outside a reactor: no hardware, the standard
/// variables at their defaults, default limits.
pub struct Inspector {
    env: Arc<ScriptEnv>,
}

impl Default for Inspector {
    fn default() -> Self {
        Inspector::new()
    }
}

impl Inspector {
    pub fn new() -> Inspector {
        Inspector {
            env: Arc::new(ScriptEnv::new(SystemClock::shared(), Arc::new(MetaVars::standard()), Limits::default())),
        }
    }

    /// See [`inspect`].
    pub fn inspect(&self, name: &str, src: &str, others: &[String]) -> ControlResult<ScriptInfo> {
        inspect(&self.env, name, src, others)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_top_level_declares_and_reads_the_standard_variables() {
        let i = Inspector::new();
        let src = r#"
describe(#{ title: "T", standard: true });
own(["heater"]);
needs(["other"]);
export("target", #{ default: 30.0, min: 0.0, max: 50.0, direction: "bidirectional" });
const MAX = hw.heater.duty + 1.0;
on(every(5), "tick");
on(updated("other.x"), "tick");
fn tick(info) { hw.heater.duty = 0.1; }
"#;
        let info = i.inspect("t", src, &["other".into()]).unwrap();
        assert_eq!(info.sha256, sha256_hex(src));
        let d = info.decl;
        assert_eq!((d.title.as_deref(), d.standard), (Some("T"), true));
        assert_eq!(d.owns, ["heater"]);
        assert_eq!(d.needs, ["other"]);
        assert_eq!(d.vars.len(), 1);
        assert_eq!(d.events.len(), 2);
    }

    #[test]
    fn top_level_errors_are_load_errors() {
        let i = Inspector::new();
        let err = |src: &str| match i.inspect("t", src, &[]) {
            Err(ControlError::Script { script, message }) => {
                assert_eq!(script, "t");
                message
            }
            r => panic!("{r:?}"),
        };
        assert!(err("let x = ;").starts_with("syntax error"));
        assert!(err("let x = 1;").contains("top-level `let`"));
        assert!(err("hw.heater.duty = 0.5;").contains("not allowed at the top level"));
        assert!(err("const T = hw.temp.ir;").contains("no value yet"));
        assert!(err("const T = hw.nothing.x;").contains("unknown variable"));
        assert!(err("now();").contains("not available at the top level"));
        assert!(err("on(every(1), \"missing\");").contains("does not exist"));
        assert!(matches!(i.inspect("Bad", "", &[]), Err(ControlError::Script { .. })));
    }
}
