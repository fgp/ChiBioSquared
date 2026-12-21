//! The stored state of the devices (design.md 6.10): the
//! `state` table (one row per key of a device's consistent state as of its
//! last commit) and `state_commits` (the checkpoint it is from).

use chibio_api::stream::{Meta, PlainValue};
use chibio_api::vars::VarType;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{DbError, Result, json_err};

/// One stored key.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredEntry {
    pub key: String,
    /// `None`: null (docs/datasink.md 1: a key set to null is kept, with
    /// no value).
    pub value: Option<PlainValue>,
    pub meta: Option<Meta>,
}

/// A device's `state_commits` row.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredCommit {
    /// The highest `seq` given to the device before the checkpoint.
    pub seq: u64,
    /// Experiment time of the checkpoint; `None` without a run.
    pub t_exp: Option<f64>,
}

/// The value of a `state.value` column: arrays and maps are JSON text
/// starting with `[` or `{`; other text is a string.
fn value_of(v: ValueRef<'_>) -> Result<Option<PlainValue>> {
    Ok(match v {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(PlainValue::Int(i)),
        ValueRef::Real(f) => Some(PlainValue::Float(f)),
        ValueRef::Text(t) => {
            let s = std::str::from_utf8(t).map_err(|e| DbError::Invalid(format!("state value: {e}")))?;
            if s.starts_with('[') || s.starts_with('{') {
                let j: serde_json::Value = serde_json::from_str(s).map_err(json_err("state value"))?;
                PlainValue::from_json(&j)
            } else {
                Some(PlainValue::String(s.to_string()))
            }
        }
        ValueRef::Blob(_) => return Err(DbError::Invalid("state value: a blob".into())),
    })
}

/// The stored state of `dev`, by key, nulls included (`value` `None`).
/// SQLite has no booleans: a declared variable's type turns 0/1 back into
/// one; other booleans read back as integers.
pub fn read_state(conn: &Connection, dev: i64) -> Result<Vec<StoredEntry>> {
    let mut st = conn.prepare_cached("SELECT key, value, meta FROM state WHERE dev = ?1 ORDER BY key")?;
    let mut rows = st.query([dev])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let key: String = r.get(0)?;
        let value = value_of(r.get_ref(1)?)?;
        let meta: Option<String> = r.get(2)?;
        let meta: Option<Meta> = match meta {
            Some(m) => Some(serde_json::from_str(&m).map_err(json_err(format!("meta of {key}")))?),
            None => None,
        };
        // A declared type says what a scalar was.
        let value = match (meta.as_ref().and_then(|m| m.ty), value) {
            (Some(VarType::Bool), Some(PlainValue::Int(i))) => Some(PlainValue::Bool(i != 0)),
            (Some(VarType::String), Some(PlainValue::Array(_) | PlainValue::Map(_))) => match r.get_ref(1)? {
                ValueRef::Text(t) => Some(PlainValue::String(String::from_utf8_lossy(t).into_owned())),
                _ => unreachable!("arrays and maps are text"),
            },
            (_, v) => v,
        };
        out.push(StoredEntry { key, value, meta });
    }
    Ok(out)
}

/// The `state_commits` row of `dev`.
pub fn read_state_commit(conn: &Connection, dev: i64) -> Result<Option<StoredCommit>> {
    Ok(conn
        .query_row(
            "SELECT seq, t_exp FROM state_commits WHERE dev = ?1",
            params![dev],
            |r| Ok(StoredCommit { seq: r.get::<_, i64>(0)? as u64, t_exp: r.get(1)? }),
        )
        .optional()?)
}
