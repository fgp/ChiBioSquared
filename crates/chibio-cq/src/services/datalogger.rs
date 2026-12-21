//! The datalogger on the command queue: the wire layer generated from
//! [`datalogger_methods!`](crate::datalogger_methods!), the data-stream
//! sender and the clients of its other callers:
//!
//! * [`DataSink`]: one owner's side of the data stream (docs/datasink.md
//!   4): non-blocking, timer-driven, one connection per owner;
//! * [`DataStream`]: the senders' side of the data stream (design.md 6.10):
//!   `event`, `value` and `checkpoint` on one connection per sending
//!   thread, live sends non-blocking from the producing thread, the full
//!   state sent blocking after a (re)connect;
//! * [`DataloggerClient`]: `health`, `open_experiment`, `close_experiment`,
//!   `flush`, `record`, `stop_recording`;
//! * [`DataloggerListen`]: a subscription.
//!
//! The server side (`Ops` over the datalogger's core) is in
//! `chibio-datalogger`, which links SQLite; the clients here don't.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use chibio_api::control::ControlResult;
use chibio_api::ids::DeviceId;
use chibio_api::limits::MAX_UNSENT_EVENT_BYTES;
use chibio_api::stream::{CheckpointArgs, ClearPattern, Entry, EventRecord, RecordsLostData, SOURCE_REACTOR, SOURCE_SYSTEM};
use serde::Serialize;

use crate::client::request_header;
use crate::service::{CallOptions, CqCallError, Listener};
use crate::sock::{self, SendError};
use crate::wire::{self, MsgKind};

crate::datalogger_methods!(crate::service);

mod sink;
pub use sink::{
    BACKOFF_FIRST, BACKOFF_MAX, DataSink, DataSinkOptions, OnConnectFd, RETRY_INTERVAL, Reconnects, Schedule, SinkStats, Waker,
};

/// The `clear` message of `pattern` stamped `stamp`.
fn clear_msg(pattern: &ClearPattern, stamp: u64) -> Vec<u8> {
    encode_msg(clear::ID, &clear::Request { pattern: pattern.clone(), stamp })
}

/// The socket of the stack's listener in `socket_dir`.
pub fn socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("datalogger.sock")
}

/// The socket of the external listener (the manager's `listen` and
/// `flush`) in `socket_dir`.
pub fn ext_socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("datalogger.ext.sock")
}

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// The name of the event a sender writes when it had to drop events.
pub const RECORDS_LOST: &str = "records_lost";

// ---------------------------------------------------------------------------
// The data stream (the senders)
// ---------------------------------------------------------------------------

/// How a [`DataStream`] connects and what it sends after a (re)connect.
#[derive(Clone)]
pub struct DataStreamOptions {
    /// The datalogger's stack socket (`datalogger.sock`).
    pub path: PathBuf,
    /// The sender: `reactor-<device>` or `supervisor`. A thread's
    /// connection is named `<base>/<thread>` in its hello.
    pub base: String,
    /// A reconnect ends with a checkpoint (a reactor); the supervisor sends
    /// none.
    pub checkpoints: bool,
    /// After a failed connect, the next try waits this long (about 1 s).
    pub connect_interval: Duration,
    /// The unsent events a thread keeps, in encoded bytes.
    pub max_unsent_event_bytes: usize,
    /// Called on the sending thread with each new connection's socket,
    /// before anything is sent on it (`thread` as given to
    /// [`DataStream::send`]); e.g. to have a dispatcher watch it for a
    /// hang-up.
    pub on_connect: Option<OnConnect>,
    /// The instance id of the hellos (default
    /// [`process_instance`](crate::client::process_instance)); a test sets
    /// another one to stand for a restarted process.
    pub instance_id: u64,
}

/// See [`DataStreamOptions::on_connect`].
pub type OnConnect = Arc<dyn Fn(&str, BorrowedFd<'_>) + Send + Sync>;

impl DataStreamOptions {
    /// Options for `base` at `path`, with the defaults.
    pub fn new(path: impl Into<PathBuf>, base: impl Into<String>, checkpoints: bool) -> DataStreamOptions {
        DataStreamOptions {
            path: path.into(),
            base: base.into(),
            checkpoints,
            connect_interval: Duration::from_secs(1),
            max_unsent_event_bytes: MAX_UNSENT_EVENT_BYTES,
            on_connect: None,
            instance_id: crate::client::process_instance(),
        }
    }
}

impl std::fmt::Debug for DataStreamOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataStreamOptions")
            .field("path", &self.path)
            .field("base", &self.base)
            .field("checkpoints", &self.checkpoints)
            .finish_non_exhaustive()
    }
}

/// One update of a sending thread: its changed entries, its events and,
/// from a reactor, a checkpoint of its connection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Batch {
    /// Changed entries (nulls as entries without a value).
    pub entries: Vec<Entry>,
    /// Event records in the order made.
    pub events: Vec<EventRecord>,
    /// A checkpoint after them.
    pub checkpoint: Option<CheckpointArgs>,
}

impl Batch {
    /// Nothing to send.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.events.is_empty() && self.checkpoint.is_none()
    }
}

/// What happened to a [`DataStream::send`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// Sent on the thread's open connection.
    Live,
    /// The thread connected now: the hello, its full state (blocking) and
    /// the batch went out.
    Reconnected,
    /// Not connected (the connect failed, or its interval hasn't passed):
    /// the values go with the next full state, the events are kept.
    NotConnected,
    /// The send found the buffer full: it is lost, the connection is
    /// closed, the events are kept; the next send reconnects.
    Lost,
}

static NEXT_STREAM_ID: AtomicU64 = AtomicU64::new(1);

/// One thread's side of one [`DataStream`].
#[derive(Default)]
struct ThreadStream {
    conn: Option<OwnedFd>,
    /// No connect before this (after a failed one).
    next_connect: Option<Instant>,
    /// Events not sent yet, with their encoded sizes, in order.
    unsent: VecDeque<(EventRecord, usize)>,
    unsent_bytes: usize,
    /// Events dropped beyond the cap since the last connection (the
    /// sender knows no experiment time, and sends no other: the event has
    /// no time range).
    dropped: u64,
    /// Nulls set since the connection's last checkpoint (or the last
    /// send, without checkpoints) and while not connected (the full state
    /// has none: they go with it).
    kept: BTreeSet<String>,
}

thread_local! {
    static STREAMS: RefCell<HashMap<u64, ThreadStream>> = RefCell::new(HashMap::new());
}

/// The senders' side of the data stream (design.md 6.10).
///
/// Every thread that sends has its own connection, made at its first send
/// (thread-local, keyed by this stream's id, closed when the thread
/// exits): no lock, no sender or connect thread. A live send is
/// non-blocking; `EAGAIN` loses it and closes the connection, and the
/// thread's next send reconnects. After a (re)connect the thread sends,
/// blocking, its hello, its full state (the callback's entries and its
/// kept removals) in slices, a `records_lost` event if it dropped events,
/// its own update, its kept events and (with checkpoints) a checkpoint.
/// Share it with `Arc`.
#[derive(Debug)]
pub struct DataStream {
    id: u64,
    opts: DataStreamOptions,
}

fn encode_msg<T: Serialize>(command: u16, body: &T) -> Vec<u8> {
    let body = crate::codec::encode(body).expect("data-stream messages encode");
    wire::encode_request(&request_header(MsgKind::OneWay, command, 0, 0), &body)
}

/// The messages of a batch: values (in slices), events, the checkpoint.
/// An entry or event too large for a message on its own is dropped here,
/// with a warning (it has a message of its own, see
/// [`split_into`](crate::batch::split_into)).
pub fn batch_messages(entries: Vec<Entry>, events: Vec<EventRecord>, checkpoint: Option<CheckpointArgs>) -> Vec<Vec<u8>> {
    batch_parts(entries, events, checkpoint).into_iter().map(|(m, _)| m).collect()
}

/// [`batch_messages`], each message with the events it carries.
fn batch_parts(entries: Vec<Entry>, events: Vec<EventRecord>, checkpoint: Option<CheckpointArgs>) -> Vec<(Vec<u8>, Vec<EventRecord>)> {
    let mut out = Vec::new();
    for b in crate::batch::value_batches(entries).expect("entries encode") {
        let m = encode_msg(value::ID, &value::Request { batch: b });
        if m.len() > wire::MAX_MESSAGE {
            tracing::warn!(len = m.len(), "data stream: an entry too large for a message; dropped");
            continue;
        }
        out.push((m, Vec::new()));
    }
    for b in crate::batch::event_batches(events).expect("events encode") {
        let records = b.records.clone();
        let m = encode_msg(event::ID, &event::Request { batch: b });
        if m.len() > wire::MAX_MESSAGE {
            tracing::warn!(len = m.len(), "data stream: an event too large for a message; dropped");
            continue;
        }
        out.push((m, records));
    }
    if let Some(c) = checkpoint {
        let req = checkpoint::Request { stamp: c.stamp, dropped: c.dropped };
        out.push((encode_msg(checkpoint::ID, &req), Vec::new()));
    }
    out
}

impl DataStream {
    /// A data stream to the datalogger. Doesn't connect yet.
    pub fn new(opts: DataStreamOptions) -> DataStream {
        DataStream { id: NEXT_STREAM_ID.fetch_add(1, Ordering::Relaxed), opts }
    }

    /// The options.
    pub fn options(&self) -> &DataStreamOptions {
        &self.opts
    }

    /// Whether the calling thread's connection is up.
    pub fn connected(&self) -> bool {
        STREAMS.try_with(|s| s.borrow().get(&self.id).is_some_and(|t| t.conn.is_some())).unwrap_or(false)
    }

    /// Closes the calling thread's connection (the datalogger sees its
    /// end), keeping its unsent events; the next send reconnects.
    pub fn disconnect(&self) {
        let _ = STREAMS.try_with(|s| {
            if let Some(t) = s.borrow_mut().get_mut(&self.id) {
                Self::close(t);
            }
        });
    }

    /// Sends `batch` on the calling thread's connection, `thread` naming
    /// it (`<base>/<thread>`). Connects first if the connection is down
    /// (at most once per `connect_interval` after a failed try); then
    /// `full_state` gives the thread's full state, sent blocking with the
    /// kept removals before the batch.
    pub fn send(&self, thread: &str, batch: Batch, full_state: &mut dyn FnMut() -> Vec<Entry>) -> Sent {
        STREAMS
            .try_with(|s| {
                let mut s = s.borrow_mut();
                let ts = s.entry(self.id).or_default();
                self.send_on(ts, thread, batch, full_state)
            })
            .unwrap_or(Sent::NotConnected)
    }

    fn keep_events(&self, ts: &mut ThreadStream, events: Vec<EventRecord>) {
        for e in events {
            let len = crate::codec::encode(&e).map_or(usize::MAX, |b| b.len());
            if ts.unsent_bytes.saturating_add(len) > self.opts.max_unsent_event_bytes {
                ts.dropped += 1;
            } else {
                ts.unsent_bytes += len;
                ts.unsent.push_back((e, len));
            }
        }
    }

    fn close(ts: &mut ThreadStream) {
        if let Some(fd) = ts.conn.take() {
            sock::shutdown(fd.as_fd());
        }
    }

    fn send_on(&self, ts: &mut ThreadStream, thread: &str, batch: Batch, full_state: &mut dyn FnMut() -> Vec<Entry>) -> Sent {
        for e in batch.entries.iter().filter(|e| e.value.is_none()) {
            ts.kept.insert(e.key.clone());
        }
        let Some(fd) = &ts.conn else {
            return self.reconnect(ts, thread, batch, full_state);
        };
        let checkpointed = batch.checkpoint.is_some();
        let parts = batch_parts(batch.entries.clone(), batch.events.clone(), batch.checkpoint);
        // A message is sent whole or not at all (`SOCK_SEQPACKET`): the
        // events of the messages before the failed one are delivered.
        let failed = parts.iter().enumerate().find_map(|(i, (m, _))| sock::send(fd.as_fd(), m).err().map(|e| (i, e)));
        match failed {
            None => {
                if checkpointed || !self.opts.checkpoints {
                    ts.kept.clear();
                }
                Sent::Live
            }
            Some((i, e)) => {
                match e {
                    SendError::PeerGone | SendError::Other(_) => {
                        // The datalogger is gone (it restarted): reconnect
                        // now. What it had read and not committed is gone
                        // with it, so every event of the batch goes again.
                        tracing::debug!(thread, "data stream: {e}; reconnecting");
                        Self::close(ts);
                        ts.next_connect = None;
                        self.reconnect(ts, thread, batch, full_state)
                    }
                    _ => {
                        // Only the events of the messages not sent are kept:
                        // the others were delivered.
                        let unsent: Vec<EventRecord> = parts.into_iter().skip(i).flat_map(|(_, ev)| ev).collect();
                        tracing::debug!(thread, "data stream: send buffer full; the send is lost, the connection closed");
                        Self::close(ts);
                        self.keep_events(ts, unsent);
                        Sent::Lost
                    }
                }
            }
        }
    }

    fn reconnect(&self, ts: &mut ThreadStream, thread: &str, batch: Batch, full_state: &mut dyn FnMut() -> Vec<Entry>) -> Sent {
        let now = Instant::now();
        if ts.next_connect.is_some_and(|t| now < t) {
            self.keep_events(ts, batch.events);
            return Sent::NotConnected;
        }
        let mut hello = crate::ClientOptions::new(SERVICE, format!("{}/{thread}", self.opts.base), crate::service::BUILD_VERSION);
        hello.connect_timeout = Duration::from_millis(100);
        // A one-way stream: room for a full state and bursts.
        hello.send_buffer = sock::STREAM_BUFFER;
        hello.instance_id = self.opts.instance_id;
        let fd = match crate::client::open(&self.opts.path, &hello, hello.connect_timeout) {
            Ok(fd) => fd,
            Err(e) => {
                tracing::debug!(thread, "data stream: connect failed: {e}");
                ts.next_connect = Some(now + self.opts.connect_interval);
                // The removals stay for the next full state: a connect that
                // only timed out against a busy datalogger leaves it holding
                // the removed keys (a restarted one ignores them).
                self.keep_events(ts, batch.events);
                return Sent::NotConnected;
            }
        };
        if let Some(f) = &self.opts.on_connect {
            f(thread, fd.as_fd());
        }
        // What goes out, in order, blocking: the full state with the kept
        // removals, a records_lost event if events were dropped (after the
        // full state, so that a restarted datalogger knows the device's run
        // when it numbers it), the update, the kept events, the checkpoint.
        let mut msgs = Vec::new();
        let mut full = full_state();
        full.extend(ts.kept.iter().map(|k| Entry::null(k.clone())));
        msgs.extend(batch_messages(full, Vec::new(), None));
        if ts.dropped > 0 {
            let data = RecordsLostData { count: Some(ts.dropped), ..Default::default() };
            let source = if self.opts.checkpoints { SOURCE_REACTOR } else { SOURCE_SYSTEM };
            let lost = EventRecord::immediate(source, RECORDS_LOST, serde_json::to_value(data).unwrap_or_default());
            msgs.extend(batch_messages(Vec::new(), vec![lost], None));
        }
        let mut events: Vec<EventRecord> = ts.unsent.iter().map(|(e, _)| e.clone()).collect();
        events.extend(batch.events.iter().cloned());
        let checkpoint = if self.opts.checkpoints { Some(batch.checkpoint.unwrap_or_default()) } else { None };
        msgs.extend(batch_messages(batch.entries, events, checkpoint));
        for m in &msgs {
            if let Err(e) = sock::send_blocking(fd.as_fd(), m) {
                tracing::debug!(thread, "data stream: the datalogger went away during the full state: {e}");
                sock::shutdown(fd.as_fd());
                ts.next_connect = Some(Instant::now() + self.opts.connect_interval);
                self.keep_events(ts, batch.events);
                return Sent::NotConnected;
            }
        }
        ts.conn = Some(fd);
        ts.next_connect = None;
        ts.unsent.clear();
        ts.unsent_bytes = 0;
        ts.dropped = 0;
        ts.kept.clear();
        Sent::Reconnected
    }
}

impl Drop for DataStream {
    fn drop(&mut self) {
        let _ = STREAMS.try_with(|s| s.borrow_mut().remove(&self.id));
    }
}

// ---------------------------------------------------------------------------
// Calls
// ---------------------------------------------------------------------------

/// The datalogger's client for calls: `health` (the supervisor),
/// `open_experiment`, `close_experiment` and `flush` (the manager). Cheap
/// to clone.
#[derive(Clone, Debug)]
pub struct DataloggerClient {
    client: Client,
}

impl DataloggerClient {
    /// A client of the datalogger at `path`.
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        DataloggerClient { client: Client::new(path, client_name) }
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides (e.g. `LIVENESS` for
    /// `health`).
    pub fn with_options(&self, options: CallOptions) -> Self {
        DataloggerClient { client: self.client.with_options(options) }
    }

    /// `open_experiment`.
    pub fn open_experiment(&self, folder: &str) -> ControlResult<()> {
        domain(self.client.open_experiment(folder.to_string(), None))
    }

    /// `close_experiment`.
    pub fn close_experiment(&self, folder: &str) -> ControlResult<()> {
        domain(self.client.close_experiment(folder.to_string(), None))
    }

    /// `flush`: answers once everything received before it is committed;
    /// with `sync` forced to flash.
    pub fn flush(&self, sync: bool) -> ControlResult<()> {
        domain(self.client.flush(sync, None))
    }

    /// `record`: from now on, what `device` sends is stored in the open
    /// experiment.
    pub fn record(&self, device: &DeviceId) -> ControlResult<()> {
        domain(self.client.record(device.clone(), None))
    }

    /// `stop_recording`: what `device` sends is no longer stored.
    pub fn stop_recording(&self, device: &DeviceId) -> ControlResult<()> {
        domain(self.client.stop_recording(device.clone(), None))
    }

    /// `health`.
    pub fn health(&self) -> ControlResult<DataloggerLiveness> {
        domain(self.client.health(None))
    }

    /// The server's instance id from the last hello answer.
    pub fn instance_id(&self) -> Option<u64> {
        self.client.instance_id()
    }
}

/// A subscription to the datalogger (design.md 7.7): `Reset`, `Start`, one
/// `DeviceStart` per device, the state snapshot, the backlog, then live
/// items, until the datalogger closes it (this listener was too slow, or
/// the datalogger stopped). Then [`connect`](Self::connect) again with the
/// last `seq` received per device.
pub struct DataloggerListen {
    inner: Listener<StreamItem, ControlError>,
}

impl DataloggerListen {
    /// Connects to the datalogger at `path` and sends `request`.
    pub fn connect(path: impl Into<PathBuf>, client_name: impl Into<String>, request: ListenRequest) -> ControlResult<Self> {
        let client = Client::new(path, client_name);
        Ok(DataloggerListen { inner: domain(client.listen(request))? })
    }

    /// The next item: `Ok(None)` if none arrived within `timeout`;
    /// `Err(Unavailable)` once the subscription ended.
    pub fn next(&mut self, timeout: Duration) -> ControlResult<Option<StreamItem>> {
        domain(self.inner.next(timeout))
    }

    /// The datalogger's server instance id, once its hello answer arrived.
    pub fn instance_id(&self) -> Option<u64> {
        self.inner.instance_id()
    }
}

impl std::fmt::Debug for DataloggerListen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DataloggerListen").field("instance_id", &self.instance_id()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_matches_the_contract() {
        use crate::Class::*;
        let rows: Vec<(u16, &str, crate::Class)> = METHODS.iter().map(|m| (m.id, m.name, m.class)).collect();
        assert_eq!(
            rows,
            vec![
                (1, "health", Inline),
                (2, "event", OneWay),
                (3, "value", OneWay),
                (5, "checkpoint", OneWay),
                (6, "clear", OneWay),
                (12, "open_experiment", Lane("store")),
                (13, "close_experiment", Lane("store")),
                (14, "flush", Deferred),
                (15, "record", Lane("store")),
                (16, "stop_recording", Lane("store")),
                (20, "listen", Listen),
            ]
        );
        assert_eq!(open_experiment::DEADLINE, DEFAULT);
        assert_eq!(close_experiment::DEADLINE, LONG);
        assert_eq!(flush::DEADLINE, LONG);
        assert_eq!(lanes(), vec!["store"]);
    }

    #[test]
    fn a_batch_splits_into_values_events_and_a_checkpoint() {
        use chibio_api::stream::PlainValue;
        let entries: Vec<Entry> =
            (0..40).map(|i| Entry::set(format!("var/s.v{i}"), PlainValue::String("x".repeat(200))).stamped(i)).collect();
        let events = vec![EventRecord::immediate("s", "e", serde_json::json!({}))];
        let msgs = batch_messages(entries, events, Some(CheckpointArgs { stamp: 7, dropped: 3 }));
        assert!(msgs.len() >= 4);
        // An entry too large for a message is dropped, the rest stay.
        let big = Entry::set("var/s.big", PlainValue::String("x".repeat(5000)));
        let small = Entry::set("var/s.small", 1i64);
        assert_eq!(batch_messages(vec![big, small], Vec::new(), None).len(), 1);
        for m in &msgs {
            assert!(m.len() <= chibio_api::limits::MAX_MESSAGE);
        }
        let last = msgs.last().unwrap();
        let Ok(wire::Message::Request(h, body)) = wire::parse(last) else { panic!() };
        assert_eq!(h.command, checkpoint::ID);
        let c: checkpoint::Request = crate::codec::decode(body).unwrap();
        assert_eq!((c.stamp, c.dropped), (7, 3));
        // The method's arguments travel exactly as `CheckpointArgs`.
        let a = CheckpointArgs { stamp: 7, dropped: 3 };
        assert_eq!(crate::codec::encode(&a).unwrap(), body);
        // And `clear`'s as its pattern and stamp.
        let m = clear_msg(&ClearPattern::script_keys(), 9);
        let Ok(wire::Message::Request(h, body)) = wire::parse(&m) else { panic!() };
        assert_eq!(h.command, clear::ID);
        let c: clear::Request = crate::codec::decode(body).unwrap();
        assert_eq!((c.pattern, c.stamp), (ClearPattern::script_keys(), 9));
    }
}
