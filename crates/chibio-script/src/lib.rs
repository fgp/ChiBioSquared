//! # chibio-script
//!
//! The Rhai engine of Chi.Bio's control scripts and the loader of a
//! script's top level (docs/controlscripts.md; docs/proposal-rpc-redesign.md
//! 6.3), without the reactor's runtime, adapters or HAL. The reactor
//! (`chibio-control`) runs scripts with it: it builds each script's engine
//! here and runs the handlers, timers and threads itself. A non-RT process
//! (the manager) parses scripts with it: declarations, configuration
//! checks, the script library.
//!
//! Modules:
//! * [`engine`]: one script's engine: limits, the registered API, the
//!   device-variable resolver, `state`, the load phase ([`engine::load`]).
//!   The API's functions check their arguments and queue their effects in
//!   the run ([`engine::RunInfo`]); the reactor applies them when the run
//!   commits.
//! * [`inspect`]: a script's top level alone, to read its declarations.
//! * [`check`]: the checks of a reactor's set of scripts (`validate_config`).
//! * [`library`]: the script library, its roots and the system scripts.
//! * [`stdvars`]: the standard variables a script sees.
//! * [`convert`], [`state`], [`request`]: values, `state` / `persist`, the
//!   `measure` request.
//!
//! Depends on neither `chibio-control`, tokio nor SQLite.

pub mod check;
pub mod convert;
pub mod engine;
pub mod inspect;
pub mod library;
pub mod request;
pub mod state;
pub mod stdvars;

use std::sync::Arc;
use std::time::Duration;

use chibio_api::control::ControlResult;
use chibio_api::vars::{Owner, Value};
use chibio_clock::{Clock, EpochMs};

pub use engine::{Declarations, EventSpec};
pub use inspect::{Inspector, ScriptInfo};

/// Limits and deadlines (docs/controlscripts.md, "Limits, deadlines and failures").
#[derive(Clone, Debug, PartialEq)]
pub struct Limits {
    /// Rhai operations of one run.
    pub max_operations: u64,
    pub max_call_depth: usize,
    /// Characters per string.
    pub max_string_len: usize,
    /// Elements per array / map.
    pub max_collection_len: usize,
    /// Serialised size of a script's `state`.
    pub max_state_bytes: usize,
    /// How long a handler run may take (handlers only compute).
    pub max_run: Duration,
    /// How long a script thread may make no progress (in a handler run, or
    /// busy or late outside of one) before the script counts as wedged (the
    /// reactor's runtime).
    pub stall: Duration,
    /// Shortest `every(p)`.
    pub min_period_s: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_operations: 1_000_000,
            max_call_depth: 32,
            max_string_len: 64 * 1024,
            max_collection_len: 10_000,
            max_state_bytes: 256 * 1024,
            max_run: Duration::from_secs(10),
            stall: Duration::from_secs(30),
            min_period_s: 1.0,
        }
    }
}

/// The variables a script reads and writes (`hw.heater.duty`,
/// `thermostat.target`): the reactor's store, or the defaults of the
/// standard variables when a script is only inspected.
pub trait Vars: Send + Sync {
    /// The value of `name` and when it was last written (`None`: never
    /// written, e.g. a sensor before its first sample).
    /// `UnknownVariable` if there is no such variable.
    fn get_entry(&self, name: &str) -> ControlResult<(Value, Option<EpochMs>)>;
    /// The value of `name`.
    fn get(&self, name: &str) -> ControlResult<Value> {
        self.get_entry(name).map(|(v, _)| v)
    }
    /// Checks a write of `value` to `name` by `script` (ownership, type,
    /// range) and returns the value as it would be stored. Writes nothing.
    fn check_write(&self, name: &str, value: Value, script: &str) -> ControlResult<Value>;
    /// The owner of namespace `ns`; `None` if it has no variables.
    fn owner_of(&self, ns: &str) -> Option<Owner>;
}

/// Where a script's event records go: `(source, event, data)`.
pub type EventSink = Arc<dyn Fn(&str, &str, serde_json::Value) + Send + Sync>;

/// Everything a script's engine needs from its surroundings (shared by the
/// scripts of one host).
pub struct ScriptEnv {
    pub clock: Arc<dyn Clock>,
    pub limits: Limits,
    pub vars: Arc<dyn Vars>,
    /// Measurements and timed actions are possible (`false`: they fail with
    /// a script error).
    pub hardware: bool,
    /// An event record of a script (source, event, data): its warnings and
    /// errors (`script_log`).
    pub events: EventSink,
    /// Registers further native functions on every engine (the reactor's
    /// tests: `test_block`).
    pub extend: Option<fn(&mut rhai::Engine, &Arc<engine::ScriptCtx>)>,
    /// Called with the script's name at every Rhai operation (the progress
    /// callback, between two operations, with no lock held): the reactor
    /// pauses a script thread there that used up its real-time budget
    /// (docs/proposal-rpc-redesign.md, section 10). It must be cheap.
    pub throttle: Option<fn(&str)>,
}

impl ScriptEnv {
    /// An environment without hardware, recording nothing.
    pub fn new(clock: Arc<dyn Clock>, vars: Arc<dyn Vars>, limits: Limits) -> ScriptEnv {
        ScriptEnv {
            clock,
            limits,
            vars,
            hardware: false,
            events: Arc::new(|_, _, _| {}),
            extend: None,
            throttle: None,
        }
    }
}
