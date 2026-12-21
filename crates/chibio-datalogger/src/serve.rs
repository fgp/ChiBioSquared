//! The datalogger on the command queue: [`DataloggerService`], the generated
//! `datalogger::Ops` (`chibio_cq::services::datalogger`) over [`Datalogger`].
//!
//! * `health` runs on the dispatcher.
//! * `value`, `event`, `checkpoint` (one-way) run on `cq-dispatch`, in the
//!   order they arrived on each connection. A commit checkpoint first has
//!   the dispatcher read the device's other connections to their current
//!   end (a [`Drain`] after the message); a new connection of a sender
//!   whose old one is still open, or of a restarted sender, has the old
//!   ones read to their end and closed first (a [`Drain`] at its hello).
//!   The senders are always read; a full queue drops and counts (the
//!   board).
//! * `flush` (from `cq-dispatch-ext`) is posted to `cq-dispatch`, which
//!   reads every connection to its current end and then puts the barrier
//!   in; it answers when the commit after it is done.
//! * `open_experiment`, `close_experiment` run on the `store` lane.
//! * `listen` sends the start of the stream with retries (at most
//!   [`START_LIMIT`](crate::START_LIMIT) in all), then registers a
//!   [`Subscriber`] that pushes each live item's cached encoding without
//!   ever blocking; a full buffer ends the subscription.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use chibio_api::control::ControlError;
use chibio_api::data::{CurrentExperimentFile, SCHEMA_VERSION};
use chibio_api::stream::{CheckpointArgs, DataloggerLiveness, StreamItem};
use chibio_cq::service::{Call, Reply, Sink};
use chibio_cq::services::datalogger::{self as wire, Ops};
use chibio_cq::{ConnId, Drain, Poster, Server, ServerBuilder, StreamError, StreamSink};
use chibio_store_read::DbReader;

use crate::{Datalogger, DataloggerError, Delivery, Item, Subscriber};

/// The start of a stream: retry interval and give-up time (design.md 7.7).
pub const START_RETRY: Duration = Duration::from_millis(10);
pub const START_GIVE_UP: Duration = Duration::from_secs(5);

/// The datalogger's command-queue service. See the module docs.
pub struct DataloggerService {
    ds: Arc<Datalogger>,
    /// The subscription of a listening connection.
    subs: Mutex<HashMap<ConnId, u64>>,
    /// The drain a one-way message asked for.
    drain: Mutex<Option<Drain>>,
    poster: OnceLock<Poster>,
}

impl DataloggerService {
    /// Serves `ds`.
    pub fn new(ds: Arc<Datalogger>) -> Arc<DataloggerService> {
        Arc::new(DataloggerService { ds, subs: Mutex::new(HashMap::new()), drain: Mutex::new(None), poster: OnceLock::new() })
    }

    /// The datalogger served.
    pub fn datalogger(&self) -> &Arc<Datalogger> {
        &self.ds
    }

    fn subs(&self) -> MutexGuard<'_, HashMap<ConnId, u64>> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The domain error of a failed datalogger request.
pub fn control_error(e: DataloggerError) -> ControlError {
    match e {
        DataloggerError::OtherOpen { .. } | DataloggerError::Ended(_) => ControlError::InvalidState { message: e.to_string() },
        DataloggerError::BadFolder(_) => ControlError::InvalidArgument { message: e.to_string() },
        DataloggerError::Commit(_) => ControlError::Unavailable { message: e.to_string() },
        DataloggerError::Db(e) => ControlError::Io { message: e.to_string() },
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for DataloggerService {
    fn health(&self, _call: Call<wire::health::Request>, reply: R<DataloggerLiveness>) {
        reply.ok(self.ds.health());
    }

    fn event(&self, call: Call<wire::event::Request>) {
        self.ds.event(call.conn, call.args.batch);
    }

    fn value(&self, call: Call<wire::value::Request>) {
        self.ds.value(call.conn, call.args.batch);
    }

    fn checkpoint(&self, call: Call<wire::checkpoint::Request>) {
        let conn = call.conn;
        let args = CheckpointArgs { commit: call.args.commit, sync: call.args.sync, stamp: call.args.stamp, dropped: call.args.dropped };
        let others = self.ds.checkpoint(conn, args);
        if !others.is_empty() {
            let ds = self.ds.clone();
            *self.drain.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(Drain { conns: others, close: false, then: Some(Box::new(move || ds.finish_checkpoint(conn))) });
        }
    }

    fn after_oneway(&self) -> Option<Drain> {
        self.drain.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn connection_opened(&self, conn: ConnId, client: &str, instance_id: u64) -> Option<Drain> {
        let (old, start_over) = self.ds.hello(conn, client, instance_id);
        tracing::debug!(conn, client, instance_id, ?old, start_over, "data stream: hello");
        if old.is_empty() {
            if start_over {
                self.ds.start_over(conn);
            }
            return None;
        }
        let ds = self.ds.clone();
        let then: Option<Box<dyn FnOnce() + Send>> = start_over.then(|| Box::new(move || ds.start_over(conn)) as Box<dyn FnOnce() + Send>);
        Some(Drain { conns: old, close: true, then })
    }

    fn open_experiment(&self, call: Call<wire::open_experiment::Request>, reply: R<()>) {
        reply.send(self.ds.open_experiment(&call.args.folder).map_err(control_error));
    }

    fn close_experiment(&self, call: Call<wire::close_experiment::Request>, reply: R<()>) {
        reply.send(self.ds.close_experiment(&call.args.folder).map_err(control_error));
    }

    fn flush(&self, _call: Call<wire::flush::Request>, reply: R<()>) {
        let ds = self.ds.clone();
        let done: Box<dyn FnOnce() + Send> =
            Box::new(move || ds.flush(Box::new(move |r| reply.send(r.map_err(control_error)))));
        match self.poster.get() {
            Some(p) => p.drain_all(done),
            // Not served (in-process): nothing to read.
            None => done(),
        }
    }

    fn listen(&self, call: Call<wire::listen::Request>, sink: Sink<StreamItem>) {
        let sink = sink.into_inner();
        if let Some(id) = self.ds.listen(&call.args.request, Box::new(SinkSubscriber { sink })) {
            self.subs().insert(call.conn, id);
        }
    }

    fn connection_closed(&self, conn: ConnId) {
        tracing::debug!(conn, "data stream: closed");
        if let Some(id) = self.subs().remove(&conn) {
            self.ds.unlisten(id);
        }
        self.ds.closed(conn);
    }
}

/// One subscription's end in the transport.
struct SinkSubscriber {
    sink: StreamSink,
}

fn encoded(item: &Item) -> &[u8] {
    item.encoded(|i| {
        chibio_cq::encode(i).unwrap_or_else(|e| {
            tracing::error!("stream item doesn't encode: {e}");
            Vec::new()
        })
    })
}

impl Subscriber for SinkSubscriber {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery {
        if self.sink.is_closed() {
            return Delivery::Closed;
        }
        let bytes = encoded(item);
        if bytes.is_empty() {
            return Delivery::Sent;
        }
        match self.sink.push(bytes) {
            Ok(()) => Delivery::Sent,
            Err(StreamError::Closed) => Delivery::Full,
            Err(StreamError::TooLarge) => {
                tracing::error!(len = bytes.len(), "stream item larger than a message; not sent");
                Delivery::Sent
            }
        }
    }

    fn deliver_start(&mut self, item: &Arc<Item>, deadline: std::time::Instant) -> Delivery {
        let bytes = encoded(item);
        if bytes.is_empty() {
            return Delivery::Sent;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            self.sink.close();
            return Delivery::Full;
        }
        match self.sink.push_retrying(bytes, START_RETRY, START_GIVE_UP.min(left)) {
            Ok(()) => Delivery::Sent,
            Err(StreamError::Closed) => Delivery::Full,
            Err(StreamError::TooLarge) => {
                tracing::error!(len = bytes.len(), "stream item larger than a message; not sent");
                Delivery::Sent
            }
        }
    }
}

impl Drop for SinkSubscriber {
    /// The board dropped the subscription (too slow, or unlistened): the
    /// client sees end of file.
    fn drop(&mut self) {
        self.sink.close();
    }
}

/// A server builder with the datalogger's lane and both listeners in
/// `socket_dir` (`datalogger.sock`, `datalogger.ext.sock`).
pub fn server_builder(socket_dir: &Path) -> ServerBuilder {
    wire::server_builder()
        .listener(wire::socket_path(socket_dir))
        .ext_listener(wire::ext_socket_path(socket_dir))
}

/// Serves `ds` with `builder` (from [`server_builder`], or one of its own in
/// tests).
pub fn serve(builder: ServerBuilder, ds: Arc<Datalogger>) -> std::io::Result<Server> {
    let svc = DataloggerService::new(ds);
    let server = wire::serve(builder, svc.clone())?;
    let _ = svc.poster.set(server.poster());
    Ok(server)
}

/// The supervisor's current-experiment pointer under the data root.
pub fn current_pointer(data_root: &Path) -> PathBuf {
    data_root.join("state").join("current_experiment.json")
}

/// The experiment the current-experiment pointer names, if it exists and
/// hasn't ended. The pointer belongs to the supervisor: this only reads it
/// (no repair, no scan for another experiment).
pub fn current_experiment(ds: &Datalogger) -> Option<String> {
    let path = current_pointer(&ds.config().data_root);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!("{}: {e}", path.display());
            return None;
        }
    };
    let folder = match serde_json::from_str::<CurrentExperimentFile>(&text) {
        Ok(p) if p.schema == SCHEMA_VERSION => p.folder,
        Ok(p) => {
            tracing::warn!("{}: schema {} (expected {SCHEMA_VERSION})", path.display(), p.schema);
            return None;
        }
        Err(e) => {
            tracing::warn!("{}: {e}", path.display());
            return None;
        }
    };
    match DbReader::open(&ds.config().db_path(&folder)).and_then(|r| r.experiment()) {
        Ok(m) if m.ended.is_none() => Some(folder),
        Ok(_) => {
            tracing::info!("the current experiment {folder} has ended; none open");
            None
        }
        Err(e) => {
            tracing::warn!("current experiment {folder}: {e}; none open");
            None
        }
    }
}

/// At start: opens the experiment the pointer names, if it hasn't ended
/// (so the reactors' records are taken before the supervisor says so).
/// Returns the folder opened.
pub fn resume_current_experiment(ds: &Datalogger) -> Option<String> {
    let folder = current_experiment(ds)?;
    match ds.open_experiment(&folder) {
        Ok(()) => Some(folder),
        Err(e) => {
            tracing::error!("cannot open the current experiment {folder}: {e}");
            None
        }
    }
}
