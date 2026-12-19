//! `impl ReactorControl for Coordinator` (docs/rpc-methods.md, "Reactor").
//!
//! Read-only calls are served from memory (status cell, store snapshot,
//! sink) without the lifecycle lock; writes go straight to the store or the
//! script's structures; manual measurements run on the calling thread
//! directly against the HAL. Nothing here waits for a script thread but
//! `stop`.

use chibio_api::control::{
    ControlError, ControlResult, JoinRequest, LifecycleState, MeasureRequest, MeasureResult, PingInfo,
    ReactorControl, ReactorStatus, ResumeChunk, RunRequest, ScriptRow,
};
use chibio_api::data::events;
use chibio_api::ids::ManualSession;
use chibio_api::stream::{PlainValue, keys};
use chibio_api::vars::{Value, VarKind, VarName, VarSnapshot};
use serde_json::json;

use super::Coordinator;
use crate::runtime::ScriptKey;
use crate::store::Writer;

/// In-process reads (tests, `chibio-script-test`): no longer calls of the
/// reactor's table (design.md 7.8: clients read the manager's `state`).
impl Coordinator {
    /// The status as the `status/…` keys publish it, as one struct.
    pub fn status(&self) -> ControlResult<ReactorStatus> {
        Ok(self.inner.status_now())
    }

    /// Every variable with its metadata and value.
    pub fn variables(&self) -> ControlResult<VarSnapshot> {
        Ok(self.inner.store.snapshot())
    }

    /// A script's committed `state` map.
    pub fn script_state(&self, script: &str) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        self.inner.host.script_state(script)
    }
}

impl ReactorControl for Coordinator {
    fn ping(&self) -> ControlResult<PingInfo> {
        let i = &self.inner;
        Ok(PingInfo {
            device_id: Some(i.device.clone()),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            uptime_s: i
                .clock
                .now()
                .saturating_duration_since(i.started)
                .as_secs_f64(),
        })
    }


    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.inner.manual_set(session, name, value)
    }

    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.inner.manual_keepalive(session)
    }

    fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        self.inner.set_value(key, value)
    }

    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.inner.release_manual(session, resource)
    }

    fn lifecycle_state(&self) -> ControlResult<LifecycleState> {
        Ok(self.inner.lifecycle_state())
    }

    fn join(&self, request: JoinRequest) -> ControlResult<()> {
        self.inner.join(request, None)
    }

    fn resume(&self, chunk: ResumeChunk) -> ControlResult<()> {
        self.inner.resume(chunk, None)
    }

    fn run(&self, request: RunRequest) -> ControlResult<()> {
        self.inner.run(request)
    }

    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<()> {
        self.inner.stop(experiment, generation)
    }

    fn add_script(&self, experiment: &str, generation: u64, script: ScriptRow) -> ControlResult<()> {
        self.inner.add_script(experiment, generation, script, None)
    }

    fn activate_script(&self, name: &str) -> ControlResult<()> {
        self.inner.activate(name)
    }

    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        self.inner.deactivate(Some(name))
    }

    fn deactivate_all(&self) -> ControlResult<()> {
        self.inner.deactivate(None)
    }

    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        let i = &self.inner;
        if i.is_loaded() {
            return Err(ControlError::InvalidState {
                message: "the reactor is loaded (joined, not running): no manual measurement".into(),
            });
        }
        let m = &i.hw.measure;
        Ok(match request {
            MeasureRequest::Temperatures => MeasureResult::Temperatures { temperatures: i.adapters.read_temperatures()? },
            MeasureRequest::Spectrum { request } => MeasureResult::Spectrum {
                spectrum: m.measure_spectrum(&request.bands, request.gain, request.steps, &request.illumination)?,
            },
            MeasureRequest::Od { n } => {
                let readings = m.measure_od_readings(n, None)?;
                MeasureResult::Od { raw: readings.iter().sum::<f64>() / readings.len() as f64 }
            }
            MeasureRequest::Fp { led, bands, gain } => MeasureResult::Fp { counts: m.measure_fp(led, &bands, gain, None)? },
        })
    }
}

impl super::Inner {
    /// `set_value(key, value)` (design.md 6.3): any key, ignoring direction
    /// and owner, but the actuator variables (`InvalidArgument`: use
    /// `manual_set`) and keys no writer stands behind (`status/…`:
    /// `NotFound`). The run's identity and time (`run/experiment`, …,
    /// `run/active`) are the lifecycle's: `InvalidArgument`. Refused while
    /// `loaded`.
    pub(crate) fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        let bad = |message: String| ControlError::InvalidArgument { message };
        if self.is_loaded() {
            return Err(ControlError::InvalidState {
                message: "the reactor is loaded (joined, not running): run restores the values".into(),
            });
        }
        let not_found = || ControlError::NotFound { what: format!("key {key}") };
        let split = |rest: &str| rest.split_once('/').map(|(a, b)| (a.to_string(), b.to_string()));
        // A key's metadata, before the key itself (design.md 7.14).
        if let Some((base, field)) = keys::meta_key(key) {
            return self.set_meta(base, field, value);
        }
        if let Some(name) = keys::var_name(key) {
            return self.set_var(name, value);
        }
        let (script, what) = if let Some(rest) = key.strip_prefix("script/") {
            let (s, f) = split(rest).ok_or_else(not_found)?;
            self.host.set_script_key(&s, ScriptKey::Field(&f, &value.to_json()))?;
            (s, "field")
        } else if let Some(rest) = key.strip_prefix("run/timer/") {
            let (s, h) = split(rest).ok_or_else(not_found)?;
            let due = match &value {
                PlainValue::Map(m) => m.get("next_due_exp_s").and_then(|v| v.as_scalar()).and_then(|v| v.as_f64()),
                _ => None,
            }
            .ok_or_else(|| bad(format!("{key}: a map with next_due_exp_s is expected")))?;
            self.host.set_script_key(&s, ScriptKey::NextDue(&h, due))?;
            (s, "timer")
        } else if let Some(rest) = key.strip_prefix("run/last_run/") {
            let (s, h) = split(rest).ok_or_else(not_found)?;
            let at = value.as_scalar().and_then(|v| v.as_f64()).ok_or_else(|| bad(format!("{key}: a number is expected")))?;
            self.host.set_script_key(&s, ScriptKey::LastRun(&h, at))?;
            (s, "last run")
        } else if key.starts_with("run/") {
            // The run context, the time base, `run/joined` and the active
            // set are the reactor's own: they change only through the
            // lifecycle, which keeps them consistent with the running
            // scripts (docs/rpc-methods.md, `set_value`).
            return Err(bad(format!("{key} is set by the lifecycle (join, run, activate_script)")));
        } else {
            return Err(not_found());
        };
        tracing::info!(%script, key, "set_value: {what} set");
        self.sink.event("manual", events::VARIABLE_SET, json!({"key": key, "value": value.to_json()}));
        self.sink.send(super::keyed::Scope { script: Some(script), ..Default::default() }, None, false);
        Ok(value)
    }

    /// `<key>/meta.<field>` (design.md 7.14): the user's override of what a
    /// script declared. Only a variable's `record` can be overridden, and
    /// `record: true` that a script declares is never taken away.
    fn set_meta(&self, base: &str, field: &str, value: PlainValue) -> ControlResult<PlainValue> {
        let bad = |message: String| ControlError::InvalidArgument { message };
        let Some(name) = keys::var_name(base) else {
            return Err(bad(format!("{base} has no metadata to set; only a variable's has")));
        };
        if field != chibio_api::vars::META_RECORD {
            return Err(bad(format!(
                "{field} is not a metadata field that can be set (only {})",
                chibio_api::vars::META_RECORD
            )));
        }
        let record = match value.as_scalar() {
            Some(Value::Bool(b)) => b,
            _ => return Err(bad(format!("{base}/meta.{field}: true or false is expected"))),
        };
        // The variable must be this reactor's: its scripts may differ from
        // another reactor's, so the manager asks only those that have it.
        let meta = self.store.meta(name)?;
        if !record && meta.record {
            return Err(bad(format!("{name} is recorded by its script: that cannot be taken away")));
        }
        let var = VarName::new(name).map_err(|e| bad(e.to_string()))?;
        // An override that agrees with the declaration is no override: it is
        // removed instead of stored, so the state holds only what the user
        // really changed. That makes asking for what a script already does a
        // no-op rather than a redundant key, which is what the manager's
        // propagation to a reactor joining later relies on (design.md 7.14).
        let over = chibio_api::vars::MetaOverride {
            record: (record != meta.record).then_some(record),
        };
        if self.sink.set_meta_override(&var, over) {
            // The variable's own key must be sent again with its new
            // metadata: the store keeps one version for all variables, and
            // the view then re-sends only what really changed.
            self.store.bump_version();
            tracing::info!(%name, record, "set_value: record set");
            self.sink.event("manual", events::VARIABLE_SET, json!({"key": format!("{base}/meta.{field}"), "value": record}));
            self.sink.send(super::keyed::Scope::all(), None, false);
        }
        Ok(PlainValue::Bool(record))
    }

    fn set_var(&self, name: &str, value: PlainValue) -> ControlResult<PlainValue> {
        let meta = self.store.meta(name)?;
        if matches!(meta.kind, VarKind::Raw | VarKind::RawConfig) || name.starts_with("hw.") {
            return Err(ControlError::InvalidArgument {
                message: format!("{name} is an actuator variable: use manual_set (with a manual session)"),
            });
        }
        let value = value.as_scalar().ok_or_else(|| ControlError::InvalidArgument {
            message: format!("{name}: a variable holds a scalar"),
        })?;
        if let (VarKind::Event, Some((script, event))) = (meta.kind, name.split_once('.')) {
            if value != Value::Bool(true) {
                return Err(ControlError::InvalidArgument {
                    message: format!("{name} is an event: write true to trigger it"),
                });
            }
            self.host.press(script, event)?;
            self.sink.event("manual", events::VARIABLE_SET, json!({"name": name, "value": value}));
            self.sink.send(super::keyed::Scope::default(), None, false);
            return Ok(PlainValue::from(value));
        }
        let old = self.store.get(name).ok();
        let stored = self.store.write(name, value, Writer::Runtime)?;
        self.sink.event("manual", events::VARIABLE_SET, json!({"name": name, "value": stored, "old": old}));
        self.sink.send(super::keyed::Scope::default(), None, false);
        Ok(PlainValue::from(stored))
    }

    /// `ReactorControl::status`; also what the state publisher sends.
    pub(crate) fn status_now(&self) -> ReactorStatus {
        let i = self;
        // `Inner.status` is a leaf lock: everything that needs another lock
        // is collected first, and the cell is only cloned.
        let adapter_epoch = i.adapters.status().boot_epoch;
        let scripts = i.host.status();
        let t_exp = i.sink.t_exp();
        let segment = i.sink.segment();
        let alerts = i.sink.alerts();
        let st = i.status.read().unwrap_or_else(|e| e.into_inner());
        let info = st.info.as_ref();
        ReactorStatus {
            device_id: i.device.clone(),
            slot: info.and_then(|x| x.slot),
            hal_state: info.map(|x| x.state.clone()),
            led_version: info.and_then(|x| x.led_version),
            boot_epoch: adapter_epoch
                .or(info.map(|x| x.boot_epoch))
                .unwrap_or(0),
            heater_lock: info.and_then(|x| x.heater_lock.clone()),
            run_state: st.run_state.clone(),
            scripts,
            t_exp,
            segment,
            alerts,
        }
    }
}
