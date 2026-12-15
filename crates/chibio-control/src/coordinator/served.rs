//! [`Served`]: the coordinator as served over RPC (`chibio-reactor`).
//!
//! RPC handlers run on tokio's blocking pool (docs/design.md, "Communication"). The blocking
//! HAL client (`chibio_rpc::client::HalClient`) refuses to run inside a tokio
//! runtime context, which includes those threads, so every call that may
//! reach the HAL from the calling thread (manual measurements, calibration)
//! and every lifecycle call runs on a short-lived plain thread instead.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::control::{
    ConfigCheck, ControlError, ControlResult, ExperimentRef, MeasureRequest, MeasureResult, PingInfo, ReactorControl,
    ReactorStatus, RunConfig,
};
use chibio_api::ids::ManualSession;
use chibio_api::vars::{Value, VarName, VarSnapshot};

use chibio_rpc::deadlines;

use super::Coordinator;

/// Serves the coordinator over RPC. RPC handlers run on tokio's blocking
/// pool, where the blocking HAL client must not be used (it would block a
/// runtime context); calls that reach the HAL from the API thread run on a
/// plain thread instead.
pub struct Served(pub Arc<Coordinator>);

impl Served {
    fn off_runtime<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Coordinator) -> ControlResult<T> + Send + 'static,
    ) -> ControlResult<T> {
        let c = self.0.clone();
        std::thread::Builder::new()
            .name("api-hal".into())
            .spawn(move || f(&c))
            .map_err(|e| ControlError::Internal {
                message: format!("spawning a thread: {e}"),
            })?
            .join()
            .unwrap_or_else(|_| {
                Err(ControlError::Internal {
                    message: "panic in a HAL call".into(),
                })
            })
    }
}

/// The time by which the client of a lifecycle call (default deadline
/// `deadline`) has given up. The handler future is dropped then, but its
/// threads stay queued on the lifecycle lock; they check this time when they
/// get it and do nothing if it has passed.
fn by(deadline: Duration) -> Instant {
    Instant::now() + deadline
}

impl ReactorControl for Served {
    fn ping(&self) -> ControlResult<PingInfo> {
        self.0.ping()
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        self.0.status()
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        self.0.variables()
    }
    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        self.0.set_variable(name, value)
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.0.manual_set(session, name, value)
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.0.release_manual(session, resource)
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.0.manual_keepalive(session)
    }
    fn script_state(
        &self,
        script: &str,
    ) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        self.0.script_state(script)
    }
    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        self.0.validate_config(config)
    }
    fn join(&self, config: RunConfig) -> ControlResult<()> {
        let by = by(deadlines::DEFAULT);
        self.off_runtime(move |c| c.join_run_by(config, by))
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        // (Takes ownership and starts a thread: not dropped silently, but
        // it is quick, so it carries no deadline of its own.)
        let name = name.to_string();
        self.off_runtime(move |c| c.activate_script(&name))
    }
    // Deactivation and `leave` switch things off: never dropped because the
    // caller gave up while they waited for the lifecycle lock. Only calls
    // that start something carry a deadline.
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        let name = name.to_string();
        self.off_runtime(move |c| c.deactivate_script(&name))
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        self.off_runtime(ReactorControl::deactivate_all)
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.off_runtime(move |c| c.measure(request))
    }
    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        let by = by(deadlines::STOP);
        self.off_runtime(move |c| c.join_by(experiment, by))
    }
    fn leave_experiment(&self) -> ControlResult<()> {
        self.off_runtime(ReactorControl::leave_experiment)
    }
}
