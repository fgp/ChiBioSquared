//! The system state on the data stream (proposal 5.1, 7): `hal/…` (from
//! the supervisor's poll of the HAL's `health`) and `system/…` keys,
//! without a device and without checkpoints.
//!
//! The publishing thread sends on its own connection (`supervisor/watch`),
//! directly and non-blocking: the changed keys and, after a (re)connect,
//! the whole system state; the
//! supervisor's `cq-dispatch` watches its connection (`EPOLLRDHUP`), so a
//! restarted datalogger gets the state at once. Without a datalogger
//! nothing blocks: a failed connect costs a quick error.

use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chibio_api::hal::HalHealth;
use chibio_api::limits::{MAX_EVENT_TEXT, cut_text};
use chibio_api::stream::{KeyKind, Meta, PlainValue};
use chibio_control::coordinator::keyed::{Collected, KeyValue, Scope, Source, View, next_version};
use chibio_cq::Poster;
use chibio_cq::services::datalogger::{Batch, DataStream, DataStreamOptions};

use crate::supervisor::lock;

/// The HAL's counters go at most this often.
pub const COUNTERS_INTERVAL: Duration = Duration::from_secs(10);
/// The publishing thread's connection.
pub const WATCH: &str = "watch";

/// See the module docs.
pub struct SystemStream {
    ds: DataStream,
    view: Mutex<View>,
    counters: Mutex<Option<(Instant, PlainValue)>>,
    hung_up: Arc<AtomicBool>,
    poster: Arc<OnceLock<Poster>>,
}

impl SystemStream {
    pub fn new(socket: PathBuf) -> SystemStream {
        let hung_up: Arc<AtomicBool> = Arc::default();
        let poster: Arc<OnceLock<Poster>> = Arc::default();
        let mut opts = DataStreamOptions::new(socket, "supervisor", false);
        let (p, flag) = (poster.clone(), hung_up.clone());
        opts.on_connect = Some(Arc::new(move |thread: &str, fd: BorrowedFd<'_>| {
            if thread != WATCH {
                return;
            }
            if let (Some(p), Ok(fd)) = (p.get(), fd.try_clone_to_owned()) {
                let flag = flag.clone();
                p.watch_hangup(fd, Box::new(move || flag.store(true, Ordering::SeqCst)));
            }
        }));
        SystemStream { ds: DataStream::new(opts), view: Mutex::default(), counters: Mutex::default(), hung_up, poster }
    }

    /// The supervisor's `cq-dispatch`, which watches the publishing
    /// thread's connection.
    pub fn set_poster(&self, p: Poster) {
        let _ = self.poster.set(p);
    }

    /// On the publishing thread: the changed keys of `current` (the whole
    /// system state, read by this one thread: one new version for all of
    /// it); reconnects when the datalogger closed the connection or it is
    /// down.
    pub fn publish(&self, mut current: BTreeMap<String, KeyValue>) {
        if self.hung_up.swap(false, Ordering::SeqCst) {
            self.ds.disconnect();
        }
        let version = next_version();
        for kv in current.values_mut() {
            kv.version = version;
        }
        let read = Collected { keys: current, read_at: [((Source::Status, None), version)].into() };
        let entries = lock(&self.view).update(&Scope::all(), read);
        if entries.is_empty() && self.ds.connected() {
            return;
        }
        let batch = Batch { entries, events: Vec::new(), checkpoint: None };
        self.ds.send(WATCH, batch, &mut || lock(&self.view).full());
    }

    /// The `hal/…` keys of `h` (`None`: the HAL isn't reachable).
    pub fn hal_keys(&self, h: Option<&HalHealth>, out: &mut BTreeMap<String, KeyValue>) {
        let Some(h) = h else {
            out.insert("hal/healthy".into(), kv(PlainValue::Bool(false)));
            return;
        };
        out.insert("hal/healthy".into(), kv(PlainValue::Bool(h.healthy)));
        if let Some(b) = &h.bus {
            let mut m = BTreeMap::new();
            m.insert("state".to_string(), plain(&b.state));
            if let Some(e) = &b.last_error {
                m.insert("last_error".to_string(), PlainValue::String(cut(e)));
            }
            out.insert("hal/bus".into(), kv(PlainValue::Map(m)));
        }
        if let Some(w) = &h.watchdog {
            let mut m = BTreeMap::new();
            m.insert("enabled".to_string(), PlainValue::Bool(w.enabled));
            m.insert("kicking".to_string(), PlainValue::Bool(w.kicking));
            if let Some(r) = &w.stopped_reason {
                m.insert("stopped_reason".to_string(), PlainValue::String(cut(r)));
            }
            out.insert("hal/watchdog".into(), kv(PlainValue::Map(m)));
        }
        for s in &h.slots {
            out.insert(format!("hal/slot/{}", s.slot), kv(plain(s)));
        }
        // The counters move all the time: at most every 10 s.
        let mut c = lock(&self.counters);
        if c.as_ref().is_none_or(|(t, _)| t.elapsed() >= COUNTERS_INTERVAL) {
            let mut m = BTreeMap::new();
            if let Some(b) = &h.bus {
                m.insert("mux_resets".to_string(), PlainValue::Int(b.mux_resets as i64));
                m.insert("transient_errors".to_string(), PlainValue::Int(b.transient_errors as i64));
                m.insert("failed_bursts".to_string(), PlainValue::Int(b.failed_bursts as i64));
            }
            if let Some(w) = &h.watchdog {
                m.insert("watchdog_kicks".to_string(), PlainValue::Int(w.kicks as i64));
            }
            *c = Some((Instant::now(), PlainValue::Map(m)));
        }
        if let Some((_, v)) = c.as_ref() {
            out.insert("hal/counters".into(), kv(v.clone()));
        }
    }
}

fn cut(s: &str) -> String {
    let mut s = s.to_string();
    cut_text(&mut s, MAX_EVENT_TEXT);
    s
}

/// A system-state entry (shown, never resumed); [`SystemStream::publish`]
/// gives it its version.
pub fn kv(value: PlainValue) -> KeyValue {
    KeyValue { value, meta: Meta::new(KeyKind::Status), version: 0 }
}

/// Any serialisable value as plain data (`null` as an empty map).
pub fn plain<T: serde::Serialize>(v: &T) -> PlainValue {
    serde_json::to_value(v).ok().as_ref().and_then(PlainValue::from_json).unwrap_or(PlainValue::Map(BTreeMap::new()))
}
