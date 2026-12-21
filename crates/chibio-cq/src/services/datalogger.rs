//! The datalogger on the command queue: the wire layer generated from
//! [`datalogger_methods!`](crate::datalogger_methods!), the data-stream
//! sender and the clients of its other callers:
//!
//! * [`DataSink`]: one owner's side of the data stream (docs/datasink.md
//!   4): non-blocking, timer-driven, one connection per owner;
//! * [`DataloggerClient`]: `health`, `open_experiment`, `close_experiment`,
//!   `flush`, `record`, `stop_recording`;
//! * [`DataloggerListen`]: a subscription.
//!
//! The server side (`Ops` over the datalogger's core) is in
//! `chibio-datalogger`, which links SQLite; the clients here don't.

use std::path::{Path, PathBuf};

use chibio_api::control::ControlResult;
use chibio_api::ids::DeviceId;
use serde::Serialize;

use crate::client::request_header;
use crate::service::{CallOptions, CqCallError, Listener};
use crate::wire::{self, MsgKind};

crate::datalogger_methods!(crate::service);

mod sink;
pub use sink::{
    BACKOFF_FIRST, BACKOFF_MAX, DataSink, DataSinkOptions, HangupWatch, OnConnectFd, RETRY_INTERVAL, Reconnects, Schedule, SinkStats,
    Waker, poll_wait,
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

fn encode_msg<T: Serialize>(command: u16, body: &T) -> Vec<u8> {
    let body = crate::codec::encode(body).expect("data-stream messages encode");
    wire::encode_request(&request_header(MsgKind::OneWay, command, 0, 0), &body)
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
    fn clear_and_checkpoint_travel_as_their_arguments() {
        use chibio_api::stream::CheckpointArgs;
        let m = encode_msg(checkpoint::ID, &checkpoint::Request { stamp: 7, dropped: 3 });
        let Ok(wire::Message::Request(h, body)) = wire::parse(&m) else { panic!() };
        assert_eq!(h.command, checkpoint::ID);
        // The method's arguments travel exactly as `CheckpointArgs`.
        assert_eq!(crate::codec::encode(&CheckpointArgs { stamp: 7, dropped: 3 }).unwrap(), body);
        let m = clear_msg(&ClearPattern::script_keys(), 9);
        let Ok(wire::Message::Request(h, body)) = wire::parse(&m) else { panic!() };
        assert_eq!(h.command, clear::ID);
        let c: clear::Request = crate::codec::decode(body).unwrap();
        assert_eq!((c.pattern, c.stamp), (ClearPattern::script_keys(), 9));
    }
}
