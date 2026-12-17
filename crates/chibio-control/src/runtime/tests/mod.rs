//! Runtime tests. Most run on a `VirtualClock` driven from the test thread
//! (script threads and the monitor are participants), against the store
//! and the adapters' `MockReactor`.

mod activation;
mod basics;

mod bench;
mod concurrency;
mod conditions;
mod e2e;
mod events;
mod failures;
mod measure;
mod regressions;
mod restore;
mod rt;
mod std_scripts;

use std::sync::Arc;
use std::time::Duration;

use chibio_api::control::{ScriptState, ScriptStatus};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Owner, Value};
use chibio_clock::{Clock, EpochMs, VirtualClock};

use super::*;
use crate::adapters::testutil::MockReactor;
use crate::adapters::vars::{DeviceFacts, declare_standard};
use crate::adapters::{AdapterConfig, HealthRegistry, Liveness, RawAdapters};
use crate::store::{Store, Writer};

/// The failed runs of `script` in a captured log (their messages, without
/// the "handler failed: " prefix).
pub(crate) fn script_failures(logs: &chibio_cq::logging::capture::Captured, script: &str) -> Vec<String> {
    logs.all()
        .into_iter()
        .filter(|r| r.target == FAILURE_TARGET && r.field("script") == Some(script))
        .map(|r| r.message.strip_prefix("handler failed: ").unwrap_or(&r.message).to_string())
        .collect()
}

/// The log lines of scripts at `level` or more severe in a captured log:
/// (script, message).
pub(crate) fn script_logs(logs: &chibio_cq::logging::capture::Captured, level: tracing::Level) -> Vec<(String, String)> {
    logs.all()
        .into_iter()
        .filter(|r| r.target == chibio_script::LOG_TARGET && r.level <= level)
        .map(|r| (r.field("script").unwrap_or_default().to_string(), r.message))
        .collect()
}

/// Switches every loaded script on (the scripts of a "run": in a joined
/// reactor they all start inactive).
pub(super) fn activate_all(host: &ScriptHost) {
    for i in host.scripts() {
        host.activate(&i.name).unwrap();
    }
}

pub(super) struct H {
    pub clock: Arc<VirtualClock>,
    pub store: Arc<Store>,
    pub reactor: Arc<MockReactor>,
    pub health: Arc<HealthRegistry>,
    pub rec: Arc<MemoryRecorder>,
    pub adapters: Arc<RawAdapters>,
    pub host: ScriptHost,
    /// What `RuntimeEnv::wedged` was called with (the process would exit).
    pub wedged: Arc<std::sync::Mutex<Vec<String>>>,
    /// The log of this runtime (its threads inherit the test thread's
    /// dispatcher): script failures and script log lines.
    pub logs: chibio_cq::logging::capture::Captured,
    _log: tracing::dispatcher::DefaultGuard,
}

pub(super) fn harness() -> H {
    harness_with(Limits::default())
}

pub(super) fn harness_with(limits: Limits) -> H {
    harness_rec(limits, |rec, _| rec)
}

/// Like [`harness_with`]; `wrap` may wrap the recorder handed to the runtime.
pub(super) fn harness_rec(
    limits: Limits,
    wrap: impl FnOnce(Arc<MemoryRecorder>, Arc<dyn Clock>) -> Arc<dyn Recorder>,
) -> H {
    harness_full(limits, wrap, SafetyConfig::default())
}

/// Like [`harness_rec`] with another safety configuration.
pub(super) fn harness_full(
    limits: Limits,
    wrap: impl FnOnce(Arc<MemoryRecorder>, Arc<dyn Clock>) -> Arc<dyn Recorder>,
    safety: SafetyConfig,
) -> H {
    let (dispatch, logs) = chibio_cq::logging::capture::dispatch();
    let log_guard = tracing::dispatcher::set_default(&dispatch);
    let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
    clock.set_quiesce_timeout(Duration::from_secs(20));
    let c: Arc<dyn Clock> = clock.clone();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: "dev1".into(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: 1,
        },
    )
    .unwrap();
    let reactor = MockReactor::new();
    reactor.set_clock(c.clone());
    let health = HealthRegistry::new();
    let ad = RawAdapters::new(
        store.clone(),
        reactor.clone(),
        c.clone(),
        health.clone(),
        AdapterConfig::from_safety(&safety),
    );
    ad.read_temperatures().unwrap(); // first sample: hw.temp.* readable
    let rec = MemoryRecorder::new();
    let hw = Hardware::new(reactor.clone(), c.clone(), ad.clone());
    let adapters = ad.clone();
    let wrapped = wrap(rec.clone(), c.clone());
    let wedged: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let w2 = wedged.clone();
    let env = RuntimeEnv::new(store.clone(), c, health.clone())
        .with_wedged(Arc::new(move |what| w2.lock().unwrap().push(what.to_string())))
        .with_hardware(hw)
        .with_recorder(wrapped)
        .with_limits(limits);
    H {
        clock,
        store,
        reactor,
        health,
        rec,
        adapters,
        host: ScriptHost::new(env),
        wedged,
        logs,
        _log: log_guard,
    }
}

impl H {
    pub fn load(&self, scripts: &[(&str, &str)]) -> Result<Vec<ScriptInfo>, chibio_api::control::ControlError> {
        let v: Vec<(String, String)> = scripts
            .iter()
            .map(|(n, s)| (n.to_string(), s.to_string()))
            .collect();
        self.host.load(&v)
    }

    /// Loads and starts at t_exp = 0, then lets the first runs settle.
    pub fn run(&self, scripts: &[(&str, &str)]) {
        self.load(scripts).unwrap();
        self.host.start(StartOptions::default()).unwrap();
        activate_all(&self.host);
        self.settle();
    }

    /// Switches a script on and lets it run.
    pub fn activate(&self, name: &str) {
        self.host.activate(name).unwrap();
        self.settle();
    }

    /// Lets every participant run until all are blocked (no time passes).
    pub fn settle(&self) {
        self.clock.advance(Duration::ZERO);
    }

    pub fn adv(&self, secs: f64) {
        self.clock.advance(Duration::from_secs_f64(secs));
    }

    pub fn now(&self) -> f64 {
        self.clock.now().since_origin().as_secs_f64()
    }

    pub fn get(&self, name: &str) -> Value {
        self.store.get(name).unwrap()
    }

    pub fn f(&self, name: &str) -> f64 {
        self.store.get_f64(name).unwrap()
    }

    pub fn set_api(&self, name: &str, v: impl Into<Value>) {
        crate::adapters::testutil::api_write(&self.store, name, v.into()).unwrap();
    }

    pub fn state(&self, script: &str) -> serde_json::Map<String, serde_json::Value> {
        self.host.script_state(script).unwrap()
    }

    pub fn status(&self, script: &str) -> ScriptStatus {
        self.host
            .status()
            .into_iter()
            .find(|s| s.name == script)
            .unwrap()
    }

    /// The diagnostic "last run failed" is set.
    pub fn failed(&self, script: &str) -> bool {
        self.status(script).last_error.is_some()
    }

    /// The script is switched on.
    pub fn active(&self, script: &str) -> bool {
        matches!(self.status(script).state, ScriptState::Idle | ScriptState::InHandler { .. })
    }

    /// The failed runs of `script` (their log lines' messages).
    pub fn errors(&self, script: &str) -> Vec<String> {
        script_failures(&self.logs, script)
    }

    /// The log lines of scripts at `level` or more severe: (script, message).
    pub fn script_logs(&self, level: tracing::Level) -> Vec<(String, String)> {
        script_logs(&self.logs, level)
    }

    pub fn healthy(&self, script: &str) -> bool {
        self.health.is_healthy(&Owner::Script(script.into()))
    }
}

impl Drop for H {
    fn drop(&mut self) {
        // Stop with time running so handlers in measurements can unwind.
        self.clock.set_auto_advance(true);
        self.host.stop();
    }
}
