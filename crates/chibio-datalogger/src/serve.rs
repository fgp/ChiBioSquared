//! The datalogger on the command queue: [`DataloggerService`], the generated
//! `datalogger::Ops` (`chibio_cq::services::datalogger`) over [`Datalogger`].
//!
//! * `health` runs on the dispatcher (it takes only the board's lock).
//! * `append`, `publish`, `publish_system` (one-way) run on the dispatcher,
//!   in the order they arrived on each connection.
//! * `open`, `commit`, `open_experiment`, `close_experiment` run on the
//!   `store` lane: they wait for the database.
//! * `listen` registers a [`Subscriber`] that pushes each item's cached
//!   encoding into the connection without ever blocking; a full buffer ends
//!   the subscription (the client catches up and listens again).
//!
//! **A reactor's link.** The datalogger has no session with a reactor: the
//! reactor's `append` and `publish` go one way, each on the connection of
//! the thread that sends it. A device counts as connected while at least
//! one open connection has carried its `append` or `publish`; when the last
//! one closes, it becomes stale (`set_connected(false)`, a `Connection`
//! item for the subscribers). Both the messages and the close are handled
//! on the dispatcher in the order they happened, so the close of a
//! connection is never seen before a message it carried.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use chibio_api::control::ControlError;
use chibio_api::data::{CurrentExperimentFile, SCHEMA_VERSION};
use chibio_api::ids::DeviceId;
use chibio_cq::service::{Call, Reply, Sink};
use chibio_cq::services::datalogger::{self as wire, Ops};
use chibio_cq::{ConnId, Server, ServerBuilder, StreamError, StreamSink};
use chibio_store_read::{CommitReport, DataloggerHealth, DbReader, Loaded, StreamItem};

use crate::{Datalogger, DataloggerError, Delivery, Item, Subscriber, SubscriberId};

/// What is tied to the connections.
#[derive(Default)]
struct Links {
    /// Per connection, the devices whose `append`/`publish` it carried.
    carried: HashMap<ConnId, BTreeSet<DeviceId>>,
    /// Per device, how many open connections carried it.
    open: HashMap<DeviceId, usize>,
    /// The subscription of a listening connection.
    subs: HashMap<ConnId, SubscriberId>,
}

/// The datalogger's command-queue service. See the module docs.
pub struct DataloggerService {
    ds: Arc<Datalogger>,
    links: Mutex<Links>,
}

impl DataloggerService {
    /// Serves `ds`.
    pub fn new(ds: Arc<Datalogger>) -> Arc<DataloggerService> {
        Arc::new(DataloggerService { ds, links: Mutex::new(Links::default()) })
    }

    /// The datalogger served.
    pub fn datalogger(&self) -> &Arc<Datalogger> {
        &self.ds
    }

    fn links(&self) -> MutexGuard<'_, Links> {
        self.links.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Runs `input` (an `append` or `publish` of `device`) and notes that
    /// `conn` carries `device`. Under the links' lock, so that a close on
    /// the other listener's dispatcher can't mark the device stale between
    /// the input (which marks it connected) and the note. Lock order:
    /// links, then the board.
    fn carried(&self, conn: ConnId, device: DeviceId, input: impl FnOnce()) {
        let mut l = self.links();
        input();
        if l.carried.entry(conn).or_default().insert(device.clone()) {
            *l.open.entry(device).or_insert(0) += 1;
        }
    }
}

/// The domain error of a failed datalogger request.
pub fn control_error(e: DataloggerError) -> ControlError {
    match e {
        DataloggerError::NotOpen { .. } | DataloggerError::OtherOpen { .. } => {
            ControlError::InvalidState { message: e.to_string() }
        }
        DataloggerError::BadFolder(_) => ControlError::InvalidArgument { message: e.to_string() },
        DataloggerError::Db(e) => ControlError::Io { message: e.to_string() },
    }
}

type R<T> = Reply<T, ControlError>;

impl Ops for DataloggerService {
    fn health(&self, _call: Call<wire::health::Request>, reply: R<DataloggerHealth>) {
        reply.ok(self.ds.health());
    }

    fn append(&self, call: Call<wire::append::Request>) {
        let batch = call.args.batch;
        self.carried(call.conn, batch.device.clone(), || self.ds.append(batch));
    }

    fn publish(&self, call: Call<wire::publish::Request>) {
        let state = call.args.state;
        self.carried(call.conn, state.device.clone(), || self.ds.publish(state));
    }

    fn publish_system(&self, call: Call<wire::publish_system::Request>) {
        self.ds.publish_system(call.args.system);
    }

    fn open(&self, call: Call<wire::open::Request>, reply: R<Loaded>) {
        let a = call.args;
        reply.send(self.ds.open(&a.device, &a.folder).map_err(control_error));
    }

    fn commit(&self, call: Call<wire::commit::Request>, reply: R<CommitReport>) {
        reply.send(self.ds.commit(call.args.commit).map_err(control_error));
    }

    fn open_experiment(&self, call: Call<wire::open_experiment::Request>, reply: R<()>) {
        reply.send(self.ds.open_experiment(&call.args.folder).map_err(control_error));
    }

    fn close_experiment(&self, call: Call<wire::close_experiment::Request>, reply: R<()>) {
        reply.send(self.ds.close_experiment(&call.args.folder).map_err(control_error));
    }

    fn listen(&self, call: Call<wire::listen::Request>, sink: Sink<StreamItem>) {
        let sink = sink.into_inner();
        // `None`: the opening didn't fit into the buffer; the subscriber was
        // dropped, which closed the connection.
        if let Some(id) = self.ds.listen(&call.args.request, Box::new(SinkSubscriber { sink })) {
            self.links().subs.insert(call.conn, id);
        }
    }

    fn connection_closed(&self, conn: ConnId) {
        let mut l = self.links();
        if let Some(id) = l.subs.remove(&conn) {
            self.ds.unlisten(id);
        }
        for device in l.carried.remove(&conn).unwrap_or_default() {
            let n = l.open.get_mut(&device).expect("a carried device is counted");
            *n -= 1;
            if *n == 0 {
                l.open.remove(&device);
                tracing::info!(%device, "the reactor's last connection closed: its state is stale");
                self.ds.set_connected(&device, false);
            }
        }
    }
}

/// One subscription's end in the transport. `deliver` runs under the
/// board's lock: it only sends without blocking.
struct SinkSubscriber {
    sink: StreamSink,
}

impl Subscriber for SinkSubscriber {
    fn deliver(&mut self, item: &Arc<Item>) -> Delivery {
        if self.sink.is_closed() {
            return Delivery::Closed;
        }
        // Encoded once per item; the same bytes go to every subscriber.
        let bytes = item.encoded(|i| {
            chibio_cq::encode(i).unwrap_or_else(|e| {
                tracing::error!("stream item doesn't encode: {e}");
                Vec::new()
            })
        });
        if bytes.is_empty() {
            return Delivery::Sent;
        }
        match self.sink.push(bytes) {
            Ok(()) => Delivery::Sent,
            // The connection was open a moment ago: it is the full buffer
            // that closed it (or the client left at this very moment).
            Err(StreamError::Closed) => Delivery::Full,
            // The board splits items far below the limit; only a single
            // record above 64 KiB could get here. Skipping it, rather than
            // ending the subscription, avoids a client that re-listens
            // hitting it in the backlog again and again.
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
    wire::serve(builder, DataloggerService::new(ds))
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
