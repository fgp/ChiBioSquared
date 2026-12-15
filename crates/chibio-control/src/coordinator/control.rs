//! `impl ReactorControl for Coordinator` (docs/design.md, "The coordinator").
//!
//! Read-only calls are served from memory (status cell, store snapshot,
//! sink) without the lifecycle lock; writes go straight to the store;
//! manual measurements run on the calling thread directly against the HAL.
//! Nothing here waits for a script thread.

use std::collections::BTreeMap;

use chibio_api::control::{
    ConfigCheck, ControlError, ControlResult, LibraryScript, ExperimentRef, HistoryQuery, HistoryRange, MeasureRequest,
    MeasureResult, PingInfo, ReactorControl, ReactorStatus, RecordPage, RecordQuery,
    RunConfig, VariableUpdate, VariableUpdates,
};
use chibio_api::data::RecordBody;
use crate::storage::history;
use chibio_api::data::events;
use chibio_api::ids::ManualSession;
use chibio_api::vars::{Value, VarName, VarSnapshot};
use serde_json::json;

use super::Coordinator;
use crate::storage::db::DbReader;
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
        let i = &self.inner;
        // `Inner.status` is a leaf lock: everything that needs another lock
        // is collected first, and the cell is only cloned.
        let adapter_epoch = i.adapters.status().boot_epoch;
        let scripts = i.host.status();
        let now = i.sink.now();
        let last_flushed_seq = i.sink.last_flushed_seq();
        let alerts = i.sink.alerts();
        let st = i.status.read().unwrap_or_else(|e| e.into_inner());
        let info = st.info.as_ref();
        Ok(ReactorStatus {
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
            last_checkpoint: st.last_checkpoint.clone(),
            last_flushed_seq,
            alerts,
        })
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

    fn library(&self) -> ControlResult<Vec<LibraryScript>> {
        self.inner.library_scripts()
    }

    fn validate_config(&self, config: RunConfig) -> ControlResult<ConfigCheck> {
        Ok(self.inner.check_config(&config).check)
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

    fn history(&self, query: HistoryQuery) -> ControlResult<HistoryRange> {
        let i = &self.inner;
        let folder = i
            .status
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .experiment
            .as_ref()
            .map(|e| e.folder.clone())
            .ok_or(ControlError::NoExperiment)?;
        // The whole tail, taken before the database is read (see `history_with`).
        let recent = i.sink.tail_newer(0);
        chibio_store_read::history_with(&i.exps.db_path(&folder), &i.device, &query, &recent).map_err(history::err)
    }

    fn variable_updates(&self, after_seq: u64, names: Vec<String>, limit: u32) -> ControlResult<VariableUpdates> {
        if !(1..=1000).contains(&limit) {
            return Err(ControlError::InvalidArgument { message: format!("limit {limit} not in 1..=1000") });
        }
        let sink = &self.inner.sink;
        let last_seq = sink.last_seq();
        let mut recs = sink.tail_newer(after_seq);
        let truncated = recs.first().is_some_and(|r| r.seq > after_seq + 1);
        recs.truncate(limit as usize);
        let mut out = VariableUpdates {
            updates: Vec::new(),
            last_seq: recs.last().map_or(last_seq.max(after_seq), |r| r.seq),
            truncated,
        };
        for r in &recs {
            let RecordBody::Sample { values } = &r.body else { continue };
            for (name, v) in values {
                if names.is_empty() || names.contains(name) {
                    out.updates.push(VariableUpdate {
                        seq: r.seq,
                        t_exp: r.t_exp,
                        t_tentative: r.t_tentative,
                        name: name.clone(),
                        value: v.clone(),
                    });
                }
            }
        }
        Ok(out)
    }

    fn records(&self, query: RecordQuery) -> ControlResult<RecordPage> {
        let invalid = |message: String| ControlError::InvalidArgument { message };
        if !(1..=1000).contains(&query.limit) {
            return Err(invalid(format!("limit {} not in 1..=1000", query.limit)));
        }
        query.filter.validate().map_err(invalid)?;
        if query.before_seq.is_some() && query.after_seq != 0 {
            return Err(invalid("before_seq and after_seq cannot be combined".into()));
        }
        let i = &self.inner;
        let limit = query.limit as usize;
        let filter = &query.filter;
        let last_seq = i.sink.last_seq();
        // The database part (older than the in-memory tail) is read through
        // a read-only connection, safe while the writer works.
        let db_reader = || {
            let folder = i
                .status
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .experiment
                .as_ref()
                .map(|e| e.folder.clone());
            folder
                .map(|f| DbReader::open(&i.exps.db_path(&f)).map_err(super::io_error))
                .transpose()
        };
        if let Some(before) = query.before_seq {
            // Newest first: the tail, then the database below it.
            let before = if before == 0 { u64::MAX } else { before };
            let (mut records, tail_first) = i.sink.tail_before(before, limit, filter);
            let bound = before.min(tail_first.unwrap_or(u64::MAX));
            if records.len() < limit && bound > 1 {
                if let Some(r) = db_reader()? {
                    let rest = limit - records.len();
                    records.extend(
                        r.query_records(&i.device, 0, Some(bound), filter, rest)
                            .map_err(super::io_error)?,
                    );
                }
            }
            return Ok(RecordPage { records, last_seq });
        }
        if let Some(records) = i.sink.tail_after(query.after_seq, limit, filter) {
            return Ok(RecordPage { records, last_seq });
        }
        // Older than the in-memory tail: the database, then the newer
        // records from memory.
        let Some(reader) = db_reader()? else {
            return Ok(RecordPage {
                records: Vec::new(),
                last_seq,
            });
        };
        let mut records = reader
            .query_records(&i.device, query.after_seq, None, filter, limit)
            .map_err(super::io_error)?;
        if records.len() < limit {
            let after = records.last().map(|r| r.seq).unwrap_or(query.after_seq);
            records.extend(
                i.sink
                    .tail_newer(after)
                    .into_iter()
                    .filter(|r| filter.matches(r))
                    .take(limit - records.len()),
            );
        }
        Ok(RecordPage { records, last_seq })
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
