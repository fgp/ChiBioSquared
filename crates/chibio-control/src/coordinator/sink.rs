//! The data side of a reactor (proposal 5.1, 8): the time and run context
//! (the `run/` keys), the alerts, and the sends of the data stream.
//!
//! The reactor numbers and stamps nothing: the datalogger does. Every
//! thread sends its own updates on its own connection ([`DataStream`],
//! client name `reactor-<device>/<thread>`), directly and non-blocking,
//! without a lock on the send path:
//! * a script thread after each handler run: its script's keys and the
//!   variables it wrote, then a checkpoint;
//! * an API lane after a write, the same with the variables it wrote;
//! * the coordinator (maintenance thread) every [`CHECKPOINT_DELAY`]: what
//!   changed anywhere in the keyed view (so writes of threads that send
//!   nothing themselves, such as the adapters', get there too), then a
//!   checkpoint. Its full state after a (re)connect is the whole view; the
//!   reactor's `cq-dispatch` watches its connection (`EPOLLRDHUP`) and
//!   wakes it when the datalogger goes, so it reconnects and sends;
//! * any thread an event as it happens (without a checkpoint);
//! * commit checkpoints (join, leave, shutdown, the restart for a wedged
//!   script) from the thread that makes them, after the whole view.
//!
//! A thread whose connection is new sends the whole keyed view as last
//! seen first (blocking); versions make the overlap with other threads'
//! keys harmless.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chibio_api::ids::{DeviceId, Slot};
use chibio_api::stream::{CheckpointArgs, EventRecord, KeyKind, Meta, PlainValue, keys};
use chibio_api::time::TimeSource;
use chibio_api::vars::VarName;
use chibio_clock::{Clock, EpochMs, MonoTime};
use chibio_cq::Poster;
use chibio_cq::services::datalogger::{Batch, DataStream, DataStreamOptions, Sent};

use super::keyed::{KeyValue, Scope, View};
use crate::runtime::Recorder;
use crate::store::{Store, StoreEvent};

/// Alerts kept for the UI banner.
pub const MAX_ALERTS: usize = 20;
/// A thread checkpoints at most this long after its first change; the
/// coordinator looks for changes this often.
pub const CHECKPOINT_DELAY: Duration = Duration::from_secs(1);
/// The coordinator's thread name, and its connection's.
pub const COORDINATOR: &str = "coordinator";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A resume made with an unconfirmed clock (docs/design.md, "Clock trust"): the zero-gap assumption
/// starts here.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    /// Monotonic time of the resume.
    pub mono: MonoTime,
    /// `last_commit_wall` of the checkpoint resumed from: the tentative wall
    /// time at the resume.
    pub wall_before: EpochMs,
    /// Segments opened since (all tentative, all corrected by the same gap,
    /// since monotonic time is continuous within the process).
    pub segments: Vec<u32>,
}

/// The time context of a live run (docs/design.md, "Experiment time and segments").
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    /// `t_exp = base_exp + (now − mono_base)`.
    pub mono_base: MonoTime,
    pub base_exp: f64,
    pub segment: u32,
    /// `Some` while the current segment is tentative.
    pub anchor: Option<Anchor>,
}

impl Stream {
    pub fn tentative(&self) -> bool {
        self.anchor.is_some()
    }
}

/// What a clock confirmation did.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub gap_s: f64,
    pub segments: Vec<u32>,
    pub true_resume_wall: EpochMs,
}

/// The run a joined reactor belongs to: `run/experiment`,
/// `run/generation`, `run/config/<script>`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunCtx {
    pub experiment: String,
    /// Random per join (until WP13b2, at phase A's join).
    pub generation: i64,
    /// Script name → (path, SHA-256).
    pub config: BTreeMap<String, (String, String)>,
}

#[derive(Default)]
struct Fast {
    stream: Option<Stream>,
    /// `run/time_base`: (experiment time, raw monotonic ns), taken
    /// when the stream was set or shifted.
    time_base: Option<(f64, i64)>,
    slot: Option<Slot>,
    run: Option<RunCtx>,
}

type Collector = Box<dyn Fn(&Scope) -> BTreeMap<String, KeyValue> + Send + Sync>;

thread_local! {
    /// Variables this thread wrote since its last send (the store's hook).
    static DIRTY: RefCell<BTreeSet<VarName>> = const { RefCell::new(BTreeSet::new()) };
    /// This thread's connection name.
    static LABEL: RefCell<Option<String>> = const { RefCell::new(None) };
    static SENDING: Cell<bool> = const { Cell::new(false) };
}

static NEXT_LABEL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The calling thread's connection name: `coordinator` for the
/// coordinator, else its thread name (`:` as `/`) with a number that makes
/// it unique in the process.
fn label() -> String {
    LABEL.with(|l| {
        l.borrow_mut()
            .get_or_insert_with(|| {
                let t = std::thread::current();
                match t.name() {
                    Some(COORDINATOR) => COORDINATOR.to_string(),
                    n => {
                        let n = n.unwrap_or("thread").replace(':', "/");
                        format!("{n}-{}", NEXT_LABEL.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
                    }
                }
            })
            .clone()
    })
}

/// See the module docs.
pub struct DataSink {
    clock: Arc<dyn Clock>,
    ds: DataStream,
    /// Serialises reading the keyed view's structures with numbering what
    /// changed, so a later reader also has the higher version. Taken
    /// before any lock of the structures read; never by a thread inside a
    /// callback of the runtime or the store.
    collecting: Mutex<()>,
    /// What was last seen per key. A leaf lock: nothing else is taken
    /// while it is held (a thread's full state reads it from anywhere).
    view: Mutex<View>,
    fast: Mutex<Fast>,
    alerts: Mutex<VecDeque<String>>,
    collect: OnceLock<Collector>,
    /// Watches the coordinator's connection (set once the reactor serves).
    poster: Arc<OnceLock<Poster>>,
    /// Wakes the coordinator when its connection closes.
    on_hangup: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>>,
    /// The coordinator's connection was closed by the datalogger.
    hung_up: Arc<AtomicBool>,
}

impl DataSink {
    /// The sink of `device`, sending to the datalogger at `socket`.
    pub fn new(device: &DeviceId, clock: Arc<dyn Clock>, store: &Arc<Store>, socket: PathBuf) -> Arc<DataSink> {
        let poster: Arc<OnceLock<Poster>> = Arc::default();
        let on_hangup: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>> = Arc::default();
        let mut opts = DataStreamOptions::new(socket, format!("reactor-{device}"), true);
        let hung_up: Arc<AtomicBool> = Arc::default();
        let (p, h, flag) = (poster.clone(), on_hangup.clone(), hung_up.clone());
        opts.on_connect = Some(Arc::new(move |thread: &str, fd: BorrowedFd<'_>| {
            if thread != COORDINATOR {
                return;
            }
            if let (Some(p), Some(h), Ok(fd)) = (p.get(), h.get(), fd.try_clone_to_owned()) {
                let (h, flag) = (h.clone(), flag.clone());
                p.watch_hangup(
                    fd,
                    Box::new(move || {
                        flag.store(true, Ordering::SeqCst);
                        h()
                    }),
                );
            }
        }));
        store.subscribe(Arc::new(|ev: &StoreEvent| {
            if let StoreEvent::Value { name, .. } = ev {
                let _ = DIRTY.try_with(|d| d.borrow_mut().insert(name.clone()));
            }
        }));
        Arc::new(DataSink {
            clock,
            ds: DataStream::new(opts),
            collecting: Mutex::new(()),
            view: Mutex::new(View::default()),
            fast: Mutex::new(Fast::default()),
            alerts: Mutex::new(VecDeque::new()),
            collect: OnceLock::new(),
            poster,
            on_hangup,
            hung_up,
        })
    }

    /// The keyed view's reader (set once, by the coordinator).
    pub fn set_collector(&self, f: Collector) {
        let _ = self.collect.set(f);
    }

    /// The reactor's `cq-dispatch` (watches the coordinator's connection)
    /// and what wakes the coordinator.
    /// The coordinator then reconnects (its connection so far isn't
    /// watched).
    pub fn set_hangup_watch(&self, poster: Poster, wake: Arc<dyn Fn() + Send + Sync>) {
        let _ = self.on_hangup.set(wake.clone());
        let _ = self.poster.set(poster);
        self.hung_up.store(true, Ordering::SeqCst);
        wake();
    }

    // ---- run and time --------------------------------------------------------

    /// The run of a join (`None`: idle).
    pub fn set_run(&self, run: Option<RunCtx>) {
        let mut f = lock(&self.fast);
        if run.is_none() {
            f.stream = None;
            f.time_base = None;
        }
        f.run = run;
    }

    pub fn run(&self) -> Option<RunCtx> {
        lock(&self.fast).run.clone()
    }

    pub fn stream(&self) -> Option<Stream> {
        lock(&self.fast).stream.clone()
    }

    pub fn set_stream(&self, s: Option<Stream>) {
        let mut f = lock(&self.fast);
        f.stream = s;
        self.take_time_base(&mut f);
    }

    /// Changes the live stream in place (`None` if there is none).
    pub fn with_stream<R>(&self, g: impl FnOnce(&mut Stream) -> R) -> Option<R> {
        let mut f = lock(&self.fast);
        let r = f.stream.as_mut().map(g);
        self.take_time_base(&mut f);
        r
    }

    fn take_time_base(&self, f: &mut Fast) {
        f.time_base = f.stream.as_ref().map(|s| {
            let (_, t_exp) = self.times(s);
            (t_exp, self.clock.mono_ns())
        });
    }

    pub fn set_slot(&self, slot: Option<Slot>) {
        lock(&self.fast).slot = slot;
    }

    pub fn slot(&self) -> Option<Slot> {
        lock(&self.fast).slot
    }

    fn times(&self, s: &Stream) -> (EpochMs, f64) {
        let now = self.clock.now();
        let t_exp = s.base_exp + now.saturating_duration_since(s.mono_base).as_secs_f64();
        let t_wall = match &s.anchor {
            Some(a) => a.wall_before.plus(now.saturating_duration_since(a.mono)),
            None => self.clock.wall(),
        };
        (t_wall, t_exp)
    }

    /// `(t_wall, t_exp, tentative, segment)` now, if a stream is live.
    pub fn now(&self) -> Option<(EpochMs, f64, bool, u32)> {
        let f = lock(&self.fast);
        f.stream.as_ref().map(|s| {
            let (w, e) = self.times(s);
            (w, e, s.tentative(), s.segment)
        })
    }

    /// Experiment time now.
    pub fn t_exp(&self) -> Option<f64> {
        self.now().map(|(_, e, _, _)| e)
    }

    /// The `run/` keys of the run context (`run/active`, timers and last
    /// runs are the scripts').
    pub fn run_keys(&self) -> BTreeMap<String, KeyValue> {
        let f = lock(&self.fast);
        let mut out = BTreeMap::new();
        let mut put = |k: String, v: PlainValue| {
            out.insert(k, KeyValue { value: v, meta: Meta::new(KeyKind::Run) });
        };
        if let Some(slot) = f.slot {
            put(keys::RUN_SLOT.into(), PlainValue::String(slot.to_string()));
        }
        if let Some(r) = &f.run {
            put(keys::RUN_EXPERIMENT.into(), PlainValue::String(r.experiment.clone()));
            put(keys::RUN_GENERATION.into(), PlainValue::Int(r.generation));
            for (s, (path, sha)) in &r.config {
                let m = [("path".to_string(), PlainValue::from(path.as_str())), ("sha256".to_string(), PlainValue::from(sha.as_str()))];
                put(keys::run_config(s), PlainValue::Map(m.into()));
            }
        }
        if let (Some(s), Some((exp, mono_ns))) = (&f.stream, f.time_base) {
            put(keys::RUN_SEGMENT.into(), PlainValue::Int(s.segment as i64));
            let m = [
                ("exp".to_string(), PlainValue::Float(exp)),
                ("mono_ns".to_string(), PlainValue::Int(mono_ns)),
                ("boot_id".to_string(), PlainValue::from(chibio_clock::boot_id())),
            ];
            put(keys::RUN_TIME_BASE.into(), PlainValue::Map(m.into()));
        }
        out
    }

    /// `clock_unresolved` for an earlier tentative segment.
    pub fn unresolved(&self, segment: u32) {
        self.event("runtime", "clock_unresolved", serde_json::json!({"segment": segment}));
    }

    /// The clock became trusted: shifts experiment time by the gap, sends
    /// one `clock_confirmed` per tentative segment. The caller shifts the
    /// script runtime by the same gap.
    pub fn confirm(&self, source: TimeSource) -> Option<Confirmation> {
        let c = {
            let mut f = lock(&self.fast);
            let s = f.stream.as_mut()?;
            let a = s.anchor.take()?;
            let now = self.clock.now();
            let wall = self.clock.wall();
            let since = now.saturating_duration_since(a.mono);
            let true_resume_wall = EpochMs(wall.0 - since.as_millis() as i64);
            let gap_s = true_resume_wall.seconds_since(a.wall_before);
            s.base_exp += gap_s;
            self.take_time_base(&mut f);
            Confirmation { gap_s, segments: a.segments, true_resume_wall }
        };
        for seg in &c.segments {
            self.event(
                source.as_str(),
                "clock_confirmed",
                serde_json::json!({"segment": seg, "gap_s": c.gap_s, "true_resume_wall": c.true_resume_wall}),
            );
        }
        Some(c)
    }

    // ---- sends -------------------------------------------------------------

    fn label_and_send(&self, batch: Batch) -> Sent {
        // A send from inside a send (a hook while reading the view) goes
        // with the next one.
        if SENDING.with(|s| s.replace(true)) {
            return Sent::NotConnected;
        }
        let sent = self.ds.send(&label(), batch, &mut || self.full_state());
        SENDING.with(|s| s.set(false));
        match sent {
            Sent::Lost => tracing::debug!("a data-stream send was lost (EAGAIN): reconnecting at the next send"),
            Sent::NotConnected => tracing::debug!("the datalogger is not reachable"),
            _ => {}
        }
        sent
    }

    /// An event, sent now on the calling thread's connection (without a
    /// checkpoint).
    pub fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        let e = EventRecord { source: source.to_string(), event: event.to_string(), data };
        self.label_and_send(Batch { entries: Vec::new(), events: vec![e], checkpoint: None });
    }

    /// The changes of `scope` (plus the variables this thread wrote) and a
    /// checkpoint, on the calling thread's connection. Nothing if nothing
    /// changed, unless `checkpoint` is given or the thread isn't connected
    /// and `connect` is set.
    pub fn send(&self, mut scope: Scope, checkpoint: Option<CheckpointArgs>, connect: bool) -> Sent {
        let dirty = DIRTY.with(|d| std::mem::take(&mut *d.borrow_mut()));
        scope.vars.extend(dirty);
        let entries = match (scope.is_empty(), self.collect.get()) {
            (false, Some(c)) => {
                let _g = lock(&self.collecting);
                let cur = c(&scope);
                lock(&self.view).update(&scope, cur)
            }
            _ => Vec::new(),
        };
        let checkpoint = match checkpoint {
            Some(c) => Some(c),
            None if !entries.is_empty() || (connect && !self.ds.connected()) => Some(CheckpointArgs::default()),
            None => return Sent::Live,
        };
        self.label_and_send(Batch { entries, events: Vec::new(), checkpoint })
    }

    /// The whole view's changes and a commit checkpoint (`sync`: forced to
    /// flash).
    pub fn commit(&self, sync: bool) -> Sent {
        self.send(Scope::all(), Some(CheckpointArgs { commit: true, sync }), true)
    }

    /// The calling thread's full state: the whole keyed view as last seen
    /// (read without touching the structures behind it: a thread may send
    /// an event from inside the runtime; what changed since goes with the
    /// next sends).
    fn full_state(&self) -> Vec<chibio_api::stream::Entry> {
        lock(&self.view).full()
    }

    /// Closes the calling thread's connection (the datalogger sees its end).
    pub fn disconnect(&self) {
        self.ds.disconnect();
    }

    /// Whether the datalogger closed the coordinator's connection since the
    /// last call (then it is closed here too, so the next send reconnects).
    pub fn take_hangup(&self) -> bool {
        let h = self.hung_up.swap(false, Ordering::SeqCst);
        if h {
            self.ds.disconnect();
        }
        h
    }

    /// Whether the calling thread's connection is up.
    pub fn connected(&self) -> bool {
        self.ds.connected()
    }

    // ---- alerts ------------------------------------------------------------------

    pub fn alert(&self, msg: impl Into<String>) {
        let mut a = lock(&self.alerts);
        a.push_back(msg.into());
        while a.len() > MAX_ALERTS {
            a.pop_front();
        }
    }

    /// Drops the alerts that start with `prefix`: their cause is gone.
    pub fn clear_alerts(&self, prefix: &str) {
        lock(&self.alerts).retain(|a| !a.starts_with(prefix));
    }

    pub fn alerts(&self) -> Vec<String> {
        lock(&self.alerts).iter().cloned().collect()
    }
}

/// The runtime's [`Recorder`] for a reactor: events go out at once; a
/// finished handler run sends its script's keys and the variables the
/// thread wrote, with a checkpoint. `record(map)` rows are no longer sent
/// (history comes from the `record` variables at checkpoints).
pub struct RunRecorder {
    pub sink: Arc<DataSink>,
}

impl Recorder for RunRecorder {
    fn sample(&self, _source: &str, _values: BTreeMap<String, chibio_api::vars::Value>) {}

    fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        use chibio_api::data::events;
        if event == events::SCRIPT_ERROR {
            let script = data.get("script").and_then(|v| v.as_str()).unwrap_or(source);
            let err = data.get("error").and_then(|v| v.as_str()).unwrap_or("");
            self.sink.alert(format!("script {script} error: {err}"));
        }
        self.sink.event(source, event, data);
    }

    fn run_finished(&self, script: &str, _run: &chibio_api::control::HandlerRun) {
        self.sink.send(Scope { script: Some(script.to_string()), ..Scope::default() }, None, false);
    }
}
