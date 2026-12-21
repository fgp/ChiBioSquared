//! The reactor's keyed view (design.md 6.10, 6.3): its own structures (the
//! variable store, the scripts' committed fields, timers and last runs, the
//! run context, the status) seen as keys, each with one value, for the data
//! stream.
//!
//! Every value carries its version, taken from the process's one counter
//! ([`next_version`]) where it is written, under the lock that guards it
//! (the store's write, a script's committed fields, the run context), so
//! a later value of a key always has the higher version. Keys without a
//! write of their own (a script's timers, last runs and active flag, the
//! status) take theirs while the reader holds their structure's lock (the
//! slot's timers lock; the status: when read, and an out-of-order read is
//! corrected by the next one, within the reactor's `CHECKPOINT_DELAY`).
//!
//! [`View`] remembers what was last seen per key: the value with the
//! highest version so far (a stale read from a slower thread, with a
//! lower version, is dropped), and removals as tombstones with the
//! version of the read that found the key gone. Threads collect without
//! waiting for each other; only `View`'s own lock, a leaf held for the
//! comparison, is shared. Metadata goes with the first entry of a key and
//! when it changes; a thread's full state after a (re)connect carries it
//! for every key.

use std::collections::{BTreeMap, BTreeSet};

pub use chibio_api::stream::next_version;
use chibio_api::stream::{Entry, Meta, PlainValue, keys};
use chibio_api::vars::{VarMeta, VarName};

/// A key's current value, metadata and version.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyValue {
    /// The value.
    pub value: PlainValue,
    /// Its metadata. `None` for a key that has none and never will: the
    /// metadata of another key (`<key>/meta.<field>`, design.md 7.14).
    pub meta: Option<Meta>,
    /// Its version ([`next_version`]).
    pub version: u64,
}

/// The structure a key belongs to (its versions come from there).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    /// `var/…`: the store.
    Store,
    /// `script/<s>/…`: the script's committed fields.
    Fields,
    /// `run/active|timer|last_run/<s>…`: the script's timers.
    Timers,
    /// Other `run/…` keys: the run context.
    Run,
    /// `status/…`, and everything else.
    Status,
}

impl Source {
    /// The structure of `key`.
    pub fn of(key: &str) -> Source {
        if key.starts_with("var/") {
            Source::Store
        } else if key.starts_with("script/") {
            Source::Fields
        } else if key.starts_with("run/active/") || key.starts_with("run/timer/") || key.starts_with("run/last_run/") {
            Source::Timers
        } else if key.starts_with("run/") {
            Source::Run
        } else {
            Source::Status
        }
    }
}

/// What a send read: the current keys and, per structure read (and per
/// script for a script's parts), the version of that read, which a key
/// found missing is removed at. A structure not read removes nothing.
#[derive(Clone, Debug, Default)]
pub struct Collected {
    /// The keys read, with their values.
    pub keys: BTreeMap<String, KeyValue>,
    /// `(source, script)` → the version of the read.
    pub read_at: BTreeMap<(Source, Option<String>), u64>,
}

impl Collected {
    /// The version at which `key`'s absence was seen, if its structure was
    /// read.
    fn absent_at(&self, key: &str) -> Option<u64> {
        let src = Source::of(key);
        let script = match src {
            Source::Fields => key.strip_prefix("script/").and_then(|r| r.split('/').next()),
            Source::Timers => key.split('/').nth(2),
            _ => None,
        };
        self.read_at
            .get(&(src, script.map(str::to_string)))
            .or_else(|| self.read_at.get(&(src, None)))
            .copied()
    }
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
    /// The whole view.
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

    /// Covers no key.
    pub fn is_empty(&self) -> bool {
        !self.all && self.script.is_none() && self.vars.is_empty()
    }
}

struct Known {
    /// `None`: removed (a tombstone, so a stale read doesn't bring it back).
    value: Option<PlainValue>,
    meta: Option<Meta>,
    version: u64,
}

/// What was last seen per key. See the module docs.
#[derive(Default)]
pub struct View {
    known: BTreeMap<String, Known>,
}

impl View {
    /// Takes what a send read (keys of `scope` missing from it are
    /// removed) and returns the entries that are newer than what was seen.
    pub fn update(&mut self, scope: &Scope, current: Collected) -> Vec<Entry> {
        let mut out = Vec::new();
        for (k, old) in self.known.iter_mut() {
            if old.value.is_none() || !scope.covers(k) || current.keys.contains_key(k) {
                continue;
            }
            if let Some(v) = current.absent_at(k).filter(|v| *v > old.version) {
                old.value = None;
                old.version = v;
                out.push(Entry::remove(k.clone()).at(v));
            }
        }
        for (k, kv) in current.keys {
            match self.known.get_mut(&k) {
                Some(old) if kv.version <= old.version => {}
                Some(old) if old.value.as_ref().is_some_and(|v| same(v, &kv.value)) && old.meta == kv.meta => {
                    old.version = kv.version;
                }
                Some(old) => {
                    let meta = (old.value.is_none() || old.meta != kv.meta).then(|| kv.meta.clone()).flatten();
                    old.version = kv.version;
                    old.value = Some(kv.value.clone());
                    old.meta = kv.meta;
                    out.push(Entry { key: k, value: Some(kv.value), version: kv.version, meta, stamp: 0 });
                }
                None => {
                    out.push(Entry { key: k.clone(), value: Some(kv.value.clone()), version: kv.version, meta: kv.meta.clone(), stamp: 0 });
                    self.known.insert(k, Known { value: Some(kv.value), meta: kv.meta, version: kv.version });
                }
            }
        }
        out
    }

    /// Every present key with its value, version and metadata.
    pub fn full(&self) -> Vec<Entry> {
        self.known
            .iter()
            .filter_map(|(k, v)| {
                Some(Entry { key: k.clone(), value: Some(v.value.clone()?), version: v.version, meta: v.meta.clone(), stamp: 0 })
            })
            .collect()
    }

    /// Every key with its value (removed ones as removals), version and
    /// metadata: what a commit checkpoint carries (see the sink).
    pub fn all(&self) -> Vec<Entry> {
        self.known
            .iter()
            .map(|(k, v)| match &v.value {
                Some(x) => Entry { key: k.clone(), value: Some(x.clone()), version: v.version, meta: v.meta.clone(), stamp: 0 },
                None => Entry::remove(k.clone()).at(v.version),
            })
            .collect()
    }

    /// The current value of `key`, if known.
    pub fn get(&self, key: &str) -> Option<&PlainValue> {
        self.known.get(key).and_then(|k| k.value.as_ref())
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
    Meta::of_var(m)
}

/// A JSON value as plain data (`null`: none).
pub fn plain(j: &serde_json::Value) -> Option<PlainValue> {
    PlainValue::from_json(j)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::stream::KeyKind;

    fn kv(v: i64, version: u64) -> KeyValue {
        KeyValue { value: PlainValue::Int(v), meta: Some(Meta::new(KeyKind::Run)), version }
    }

    fn col(keys: Vec<(&str, KeyValue)>, read_at: u64) -> Collected {
        let mut c = Collected { keys: keys.into_iter().map(|(k, v)| (k.to_string(), v)).collect(), ..Collected::default() };
        for s in [Source::Fields, Source::Timers] {
            c.read_at.insert((s, Some("od".into())), read_at);
        }
        c
    }

    #[test]
    fn newer_versions_win_metadata_first_and_removals_within_the_scope() {
        let mut v = View::default();
        let s = Scope { script: Some("od".into()), ..Scope::default() };
        let e = v.update(&s, col(vec![("script/od/a", kv(1, 1)), ("run/timer/od/t", kv(2, 2))], 2));
        assert_eq!(e.len(), 2);
        assert!(e.iter().all(|e| e.meta.is_some()));
        let e2 = v.update(&s, col(vec![("script/od/a", kv(1, 1)), ("run/timer/od/t", kv(3, 5))], 5));
        assert_eq!(e2.len(), 1);
        assert!(e2[0].meta.is_none() && e2[0].version == 5);
        // A stale read (a slower thread, lower version) is dropped.
        assert!(v.update(&s, col(vec![("script/od/a", kv(1, 1)), ("run/timer/od/t", kv(2, 4))], 4)).is_empty());
        assert_eq!(v.get("run/timer/od/t"), Some(&PlainValue::Int(3)));
        // Another script's keys are not touched; a missing key of the scope
        // goes at the version of the read that found it missing.
        let other = Scope { script: Some("o".into()), ..Scope::default() };
        assert!(v.update(&other, Collected::default()).is_empty());
        let e3 = v.update(&s, col(vec![("script/od/a", kv(1, 1))], 7));
        assert_eq!(e3.len(), 1);
        assert_eq!((e3[0].key.as_str(), e3[0].value.as_ref(), e3[0].version), ("run/timer/od/t", None, 7));
        // An older read that still saw it doesn't bring it back.
        assert!(v.update(&s, col(vec![("script/od/a", kv(1, 1)), ("run/timer/od/t", kv(3, 6))], 6)).is_empty());
        assert!(v.full().iter().all(|e| e.key != "run/timer/od/t"));
        assert!(!s.covers("script/odx/a") && s.covers("run/active/od"));
        // NaN is no change.
        let n = KeyValue { value: PlainValue::Float(f64::NAN), meta: Some(Meta::new(KeyKind::Run)), version: 8 };
        let all = Scope::all();
        assert_eq!(v.update(&all, col(vec![("script/od/a", kv(1, 1)), ("x", n.clone())], 8)).len(), 1);
        let n2 = KeyValue { version: 9, ..n };
        assert!(v.update(&all, col(vec![("script/od/a", kv(1, 1)), ("x", n2)], 9)).is_empty());
    }
}
