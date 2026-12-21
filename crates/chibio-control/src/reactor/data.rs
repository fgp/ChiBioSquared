//! The reactor's data sinks (docs/datasink.md 2, 4): every owner thread
//! opens its own [`DataSink`] on the datalogger's socket, named
//! `reactor-<device>/<owner>`. The lanes (lifecycle, API, measure) own no
//! keys: their sinks carry the events their calls make, flushed at the end
//! of each call.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chibio_api::ids::DeviceId;
use chibio_cq::services::datalogger::{DataSink, DataSinkOptions, Reconnects, Schedule, Waker};

use crate::runtime::{SinkOpener, take_thread_events};

/// A sink's connection callback (the adapters thread's hang-up watch).
pub(super) type OnConnect = Box<dyn Fn(BorrowedFd<'_>)>;

/// Where and how the owners connect.
#[derive(Clone)]
pub(super) struct DataTarget {
    pub socket: PathBuf,
    pub base: String,
    pub reconnects: Arc<Reconnects>,
}

impl DataTarget {
    pub fn new(socket: PathBuf, device: &DeviceId, reconnects: Arc<Reconnects>) -> DataTarget {
        DataTarget { socket, base: format!("reactor-{device}"), reconnects }
    }

    fn options(&self, owner: &str, waker: Option<Waker>) -> DataSinkOptions {
        let mut o = DataSinkOptions::new(self.socket.clone(), self.base.clone(), owner);
        o.reconnects = self.reconnects.clone();
        o.waker = waker;
        o
    }

    /// A sink for `owner` on the calling thread.
    pub fn open(&self, owner: &str, waker: Option<Waker>, schedule: Schedule, on_connect: Option<OnConnect>) -> DataSink {
        let o = self.options(owner, waker);
        match on_connect {
            Some(f) => DataSink::with_on_connect(o, schedule, f),
            None => DataSink::new(o, schedule),
        }
    }

    /// The runtime's opener (script threads, the script monitor).
    pub fn opener(&self) -> SinkOpener {
        let t = self.clone();
        Arc::new(move |owner: &str, waker: Waker, schedule: Schedule| t.open(owner, Some(waker), schedule, None))
    }
}

thread_local! {
    /// This thread's lane sinks, per reactor (tests run several in a
    /// process, all on the test thread).
    static LANE_SINKS: RefCell<BTreeMap<u64, DataSink>> = RefCell::default();
}

/// The lane's owner name: `lifecycle`, `api`, `measure` on a `cq` lane;
/// `lane-<n>` on another thread (tests call the reactor directly).
fn lane_owner() -> String {
    static N: AtomicU64 = AtomicU64::new(1);
    match std::thread::current().name().and_then(|n| n.strip_prefix("cq-lane-")) {
        Some(lane) => lane.to_string(),
        None => format!("lane-{}", N.fetch_add(1, Ordering::Relaxed)),
    }
}

/// Whether the calling thread is a `cq` lane (whose run loop runs its
/// timers).
fn on_lane() -> bool {
    std::thread::current().name().is_some_and(|n| n.starts_with("cq-lane-"))
}

/// The end of a lane call of reactor `id`: the events the call made, with
/// a checkpoint (a transactional event needs one), on this thread's lane
/// sink. Never waits for the datalogger. On a thread that is not a lane,
/// the sinks' due timers run first (its retries).
pub(super) fn flush_lane(id: u64, target: &DataTarget, stamp: u64) {
    if !on_lane() {
        chibio_cq::timers::run_due();
    }
    let events = take_thread_events();
    if events.is_empty() {
        return;
    }
    LANE_SINKS.with(|m| {
        let mut m = m.borrow_mut();
        let sink = m.entry(id).or_insert_with(|| target.open(&lane_owner(), None, Box::new(chibio_cq::timers::schedule), None));
        sink.report(Vec::new(), events, Some(stamp));
    });
}

/// A clear on this thread's lane sink, with a checkpoint (the datalogger
/// applies a clear at the next checkpoint).
pub(super) fn lane_clear(id: u64, target: &DataTarget, pattern: chibio_api::stream::ClearPattern, stamp: u64) {
    LANE_SINKS.with(|m| {
        let mut m = m.borrow_mut();
        let sink = m.entry(id).or_insert_with(|| target.open(&lane_owner(), None, Box::new(chibio_cq::timers::schedule), None));
        sink.clear(pattern, stamp);
        sink.report(Vec::new(), take_thread_events(), Some(stamp));
    });
}

/// Forgets this thread's lane sink of reactor `id` (it is dropped).
pub(super) fn drop_lane(id: u64) {
    let _ = LANE_SINKS.try_with(|m| m.borrow_mut().remove(&id));
}
