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
//! * any thread an event as it happens (without a checkpoint). The events
//!   of a script handler run (sent on its script thread: `emit`, `log`, its
//!   `script_error`) are *transactional*: the datalogger keeps them with
//!   the connection's keys until its next checkpoint, and the run's send
//!   then always ends with a checkpoint, even without a key change. Every
//!   other event (the coordinator's, manual, lifecycle, HAL) is
//!   *immediate*;
//! * commit checkpoints (`run`, `stop`, shutdown, the restart for a wedged
//!   script) from the thread that makes them, with the whole view (every
//!   key, not only what changed since the view was last read): a change
//!   another thread has taken from the view but not sent yet is in the
//!   commit too. Without it, `stop` could miss a script's last values that
//!   the coordinator had read just before (the script thread itself, joined
//!   by then, found nothing new to send), and they would never be written
//!   (the run keys go right after the commit).
//!
//! A thread whose connection is new sends the whole keyed view as last
//! seen first (blocking); versions make the overlap with other threads'
//! keys harmless.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::os::fd::BorrowedFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chibio_api::ids::{DeviceId, Slot};
use chibio_api::stream::{CheckpointArgs, EventRecord, KeyKind, Meta, PlainValue, keys};
use chibio_api::vars::VarName;
use chibio_clock::Clock;
use chibio_cq::Poster;
use chibio_cq::services::datalogger::{Batch, DataStream, DataStreamOptions, Sent};

use super::keyed::{Collected, KeyValue, Scope, View, next_version};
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

/// The time base of a run (proposal 8, `run/time_base` and
/// `run/segment`): experiment time `exp` at the monotonic instant
/// `mono_ns` of boot `boot_id`.
#[derive(Clone, Debug, PartialEq)]
pub struct TimeBase {
    pub exp: f64,
    pub mono_ns: i64,
    pub boot_id: String,
    pub segment: u32,
}

impl TimeBase {
    /// A first start: experiment time 0 now, segment 0.
    pub fn fresh(clock: &dyn Clock) -> TimeBase {
        TimeBase { exp: 0.0, mono_ns: clock.mono_ns(), boot_id: chibio_clock::boot_id().to_string(), segment: 0 }
    }

    /// A stored `run/time_base` (segment 0; the segment is its own key).
    pub fn from_plain(v: &PlainValue) -> Option<TimeBase> {
        let PlainValue::Map(m) = v else { return None };
        let exp = match m.get("exp")? {
            PlainValue::Float(x) => *x,
            PlainValue::Int(x) => *x as f64,
            _ => return None,
        };
        let PlainValue::Int(mono_ns) = m.get("mono_ns")? else { return None };
        let PlainValue::String(boot_id) = m.get("boot_id")? else { return None };
        Some(TimeBase { exp, mono_ns: *mono_ns, boot_id: boot_id.clone(), segment: 0 })
    }

    /// The base of a resume: the stored one within the same boot (time
    /// continues exactly); after a reboot a new segment at `continue_exp`
    /// (the stored base's time if the manager gave none).
    pub fn resumed(stored: Option<TimeBase>, segment: Option<u32>, continue_exp: Option<f64>, clock: &dyn Clock) -> TimeBase {
        match stored {
            Some(b) if b.boot_id == chibio_clock::boot_id() => TimeBase { segment: segment.unwrap_or(0), ..b },
            b => {
                let exp = continue_exp.unwrap_or_else(|| {
                    tracing::warn!("resume after a reboot without run/continue_exp: continuing at the stored time base");
                    b.as_ref().map_or(0.0, |b| b.exp)
                });
                TimeBase {
                    exp,
                    mono_ns: clock.mono_ns(),
                    boot_id: chibio_clock::boot_id().to_string(),
                    segment: segment.map_or(0, |s| s + 1),
                }
            }
        }
    }

    /// Experiment time now.
    pub fn t_exp(&self, clock: &dyn Clock) -> f64 {
        self.exp + (clock.mono_ns() - self.mono_ns) as f64 / 1e9
    }
}

/// The run a joined reactor belongs to: `run/experiment`,
/// `run/generation`, `run/config/<script>`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunCtx {
    pub experiment: String,
    /// Random per join (stored as an `i64`).
    pub generation: i64,
    /// Script name → (path, SHA-256).
    pub config: BTreeMap<String, (String, String)>,
}

#[derive(Default)]
struct Fast {
    /// The time base of a running reactor.
    time: Option<TimeBase>,
    slot: Option<Slot>,
    run: Option<RunCtx>,
    /// The write version of the run context (each change takes one).
    version: u64,
}

type Collector = Box<dyn Fn(&Scope) -> Collected + Send + Sync>;

thread_local! {
    /// Variables this thread wrote since its last send (the store's hook).
    static DIRTY: RefCell<BTreeSet<VarName>> = const { RefCell::new(BTreeSet::new()) };
    /// This thread's connection name.
    static LABEL: RefCell<Option<String>> = const { RefCell::new(None) };
    static SENDING: Cell<bool> = const { Cell::new(false) };
    /// This thread sent a transactional event since its last checkpoint.
    static TX_EVENTS: Cell<bool> = const { Cell::new(false) };
    /// Events of a send from inside a send, sent right after the outer one.
    static DEFERRED: RefCell<Vec<EventRecord>> = const { RefCell::new(Vec::new()) };
}

/// The runtime names a script's thread `script:<name>`; its events are
/// those of a handler run.
fn on_script_thread() -> bool {
    std::thread::current().name().is_some_and(|n| n.starts_with("script:"))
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
    /// What was last seen per key. A leaf lock, held only to compare what a
    /// thread read with it (or to copy it for a full state); the reading
    /// itself happens outside.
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
    /// The number of the coordinator's current connection (`new`).
    current: Arc<AtomicU64>,
}

impl DataSink {
    /// The sink of `device`, sending to the datalogger at `socket`.
    pub fn new(device: &DeviceId, clock: Arc<dyn Clock>, store: &Arc<Store>, socket: PathBuf) -> Arc<DataSink> {
        let poster: Arc<OnceLock<Poster>> = Arc::default();
        let on_hangup: Arc<OnceLock<Arc<dyn Fn() + Send + Sync>>> = Arc::default();
        let mut opts = DataStreamOptions::new(socket, format!("reactor-{device}"), true);
        let hung_up: Arc<AtomicBool> = Arc::default();
        // The coordinator's connections, numbered: a watch reports only the
        // current one's hang-up. The watch of a connection the coordinator
        // closed itself (`take_hangup`) fires too, often after the next
        // connection is up; taken as a hang-up of that one, it would close
        // it, whose watch would close the next... (a reconnect livelock,
        // each connection with the full state). So a connection the
        // coordinator closes stops being current first.
        let current: Arc<AtomicU64> = Arc::default();
        let (p, h, flag, cur) = (poster.clone(), on_hangup.clone(), hung_up.clone(), current.clone());
        opts.on_connect = Some(Arc::new(move |thread: &str, fd: BorrowedFd<'_>| {
            if thread != COORDINATOR {
                return;
            }
            let n = cur.fetch_add(1, Ordering::SeqCst) + 1;
            if let (Some(p), Some(h), Ok(fd)) = (p.get(), h.get(), fd.try_clone_to_owned()) {
                let (h, flag, current) = (h.clone(), flag.clone(), cur.clone());
                p.watch_hangup(
                    fd,
                    Box::new(move || {
                        if current.load(Ordering::SeqCst) == n {
                            flag.store(true, Ordering::SeqCst);
                            h()
                        }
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
            view: Mutex::new(View::default()),
            fast: Mutex::new(Fast::default()),
            alerts: Mutex::new(VecDeque::new()),
            collect: OnceLock::new(),
            poster,
            on_hangup,
            hung_up,
            current,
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

    /// The run of a join (`None`: idle; the time base goes too).
    pub fn set_run(&self, run: Option<RunCtx>) {
        let mut f = lock(&self.fast);
        if run.is_none() {
            f.time = None;
        }
        f.run = run;
        f.version = next_version();
    }

    pub fn run(&self) -> Option<RunCtx> {
        lock(&self.fast).run.clone()
    }

    /// The time base of the run.
    pub fn set_time(&self, t: Option<TimeBase>) {
        let mut f = lock(&self.fast);
        f.time = t;
        f.version = next_version();
    }

    pub fn time(&self) -> Option<TimeBase> {
        lock(&self.fast).time.clone()
    }

    pub fn set_slot(&self, slot: Option<Slot>) {
        let mut f = lock(&self.fast);
        f.slot = slot;
        f.version = next_version();
    }

    pub fn slot(&self) -> Option<Slot> {
        lock(&self.fast).slot
    }

    /// Experiment time now, if running.
    pub fn t_exp(&self) -> Option<f64> {
        lock(&self.fast).time.as_ref().map(|t| t.t_exp(&*self.clock))
    }

    /// The segment, if running.
    pub fn segment(&self) -> Option<u32> {
        lock(&self.fast).time.as_ref().map(|t| t.segment)
    }

    /// The `run/` keys of the run context (`run/active`, timers and last
    /// runs are the scripts').
    pub fn run_keys(&self) -> (BTreeMap<String, KeyValue>, u64) {
        let f = lock(&self.fast);
        let version = f.version;
        let mut out = BTreeMap::new();
        let mut put = |k: String, v: PlainValue| {
            out.insert(k, KeyValue { value: v, meta: Meta::new(KeyKind::Run), version });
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
        if let Some(t) = &f.time {
            put(keys::RUN_SEGMENT.into(), PlainValue::Int(t.segment as i64));
            let m = [
                ("exp".to_string(), PlainValue::Float(t.exp)),
                ("mono_ns".to_string(), PlainValue::Int(t.mono_ns)),
                ("boot_id".to_string(), PlainValue::from(t.boot_id.as_str())),
            ];
            put(keys::RUN_TIME_BASE.into(), PlainValue::Map(m.into()));
        }
        (out, version)
    }

    // ---- sends -------------------------------------------------------------

    fn label_and_send(&self, batch: Batch) -> Sent {
        // A send from inside a send (a hook while reading the view): its
        // values go with the next send (the view still has them as
        // changed), its events right after this one.
        if SENDING.with(|s| s.replace(true)) {
            DEFERRED.with(|d| d.borrow_mut().extend(batch.events));
            return Sent::NotConnected;
        }
        let sent = self.ds.send(&label(), batch, &mut || self.full_state());
        SENDING.with(|s| s.set(false));
        let deferred = DEFERRED.with(|d| std::mem::take(&mut *d.borrow_mut()));
        if !deferred.is_empty() {
            self.label_and_send(Batch { entries: Vec::new(), events: deferred, checkpoint: None });
        }
        match sent {
            Sent::Lost => tracing::debug!("a data-stream send was lost (EAGAIN): reconnecting at the next send"),
            Sent::NotConnected => tracing::debug!("the datalogger is not reachable"),
            _ => {}
        }
        sent
    }

    /// An immediate event, sent now on the calling thread's connection
    /// (without a checkpoint).
    pub fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        let e = EventRecord::immediate(source, event, data);
        self.label_and_send(Batch { entries: Vec::new(), events: vec![e], checkpoint: None });
    }

    /// A transactional event (of a script handler run), sent now on the
    /// calling thread's connection; the datalogger takes it at the
    /// connection's next checkpoint, which the thread's next
    /// [`send`](Self::send) makes.
    pub fn run_event(&self, source: &str, event: &str, data: serde_json::Value) {
        TX_EVENTS.with(|t| t.set(true));
        let e = EventRecord::transactional(source, event, data);
        self.label_and_send(Batch { entries: Vec::new(), events: vec![e], checkpoint: None });
    }

    /// The changes of `scope` (plus the variables this thread wrote) and a
    /// checkpoint, on the calling thread's connection. Nothing if nothing
    /// changed, unless `checkpoint` is given, the thread sent a
    /// transactional event since its last checkpoint, or the thread isn't
    /// connected and `connect` is set.
    pub fn send(&self, mut scope: Scope, checkpoint: Option<CheckpointArgs>, connect: bool) -> Sent {
        let tx = TX_EVENTS.with(|t| t.replace(false));
        let dirty = DIRTY.with(|d| std::mem::take(&mut *d.borrow_mut()));
        scope.vars.extend(dirty);
        let entries = match (scope.is_empty(), self.collect.get()) {
            (false, Some(c)) => {
                let cur = c(&scope);
                lock(&self.view).update(&scope, cur)
            }
            _ => Vec::new(),
        };
        let checkpoint = match checkpoint {
            Some(c) => Some(c),
            None if tx || !entries.is_empty() || (connect && !self.ds.connected()) => Some(CheckpointArgs::default()),
            None => return Sent::Live,
        };
        self.label_and_send(Batch { entries, events: Vec::new(), checkpoint })
    }

    /// Only the `run/` keys of the run context, without a checkpoint (a
    /// resume sends them before the restored scripts start: the
    /// datalogger stores a device's records only while its state names
    /// the open experiment).
    pub fn send_run_keys(&self) -> Sent {
        let (keys, _) = self.run_keys();
        // No scope: nothing counts as removed, only these keys are sent.
        let entries = lock(&self.view).update(&Scope::default(), Collected { keys, ..Collected::default() });
        self.label_and_send(Batch { entries, events: Vec::new(), checkpoint: None })
    }

    /// The whole view (every key, read now) and a commit checkpoint
    /// (`sync`: forced to flash). See the module docs.
    pub fn commit(&self, sync: bool) -> Sent {
        DIRTY.with(|d| d.borrow_mut().clear());
        TX_EVENTS.with(|t| t.set(false));
        let scope = Scope::all();
        let entries = match self.collect.get() {
            Some(c) => {
                let cur = c(&scope);
                let mut v = lock(&self.view);
                v.update(&scope, cur);
                v.all()
            }
            None => lock(&self.view).all(),
        };
        self.label_and_send(Batch { entries, events: Vec::new(), checkpoint: Some(CheckpointArgs { commit: true, sync }) })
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
            self.current.fetch_add(1, Ordering::SeqCst);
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

/// The runtime's [`Recorder`] for a reactor: events go out at once,
/// transactional on a script thread (a handler run's), immediate on any
/// other (the lifecycle's); a finished handler run sends its script's keys
/// and the variables the thread wrote, with a checkpoint (history comes
/// from the `record` variables at checkpoints).
pub struct RunRecorder {
    pub sink: Arc<DataSink>,
}

impl Recorder for RunRecorder {
    fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        use chibio_api::data::events;
        if event == events::SCRIPT_ERROR {
            let script = data.get("script").and_then(|v| v.as_str()).unwrap_or(source);
            let err = data.get("error").and_then(|v| v.as_str()).unwrap_or("");
            self.sink.alert(format!("script {script} error: {err}"));
        }
        if on_script_thread() {
            self.sink.run_event(source, event, data);
        } else {
            self.sink.event(source, event, data);
        }
    }

    fn run_finished(&self, script: &str, _run: &chibio_api::control::HandlerRun) {
        self.sink.send(Scope { script: Some(script.to_string()), ..Scope::default() }, None, false);
    }
}
