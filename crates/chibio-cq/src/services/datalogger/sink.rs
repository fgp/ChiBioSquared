//! One owner's side of the data stream (docs/datasink.md 4): [`DataSink`].
//!
//! Every key has exactly one owner thread, and only the owner sends it,
//! on its own connection to the datalogger, through its own sink. The sink
//! lives on the owner's thread: no lock on the send path, never a wait.
//!
//! * **State:** the connection (or none); a shadow of what was sent per
//!   key (value, metadata, stamp); the pending changes (the newest value
//!   per key, with its stamp); an ordered queue of unsent events capped at
//!   [`MAX_UNSENT_EVENT_BYTES`]; a checkpoint owed; the count of dropped
//!   updates (5.4).
//! * **Send order on a connection:** a `clear` if any (review G2), then
//!   changed entries, then events, then the checkpoint, all under that one
//!   checkpoint. A key is marked sent
//!   (moved to the shadow) only once its message was queued; an event
//!   leaves the queue the same way. `SOCK_SEQPACKET`: a message goes whole
//!   or not at all, so `EAGAIN` stops a batch only between messages.
//! * **`EAGAIN`:** the rest stays; the next try is the retry timer's,
//!   after a progressive back-off: [`BACKOFF_FIRST`] after a try that
//!   got something out before its `EAGAIN` (the first try, or a retry that
//!   made progress); doubled after a retry that sent nothing, at most
//!   [`BACKOFF_MAX`]; none once a send got everything out.
//! * **Disconnected** (the peer gone, a connect failed): the next connect
//!   is the retry timer's, one [`RETRY_INTERVAL`] later; but an unwatched
//!   sink (no waker, no connection callback: a lane's) that finds its
//!   connection dead at a call connects at once (once; the timer if that
//!   fails). After a connect: the hello, every key the sink
//!   holds (the shadow overlaid with the pending changes, with their
//!   metadata), the queued events, then a checkpoint carrying the dropped
//!   count. A full state that does not fit the socket buffer goes out over
//!   several retries (with the back-off).
//! * **A dead connection** (a failed send, an end of file, or
//!   [`hung_up`](DataSink::hung_up)) raises the process-wide
//!   [`Reconnects`] counter, unless a newer connection generation began
//!   since this sink connected; raising it wakes every other owner
//!   ([`DataSinkOptions::waker`]), whose sink then reconnects and sends
//!   its full state at its next call ([`pump`](DataSink::pump)), even
//!   with nothing new (review B6).
//! * **Re-entrancy:** a call from inside the sink (from its callbacks: the
//!   scheduler, the connection callback, a waker) queues and does not send;
//!   the outer call sends it before it returns.
//! * **Shutdown** ([`close`](DataSink::close), drop): one last
//!   non-blocking try on the open connection; what does not go is dropped.
//!   No commit checkpoint: the end of the connection commits what was
//!   checkpointed.
//! * **Clears** ([`clear`](DataSink::clear)) are applied by the datalogger
//!   at the connection's next checkpoint, before its values; the sink keeps
//!   a clear until a checkpoint after it went out, and sends it again first
//!   on a new connection (harmless: it removes only keys stamped at or
//!   before it, and the full state that follows sends the owner's keys
//!   again).

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chibio_api::limits::MAX_UNSENT_EVENT_BYTES;
use chibio_api::stream::{ClearPattern, Entry, EventBatch, EventRecord, ValueBatch};

use super::{SERVICE, checkpoint, clear_msg, encode_msg, event, value};
use crate::sock::{self, SendError};
use crate::wire::{self, MAX_MESSAGE, Message, MsgKind};

/// How long a sink waits before it connects again after a dead connection
/// or a failed connect.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// The retry after `EAGAIN` (docs/datasink.md 4) when the try got
/// something out (or was the first): each retry that sends nothing
/// doubles the wait, up to [`BACKOFF_MAX`].
pub const BACKOFF_FIRST: Duration = Duration::from_millis(32);

/// The longest wait after `EAGAIN`.
pub const BACKOFF_MAX: Duration = Duration::from_secs(4);

/// The sink's one required callback (docs/datasink.md 4, "Scheduling"):
/// `schedule(delay, f)` registers a one-shot timer that runs `f` on the
/// owner's thread after `delay`. Not cancellable (the sink ignores a timer
/// it no longer needs); the sink has at most one pending at a time.
pub type Schedule = Box<dyn Fn(Duration, Box<dyn FnOnce()>)>;

/// Wakes an owner from any thread, through the wake path it has for store
/// writes; the woken owner calls [`DataSink::pump`] on its thread.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// The optional connection callback: called on the owner's thread with
/// each new connection's socket, before anything but the hello is sent on
/// it (e.g. to add it to an `epoll` set for `POLLRDHUP`; the socket leaves
/// the set by itself when the sink closes it).
pub type OnConnectFd = Box<dyn Fn(BorrowedFd<'_>)>;

// ---------------------------------------------------------------------------
// The process-wide reconnect counter
// ---------------------------------------------------------------------------

/// The process-wide reconnect counter (docs/datasink.md 4, review B6). All
/// sinks of a process talk to the same datalogger: whichever finds its
/// connection dead raises the counter and wakes every owner, and a sink
/// whose connection is older than the counter reconnects.
///
/// A sink raises it only if the value at which it connected is still
/// current, so the sinks that find their old connections dead one after
/// another after a datalogger restart raise it once, not once each.
pub struct Reconnects {
    counter: AtomicU64,
    next_waker: AtomicU64,
    wakers: Mutex<Vec<(u64, Waker)>>,
}

impl Reconnects {
    /// A counter of its own (tests: one per simulated process).
    pub fn new() -> Arc<Reconnects> {
        Arc::new(Reconnects { counter: AtomicU64::new(0), next_waker: AtomicU64::new(1), wakers: Mutex::new(Vec::new()) })
    }

    /// The process's counter (the default of [`DataSinkOptions`]).
    pub fn process() -> Arc<Reconnects> {
        static P: OnceLock<Arc<Reconnects>> = OnceLock::new();
        P.get_or_init(Reconnects::new).clone()
    }

    /// The current value.
    pub fn current(&self) -> u64 {
        self.counter.load(Ordering::SeqCst)
    }

    fn register(&self, w: Waker) -> u64 {
        let id = self.next_waker.fetch_add(1, Ordering::Relaxed);
        self.wakers.lock().unwrap_or_else(|e| e.into_inner()).push((id, w));
        id
    }

    fn unregister(&self, id: u64) {
        self.wakers.lock().unwrap_or_else(|e| e.into_inner()).retain(|(i, _)| *i != id);
    }

    /// Raises the counter from `seen` if that is still its value, and then
    /// wakes every registered owner but `except`. Returns whether it
    /// raised.
    fn raise(&self, seen: u64, except: u64) -> bool {
        if self.counter.compare_exchange(seen, seen + 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
            return false;
        }
        let wakers: Vec<Waker> =
            self.wakers.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|(i, _)| *i != except).map(|(_, w)| w.clone()).collect();
        for w in wakers {
            w();
        }
        true
    }
}

impl std::fmt::Debug for Reconnects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reconnects").field("counter", &self.current()).finish_non_exhaustive()
    }
}

// ---------------------------------------------------------------------------
// Options and stats
// ---------------------------------------------------------------------------

/// How a [`DataSink`] connects.
#[derive(Clone)]
pub struct DataSinkOptions {
    /// The datalogger's stack socket (`datalogger.sock`).
    pub path: PathBuf,
    /// The sender: `reactor-<device>` or `supervisor`.
    pub base: String,
    /// The owner, stable for its life: `script:<s>`, `adapters`,
    /// `lifecycle`, … The connection is named `<base>/<owner>`, so a
    /// reconnect of the same owner replaces its old connection in the
    /// datalogger.
    pub owner: String,
    /// The reconnect interval ([`RETRY_INTERVAL`]).
    pub retry_interval: Duration,
    /// The wait after `EAGAIN` when the try got something out, and the
    /// one the doubling starts from ([`BACKOFF_FIRST`]).
    pub backoff_first: Duration,
    /// The longest wait after `EAGAIN` ([`BACKOFF_MAX`]).
    pub backoff_max: Duration,
    /// The unsent events kept, in encoded bytes
    /// ([`MAX_UNSENT_EVENT_BYTES`]).
    pub max_unsent_event_bytes: usize,
    /// `SO_SNDBUF` of the connection ([`sock::DATA_SINK_BUFFER`]).
    pub send_buffer: usize,
    /// The instance id of the hellos (default
    /// [`process_instance`](crate::client::process_instance)).
    pub instance_id: u64,
    /// The reconnect counter (default [`Reconnects::process`]).
    pub reconnects: Arc<Reconnects>,
    /// Wakes the owner when another sink of the process found the
    /// datalogger gone; `None` for an owner that needs no wake (it pumps
    /// often anyway).
    pub waker: Option<Waker>,
}

impl DataSinkOptions {
    /// Options for owner `owner` of `base` at `path`, with the defaults.
    pub fn new(path: impl Into<PathBuf>, base: impl Into<String>, owner: impl Into<String>) -> DataSinkOptions {
        DataSinkOptions {
            path: path.into(),
            base: base.into(),
            owner: owner.into(),
            retry_interval: RETRY_INTERVAL,
            backoff_first: BACKOFF_FIRST,
            backoff_max: BACKOFF_MAX,
            max_unsent_event_bytes: MAX_UNSENT_EVENT_BYTES,
            send_buffer: sock::DATA_SINK_BUFFER,
            instance_id: crate::client::process_instance(),
            reconnects: Reconnects::process(),
            waker: None,
        }
    }

    /// The connection's name in its hello: `<base>/<owner>`.
    pub fn connection_name(&self) -> String {
        format!("{}/{}", self.base, self.owner)
    }
}

impl std::fmt::Debug for DataSinkOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataSinkOptions").field("path", &self.path).field("name", &self.connection_name()).finish_non_exhaustive()
    }
}

/// A sink's state, as of the end of its last call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SinkStats {
    /// A connection is open.
    pub connected: bool,
    /// The last send found the buffer full; the retry timer sends next.
    pub blocked: bool,
    /// The wait of the retry after the last `EAGAIN` (zero: none since a
    /// send last got everything out).
    pub backoff: Duration,
    /// Keys changed and not sent yet (a full state counts every key).
    pub pending: usize,
    /// Events not sent yet.
    pub unsent_events: usize,
    /// Their encoded size.
    pub unsent_event_bytes: usize,
    /// A checkpoint is owed.
    pub checkpoint_owed: bool,
    /// Dropped updates not reported in a checkpoint yet.
    pub dropped: u64,
    /// Events dropped beyond the cap, in the sink's life.
    pub dropped_events_total: u64,
    /// Value updates overwritten before they could be sent (and entries
    /// or events too large for a message), in the sink's life.
    pub dropped_values_total: u64,
    /// Connections made, in the sink's life.
    pub connects: u64,
    /// Times this sink raised the reconnect counter.
    pub raised: u64,
}

// ---------------------------------------------------------------------------
// The sink
// ---------------------------------------------------------------------------

/// One owner's sink (docs/datasink.md 4; see the module docs).
///
/// Lives on the owner's thread (not `Send`); every method takes `&self`
/// and may be called from the sink's own callbacks (then it only queues).
/// Report a consistent step (a handler run: its changed keys, its events,
/// its checkpoint) in one [`report`](Self::report), so a reconnect never
/// checkpoints half of it.
pub struct DataSink {
    inner: Rc<Inner>,
}

enum Op {
    /// `if_changed`: the checkpoint only if something was reported since
    /// the last checkpoint (an entry not skipped, an event).
    Report { entries: Vec<Entry>, events: Vec<EventRecord>, checkpoint: Option<u64>, if_changed: bool },
    Clear { pattern: ClearPattern, stamp: u64 },
    Pump,
    Timer,
    HungUp,
    Close,
}

struct Conn {
    fd: OwnedFd,
    /// The reconnect counter's value when it was made.
    at: u64,
}

struct Pending {
    entry: Entry,
    /// From a full state: the value went out before, on an earlier
    /// connection; overwriting it loses nothing.
    resend: bool,
}

#[derive(Default)]
struct State {
    conn: Option<Conn>,
    /// Something was reported since the last checkpoint (`report_changes`).
    unchecked: bool,
    /// No connect before the retry timer fires.
    wait_connect: bool,
    /// A send found the buffer full: no send before the retry timer fires.
    blocked: bool,
    /// The wait before the next retry after `EAGAIN` (zero: no `EAGAIN`
    /// since a send last got everything out).
    backoff: Duration,
    /// The current try (`send_all`) got at least one message out.
    progress: bool,
    timer_pending: bool,
    /// The pending timer is a back-off's (after `EAGAIN`), not a
    /// reconnect's: it ends a block, never the wait for a connect.
    timer_backoff: bool,
    closed: bool,
    /// What was sent per key, with its full metadata.
    shadow: HashMap<String, Entry>,
    pending: BTreeMap<String, Pending>,
    events: VecDeque<(EventRecord, usize)>,
    event_bytes: usize,
    /// Clears not sent yet on the current connection, in order.
    clears: Vec<(ClearPattern, u64)>,
    /// Clears sent on the current connection, with no checkpoint after
    /// them yet: sent again on a new connection.
    clears_sent: Vec<(ClearPattern, u64)>,
    /// The owed checkpoint's stamp.
    checkpoint: Option<u64>,
    /// The newest stamp reported: a reconnect's own checkpoint has it.
    latest_stamp: u64,
    dropped: u64,
    stats: SinkStats,
}

struct Inner {
    opts: DataSinkOptions,
    name: String,
    schedule: Schedule,
    on_connect: Option<OnConnectFd>,
    waker_id: u64,
    state: RefCell<State>,
    /// Calls not applied yet (re-entrant ones wait here).
    queue: RefCell<VecDeque<Op>>,
    stats: Cell<SinkStats>,
}

impl DataSink {
    /// A sink with `opts`, its timers registered through `schedule`.
    /// Doesn't connect yet: the first call does.
    pub fn new(opts: DataSinkOptions, schedule: impl Fn(Duration, Box<dyn FnOnce()>) + 'static) -> DataSink {
        DataSink::build(opts, Box::new(schedule), None)
    }

    /// Like [`new`](Self::new), with the connection callback.
    pub fn with_on_connect(
        opts: DataSinkOptions,
        schedule: impl Fn(Duration, Box<dyn FnOnce()>) + 'static,
        on_connect: impl Fn(BorrowedFd<'_>) + 'static,
    ) -> DataSink {
        DataSink::build(opts, Box::new(schedule), Some(Box::new(on_connect)))
    }

    fn build(opts: DataSinkOptions, schedule: Schedule, on_connect: Option<OnConnectFd>) -> DataSink {
        let waker_id = opts.waker.clone().map_or(0, |w| opts.reconnects.register(w));
        let name = opts.connection_name();
        DataSink {
            inner: Rc::new(Inner {
                opts,
                name,
                schedule,
                on_connect,
                waker_id,
                state: RefCell::default(),
                queue: RefCell::default(),
                stats: Cell::default(),
            }),
        }
    }

    /// The options.
    pub fn options(&self) -> &DataSinkOptions {
        &self.inner.opts
    }

    /// A step: changed keys (each the key's current value, metadata and
    /// stamp), events (each with its stamp and its immediate or
    /// transactional kind), and a checkpoint with its stamp (`None`: no
    /// checkpoint now). Sends at once, non-blocking.
    ///
    /// A key's metadata goes out with the first value on a connection and
    /// whenever it changes; a key reported with the value, metadata and
    /// experiment it already has at the datalogger is not sent again. Each
    /// entry and event keeps the experiment its owner tagged it with, also
    /// when it is sent again after a reconnect.
    pub fn report(&self, entries: Vec<Entry>, events: Vec<EventRecord>, checkpoint: Option<u64>) {
        Inner::submit(&self.inner, Op::Report { entries, events, checkpoint, if_changed: false });
    }

    /// An owner's step reported as its whole key set: like
    /// [`report`](Self::report) with a checkpoint stamped `stamp`, but the
    /// checkpoint is left out if nothing was reported since the last one
    /// (every entry skipped, as the datalogger has it already, and no
    /// events, in this call and the reports without a checkpoint before
    /// it). For an owner that reports all its keys at every wake.
    pub fn report_changes(&self, entries: Vec<Entry>, events: Vec<EventRecord>, stamp: u64) {
        Inner::submit(&self.inner, Op::Report { entries, events, checkpoint: Some(stamp), if_changed: true });
    }

    /// Removes the keys of the owner's device that match `pattern` and
    /// whose last update is stamped at or before `stamp` from the
    /// datalogger's live view, never from the stored state (review G2).
    /// Sent at once, before anything reported later; the datalogger
    /// applies it at this sink's next checkpoint, before the values sent
    /// with that checkpoint (clear, values, checkpoint: the live view is
    /// never half cleared). So report the step's values and its checkpoint
    /// right after; a clear owes no checkpoint by itself.
    pub fn clear(&self, pattern: ClearPattern, stamp: u64) {
        Inner::submit(&self.inner, Op::Clear { pattern, stamp });
    }

    /// One changed key ([`report`](Self::report)).
    pub fn update(&self, entry: Entry) {
        self.report(vec![entry], Vec::new(), None);
    }

    /// One event ([`report`](Self::report)).
    pub fn event(&self, event: EventRecord) {
        self.report(Vec::new(), vec![event], None);
    }

    /// A checkpoint stamped `stamp` ([`report`](Self::report)).
    pub fn checkpoint(&self, stamp: u64) {
        self.report(Vec::new(), Vec::new(), Some(stamp));
    }

    /// Sends what can go now: after a wake by the reconnect counter (the
    /// sink then reconnects and sends its full state), or any time.
    pub fn pump(&self) {
        Inner::submit(&self.inner, Op::Pump);
    }

    /// The owner's poll saw `POLLRDHUP` on the connection it got from the
    /// connection callback. A stale report (the connection was replaced
    /// meanwhile) is ignored.
    pub fn hung_up(&self) {
        Inner::submit(&self.inner, Op::HungUp);
    }

    /// Shuts the sink down: one last non-blocking try to send on the open
    /// connection, then it closes; later calls do nothing. Also on drop.
    pub fn close(&self) {
        Inner::submit(&self.inner, Op::Close);
    }

    /// The state as of the end of the last call.
    pub fn stats(&self) -> SinkStats {
        self.inner.stats.get()
    }

    /// Whether a connection is open.
    pub fn connected(&self) -> bool {
        self.stats().connected
    }
}

impl Drop for DataSink {
    fn drop(&mut self) {
        self.close();
        if self.inner.waker_id != 0 {
            self.inner.opts.reconnects.unregister(self.inner.waker_id);
        }
    }
}

impl std::fmt::Debug for DataSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataSink").field("name", &self.inner.name).field("stats", &self.stats()).finish()
    }
}

/// What a failed send means.
enum Failed {
    /// The buffer is full: retry later.
    Busy,
    /// The connection is dead.
    Dead,
}

impl Inner {
    fn submit(this: &Rc<Inner>, op: Op) {
        this.queue.borrow_mut().push_back(op);
        // Re-entrant: the outer call applies and sends it.
        let Ok(mut st) = this.state.try_borrow_mut() else {
            return;
        };
        loop {
            let ops: Vec<Op> = this.queue.borrow_mut().drain(..).collect();
            if ops.is_empty() {
                break;
            }
            let mut send = false;
            for op in ops {
                send |= this.apply(&mut st, op);
            }
            if send && !st.closed {
                this.flush(this, &mut st);
            }
        }
        let mut stats = st.stats;
        stats.connected = st.conn.is_some();
        stats.blocked = st.blocked;
        stats.backoff = st.backoff;
        stats.pending = st.pending.len();
        stats.unsent_events = st.events.len();
        stats.unsent_event_bytes = st.event_bytes;
        stats.checkpoint_owed = st.checkpoint.is_some();
        stats.dropped = st.dropped;
        this.stats.set(stats);
    }

    /// Applies one call; returns whether to try sending.
    fn apply(&self, st: &mut State, op: Op) -> bool {
        if st.closed {
            return false;
        }
        match op {
            Op::Report { entries, events, checkpoint, if_changed } => {
                let mut changed = !events.is_empty();
                for e in entries {
                    changed |= self.apply_entry(st, e);
                }
                for e in events {
                    self.apply_event(st, e);
                }
                st.unchecked |= changed;
                if let Some(stamp) = checkpoint.filter(|_| st.unchecked || !if_changed) {
                    st.unchecked = false;
                    st.latest_stamp = st.latest_stamp.max(stamp);
                    st.checkpoint = Some(st.checkpoint.map_or(stamp, |s| s.max(stamp)));
                }
                true
            }
            Op::Clear { pattern, stamp } => {
                st.latest_stamp = st.latest_stamp.max(stamp);
                st.clears.push((pattern, stamp));
                true
            }
            Op::Pump => true,
            Op::Timer => {
                st.timer_pending = false;
                if st.timer_backoff {
                    st.blocked = false;
                } else {
                    st.wait_connect = false;
                }
                true
            }
            Op::HungUp => {
                if st.conn.as_ref().is_some_and(|c| sock::hung_up(c.fd.as_fd())) {
                    tracing::debug!(conn = %self.name, "data sink: the datalogger hung up");
                    self.dead(st);
                }
                true
            }
            Op::Close => {
                // One last try, never a connect.
                if st.conn.is_some() {
                    st.blocked = false;
                    st.wait_connect = true;
                    self.send_all(st);
                }
                if let Some(c) = st.conn.take() {
                    sock::shutdown(c.fd.as_fd());
                }
                st.closed = true;
                false
            }
        }
    }

    /// Whether what is reported now has to wait (and an overwrite of a
    /// pending value is a loss, 5.4).
    fn cannot_send(st: &State) -> bool {
        st.conn.is_none() || st.blocked
    }

    /// Whether the entry was taken (not skipped as known).
    fn apply_entry(&self, st: &mut State, e: Entry) -> bool {
        st.latest_stamp = st.latest_stamp.max(e.stamp);
        let cannot_send = Self::cannot_send(st);
        match st.pending.get_mut(&e.key) {
            Some(p) => {
                if same(&p.entry, &e) {
                    return false;
                }
                if cannot_send && !p.resend {
                    st.dropped += 1;
                    st.stats.dropped_values_total += 1;
                }
                *p = Pending { entry: e, resend: false };
            }
            None => {
                if st.shadow.get(&e.key).is_some_and(|s| same(s, &e)) {
                    return false;
                }
                st.pending.insert(e.key.clone(), Pending { entry: e, resend: false });
            }
        }
        true
    }

    fn apply_event(&self, st: &mut State, e: EventRecord) {
        st.latest_stamp = st.latest_stamp.max(e.stamp);
        let len = crate::codec::encode(&e).map_or(usize::MAX, |b| b.len());
        let over = |st: &State| st.event_bytes.saturating_add(len) > self.opts.max_unsent_event_bytes;
        if over(st) && !Self::cannot_send(st) {
            // A burst larger than the cap while the connection takes it:
            // send what is queued first.
            self.send_all(st);
        }
        if over(st) {
            st.dropped += 1;
            st.stats.dropped_events_total += 1;
            return;
        }
        st.event_bytes += len;
        st.events.push_back((e, len));
    }

    fn ensure_timer(&self, this: &Rc<Inner>, st: &mut State) {
        if st.timer_pending {
            return;
        }
        st.timer_pending = true;
        let weak: Weak<Inner> = Rc::downgrade(this);
        st.timer_backoff = st.blocked;
        let delay = if st.blocked { st.backoff } else { self.opts.retry_interval };
        (self.schedule)(
            delay,
            Box::new(move || {
                if let Some(inner) = weak.upgrade() {
                    Inner::submit(&inner, Op::Timer);
                }
            }),
        );
    }

    /// The connection is dead: closed; the counter raised if no newer
    /// generation began since it was made; the next connect waits for the
    /// retry timer. What was sent on it stays in the shadow (the full state
    /// sends it again).
    fn dead(&self, st: &mut State) {
        let Some(c) = st.conn.take() else { return };
        sock::shutdown(c.fd.as_fd());
        drop(c.fd);
        st.blocked = false;
        st.wait_connect = true;
        if self.opts.reconnects.raise(c.at, self.waker_id) {
            st.stats.raised += 1;
        }
    }

    fn flush(&self, this: &Rc<Inner>, st: &mut State) {
        let had = st.conn.is_some();
        // Older than the counter: another sink found the datalogger gone.
        if st.conn.as_ref().is_some_and(|c| c.at != self.opts.reconnects.current()) {
            tracing::debug!(conn = %self.name, "data sink: the datalogger went away; reconnecting");
            if let Some(c) = st.conn.take() {
                sock::shutdown(c.fd.as_fd());
            }
            st.blocked = false;
            st.wait_connect = true;
        }
        if st.conn.is_some() {
            self.read_incoming(st);
        }
        // An owner nobody wakes (a lane: no waker, no hang-up watch) finds
        // a dead connection only at its next call, mostly long after the
        // datalogger came back: one connect now, not a retry interval
        // later (what it reports now, e.g. at `stop`, must go before the
        // calls that follow it). The retry timer only if that fails.
        if had && st.conn.is_none() && self.waker_id == 0 && self.on_connect.is_none() {
            st.wait_connect = false;
        }
        if st.conn.is_none() && !st.wait_connect {
            self.connect(st);
        }
        if st.conn.is_some() && !st.blocked {
            self.send_all(st);
        }
        let idle = st.clears.is_empty() && st.pending.is_empty() && st.events.is_empty() && st.checkpoint.is_none();
        if st.blocked || (st.conn.is_none() && (st.wait_connect || !idle)) {
            self.ensure_timer(this, st);
        }
    }

    /// Reads what the datalogger sent (the hello's answer), without
    /// waiting: an end of file or a refusal ends the connection.
    fn read_incoming(&self, st: &mut State) {
        let Some(c) = &st.conn else { return };
        let mut buf = [0u8; MAX_MESSAGE + 1];
        let dead = loop {
            match sock::recv(c.fd.as_fd(), &mut buf) {
                Ok(0) => break true,
                Ok(n) => {
                    if let Ok(Message::Reply(h, body)) = wire::parse(&buf[..n]) {
                        if h.request_id == 0 && h.kind == MsgKind::Reply {
                            if let Err(e) = crate::client::hello_answer(&h, body) {
                                tracing::warn!(conn = %self.name, "data sink: the datalogger refused the hello: {e}");
                            }
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break false,
                Err(e) if e.raw_os_error() == Some(libc::ECONNRESET) => continue,
                Err(_) => break true,
            }
        };
        if dead {
            tracing::debug!(conn = %self.name, "data sink: the datalogger closed the connection");
            self.dead(st);
        }
    }

    /// Connects without waiting and sends the hello; on success every key
    /// becomes pending (the full state) and a checkpoint is owed.
    fn connect(&self, st: &mut State) {
        let at = self.opts.reconnects.current();
        let mut hello = crate::ClientOptions::new(SERVICE, self.name.clone(), crate::service::BUILD_VERSION);
        hello.instance_id = self.opts.instance_id;
        let fd = match sock::try_connect(&self.opts.path, self.opts.send_buffer) {
            Ok(fd) => fd,
            Err(e) => {
                tracing::debug!(conn = %self.name, "data sink: connect failed: {e}");
                st.wait_connect = true;
                return;
            }
        };
        if let Err(e) = sock::send(fd.as_fd(), &hello.hello_message()) {
            tracing::debug!(conn = %self.name, "data sink: hello not sent: {e}");
            st.wait_connect = true;
            return;
        }
        if let Some(f) = &self.on_connect {
            f(fd.as_fd());
        }
        st.conn = Some(Conn { fd, at });
        st.blocked = false;
        st.backoff = Duration::ZERO;
        st.stats.connects += 1;
        for (k, e) in st.shadow.drain() {
            st.pending.entry(k).or_insert(Pending { entry: e, resend: true });
        }
        // Clears the old connection may have lost go first again.
        let mut clears = std::mem::take(&mut st.clears_sent);
        clears.append(&mut st.clears);
        st.clears = clears;
        st.checkpoint = Some(st.checkpoint.unwrap_or(0).max(st.latest_stamp));
    }

    /// Sends a message; `Err` says why it did not go.
    fn send_msg(&self, st: &mut State, m: &[u8]) -> Result<(), Failed> {
        let Some(c) = &st.conn else {
            return Err(Failed::Dead);
        };
        match sock::send(c.fd.as_fd(), m) {
            Ok(()) => {
                st.progress = true;
                Ok(())
            }
            Err(SendError::Busy | SendError::NoMemory | SendError::TooLarge) => {
                st.blocked = true;
                // The progressive back-off (docs/datasink.md 4): a try that
                // got something out starts it anew, one that sent nothing
                // doubles it.
                st.backoff = if st.backoff.is_zero() || st.progress {
                    self.opts.backoff_first
                } else {
                    (st.backoff * 2).min(self.opts.backoff_max)
                };
                Err(Failed::Busy)
            }
            Err(e @ (SendError::PeerGone | SendError::Other(_))) => {
                tracing::debug!(conn = %self.name, "data sink: {e}");
                self.dead(st);
                Err(Failed::Dead)
            }
        }
    }

    /// Sends in order — the clears, the pending entries, the events, the
    /// checkpoint — until done or a send fails.
    fn send_all(&self, st: &mut State) {
        st.progress = false;
        // The clears first (review G2): the datalogger applies them at the
        // checkpoint before the values sent with it.
        if self.send_clears(st).is_err() || self.send_entries(st).is_err() || self.send_events(st).is_err() {
            return;
        }
        if let Some(stamp) = st.checkpoint {
            let req = checkpoint::Request { stamp, dropped: st.dropped };
            if self.send_msg(st, &encode_msg(checkpoint::ID, &req)).is_err() {
                return;
            }
            st.checkpoint = None;
            st.dropped = 0;
            st.clears_sent.clear();
        }
        // Everything went out: the next EAGAIN starts the back-off anew.
        st.backoff = Duration::ZERO;
    }

    fn send_clears(&self, st: &mut State) -> Result<(), Failed> {
        while let Some((pattern, stamp)) = st.clears.first().cloned() {
            self.send_msg(st, &clear_msg(&pattern, stamp))?;
            st.clears.remove(0);
            st.clears_sent.push((pattern, stamp));
        }
        Ok(())
    }

    fn send_entries(&self, st: &mut State) -> Result<(), Failed> {
        if st.pending.is_empty() {
            return Ok(());
        }
        // On the wire, metadata only where the datalogger lacks it.
        let wire: Vec<Entry> = st
            .pending
            .values()
            .map(|p| {
                let mut e = p.entry.clone();
                if st.shadow.get(&e.key).is_some_and(|s| s.meta == e.meta) {
                    e.meta = None;
                }
                e
            })
            .collect();
        for batch in crate::batch::value_batches(wire).expect("entries encode") {
            let keys: Vec<String> = batch.entries.iter().map(|e| e.key.clone()).collect();
            let m = encode_msg(value::ID, &value::Request { batch: ValueBatch { entries: batch.entries } });
            if m.len() > MAX_MESSAGE {
                tracing::warn!(conn = %self.name, key = %keys[0], len = m.len(), "data sink: an entry too large for a message; dropped");
                st.pending.remove(&keys[0]);
                st.dropped += 1;
                st.stats.dropped_values_total += 1;
                continue;
            }
            self.send_msg(st, &m)?;
            for k in keys {
                if let Some(p) = st.pending.remove(&k) {
                    st.shadow.insert(k, p.entry);
                }
            }
        }
        Ok(())
    }

    fn send_events(&self, st: &mut State) -> Result<(), Failed> {
        if st.events.is_empty() {
            return Ok(());
        }
        let all: Vec<EventRecord> = st.events.iter().map(|(e, _)| e.clone()).collect();
        for batch in crate::batch::event_batches(all).expect("events encode") {
            let n = batch.records.len();
            let m = encode_msg(event::ID, &event::Request { batch: EventBatch { records: batch.records } });
            if m.len() > MAX_MESSAGE {
                tracing::warn!(conn = %self.name, len = m.len(), "data sink: an event too large for a message; dropped");
                st.dropped += n as u64;
                st.stats.dropped_events_total += n as u64;
            } else {
                self.send_msg(st, &m)?;
            }
            for _ in 0..n {
                if let Some((_, len)) = st.events.pop_front() {
                    st.event_bytes -= len;
                }
            }
        }
        Ok(())
    }
}

/// Whether `b` says nothing new over `a`: the same value, metadata and
/// experiment (a value written again in another experiment is sent again,
/// docs/design.md 6.10).
fn same(a: &Entry, b: &Entry) -> bool {
    a.value == b.value && a.meta == b.meta && a.experiment == b.experiment
}

// ---------------------------------------------------------------------------
// Waiting for a hang-up
// ---------------------------------------------------------------------------

/// The other half of the connection callback for an owner that waits for
/// the datalogger's hang-up in its own `poll(2)` (docs/datasink.md 4,
/// review B6): [`on_connect`](Self::on_connect) keeps a duplicate of each
/// new connection's socket, [`fd`](Self::fd) is what to poll for
/// `POLLRDHUP`, [`check`](Self::check) tells after the poll whether the
/// peer went away (then call [`DataSink::hung_up`]). Lives on the owner's
/// thread with its sink.
#[derive(Clone, Default)]
pub struct HangupWatch {
    fd: Rc<RefCell<Option<OwnedFd>>>,
}

impl HangupWatch {
    /// A watch without a connection yet.
    pub fn new() -> HangupWatch {
        HangupWatch::default()
    }

    /// The sink's connection callback: watches the new connection instead
    /// of the old one.
    pub fn on_connect(&self) -> impl Fn(BorrowedFd<'_>) + 'static {
        let cell = self.fd.clone();
        move |fd: BorrowedFd<'_>| {
            *cell.borrow_mut() = fd.try_clone_to_owned().ok();
        }
    }

    /// The socket to poll for `POLLRDHUP` (`None`: no connection seen yet,
    /// or the last one hung up).
    pub fn fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        self.fd.borrow().as_ref().map(|f| f.as_raw_fd())
    }

    /// Whether the watched connection hung up (a poll that does not wait);
    /// it is then no longer watched.
    pub fn check(&self) -> bool {
        let Some(fd) = self.fd() else { return false };
        let mut p = libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 };
        // SAFETY: one valid pollfd, no wait.
        let n = unsafe { libc::poll(&mut p, 1, 0) };
        let gone = n > 0 && p.revents & (libc::POLLRDHUP | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        if gone {
            *self.fd.borrow_mut() = None;
        }
        gone
    }
}

/// Waits up to `timeout` for a hang-up on `watch`'s connection (if any) or
/// a read on any of `fds` (`POLLIN`), with `poll(2)`. Returns early on
/// either; the caller then checks what happened.
pub fn poll_wait(watch: Option<&HangupWatch>, fds: &[std::os::fd::RawFd], timeout: Duration) {
    let mut set: Vec<libc::pollfd> = fds.iter().map(|&fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 }).collect();
    if let Some(fd) = watch.and_then(HangupWatch::fd) {
        set.push(libc::pollfd { fd, events: libc::POLLRDHUP, revents: 0 });
    }
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    // SAFETY: valid pollfds for the call's duration.
    unsafe { libc::poll(set.as_mut_ptr(), set.len() as libc::nfds_t, ms) };
}
