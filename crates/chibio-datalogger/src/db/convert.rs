//! Conversions between `chibio_api` types and table rows.

use chibio_api::vars::Value;
use rusqlite::types::{ToSqlOutput, ValueRef};

/// The SQL value of a sample value (bools as 0/1).
pub(crate) fn value_sql(v: &Value) -> ToSqlOutput<'_> {
    ToSqlOutput::Borrowed(match v {
        Value::Bool(b) => ValueRef::Integer(*b as i64),
        Value::Int(i) => ValueRef::Integer(*i),
        Value::Float(f) => ValueRef::Real(*f),
        Value::String(s) => ValueRef::Text(s.as_bytes()),
    })
}
