//! Row to API type conversions of the read side.

use std::collections::BTreeMap;

use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::Slot;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;
use rusqlite::types::ValueRef;

use super::{DbError, Result, json_err};

/// Type of a recorded variable (`variables.type`). A variable is identified by
/// name and type, so a value reads back with the type it was written with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum VType {
    Bool,
    Int,
    Float,
    String,
}

impl VType {
    pub fn of(v: &Value) -> VType {
        match v {
            Value::Bool(_) => VType::Bool,
            Value::Int(_) => VType::Int,
            Value::Float(_) => VType::Float,
            Value::String(_) => VType::String,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            VType::Bool => "bool",
            VType::Int => "int",
            VType::Float => "float",
            VType::String => "string",
        }
    }
    pub fn parse(s: &str) -> Result<VType> {
        Ok(match s {
            "bool" => VType::Bool,
            "int" => VType::Int,
            "float" => VType::Float,
            "string" => VType::String,
            _ => return Err(DbError::Invalid(format!("unknown variable type {s:?}"))),
        })
    }
}

/// A stored sample value back as a [`Value`] of type `t`.
pub fn value_from(t: VType, v: ValueRef<'_>) -> Result<Value> {
    Ok(match (t, v) {
        (VType::Bool, ValueRef::Integer(i)) => Value::Bool(i != 0),
        (VType::Int, ValueRef::Integer(i)) => Value::Int(i),
        (VType::Float, ValueRef::Real(f)) => Value::Float(f),
        (VType::Float, ValueRef::Integer(i)) => Value::Float(i as f64),
        (VType::String, ValueRef::Text(t)) => Value::String(
            std::str::from_utf8(t).map_err(|e| DbError::Invalid(format!("sample value: {e}")))?.to_string(),
        ),
        (t, v) => return Err(DbError::Invalid(format!("sample value of type {} stored as {:?}", t.as_str(), v.data_type()))),
    })
}

pub const KIND_SAMPLE: i64 = 0;
pub const KIND_EVENT: i64 = 1;
pub const KIND_CLOCK_CONFIRMED: i64 = 2;
pub const KIND_CLOCK_UNRESOLVED: i64 = 3;

/// The `kind` code of a record kind name (validated by `RecordFilter::validate`).
pub fn kind_of_name(n: &str) -> i64 {
    match n {
        "sample" => KIND_SAMPLE,
        "event" => KIND_EVENT,
        "clock_confirmed" => KIND_CLOCK_CONFIRMED,
        _ => KIND_CLOCK_UNRESOLVED,
    }
}

/// The columns of a `records` row, before the sample values are attached.
pub struct RecordRow {
    pub seq: i64,
    pub kind: i64,
    pub t_wall: i64,
    pub t_exp: f64,
    pub t_tentative: bool,
    pub segment: i64,
    pub slot: Option<String>,
    pub source: String,
    pub event: Option<String>,
    pub data: Option<String>,
}

/// `t_exp` and `segment` are NULL for an item without a run context; read
/// as 0.
pub const RECORD_COLUMNS: &str =
    "seq, kind, t_wall, coalesce(t_exp, 0.0), t_tentative, coalesce(segment, 0), slot, source, event, data";

impl RecordRow {
    pub fn from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RecordRow> {
        Ok(RecordRow {
            seq: r.get(0)?,
            kind: r.get(1)?,
            t_wall: r.get(2)?,
            t_exp: r.get(3)?,
            t_tentative: r.get(4)?,
            segment: r.get(5)?,
            slot: r.get(6)?,
            source: r.get(7)?,
            event: r.get(8)?,
            data: r.get(9)?,
        })
    }

    /// The [`Record`]; `values` are the sample values (kind sample only).
    pub fn into_record(self, values: Option<BTreeMap<String, Value>>) -> Result<Record> {
        let ctx = |w: &str| format!("record {}: {w}", self.seq);
        let data = |d: &Option<String>, what: &str| -> Result<serde_json::Value> {
            match d {
                None => Ok(serde_json::Value::Null),
                Some(s) => serde_json::from_str(s).map_err(json_err(ctx(what))),
            }
        };
        let body = match self.kind {
            KIND_SAMPLE => RecordBody::Sample { values: values.unwrap_or_default() },
            KIND_EVENT => RecordBody::Event {
                event: self.event.clone().ok_or_else(|| DbError::Invalid(ctx("event without name")))?,
                data: data(&self.data, "event data")?,
            },
            KIND_CLOCK_CONFIRMED => {
                let d = data(&self.data, "clock_confirmed")?;
                let gap_s = d.get("gap_s").and_then(|v| v.as_f64());
                let trw = d.get("true_resume_wall").and_then(|v| v.as_i64());
                match (gap_s, trw) {
                    (Some(gap_s), Some(t)) => RecordBody::ClockConfirmed { gap_s, true_resume_wall: EpochMs(t) },
                    _ => return Err(DbError::Invalid(ctx("clock_confirmed without gap_s/true_resume_wall"))),
                }
            }
            KIND_CLOCK_UNRESOLVED => RecordBody::ClockUnresolved {},
            k => return Err(DbError::Invalid(ctx(&format!("unknown kind {k}")))),
        };
        let slot = match &self.slot {
            None => None,
            Some(s) => Some(s.parse::<Slot>().map_err(|e| DbError::Invalid(ctx(&format!("slot: {e}"))))?),
        };
        Ok(Record {
            seq: self.seq as u64,
            body,
            source: self.source,
            slot,
            t_wall: EpochMs(self.t_wall),
            t_exp: self.t_exp,
            t_tentative: self.t_tentative,
            segment: self.segment as u32,
        })
    }
}
