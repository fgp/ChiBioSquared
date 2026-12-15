//! The reactor's keyed view (proposal 5.1, 8): its own structures (the
//! variable store, the scripts' committed fields, timers and last runs, the
//! run context, the status) seen as keys, each with one value, for the data
//! stream.
//!
//! [`View`] remembers what was last seen per key, with its version and
//! metadata. A send reads the current values of the keys it covers (its
//! [`Scope`]) and numbers each change with the next value of the process's
//! one counter, reads and numbering serialised (the sink's `collecting`
//! lock), so of two threads that see the same key the later one also has
//! the higher version: the datalogger's "newest version per key" then
//! holds the newest value. (The versions are the view's, given when it
//! sees a change, not the store's at the write.) Metadata goes with the
//! first entry of a key and when it changes; a thread's full state after a
//! (re)connect carries it for every key.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use chibio_api::stream::{Entry, KeyKind, Meta, PlainValue, keys};
use chibio_api::vars::{VarKind, VarMeta, VarName};

static VERSION: AtomicU64 = AtomicU64::new(0);

/// The next write version of this process (never 0).
pub fn next_version() -> u64 {
    VERSION.fetch_add(1, Ordering::SeqCst) + 1
}

/// A key's current value and metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyValue {
    pub value: PlainValue,
    pub meta: Meta,
}

/// The keys a send covers.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// The whole view (the coordinator, a full state, a commit checkpoint).
    pub all: bool,
    /// A script's own keys: `script/<s>/…`, `run/timer/<s>/…`,
    /// `run/last_run/<s>/…`, `run/active/<s>`.
    pub script: Option<String>,
    /// Variables written by the sending thread.
    pub vars: BTreeSet<VarName>,
}

impl Scope {
    pub fn all() -> Scope {
        Scope { all: true, ..Scope::default() }
    }

    /// Whether `key` is one of the scope's keys.
    pub fn covers(&self, key: &str) -> bool {
        if self.all {
            return true;
        }
        if let Some(s) = &self.script
            && (key.strip_prefix("script/").is_some_and(|r| r.strip_prefix(s.as_str()).is_some_and(|r| r.starts_with('/')))
                || key.strip_prefix("run/timer/").is_some_and(|r| r.strip_prefix(s.as_str()).is_some_and(|r| r.starts_with('/')))
                || key.strip_prefix("run/last_run/").is_some_and(|r| r.strip_prefix(s.as_str()).is_some_and(|r| r.starts_with('/')))
                || key == keys::run_active(s))
        {
            return true;
        }
        keys::var_name(key).is_some_and(|n| self.vars.iter().any(|v| v.as_str() == n))
    }

    pub fn is_empty(&self) -> bool {
        !self.all && self.script.is_none() && self.vars.is_empty()
    }
}

struct Known {
    value: PlainValue,
    meta: Meta,
    version: u64,
}

/// What was last seen per key. See the module docs.
#[derive(Default)]
pub struct View {
    known: BTreeMap<String, Known>,
}

impl View {
    /// Takes the current values of `scope`'s keys (`current`; a key of the
    /// scope that is missing is removed) and returns the entries that
    /// changed, each with a new version.
    pub fn update(&mut self, scope: &Scope, current: BTreeMap<String, KeyValue>) -> Vec<Entry> {
        let mut out = Vec::new();
        let gone: Vec<String> = self.known.keys().filter(|k| scope.covers(k) && !current.contains_key(*k)).cloned().collect();
        for k in gone {
            self.known.remove(&k);
            out.push(Entry::remove(k).at(next_version()));
        }
        for (k, kv) in current {
            match self.known.get_mut(&k) {
                Some(old) if same(&old.value, &kv.value) && old.meta == kv.meta => {}
                Some(old) => {
                    let meta = (old.meta != kv.meta).then(|| kv.meta.clone());
                    old.version = next_version();
                    old.value = kv.value.clone();
                    old.meta = kv.meta;
                    out.push(Entry { key: k, value: Some(kv.value), version: old.version, meta });
                }
                None => {
                    let version = next_version();
                    out.push(Entry { key: k.clone(), value: Some(kv.value.clone()), version, meta: Some(kv.meta.clone()) });
                    self.known.insert(k, Known { value: kv.value, meta: kv.meta, version });
                }
            }
        }
        out
    }

    /// Every known key with its value, version and metadata.
    pub fn full(&self) -> Vec<Entry> {
        self.known
            .iter()
            .map(|(k, v)| Entry { key: k.clone(), value: Some(v.value.clone()), version: v.version, meta: Some(v.meta.clone()) })
            .collect()
    }

    /// The current value of `key`, if known.
    pub fn get(&self, key: &str) -> Option<&PlainValue> {
        self.known.get(key).map(|k| &k.value)
    }
}

/// Equal, floats by their bits (a NaN equals itself: no new version every
/// time it is looked at).
fn same(a: &PlainValue, b: &PlainValue) -> bool {
    match (a, b) {
        (PlainValue::Float(x), PlainValue::Float(y)) => x.to_bits() == y.to_bits(),
        (PlainValue::Array(x), PlainValue::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b)),
        (PlainValue::Map(x), PlainValue::Map(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|((ka, a), (kb, b))| ka == kb && same(a, b))
        }
        (a, b) => a == b,
    }
}

/// The metadata of a declared variable.
pub fn var_meta(m: &VarMeta) -> Meta {
    let kind = match m.kind {
        VarKind::Output | VarKind::Bidirectional | VarKind::Raw | VarKind::RawConfig => KeyKind::Output { persist: m.persist },
        _ => KeyKind::Input { persist: m.persist },
    };
    let mut meta = Meta::new(kind);
    meta.ty = Some(m.ty);
    meta.direction = Some(m.kind);
    meta.owner = Some(m.owner.clone());
    meta.controlled_by = m.controlled_by.clone();
    meta.role = m.role;
    meta.record = m.record;
    meta.unit = m.unit.clone();
    meta.description = m.description.clone();
    meta.label = m.label.clone();
    meta.group = m.group.clone();
    meta.plot = m.plot.clone();
    meta.min = m.min;
    meta.max = m.max;
    meta.step = m.step;
    meta.precision = m.precision;
    meta.choices = m.choices.clone();
    meta.advanced = m.advanced;
    meta.overview = m.overview;
    meta
}

/// A JSON value as plain data (`null`: none).
pub fn plain(j: &serde_json::Value) -> Option<PlainValue> {
    PlainValue::from_json(j)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kv(v: i64) -> KeyValue {
        KeyValue { value: PlainValue::Int(v), meta: Meta::new(KeyKind::Run) }
    }

    #[test]
    fn changes_get_new_versions_metadata_first_and_removals_within_the_scope() {
        let mut v = View::default();
        let s = Scope { script: Some("od".into()), ..Scope::default() };
        let e = v.update(&s, [("script/od/a".to_string(), kv(1)), ("run/timer/od/t".to_string(), kv(2))].into());
        assert_eq!(e.len(), 2);
        assert!(e.iter().all(|e| e.meta.is_some()));
        let e2 = v.update(&s, [("script/od/a".to_string(), kv(1)), ("run/timer/od/t".to_string(), kv(3))].into());
        assert_eq!(e2.len(), 1);
        assert!(e2[0].meta.is_none() && e2[0].version > e[1].version.max(e[0].version));
        // Another script's keys are not touched; a missing key of the scope goes.
        let other = Scope { script: Some("o".into()), ..Scope::default() };
        assert!(v.update(&other, BTreeMap::new()).is_empty());
        let e3 = v.update(&s, [("script/od/a".to_string(), kv(1))].into());
        assert_eq!(e3.len(), 1);
        assert_eq!((e3[0].key.as_str(), e3[0].value.as_ref()), ("run/timer/od/t", None));
        assert!(!s.covers("script/odx/a") && s.covers("run/active/od"));
        // NaN is no change.
        let n = KeyValue { value: PlainValue::Float(f64::NAN), meta: Meta::new(KeyKind::Run) };
        let all = Scope::all();
        let mut cur: BTreeMap<String, KeyValue> = [("script/od/a".to_string(), kv(1)), ("x".to_string(), n)].into();
        assert_eq!(v.update(&all, cur.clone()).len(), 1);
        assert!(v.update(&all, std::mem::take(&mut cur)).is_empty());
    }
}
