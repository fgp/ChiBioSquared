//! The live thread (docs/proposal-rpc-redesign.md, 7.2): one subscription
//! to the datalogger for all browsers, turned into the stream's SSE events
//! ([`crate::stream`]).
//!
//! * **Lifetime.** Started by the first stream client; it ends [`LINGER`]
//!   after the last one left, so a page reload doesn't restart it (and
//!   doesn't cost the datalogger a new backlog). Its state goes with it: the
//!   next start begins from a fresh subscription.
//! * **Reconnects.** When the datalogger closes the subscription (this
//!   thread was too slow, or the datalogger stopped), it waits [`BACKOFF`]
//!   and listens again with the last `seq` it has per device, so a slow web
//!   costs the datalogger at most one backlog per second (proposal 6.1).
//! * **One process, no polling.** The reactors and the supervisor publish
//!   to the datalogger; nothing here calls them. The supervisor's health and
//!   reactor list come as `System` items (decision Q3).
//!
//! [`View`] is the state machine without I/O: items in, SSE messages and the
//! snapshot out.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use chibio_api::EpochMs;
use chibio_api::control::{ControlError, ReactorEntry, ReactorStatus, SystemHealth, VariableUpdate};
use chibio_api::data::{Record, RecordBody, RecordsLost};
use chibio_api::ids::DeviceId;
use chibio_api::vars::{VarEntry, VarSnapshot};
use chibio_cq::services::datalogger::DataloggerListen;
use chibio_store_read::{ListenRequest, StatePublish, StreamItem, SystemPublish};
use serde::Serialize;
use serde_json::{Value as Json, json};
use tokio::sync::broadcast;

use crate::datalogger::{SETTLE, backlog_targets, note_records};

/// How long the thread outlives its last client.
pub const LINGER: Duration = Duration::from_secs(30);
/// Wait before listening again after the subscription ended.
pub const BACKOFF: Duration = Duration::from_secs(1);
/// `system` / `reactor` are re-sent at least this often (when items arrive).
pub const REFRESH: Duration = Duration::from_secs(10);
/// Recent variable updates kept per reactor (sent in the snapshot).
pub const RECENT_UPDATES: usize = 2000;
/// Broadcast buffer (messages); a slower client is resynced.
const BUFFER: usize = 256;
/// How often the thread looks up from the subscription (to end, or pause).
const LOOK_UP: Duration = Duration::from_millis(200);
/// The first snapshot is sent at the latest this long after the thread
/// started, even if no opening could be read to its end.
const OPENING_LIMIT: Duration = Duration::from_secs(2);

/// One reactor in the state.
#[derive(Clone, Debug, Serialize)]
pub struct ReactorSnap {
    pub entry: ReactorEntry,
    pub status: Option<ReactorStatus>,
    pub status_error: Option<ControlError>,
    pub vars: Option<VarSnapshot>,
    /// The most recent variable updates (≤ [`RECENT_UPDATES`]), oldest first.
    pub updates: VecDeque<VariableUpdate>,
    /// The record `seq` the updates cover up to.
    pub last_seq: u64,
}

/// The whole state, as sent in a `snapshot` and by `GET /state`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Snapshot {
    pub tick: u64,
    pub health: Option<SystemHealth>,
    pub health_error: Option<ControlError>,
    /// By device ID: the reactors of the supervisor's list.
    pub reactors: BTreeMap<String, ReactorSnap>,
}

/// A broadcast message: SSE event name, its tick and its JSON data.
#[derive(Clone, Debug)]
pub struct Msg {
    pub event: &'static str,
    pub tick: u64,
    pub data: Arc<String>,
}

/// What the datalogger says about one device.
#[derive(Debug, Default)]
struct Dev {
    /// Its reactor's link to the datalogger is up (else its state is stale).
    connected: bool,
    status: Option<ReactorStatus>,
    /// `None` until a state with variables arrived.
    vars: Option<BTreeMap<String, VarEntry>>,
    var_version: u64,
    updates: VecDeque<VariableUpdate>,
    /// The highest `seq` received (a gap marker counts for its gap): where
    /// a new subscription continues.
    last_seq: u64,
}

impl Dev {
    fn var_snapshot(&self) -> Option<VarSnapshot> {
        let vars = self.vars.as_ref()?;
        Some(VarSnapshot {
            version: self.var_version,
            taken_at: EpochMs::from_system_time(SystemTime::now()),
            vars: vars.values().cloned().collect(),
        })
    }
}

/// An SSE message before its tick is added: event, dedupe key (empty: always
/// sent), data.
type Out = (&'static str, String, Json);

/// What the thread does after an item.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Continue,
    /// A device's records started again below what this view has (a new
    /// experiment): listen again, with `after` from [`View::after`].
    Relisten,
}

/// The live state, built from stream items.
#[derive(Debug, Default)]
pub struct View {
    tick: u64,
    health: Option<SystemHealth>,
    health_error: Option<ControlError>,
    /// The supervisor's reactor list, in its order.
    entries: Vec<ReactorEntry>,
    devs: BTreeMap<DeviceId, Dev>,
    incarnation: Option<u64>,
    /// The last data sent per dedupe key, without its volatile fields.
    last_sent: BTreeMap<String, (Json, Instant)>,
}

// --- comparing without the fast-moving fields ---------------------------------

/// Removes the fast-moving fields before comparing.
fn stable(mut v: Json, volatile: &[&str]) -> Json {
    for p in volatile {
        strip(&mut v, &p.split('/').collect::<Vec<_>>());
    }
    v
}

fn strip(v: &mut Json, path: &[&str]) {
    match (path, v) {
        ([last], Json::Object(m)) => {
            m.remove(*last);
        }
        (["*", rest @ ..], Json::Array(a)) => a.iter_mut().for_each(|x| strip(x, rest)),
        ([first, rest @ ..], Json::Object(m)) => {
            if let Some(x) = m.get_mut(*first) {
                strip(x, rest)
            }
        }
        _ => {}
    }
}

const SYSTEM_VOLATILE: &[&str] = &[
    "health/supervisor_uptime_s",
    "health/time/now",
    "health/hal/watchdog/kicks",
    "health/hal/slots/*/stuck/busy_for",
    "health/hal/bus/transient_errors",
];
const REACTOR_VOLATILE: &[&str] = &[
    "status/t_exp",
    "status/last_checkpoint",
    "status/last_flushed_seq",
    "status/scripts/*/timers",
    "status/scripts/*/last_run",
];

fn volatile(ev: &str) -> &'static [&'static str] {
    match ev {
        "system" => SYSTEM_VOLATILE,
        "reactor" => REACTOR_VOLATILE,
        _ => &[],
    }
}

fn not_connected() -> ControlError {
    ControlError::Unavailable { message: "the reactor process is not connected".into() }
}

/// The variable updates of `records` (the sampled values), as the reactor's
/// `variable_updates` gave them.
pub fn updates_of(records: &[Record]) -> Vec<VariableUpdate> {
    let mut out = Vec::new();
    for r in records {
        let RecordBody::Sample { values } = &r.body else { continue };
        for (name, v) in values {
            out.push(VariableUpdate { seq: r.seq, t_exp: r.t_exp, t_tentative: r.t_tentative, name: name.clone(), value: v.clone() });
        }
    }
    out
}

impl View {
    /// The current tick (that of the last item applied).
    pub fn tick(&self) -> u64 {
        self.tick
    }

    /// Where a new subscription continues: the last `seq` per device.
    pub fn after(&self) -> BTreeMap<DeviceId, u64> {
        self.devs.iter().filter(|(_, d)| d.last_seq > 0).map(|(id, d)| (id.clone(), d.last_seq)).collect()
    }

    /// The datalogger can't be reached: shown as the health's error.
    pub fn unreachable(&mut self, error: ControlError) -> Vec<Out> {
        self.tick += 1;
        self.health_error = Some(error);
        vec![self.system_msg()]
    }

    fn system_msg(&self) -> Out {
        ("system", "system".into(), json!({"health": self.health, "error": self.health_error}))
    }

    fn reactor_msg(&self, entry: &ReactorEntry) -> Out {
        let id = entry.device_id.to_string();
        let (status, status_error) = self.status_of(&entry.device_id);
        ("reactor", format!("reactor:{id}"), json!({"device": id, "entry": entry, "status": status, "status_error": status_error}))
    }

    /// A reactor's status, as shown: none while its link is down.
    fn status_of(&self, device: &DeviceId) -> (Option<ReactorStatus>, Option<ControlError>) {
        match self.devs.get(device) {
            Some(d) if d.connected && d.status.is_some() => (d.status.clone(), None),
            _ => (None, Some(not_connected())),
        }
    }

    fn clock_msg(&self) -> Out {
        let t_exp: BTreeMap<String, f64> = self
            .entries
            .iter()
            .filter_map(|e| Some((e.device_id.to_string(), self.devs.get(&e.device_id)?.status.as_ref()?.t_exp?)))
            .collect();
        let now = self.health.as_ref().map(|h| h.time.now);
        ("clock", String::new(), json!({"now": now, "t_exp": t_exp}))
    }

    fn listed(&self, device: &DeviceId) -> Option<&ReactorEntry> {
        self.entries.iter().find(|e| &e.device_id == device)
    }

    /// Drops a device's updates: the browser reloads its history.
    fn reset_updates(&mut self, device: &DeviceId, out: &mut Vec<Out>) {
        let dev = self.devs.entry(device.clone()).or_default();
        dev.updates.clear();
        out.push(("updates", String::new(), json!({"device": device, "updates": [], "last_seq": dev.last_seq, "reset": true})));
    }

    /// Applies one item; returns the messages describing the change (still
    /// to be deduplicated, see [`View::stamp`]) and what to do next.
    pub fn apply(&mut self, item: StreamItem) -> (Vec<Out>, Next) {
        self.tick += 1;
        let mut out = Vec::new();
        let mut next = Next::Continue;
        match item {
            StreamItem::Start { incarnation, devices } => {
                if self.health_error.take().is_some() {
                    out.push(self.system_msg());
                }
                // Another incarnation: the datalogger restarted and lost what
                // it held uncommitted, which the browsers may have as
                // updates. They reload from the database (proposal 6.1).
                let restarted = self.incarnation.is_some_and(|i| i != incarnation);
                if restarted {
                    let ids: Vec<DeviceId> = self.devs.keys().cloned().collect();
                    for d in ids {
                        self.reset_updates(&d, &mut out);
                    }
                }
                self.incarnation = Some(incarnation);
                for ds in devices {
                    let dev = self.devs.entry(ds.device.clone()).or_default();
                    dev.connected = ds.connected;
                    let ours = dev.last_seq;
                    if ours > 0 && ds.last_seq < ours {
                        // The datalogger has less than this view: its records
                        // start again (a new experiment), or, after a
                        // restart, what this view got was lost before its
                        // commit. Either way the backlog was cut at our old
                        // `after`: ask again from the start.
                        dev.last_seq = 0;
                        if !restarted {
                            self.reset_updates(&ds.device, &mut out);
                        }
                        next = Next::Relisten;
                    } else if ours > 0 && !ds.covered {
                        // The window moved past us: a hole in the updates.
                        self.reset_updates(&ds.device, &mut out);
                    }
                    if let Some(e) = self.listed(&ds.device).cloned() {
                        out.push(self.reactor_msg(&e));
                    }
                }
            }
            StreamItem::System(s) => self.system(*s, &mut out),
            StreamItem::State(p) => self.state(*p, &mut out),
            StreamItem::Records { device, records } => self.records(device, records, &mut out),
            StreamItem::Committed { .. } => {}
            StreamItem::Connection { device, connected } => {
                self.devs.entry(device.clone()).or_default().connected = connected;
                if let Some(e) = self.listed(&device).cloned() {
                    out.push(self.reactor_msg(&e));
                }
            }
            StreamItem::Gone { device } => {
                self.devs.remove(&device);
                let n = self.entries.len();
                self.entries.retain(|e| e.device_id != device);
                if self.entries.len() != n {
                    self.last_sent.remove(&format!("reactor:{device}"));
                    out.push(("gone", String::new(), json!({"device": device})));
                }
            }
        }
        (out, next)
    }

    fn system(&mut self, s: SystemPublish, out: &mut Vec<Out>) {
        let SystemPublish { health, reactors } = s;
        for gone in self.entries.iter().filter(|e| !reactors.iter().any(|r| r.device_id == e.device_id)) {
            out.push(("gone", String::new(), json!({"device": gone.device_id})));
            self.last_sent.remove(&format!("reactor:{}", gone.device_id));
        }
        self.entries = reactors;
        self.health = Some(health);
        self.health_error = None;
        out.push(self.system_msg());
        for e in &self.entries {
            out.push(self.reactor_msg(e));
        }
        out.push(self.clock_msg());
    }

    fn state(&mut self, p: StatePublish, out: &mut Vec<Out>) {
        let id = p.device.to_string();
        let dev = self.devs.entry(p.device.clone()).or_default();
        // A publish comes over the reactor's link: it is up.
        dev.connected = true;
        let status_changed = p.status.is_some();
        if let Some(s) = p.status {
            dev.status = Some(s);
        }
        if p.full || !p.variables.is_empty() {
            let had = dev.vars.clone();
            let mut vars = if p.full { BTreeMap::new() } else { had.clone().unwrap_or_default() };
            for v in p.variables {
                vars.insert(v.meta.name.as_str().to_string(), v);
            }
            dev.var_version = p.version;
            let same_meta = had.as_ref().is_some_and(|h| {
                h.len() == vars.len() && h.iter().zip(&vars).all(|((a, x), (b, y))| a == b && x.meta == y.meta)
            });
            if same_meta {
                let had = had.unwrap_or_default();
                let values: serde_json::Map<String, Json> = vars
                    .iter()
                    .filter(|(n, v)| had.get(*n).is_none_or(|o| o.value != v.value || o.updated != v.updated))
                    .map(|(n, v)| (n.clone(), json!({"value": v.value, "updated": v.updated})))
                    .collect();
                dev.vars = Some(vars);
                if !values.is_empty() {
                    out.push(("values", String::new(), json!({"device": id, "version": p.version, "values": values})));
                }
            } else {
                dev.vars = Some(vars);
                out.push(("vars", String::new(), json!({"device": id, "vars": dev.var_snapshot()})));
            }
        }
        if status_changed {
            if let Some(e) = self.listed(&p.device).cloned() {
                out.push(self.reactor_msg(&e));
            }
            // The page's experiment time moves with the statuses (its
            // `t_exp` is not in the deduplicated `reactor` event).
            out.push(self.clock_msg());
        }
    }

    fn records(&mut self, device: DeviceId, records: Vec<Record>, out: &mut Vec<Out>) {
        let (Some(first), Some(last)) = (records.first(), records.last()) else { return };
        // A gap marker may start at or below what this view has: after a
        // datalogger restart, records this view received were lost before
        // their commit (the new incarnation already reset the updates).
        let gap = RecordsLost::of(first).is_some();
        let (first, last) = (first.seq, RecordsLost::covered_by(last));
        if !gap && first <= self.devs.get(&device).map_or(0, |d| d.last_seq) {
            // `seq` started again: a new experiment's records. (The board
            // never sends a record twice, and a new subscription starts
            // above what this view has.) The reactor's status names the new
            // experiment too, but the two streams aren't ordered; the
            // records are what the updates continue.
            self.reset_updates(&device, out);
        }
        let dev = self.devs.entry(device.clone()).or_default();
        let ups = updates_of(&records);
        dev.last_seq = last;
        dev.updates.extend(ups.iter().cloned());
        while dev.updates.len() > RECENT_UPDATES {
            dev.updates.pop_front();
        }
        if !ups.is_empty() {
            out.push(("updates", String::new(), json!({"device": device, "updates": ups, "last_seq": last, "reset": false})));
        }
    }

    /// Drops messages whose keyed content hasn't changed (compared without
    /// volatile fields, and re-sent at least every [`REFRESH`]); stamps the
    /// rest with the current tick.
    pub fn stamp(&mut self, msgs: Vec<Out>) -> Vec<Msg> {
        let now = Instant::now();
        let mut sent = Vec::new();
        for (event, key, mut v) in msgs {
            if !key.is_empty() {
                let s = stable(v.clone(), volatile(event));
                if self.last_sent.get(&key).is_some_and(|(o, at)| *o == s && now - *at < REFRESH) {
                    continue;
                }
                self.last_sent.insert(key, (s, now));
            }
            if let Json::Object(m) = &mut v {
                m.insert("tick".into(), json!(self.tick));
            }
            sent.push(Msg { event, tick: self.tick, data: Arc::new(v.to_string()) });
        }
        sent
    }

    /// The whole state: the reactors of the supervisor's list.
    pub fn snapshot(&self) -> Snapshot {
        let reactors = self
            .entries
            .iter()
            .map(|e| {
                let dev = self.devs.get(&e.device_id);
                let (status, status_error) = self.status_of(&e.device_id);
                let snap = ReactorSnap {
                    entry: e.clone(),
                    status,
                    status_error,
                    vars: dev.and_then(Dev::var_snapshot),
                    updates: dev.map(|d| d.updates.clone()).unwrap_or_default(),
                    last_seq: dev.map_or(0, |d| d.last_seq),
                };
                (e.device_id.to_string(), snap)
            })
            .collect();
        Snapshot { tick: self.tick, health: self.health.clone(), health_error: self.health_error.clone(), reactors }
    }
}

// --- the thread ---------------------------------------------------------------------

#[derive(Default)]
struct Shared {
    view: View,
    /// The first snapshot was sent: the view is complete.
    ready: bool,
    running: bool,
    clients: usize,
    /// When the last client left.
    idle_since: Option<Instant>,
    /// Test seam: the thread stops reading the subscription.
    paused: bool,
    /// Subscriptions opened by the current thread (tests).
    connects: u64,
}

/// How a subscription ended.
enum Ended {
    /// The thread ends (no clients for [`LINGER`]).
    Stop,
    /// Listen again at once.
    Again,
    /// The datalogger closed it or can't be reached: listen again after
    /// [`BACKOFF`].
    Lost,
}

/// The live thread and its subscribers.
pub struct Live {
    socket: PathBuf,
    linger: Duration,
    backoff: Duration,
    tx: broadcast::Sender<Msg>,
    shared: Mutex<Shared>,
}

/// A stream client; the thread ends [`LINGER`] after the last one is dropped.
pub struct Client {
    live: Arc<Live>,
}

impl Drop for Client {
    fn drop(&mut self) {
        let mut sh = self.live.lock();
        sh.clients -= 1;
        if sh.clients == 0 {
            sh.idle_since = Some(Instant::now());
        }
    }
}

impl Live {
    /// The live thread for the datalogger at `socket` (not started yet).
    pub fn new(socket: impl Into<PathBuf>, linger: Duration, backoff: Duration) -> Arc<Live> {
        let (tx, _) = broadcast::channel(BUFFER);
        Arc::new(Live { socket: socket.into(), linger, backoff, tx, shared: Mutex::default() })
    }

    /// The datalogger's socket.
    pub fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers a stream client (starting the thread if needed) and returns
    /// its broadcast receiver and, if the view is complete, the snapshot it
    /// starts from. Both are taken under the lock the thread sends under, so
    /// no message falls between them.
    pub fn subscribe(self: &Arc<Self>) -> (Client, broadcast::Receiver<Msg>, Option<Snapshot>) {
        let mut sh = self.lock();
        sh.clients += 1;
        sh.idle_since = None;
        let rx = self.tx.subscribe();
        if !sh.running {
            sh.running = true;
            let live = self.clone();
            let spawned = std::thread::Builder::new().name("web-live".into()).spawn(move || live.run());
            if let Err(e) = spawned {
                tracing::error!("starting the live thread: {e}");
                sh.running = false;
            }
        }
        let snap = sh.ready.then(|| sh.view.snapshot());
        (Client { live: self.clone() }, rx, snap)
    }

    /// The snapshot, if the thread runs and its view is complete.
    pub fn snapshot(&self) -> Option<Snapshot> {
        let sh = self.lock();
        sh.ready.then(|| sh.view.snapshot())
    }

    /// Whether the thread runs.
    pub fn running(&self) -> bool {
        self.lock().running
    }

    /// Connected stream clients.
    pub fn clients(&self) -> usize {
        self.lock().clients
    }

    /// Subscriptions the current thread opened (a test probe).
    pub fn connects(&self) -> u64 {
        self.lock().connects
    }

    /// Test seam: the thread stops reading (a slow consumer).
    #[doc(hidden)]
    pub fn pause(&self, paused: bool) {
        self.lock().paused = paused;
    }

    /// Whether the thread should end now (under the lock, so that no client
    /// slips in between the check and `running = false`).
    fn should_end(&self, sh: &mut Shared) -> bool {
        if sh.clients == 0 && sh.idle_since.is_some_and(|t| t.elapsed() >= self.linger) {
            sh.running = false;
            sh.ready = false;
            sh.view = View::default();
            sh.connects = 0;
            sh.paused = false;
            return true;
        }
        false
    }

    /// Applies `item` and broadcasts its messages under the lock.
    fn apply(&self, sh: &mut Shared, item: StreamItem) -> Next {
        let (msgs, next) = sh.view.apply(item);
        for m in sh.view.stamp(msgs) {
            let _ = self.tx.send(m);
        }
        next
    }

    /// Marks the view complete and sends the snapshot to the clients that
    /// connected before.
    fn make_ready(&self, sh: &mut Shared) {
        if !sh.ready {
            sh.ready = true;
            let snap = sh.view.snapshot();
            let data = serde_json::to_string(&snap).unwrap_or_default();
            let _ = self.tx.send(Msg { event: "snapshot", tick: snap.tick, data: Arc::new(data) });
        }
    }

    /// Sleeps `d` in short steps; `false` if the thread should end.
    fn sleep(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            if self.should_end(&mut self.lock()) {
                return false;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return true;
            }
            std::thread::sleep(left.min(LOOK_UP));
        }
    }

    fn run(self: Arc<Self>) {
        tracing::info!("live thread started");
        let born = Instant::now();
        loop {
            match self.subscription(born) {
                Ended::Stop => break,
                Ended::Again => {}
                Ended::Lost => {
                    if !self.sleep(self.backoff) {
                        break;
                    }
                }
            }
        }
        tracing::info!("live thread stopped");
    }

    /// One subscription, until it ends. `born`: when the thread started.
    fn subscription(&self, born: Instant) -> Ended {
        let request = {
            let mut sh = self.lock();
            if self.should_end(&mut sh) {
                return Ended::Stop;
            }
            sh.connects += 1;
            ListenRequest { devices: None, after: sh.view.after(), state: true }
        };
        let mut l = match DataloggerListen::connect(&self.socket, "chibio-web-live", request.clone()) {
            Ok(l) => l,
            Err(e) => {
                tracing::debug!("listening to the datalogger: {e}");
                let mut sh = self.lock();
                let msgs = sh.view.unreachable(ControlError::Unavailable { message: format!("datalogger: {e}") });
                for m in sh.view.stamp(msgs) {
                    let _ = self.tx.send(m);
                }
                // The page shows the error instead of waiting.
                self.make_ready(&mut sh);
                return Ended::Lost;
            }
        };
        // The opening: until the backlog is complete and nothing more comes
        // at once (see `datalogger::read_opening`); then the view is complete.
        let mut targets: Option<BTreeMap<DeviceId, u64>> = None;
        loop {
            let (paused, opening) = {
                let mut sh = self.lock();
                if self.should_end(&mut sh) {
                    return Ended::Stop;
                }
                // Counted from the thread's start, not this subscription's:
                // a datalogger that keeps dropping us during the opening
                // must not keep the pages waiting.
                if !sh.ready && born.elapsed() >= OPENING_LIMIT {
                    self.make_ready(&mut sh);
                }
                (sh.paused, !sh.ready && targets.as_ref().is_some_and(BTreeMap::is_empty))
            };
            if paused {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            let wait = if opening { SETTLE } else { LOOK_UP };
            match l.next(wait) {
                Ok(None) => {
                    if opening {
                        self.make_ready(&mut self.lock());
                    }
                }
                Ok(Some(item)) => {
                    match &item {
                        StreamItem::Start { devices, .. } => {
                            targets = Some(backlog_targets(devices, &request.after));
                        }
                        StreamItem::Records { device, records } => {
                            if let Some(t) = &mut targets {
                                note_records(t, device, records);
                            }
                        }
                        _ => {}
                    }
                    if self.apply(&mut self.lock(), item) == Next::Relisten {
                        // At once: nothing is wrong with the datalogger.
                        return Ended::Again;
                    }
                }
                Err(e) => {
                    tracing::info!("the datalogger ended the subscription: {e}");
                    return Ended::Lost;
                }
            }
        }
    }
}

/// A one-off view (`GET /state` without a running thread): a short listen
/// with the state, read to the end of its opening.
pub fn one_off(socket: &std::path::Path) -> Snapshot {
    let mut view = View::default();
    let request = ListenRequest { devices: None, after: BTreeMap::new(), state: true };
    let r = DataloggerListen::connect(socket, "chibio-web", request.clone()).and_then(|mut l| {
        crate::datalogger::read_opening(&mut l, &request, Some(SETTLE), crate::datalogger::ONE_OFF_TIMEOUT, |item| {
            view.apply(item);
        })
    });
    if let Err(e) = r {
        view.unreachable(ControlError::Unavailable { message: format!("datalogger: {e}") });
    }
    view.snapshot()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_store_read::DeviceStart;

    fn dev() -> DeviceId {
        DeviceId::new("49163623021729157794").unwrap()
    }

    fn start(incarnation: u64, last_seq: u64, covered: bool) -> StreamItem {
        StreamItem::Start {
            incarnation,
            devices: vec![DeviceStart { device: dev(), first_seq_held: 1, last_seq, committed_seq: 0, connected: true, covered }],
        }
    }

    fn records(seqs: std::ops::RangeInclusive<u64>) -> StreamItem {
        let recs = seqs
            .map(|seq| Record {
                seq,
                body: RecordBody::Sample { values: [("od.value".to_string(), chibio_api::vars::Value::Float(seq as f64))].into() },
                source: "od".into(),
                slot: None,
                t_wall: EpochMs(0),
                t_exp: seq as f64,
                t_tentative: false,
                segment: 0,
            })
            .collect();
        StreamItem::Records { device: dev(), records: recs }
    }

    fn events(out: &[Out]) -> Vec<&str> {
        out.iter().map(|o| o.0).collect()
    }

    #[test]
    fn records_become_updates_and_a_restarted_seq_resets() {
        let mut v = View::default();
        v.apply(start(1, 0, true));
        let (out, _) = v.apply(records(1..=3));
        assert_eq!(events(&out), ["updates"]);
        assert_eq!(out[0].2["last_seq"], 3);
        assert_eq!(v.after()[&dev()], 3);
        // seq starts again: a reset, then the new ones.
        let (out, _) = v.apply(records(1..=1));
        assert_eq!(events(&out), ["updates", "updates"]);
        assert_eq!(out[0].2["reset"], true);
        assert_eq!(v.devs[&dev()].updates.len(), 1);
    }

    #[test]
    fn a_new_incarnation_or_a_lower_last_seq_resets() {
        let mut v = View::default();
        v.apply(start(1, 0, true));
        v.apply(records(1..=5));
        let (out, next) = v.apply(start(2, 5, true));
        assert_eq!((events(&out), next), (vec!["updates"], Next::Continue));
        assert_eq!(out[0].2["reset"], true);
        // The datalogger has less than we do: a new stream; listen again from 0.
        let (_, next) = v.apply(start(2, 2, true));
        assert_eq!(next, Next::Relisten);
        assert!(v.after().is_empty());
        // Not covered: a hole, the browser reloads.
        v.apply(records(1..=4));
        let (out, next) = v.apply(start(2, 9, false));
        assert_eq!((events(&out), next), (vec!["updates"], Next::Continue));
    }
}
