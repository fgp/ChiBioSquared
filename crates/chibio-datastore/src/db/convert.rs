//! Conversions between `chibio_api` types and table rows.

use chibio_api::data::{Record, RecordBody};
use chibio_api::data::events;
use chibio_api::vars::Value;
use rusqlite::types::{ToSqlOutput, ValueRef};

use chibio_store_read::{DbError, KIND_CLOCK_CONFIRMED, KIND_CLOCK_UNRESOLVED, KIND_EVENT, KIND_SAMPLE, Result, json_err};

/// The SQL value of a sample value (bools as 0/1).
pub(crate) fn value_sql(v: &Value) -> ToSqlOutput<'_> {
    ToSqlOutput::Borrowed(match v {
        Value::Bool(b) => ValueRef::Integer(*b as i64),
        Value::Int(i) => ValueRef::Integer(*i),
        Value::Float(f) => ValueRef::Real(*f),
        Value::String(s) => ValueRef::Text(s.as_bytes()),
    })
}

pub(crate) fn kind_code(b: &RecordBody) -> i64 {
    match b {
        RecordBody::Sample { .. } => KIND_SAMPLE,
        RecordBody::Event { .. } => KIND_EVENT,
        RecordBody::ClockConfirmed { .. } => KIND_CLOCK_CONFIRMED,
        RecordBody::ClockUnresolved {} => KIND_CLOCK_UNRESOLVED,
    }
}

/// `(event, data)` columns of a record.
pub(crate) fn event_data(b: &RecordBody) -> Result<(Option<&str>, Option<String>)> {
    Ok(match b {
        RecordBody::Event { event, data } => (
            Some(event.as_str()),
            if data.is_null() { None } else { Some(serde_json::to_string(data).map_err(json_err("event data"))?) },
        ),
        RecordBody::ClockConfirmed { gap_s, true_resume_wall } => (
            None,
            Some(
                serde_json::to_string(&serde_json::json!({"gap_s": gap_s, "true_resume_wall": true_resume_wall}))
                    .map_err(json_err("clock_confirmed"))?,
            ),
        ),
        RecordBody::Sample { .. } | RecordBody::ClockUnresolved {} => (None, None),
    })
}

/// Rejects values SQLite or JSON cannot store faithfully (NaN becomes NULL).
pub fn validate_record(r: &Record) -> Result<()> {
    let bad = |what: &str| Err(DbError::Invalid(format!("record {}: {what} is not finite", r.seq)));
    if !r.t_exp.is_finite() {
        return bad("t_exp");
    }
    match &r.body {
        RecordBody::Sample { values } => {
            for (k, v) in values {
                if matches!(v, Value::Float(f) if !f.is_finite()) {
                    return bad(k);
                }
            }
        }
        RecordBody::ClockConfirmed { gap_s, .. } if !gap_s.is_finite() => return bad("gap_s"),
        _ => {}
    }
    Ok(())
}


/// Replaces a record the database would refuse ([`validate_record`]: a
/// non-finite number) by a `record_dropped` event with the same `seq`, so
/// one bad record cannot block the stream (docs/design.md, "The in-memory
/// tail and flush"). Returns whether it did.
pub fn sanitize_record(r: &mut Record) -> bool {
    let Err(e) = validate_record(r) else { return false };
    tracing::error!(seq = r.seq, "dropping a record the database refuses: {e}");
    *r = Record {
        seq: r.seq,
        body: RecordBody::Event { event: events::RECORD_DROPPED.into(), data: serde_json::json!({"error": e.to_string()}) },
        source: "runtime".into(),
        slot: r.slot,
        t_wall: r.t_wall,
        t_exp: if r.t_exp.is_finite() { r.t_exp } else { 0.0 },
        t_tentative: r.t_tentative,
        segment: r.segment,
    };
    true
}
