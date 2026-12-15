//! Conversions between Rhai [`Dynamic`]s, store [`Value`]s and JSON, and the
//! "plain data" rule of `state` (docs/controlscripts.md, "Rules for `persist` and `state`").

use chibio_api::vars::Value;
use rhai::{Array, Dynamic, Map};

/// A store value as a Rhai value.
pub fn value_to_dynamic(v: &Value) -> Dynamic {
    match v {
        Value::Bool(b) => Dynamic::from_bool(*b),
        Value::Int(i) => Dynamic::from_int(*i),
        Value::Float(x) => Dynamic::from_float(*x),
        Value::String(s) => Dynamic::from(s.clone()),
    }
}

/// A Rhai scalar as a store value (`None` for anything else).
pub fn dynamic_to_value(d: &Dynamic) -> Option<Value> {
    if let Ok(b) = d.as_bool() {
        Some(Value::Bool(b))
    } else if let Ok(i) = d.as_int() {
        Some(Value::Int(i))
    } else if let Ok(x) = d.as_float() {
        Some(Value::Float(x))
    } else if d.is_string() {
        Some(Value::String(d.clone().into_string().ok()?))
    } else {
        None
    }
}

/// A number (int or float) as `f64`.
pub fn num(d: &Dynamic) -> Option<f64> {
    d.as_float().ok().or_else(|| d.as_int().ok().map(|i| i as f64))
}

/// The user-facing type name of a value.
pub fn type_name(d: &Dynamic) -> String {
    let d = d.flatten_clone();
    if d.is_unit() {
        "()".into()
    } else if d.is_int() {
        "int".into()
    } else if d.is_float() {
        "float".into()
    } else if d.is_bool() {
        "bool".into()
    } else if d.is_string() {
        "string".into()
    } else if d.is_array() {
        "array".into()
    } else if d.is_map() {
        "map".into()
    } else {
        d.type_name().rsplit("::").next().unwrap_or("?").to_string()
    }
}

/// Converts plain data (numbers, bools, strings, `()` and arrays / maps of
/// those) to JSON. Anything else (function pointers, timestamps, custom
/// types, non-finite floats) is an error naming the offending path.
pub fn dynamic_to_json(d: &Dynamic, path: &str) -> Result<serde_json::Value, String> {
    let d = d.flatten_clone();
    if d.is_unit() {
        return Ok(serde_json::Value::Null);
    }
    if let Ok(b) = d.as_bool() {
        return Ok(serde_json::Value::Bool(b));
    }
    if let Ok(i) = d.as_int() {
        return Ok(serde_json::Value::from(i));
    }
    if let Ok(x) = d.as_float() {
        return serde_json::Number::from_f64(x)
            .map(serde_json::Value::Number)
            .ok_or_else(|| format!("{path} = {x} is not a finite number"));
    }
    if d.is_string() {
        return Ok(serde_json::Value::String(
            d.into_string().unwrap_or_default(),
        ));
    }
    if d.is_array() {
        let a = d.cast::<Array>();
        let mut out = Vec::with_capacity(a.len());
        for (i, x) in a.iter().enumerate() {
            out.push(dynamic_to_json(x, &format!("{path}[{i}]"))?);
        }
        return Ok(serde_json::Value::Array(out));
    }
    if d.is_map() {
        let m = d.cast::<Map>();
        let mut out = serde_json::Map::new();
        for (k, x) in m.iter() {
            out.insert(k.to_string(), dynamic_to_json(x, &format!("{path}.{k}"))?);
        }
        return Ok(serde_json::Value::Object(out));
    }
    Err(format!(
        "{path}: a {} is not plain data (allowed: numbers, bools, strings, arrays and maps of those)",
        type_name(&d)
    ))
}

/// JSON back to a Rhai value (integers stay ints, other numbers become
/// floats, `null` becomes `()`).
pub fn json_to_dynamic(j: &serde_json::Value) -> Dynamic {
    match j {
        serde_json::Value::Null => Dynamic::UNIT,
        serde_json::Value::Bool(b) => Dynamic::from_bool(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => Dynamic::from_int(i),
            None => Dynamic::from_float(n.as_f64().unwrap_or(0.0)),
        },
        serde_json::Value::String(s) => Dynamic::from(s.clone()),
        serde_json::Value::Array(a) => {
            Dynamic::from_array(a.iter().map(json_to_dynamic).collect())
        }
        serde_json::Value::Object(o) => {
            let mut m = Map::new();
            for (k, v) in o {
                m.insert(k.as_str().into(), json_to_dynamic(v));
            }
            Dynamic::from_map(m)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trip_of_plain_data() {
        let mut m = Map::new();
        m.insert("a".into(), Dynamic::from_int(3));
        m.insert("b".into(), Dynamic::from_float(0.5));
        m.insert(
            "c".into(),
            Dynamic::from_array(vec![Dynamic::from("x".to_string()), Dynamic::UNIT]),
        );
        let d = Dynamic::from_map(m);
        let j = dynamic_to_json(&d, "state").unwrap();
        assert_eq!(
            j,
            serde_json::json!({"a": 3, "b": 0.5, "c": ["x", null]})
        );
        let back = json_to_dynamic(&j);
        assert_eq!(dynamic_to_json(&back, "s").unwrap(), j);
    }

    #[test]
    fn non_plain_data_is_rejected() {
        let f = Dynamic::from(rhai::FnPtr::new("foo").unwrap());
        assert!(dynamic_to_json(&f, "state.f").unwrap_err().contains("state.f"));
        let nan = Dynamic::from_float(f64::NAN);
        assert!(dynamic_to_json(&nan, "state.x").is_err());
    }
}
