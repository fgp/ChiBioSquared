//! The system state on the data stream (design.md 6.10, 5): `hal/…` (from
//! the supervisor's poll of the HAL's `health`) and `system/…` keys,
//! without a device.
//!
//! The publishing thread (`sup-publish`) owns these keys and sends them
//! through its own [`DataSink`] (docs/datasink.md 4), on the connection
//! `supervisor/watch`: what changed, non-blocking; a key that is gone (a
//! reactor removed, the HAL unreachable) becomes null. The thread waits
//! for its timers and for the datalogger's hang-up (`POLLRDHUP`, through
//! the sink's connection callback) in one `poll(2)`, so a restarted
//! datalogger gets the whole state again at once. Without a datalogger
//! nothing blocks: a failed connect costs a quick error.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chibio_api::hal::HalHealth;
use chibio_api::limits::{MAX_EVENT_TEXT, cut_text};
use chibio_api::stream::{Entry, KeyKind, Meta, PlainValue};
use chibio_cq::services::datalogger::{DataSink, DataSinkOptions, HangupWatch, poll_wait};

use crate::supervisor::lock;

/// The HAL's counters go at most this often.
pub const COUNTERS_INTERVAL: Duration = Duration::from_secs(10);
/// The publishing thread's connection (`supervisor/watch`).
pub const WATCH: &str = "watch";

/// What the system state needs besides its sender: the HAL counters'
/// rate limit. Shared by the supervisor's threads.
#[derive(Default)]
pub struct SystemStream {
    counters: Mutex<Option<(Instant, PlainValue)>>,
}

/// The sender of the system state: lives on the publishing thread (its
/// sink is not `Send`).
pub struct Publisher {
    sink: DataSink,
    watch: HangupWatch,
    /// The keys of the last publication (a key gone since becomes null).
    sent: BTreeSet<String>,
}

impl Publisher {
    /// A publisher to the datalogger's data-stream socket. Doesn't connect
    /// yet: the first [`publish`](Self::publish) does.
    pub fn new(socket: PathBuf) -> Publisher {
        let watch = HangupWatch::new();
        let opts = DataSinkOptions::new(socket, "supervisor", WATCH);
        let sink = DataSink::with_on_connect(opts, chibio_cq::timers::schedule, watch.on_connect());
        Publisher { sink, watch, sent: BTreeSet::new() }
    }

    /// Sends the changes of `current` (the whole system state: a key not
    /// in it is null).
    pub fn publish(&mut self, current: BTreeMap<String, PlainValue>) {
        let meta = Meta::new(KeyKind::Status);
        let mut entries: Vec<Entry> = self
            .sent
            .iter()
            .filter(|k| !current.contains_key(*k))
            .map(|k| Entry { meta: Some(meta.clone()), ..Entry::null(k.clone()) })
            .collect();
        self.sent = current.keys().cloned().collect();
        entries.extend(current.into_iter().map(|(k, v)| Entry { meta: Some(meta.clone()), ..Entry::set(k, v) }));
        self.sink.report(entries, Vec::new(), None);
    }

    /// Waits up to `timeout` for the sink's timers and the datalogger's
    /// hang-up, and handles what came.
    pub fn wait(&self, timeout: Duration) {
        let timeout = chibio_cq::timers::next_due().map_or(timeout, |at| {
            timeout.min(at.saturating_duration_since(Instant::now()))
        });
        poll_wait(Some(&self.watch), &[], timeout);
        if self.watch.check() {
            self.sink.hung_up();
        }
        chibio_cq::timers::run_due();
    }

    /// Whether the sink has a connection (tests).
    #[cfg(test)]
    pub fn connected(&self) -> bool {
        self.sink.connected()
    }
}

impl SystemStream {
    /// The `hal/…` keys of `h` (`None`: the HAL isn't reachable).
    pub fn hal_keys(&self, h: Option<&HalHealth>, out: &mut BTreeMap<String, PlainValue>) {
        let Some(h) = h else {
            out.insert("hal/healthy".into(), PlainValue::Bool(false));
            return;
        };
        out.insert("hal/healthy".into(), PlainValue::Bool(h.healthy));
        if let Some(b) = &h.bus {
            let mut m = BTreeMap::new();
            m.insert("state".to_string(), plain(&b.state));
            if let Some(e) = &b.last_error {
                m.insert("last_error".to_string(), PlainValue::String(cut(e)));
            }
            out.insert("hal/bus".into(), PlainValue::Map(m));
        }
        if let Some(w) = &h.watchdog {
            let mut m = BTreeMap::new();
            m.insert("enabled".to_string(), PlainValue::Bool(w.enabled));
            m.insert("kicking".to_string(), PlainValue::Bool(w.kicking));
            if let Some(r) = &w.stopped_reason {
                m.insert("stopped_reason".to_string(), PlainValue::String(cut(r)));
            }
            out.insert("hal/watchdog".into(), PlainValue::Map(m));
        }
        for s in &h.slots {
            out.insert(format!("hal/slot/{}", s.slot), plain(s));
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
            out.insert("hal/counters".into(), v.clone());
        }
    }
}

fn cut(s: &str) -> String {
    let mut s = s.to_string();
    cut_text(&mut s, MAX_EVENT_TEXT);
    s
}

/// Any serialisable value as plain data (`null` as an empty map).
pub fn plain<T: serde::Serialize>(v: &T) -> PlainValue {
    serde_json::to_value(v).ok().as_ref().and_then(PlainValue::from_json).unwrap_or(PlainValue::Map(BTreeMap::new()))
}
