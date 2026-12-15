//! `impl ReactorControl for Coordinator` (docs/design.md, "The coordinator").
//!
//! Read-only calls are served from memory (status cell, store snapshot,
//! sink) without the lifecycle lock (the data itself is read from the
//! datalogger and the database, not from here); writes go straight to the store;
//! manual measurements run on the calling thread directly against the HAL.
//! Nothing here waits for a script thread.

use std::collections::BTreeMap;

use chibio_api::control::{
    ConfigCheck, ControlError, ControlResult, ExperimentRef, MeasureRequest, MeasureResult, PingInfo, ReactorControl,
    ReactorStatus, RunConfig,
};
use chibio_api::data::events;
use chibio_api::ids::ManualSession;
use chibio_api::vars::{Value, VarName, VarSnapshot};
use serde_json::json;

use super::Coordinator;
use crate::store::Writer;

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

    fn status(&self) -> ControlResult<ReactorStatus> {
        Ok(self.inner.status_now())
    }

    fn variables(&self) -> ControlResult<VarSnapshot> {
        Ok(self.inner.store.snapshot())
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.inner.manual_set(session, name, value)
    }

    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.inner.manual_keepalive(session)
    }

    fn set_variable(&self, name: &VarName, value: Value) -> ControlResult<Value> {
        let i = &self.inner;
        if let (Ok(m), Some((script, event))) = (i.store.meta(name.as_str()), name.as_str().split_once('.'))
            && m.kind == chibio_api::vars::VarKind::Event
        {
            if value != Value::Bool(true) {
                return Err(ControlError::InvalidArgument {
                    message: format!("{name} is an event: write true to trigger it"),
                });
            }
            i.host.press(script, event)?;
            i.sink.event("manual", events::VARIABLE_SET, json!({"name": name, "value": value}));
            i.sink.mark_dirty();
            return Ok(value);
        }
        let old = i.store.get(name.as_str()).ok();
        let stored = i.store.write(name.as_str(), value, Writer::Api)?;
        i.sink.event(
            "manual",
            events::VARIABLE_SET,
            json!({"name": name, "value": stored, "old": old}),
        );
        i.sink.mark_dirty();
        Ok(stored)
    }

    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.inner.release_manual(session, resource)
    }

    fn script_state(
        &self,
        script: &str,
    ) -> ControlResult<serde_json::Map<String, serde_json::Value>> {
        self.inner.host.script_state(script)
    }

    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        // The experiment from the status cell, not the lifecycle lock: the
        // check runs in any state and must not wait for a join or resume.
        let folder = self.inner.status_experiment().ok_or(ControlError::NoExperiment)?.folder;
        Ok(self.inner.check_config(&folder, &config)?.check)
    }

    fn join(&self, config: RunConfig) -> ControlResult<()> {
        self.inner.join_run(config)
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
        let m = &i.hw.measure;
        let mut rec = BTreeMap::new();
        let res = match request {
            MeasureRequest::Temperatures => {
                let t = i.adapters.read_temperatures()?;
                for (k, v) in [
                    ("hw.temp.internal", t.internal),
                    ("hw.temp.external", t.external),
                    ("hw.temp.ir", t.ir),
                ] {
                    if let Some(v) = v {
                        rec.insert(k.to_string(), Value::Float(v));
                    }
                }
                MeasureResult::Temperatures { temperatures: t }
            }
            MeasureRequest::Spectrum { request } => {
                let s = m.measure_spectrum(
                    &request.bands,
                    request.gain,
                    request.steps,
                    &request.illumination,
                )?;
                for r in &s.readings {
                    rec.insert(
                        format!("manual.{}", r.band.name()),
                        Value::Int(i64::from(r.counts)),
                    );
                }
                MeasureResult::Spectrum { spectrum: s }
            }
            MeasureRequest::Od { n } => {
                let readings = m.measure_od_readings(n, None)?;
                let raw = readings.iter().sum::<f64>() / readings.len() as f64;
                rec.insert("manual.od_raw".into(), Value::Float(raw));
                MeasureResult::Od { raw }
            }
            MeasureRequest::Fp { led, bands, gain } => {
                let counts = m.measure_fp(led, &bands, gain, None)?;
                for (b, c) in bands.iter().zip(&counts) {
                    rec.insert(format!("manual.fp_{}", b.name()), Value::Float(*c));
                }
                MeasureResult::Fp { counts }
            }
        };
        self.inner.sink.sample("manual", rec);
        Ok(res)
    }

    fn join_experiment(&self, experiment: ExperimentRef) -> ControlResult<()> {
        self.inner.join(experiment)
    }

    fn leave_experiment(&self) -> ControlResult<()> {
        self.inner.leave()
    }
}

impl super::Inner {
    /// The current experiment as the status shows it.
    pub(crate) fn status_experiment(&self) -> Option<ExperimentRef> {
        self.status.read().unwrap_or_else(|e| e.into_inner()).experiment.clone()
    }

    /// `ReactorControl::status`; also what the state publisher sends.
    pub(crate) fn status_now(&self) -> ReactorStatus {
        let i = self;
        // `Inner.status` is a leaf lock: everything that needs another lock
        // is collected first, and the cell is only cloned.
        let adapter_epoch = i.adapters.status().boot_epoch;
        let scripts = i.host.status();
        let now = i.sink.now();
        let last_flushed_seq = i.sink.last_flushed_seq();
        let last_checkpoint = i.sink.last_checkpoint();
        let alerts = i.sink.alerts();
        let st = i.status.read().unwrap_or_else(|e| e.into_inner());
        let info = st.info.as_ref();
        ReactorStatus {
            device_id: i.device.clone(),
            name: st.name.clone(),
            slot: info.and_then(|x| x.slot),
            hal_state: info.map(|x| x.state.clone()),
            led_version: info.and_then(|x| x.led_version),
            boot_epoch: adapter_epoch
                .or(info.map(|x| x.boot_epoch))
                .unwrap_or(0),
            heater_lock: info.and_then(|x| x.heater_lock.clone()),
            run_state: st.run_state.clone(),
            experiment: st.experiment.clone(),
            joined: st.joined,
            run_config: st.run_config.clone(),
            scripts,
            t_exp: now.map(|n| n.1),
            segment: now.map(|n| n.3),
            t_tentative: now.is_some_and(|n| n.2),
            last_checkpoint,
            last_flushed_seq,
            alerts,
        }
    }
}
