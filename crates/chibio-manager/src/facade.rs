//! A blocking [`ReactorControl`] of one device over the manager's
//! `reactors.json.sock`, for code written against the trait (`chibioctl`).

use std::time::Duration;

use chibio_api::control::{
    ControlError, ControlResult, JoinRequest, LifecycleState, MeasureRequest, MeasureResult, PingInfo,
    ReactorControl, ReactorStatus, ResumeChunk, RunRequest,
};
use chibio_api::stream::PlainValue;
use chibio_api::ids::{DeviceId, ManualSession};
use chibio_api::vars::{Value, VarName, VarSnapshot};

use crate::api::ReactorsClient;

/// The reactor of `device`, reached through the manager.
#[derive(Clone)]
pub struct DeviceReactor {
    client: ReactorsClient,
    device: DeviceId,
}

impl DeviceReactor {
    pub fn new(client: ReactorsClient, device: DeviceId) -> Self {
        DeviceReactor { client, device }
    }

    pub fn device(&self) -> &DeviceId {
        &self.device
    }

    /// The same handle with another deadline for every call.
    pub fn with_deadline(&self, deadline: Duration) -> Self {
        DeviceReactor { client: self.client.with_deadline(deadline), device: self.device.clone() }
    }

    fn d(&self) -> DeviceId {
        self.device.clone()
    }
}

fn stack_only(method: &str) -> ControlError {
    ControlError::InvalidState { message: format!("{method} is the stack's own call, not served by the manager") }
}

impl ReactorControl for DeviceReactor {
    fn ping(&self) -> ControlResult<PingInfo> {
        self.client.ping(self.d())
    }
    fn status(&self) -> ControlResult<ReactorStatus> {
        self.client.status(self.d())
    }
    fn variables(&self) -> ControlResult<VarSnapshot> {
        self.client.variables(self.d())
    }
    fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        self.client.set_value(self.d(), key.to_string(), value)
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.client.manual_set(self.d(), session.clone(), name.clone(), value)
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.client.release_manual(self.d(), session.clone(), resource.to_string())
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.client.manual_keepalive(self.d(), session.clone())
    }
    fn script_state(&self, script: &str) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        self.client.script_state(self.d(), script.to_string())
    }
    fn lifecycle_state(&self) -> ControlResult<LifecycleState> {
        self.client.lifecycle_state(self.d())
    }
    fn join(&self, _request: JoinRequest) -> ControlResult<()> {
        Err(stack_only("join"))
    }
    fn resume(&self, _chunk: ResumeChunk) -> ControlResult<()> {
        Err(stack_only("resume"))
    }
    fn run(&self, _request: RunRequest) -> ControlResult<()> {
        Err(stack_only("run"))
    }
    fn stop(&self, _experiment: &str, _generation: u64) -> ControlResult<()> {
        Err(stack_only("stop"))
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        self.client.activate_script(self.d(), name.to_string())
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        self.client.deactivate_script(self.d(), name.to_string())
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        self.client.deactivate_all(self.d())
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.client.measure(self.d(), request)
    }
}
