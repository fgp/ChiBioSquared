//! The `state` namespace of one script (docs/controlscripts.md, "Private memory: persist
//! and state"): declared fields with their types, the committed map and
//! the working copy of the current handler run.

use std::collections::BTreeMap;

use rhai::{Dynamic, Map};

use crate::convert::{dynamic_to_json, json_to_dynamic, type_name};

/// The type a field keeps (from its default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Int,
    Float,
    Bool,
    String,
    Array,
    Map,
}

impl FieldType {
    fn of(d: &Dynamic) -> Option<FieldType> {
        if d.is_int() {
            Some(FieldType::Int)
        } else if d.is_float() {
            Some(FieldType::Float)
        } else if d.is_bool() {
            Some(FieldType::Bool)
        } else if d.is_string() {
            Some(FieldType::String)
        } else if d.is_array() {
            Some(FieldType::Array)
        } else if d.is_map() {
            Some(FieldType::Map)
        } else {
            None
        }
    }

    fn name(self) -> &'static str {
        match self {
            FieldType::Int => "an int",
            FieldType::Float => "a float",
            FieldType::Bool => "a bool",
            FieldType::String => "a string",
            FieldType::Array => "an array",
            FieldType::Map => "a map",
        }
    }
}

/// Which private map a field belongs to (docs/controlscripts.md, "Private memory: persist and state").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `persist.x`: kept for the whole experiment.
    Persist,
    /// `state.x`: set back to its default at every deactivation.
    Session,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Kind::Persist => "persist",
            Kind::Session => "state",
        }
    }
}

/// The two private maps (`persist` and `state`) of one script. Field names
/// are unique across both, so a checkpoint and the API see one flat map.
#[derive(Default)]
pub struct StateStore {
    fields: BTreeMap<String, (FieldType, Kind)>,
    committed: Map,
    working: Map,
    /// The declared defaults (for the reset of the `state` fields).
    defaults: Map,
    loading: bool,
    /// The write version of the committed state (each change of it takes
    /// [`chibio_api::stream::next_version`]).
    version: u64,
}

impl StateStore {
    pub fn new_loading() -> Self {
        StateStore {
            loading: true,
            ..Default::default()
        }
    }

    fn declared_list(&self, kind: Kind) -> String {
        let l: Vec<&str> = self
            .fields
            .iter()
            .filter(|(_, (_, k))| *k == kind)
            .map(|(n, _)| n.as_str())
            .collect();
        if l.is_empty() {
            "none".into()
        } else {
            l.join(", ")
        }
    }

    fn undeclared(&self, kind: Kind, name: &str) -> String {
        format!(
            "{}.{name} is not declared (declared: {})",
            kind.label(),
            self.declared_list(kind)
        )
    }

    /// Checks `value` against `name`'s type; returns the (coerced) value.
    fn check(&self, name: &str, ty: FieldType, value: Dynamic) -> Result<Dynamic, String> {
        let value = value.flatten();
        let label = self.fields.get(name).map_or("state", |(_, k)| k.label());
        // Plain data only (also checks nested contents).
        dynamic_to_json(&value, &format!("{label}.{name}"))?;
        match (ty, FieldType::of(&value)) {
            (a, Some(b)) if a == b => Ok(value),
            (FieldType::Float, Some(FieldType::Int)) => {
                Ok(Dynamic::from_float(value.as_int().unwrap_or(0) as f64))
            }
            (FieldType::Int, Some(FieldType::Float)) => {
                let x = value.as_float().unwrap_or(f64::NAN);
                if x.is_finite() && x.fract() == 0.0 && x.abs() < 9.0e15 {
                    Ok(Dynamic::from_int(x as i64))
                } else {
                    Err(format!(
                        "{label}.{name} is an int (declared with an int default); got {x} \
                         (declare it with a float default such as 0.0)"
                    ))
                }
            }
            _ => Err(format!(
                "{label}.{name} is {}; cannot assign a {}",
                ty.name(),
                type_name(&value)
            )),
        }
    }

    /// `state.name` / `persist.name` (reads the working copy).
    pub fn get(&self, kind: Kind, name: &str) -> Result<Dynamic, String> {
        match self.working.get(name) {
            Some(v) if self.fields.get(name).is_some_and(|(_, k)| *k == kind) => Ok(v.clone()),
            _ => Err(self.undeclared(kind, name)),
        }
    }

    /// `state.name = value`. While loading this declares the field.
    pub fn set(&mut self, kind: Kind, name: &str, value: Dynamic) -> Result<(), String> {
        let label = kind.label();
        if self.loading {
            let value = value.flatten();
            dynamic_to_json(&value, &format!("{label}.{name}"))?;
            let ty = FieldType::of(&value).ok_or_else(|| {
                format!(
                    "{label}.{name}: a {} cannot be a field (numbers, bools, strings, arrays, maps)",
                    type_name(&value)
                )
            })?;
            if let Some((_, other)) = self.fields.get(name) {
                if *other != kind {
                    return Err(format!(
                        "{label}.{name}: the name is already declared in {}",
                        other.label()
                    ));
                }
            }
            self.fields.insert(name.to_string(), (ty, kind));
            self.working.insert(name.into(), value);
            return Ok(());
        }
        let (ty, _) = *self
            .fields
            .get(name)
            .filter(|(_, k)| *k == kind)
            .ok_or_else(|| self.undeclared(kind, name))?;
        let v = self.check(name, ty, value)?;
        self.working.insert(name.into(), v);
        Ok(())
    }

    /// Sets the `state` fields back to their defaults (deactivation).
    pub fn reset_session(&mut self) {
        for (name, (_, k)) in &self.fields {
            if *k == Kind::Session {
                if let Some(d) = self.defaults.get(name.as_str()) {
                    self.committed.insert(name.as_str().into(), d.clone());
                }
            }
        }
        self.working = self.committed.clone();
        self.version = chibio_api::stream::next_version();
    }

    /// Ends the load phase: the declared defaults become the committed state.
    pub fn finish_loading(&mut self) {
        self.loading = false;
        self.committed = self.working.clone();
        self.defaults = self.working.clone();
        self.version = chibio_api::stream::next_version();
    }

    /// Starts a handler run: a fresh working copy.
    pub fn begin(&mut self) {
        self.working = self.committed.clone();
    }

    /// The declared field names.
    pub fn fields(&self) -> Vec<String> {
        self.fields.keys().cloned().collect()
    }

    /// Each field of the working copy is at most
    /// [`MAX_VALUE_BYTES`](chibio_api::limits::MAX_VALUE_BYTES) encoded
    /// (proposal 4.2: one value of the keyed state).
    pub fn check_fields(&self) -> Result<(), String> {
        for (k, j) in self.map_json(&self.working) {
            let len = chibio_api::stream::PlainValue::from_json(&j).map_or(0, |v| v.encoded_len());
            let max = chibio_api::limits::MAX_VALUE_BYTES;
            if len > max {
                let label = self.fields.get(&k).map_or("state", |(_, kind)| kind.label());
                return Err(format!(
                    "{label}.{k} is {len} bytes, at most {max} allowed (split it over several fields)"
                ));
            }
        }
        Ok(())
    }

    /// Whether the working copy fits `max_bytes` serialised and each field
    /// its bound (the check of [`commit`](Self::commit), without
    /// committing).
    pub fn check_size(&self, max_bytes: usize) -> Result<(), String> {
        self.check_fields()?;
        let json = serde_json::to_vec(&self.map_json(&self.working)).unwrap_or_default();
        if json.len() > max_bytes {
            return Err(format!(
                "state is {} bytes serialised, more than the limit of {max_bytes}",
                json.len()
            ));
        }
        Ok(())
    }

    /// Completes a run: the working copy becomes the committed state, unless
    /// it exceeds `max_bytes` serialised (then it is discarded, error).
    pub fn commit(&mut self, max_bytes: usize) -> Result<(), String> {
        let json = serde_json::to_vec(&self.map_json(&self.working)).unwrap_or_default();
        if let Err(e) = self.check_fields() {
            self.working = self.committed.clone();
            return Err(e);
        }
        if json.len() > max_bytes {
            self.working = self.committed.clone();
            return Err(format!(
                "state is {} bytes serialised, more than the limit of {max_bytes}",
                json.len()
            ));
        }
        self.committed = std::mem::take(&mut self.working);
        self.working = self.committed.clone();
        self.version = chibio_api::stream::next_version();
        Ok(())
    }

    /// Discards the working copy.
    pub fn rollback(&mut self) {
        self.working = self.committed.clone();
    }

    fn map_json(&self, m: &Map) -> serde_json::Map<String, serde_json::Value> {
        m.iter()
            .filter_map(|(k, v)| {
                dynamic_to_json(v, k)
                    .ok()
                    .map(|j| (k.to_string(), j))
            })
            .collect()
    }

    /// Whether `field` is a `persist` or a `state` field.
    pub fn kind_of(&self, field: &str) -> Option<Kind> {
        self.fields.get(field).map(|(_, k)| *k)
    }

    /// The committed state as JSON (for the API and checkpoints).
    pub fn committed_json(&self) -> serde_json::Map<String, serde_json::Value> {
        self.map_json(&self.committed)
    }

    /// Overwrites the committed state with saved values (restore). Returns the
    /// saved fields that were dropped, with the reason (undeclared, or no
    /// longer of the declared type; those keep their default).
    pub fn restore(
        &mut self,
        saved: &serde_json::Map<String, serde_json::Value>,
    ) -> Vec<(String, String)> {
        let mut dropped = Vec::new();
        for (k, j) in saved {
            let Some((ty, _)) = self.fields.get(k).copied() else {
                dropped.push((k.clone(), "no longer declared".to_string()));
                continue;
            };
            // (SQLite has no booleans: a stored top-level bool reads back
            // as 0 or 1.)
            let j = match (ty, j.as_i64()) {
                (FieldType::Bool, Some(i @ (0 | 1))) => &serde_json::Value::Bool(i == 1),
                _ => j,
            };
            match self.check(k, ty, json_to_dynamic(j)) {
                Ok(v) => {
                    self.committed.insert(k.as_str().into(), v);
                }
                Err(e) => dropped.push((k.clone(), format!("type changed: {e}"))),
            }
        }
        self.working = self.committed.clone();
        self.version = chibio_api::stream::next_version();
        dropped
    }

    /// Sets one committed field from outside (`set_value`): of its declared
    /// type, at most [`MAX_VALUE_BYTES`](chibio_api::limits::MAX_VALUE_BYTES)
    /// encoded. A run in progress continues from it.
    pub fn set_committed(&mut self, field: &str, value: &serde_json::Value) -> Result<(), String> {
        let (ty, kind) = *self.fields.get(field).ok_or_else(|| format!("no field {field}"))?;
        let v = self.check(field, ty, json_to_dynamic(value))?;
        let len = chibio_api::stream::PlainValue::from_json(value).map_or(0, |v| v.encoded_len());
        let max = chibio_api::limits::MAX_VALUE_BYTES;
        if len > max {
            return Err(format!("{}.{field}: {len} bytes, at most {max} allowed", kind.label()));
        }
        self.committed.insert(field.into(), v.clone());
        self.working.insert(field.into(), v);
        self.version = chibio_api::stream::next_version();
        Ok(())
    }

    /// The write version of the committed state.
    pub fn version(&self) -> u64 {
        self.version
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loaded() -> StateStore {
        let mut s = StateStore::new_loading();
        s.set(Kind::Session, "n", Dynamic::from_int(0)).unwrap();
        s.set(Kind::Session, "x", Dynamic::from_float(0.0)).unwrap();
        s.set(Kind::Session, "list", Dynamic::from_array(vec![])).unwrap();
        s.finish_loading();
        s
    }

    #[test]
    fn types_are_enforced_with_number_coercion() {
        let mut s = loaded();
        s.begin();
        s.set(Kind::Session, "x", Dynamic::from_int(2)).unwrap();
        assert!(s.get(Kind::Session, "x").unwrap().is_float());
        s.set(Kind::Session, "n", Dynamic::from_float(3.0)).unwrap();
        assert_eq!(s.get(Kind::Session, "n").unwrap().as_int().unwrap(), 3);
        assert!(s.set(Kind::Session, "n", Dynamic::from_float(3.5)).unwrap_err().contains("int"));
        assert!(s.set(Kind::Session, "x", Dynamic::from("a".to_string())).is_err());
        let e = s.set(Kind::Session, "nn", Dynamic::from_int(1)).unwrap_err();
        assert_eq!(e, "state.nn is not declared (declared: list, n, x)");
        assert!(s.get(Kind::Session, "nn").is_err());
    }

    #[test]
    fn commit_and_rollback() {
        let mut s = loaded();
        s.begin();
        s.set(Kind::Session, "n", Dynamic::from_int(5)).unwrap();
        s.commit(1 << 20).unwrap();
        s.begin();
        s.set(Kind::Session, "n", Dynamic::from_int(6)).unwrap();
        s.rollback();
        assert_eq!(s.committed_json()["n"], 5);
        s.begin();
        s.set(Kind::Session, "list", Dynamic::from_array(vec![Dynamic::from_int(1); 100]))
            .unwrap();
        assert!(s.commit(50).is_err());
        assert_eq!(s.committed_json()["list"], serde_json::json!([]));
    }

    #[test]
    fn persist_and_session_maps() {
        let mut s = StateStore::new_loading();
        s.set(Kind::Persist, "keep", Dynamic::from_int(1)).unwrap();
        s.set(Kind::Session, "tmp", Dynamic::from_int(2)).unwrap();
        assert!(s.set(Kind::Persist, "tmp", Dynamic::from_int(0)).is_err());
        s.finish_loading();
        s.begin();
        s.set(Kind::Persist, "keep", Dynamic::from_int(10)).unwrap();
        s.set(Kind::Session, "tmp", Dynamic::from_int(20)).unwrap();
        // A name of one map is not visible in the other.
        assert!(s.get(Kind::Session, "keep").is_err());
        assert!(s.set(Kind::Persist, "tmp", Dynamic::from_int(1)).is_err());
        s.commit(1 << 20).unwrap();
        s.reset_session();
        assert_eq!(s.committed_json()["keep"], 10);
        assert_eq!(s.committed_json()["tmp"], 2);
    }

    #[test]
    fn restore_drops_undeclared_and_mistyped() {
        let mut s = loaded();
        let saved: serde_json::Map<_, _> = serde_json::json!({"n": 7, "gone": 1, "x": "s"})
            .as_object()
            .unwrap()
            .clone();
        let dropped = s.restore(&saved);
        assert_eq!(dropped.len(), 2);
        assert_eq!(s.committed_json()["n"], 7);
        assert_eq!(s.committed_json()["x"], 0.0);
    }
}
