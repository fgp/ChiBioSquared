//! The datalogger on the command queue: the wire layer generated from
//! [`datalogger_methods!`](crate::datalogger_methods!) and the clients of its
//! three kinds of callers:
//!
//! * [`ReactorDatalogger`]: a reactor's `append` and `publish` (one-way) and
//!   its `open` and `commit` (requests at the forced points);
//! * [`SupervisorDatalogger`]: `publish_system`, `open_experiment`,
//!   `close_experiment`, `health`;
//! * [`DataloggerListen`]: a subscription (the web, `chibioctl`).
//!
//! The server side (`Ops` over the datalogger's core) is in
//! `chibio-datalogger`, which links SQLite; the clients here don't.

use std::path::{Path, PathBuf};

use chibio_api::control::ControlResult;

use crate::client::{CqError, NotDelivered};
use crate::service::{CallOptions, CqCallError, Listener};

crate::datalogger_methods!(crate::service);

/// The socket of the stack's listener in `socket_dir`.
pub fn socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("datalogger.sock")
}

/// The socket of the external listener (the RPC service, phase B) in
/// `socket_dir`.
pub fn ext_socket_path(socket_dir: &Path) -> PathBuf {
    socket_dir.join("datalogger.ext.sock")
}

fn domain<T>(r: Result<T, CqCallError<ControlError>>) -> ControlResult<T> {
    r.map_err(CqCallError::into_domain)
}

/// Why a one-way message to the datalogger was not sent. The datalogger never
/// saw it; a sender tells these apart to decide what to do with the data
/// (proposal 6: keep and retry a batch while `Busy`, merge state into the
/// next send, give up on `TooLarge`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendFailure {
    /// The connection's send buffer is full (the datalogger is slow or
    /// stalled), or the kernel had no memory for it. The connection stays.
    #[error("datalogger busy: send buffer full")]
    Busy,
    /// Larger than the largest message: split it.
    #[error("message larger than the maximum")]
    TooLarge,
    /// The datalogger is not reachable (not running, restarting), or the
    /// message didn't encode.
    #[error("datalogger unreachable: {0}")]
    Failed(String),
}

fn sent(r: Result<(), CqCallError<ControlError>>) -> Result<(), SendFailure> {
    r.map_err(|e| match e {
        CqCallError::Transport { error: CqError::NotDelivered(NotDelivered::Busy | NotDelivered::NoMemory), .. } => {
            SendFailure::Busy
        }
        CqCallError::Transport { error: CqError::NotDelivered(NotDelivered::TooLarge), .. } => SendFailure::TooLarge,
        other => SendFailure::Failed(other.to_string()),
    })
}

/// A reactor's datalogger client. Each thread that sends gets its own
/// connection (as every [`CqClient`](crate::CqClient)); the datalogger
/// considers the device connected while any connection that carried its
/// `append` or `publish` is open. Cheap to clone; clones share the
/// connections.
#[derive(Clone, Debug)]
pub struct ReactorDatalogger {
    client: Client,
}

impl ReactorDatalogger {
    /// A client of the datalogger at `path` (`datalogger.sock`). Doesn't
    /// connect yet.
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        // A one-way stream: the larger buffer of proposal 5.1, so that a
        // datalogger that stalls for a moment (a commit) doesn't refuse the
        // next batch at once.
        let mut hello = crate::ClientOptions::new(SERVICE, client_name, crate::service::BUILD_VERSION);
        hello.send_buffer = crate::sock::STREAM_BUFFER;
        ReactorDatalogger { client: Client::with_hello(path, hello) }
    }

    /// The default path of the datalogger's stack socket, given the
    /// process's socket directory (`--socket-dir`, else
    /// `$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`: [`crate::sock::socket_dir`]).
    pub fn default_path(socket_dir: Option<&Path>) -> PathBuf {
        socket_path(&crate::sock::socket_dir(socket_dir))
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides.
    pub fn with_options(&self, options: CallOptions) -> Self {
        ReactorDatalogger { client: self.client.with_options(options) }
    }

    /// `append`: records in `seq` order and the newest checkpoint. Returns
    /// at once; never waits for the datalogger.
    pub fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        // The generated method takes the batch by value; encoding borrows it.
        sent(crate::service::send_oneway(&self.client.cq, append::NAME, append::ID, &BorrowedAppend { batch }))
    }

    /// `publish`: the reactor's state (latest value wins). Returns at once.
    pub fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        sent(crate::service::send_oneway(&self.client.cq, publish::NAME, publish::ID, &BorrowedPublish { state }))
    }

    /// `open`: at a join or resume. The datalogger commits what it holds,
    /// then loads the device.
    pub fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        domain(self.client.open(device.clone(), folder.to_string(), None))
    }

    /// `commit`: a forced commit; answered after it is in the database.
    pub fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        domain(self.client.commit(commit, None))
    }

    /// The server's instance id from the last hello answer (a change means
    /// the datalogger restarted: send the whole state again).
    pub fn instance_id(&self) -> Option<u64> {
        self.client.instance_id()
    }
}

/// The wire form of `append` without copying the batch (same encoding as
/// the generated `append::Request`).
#[derive(serde::Serialize)]
struct BorrowedAppend<'a> {
    batch: &'a AppendBatch,
}

/// The wire form of `publish` without copying the state.
#[derive(serde::Serialize)]
struct BorrowedPublish<'a> {
    state: &'a StatePublish,
}

/// The wire form of `publish_system` without copying.
#[derive(serde::Serialize)]
struct BorrowedSystem<'a> {
    system: &'a SystemPublish,
}

/// The supervisor's datalogger client. Cheap to clone.
#[derive(Clone, Debug)]
pub struct SupervisorDatalogger {
    client: Client,
}

impl SupervisorDatalogger {
    /// A client of the datalogger at `path` (`datalogger.sock`).
    pub fn new(path: impl Into<PathBuf>, client_name: impl Into<String>) -> Self {
        SupervisorDatalogger { client: Client::new(path, client_name) }
    }

    /// The generated client underneath.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The same client with other deadline overrides (e.g. `LIVENESS` for
    /// `health`).
    pub fn with_options(&self, options: CallOptions) -> Self {
        SupervisorDatalogger { client: self.client.with_options(options) }
    }

    /// `publish_system`: the supervisor's health and reactor list. Returns
    /// at once.
    pub fn publish_system(&self, system: &SystemPublish) -> Result<(), SendFailure> {
        sent(crate::service::send_oneway(&self.client.cq, publish_system::NAME, publish_system::ID, &BorrowedSystem { system }))
    }

    /// `open_experiment`: the datalogger starts taking records for `folder`.
    pub fn open_experiment(&self, folder: &str) -> ControlResult<()> {
        domain(self.client.open_experiment(folder.to_string(), None))
    }

    /// `close_experiment`: commits, checkpoints the WAL and stops taking
    /// records for `folder`.
    pub fn close_experiment(&self, folder: &str) -> ControlResult<()> {
        domain(self.client.close_experiment(folder.to_string(), None))
    }

    /// `health`.
    pub fn health(&self) -> ControlResult<DataloggerHealth> {
        domain(self.client.health(None))
    }

    /// The server's instance id from the last hello answer.
    pub fn instance_id(&self) -> Option<u64> {
        self.client.instance_id()
    }
}

/// A subscription to the datalogger (proposal 6.1): `Start`, the state
/// snapshot (if asked for), the backlog, then live items, until the
/// datalogger closes it (this listener was too slow, or the datalogger
/// stopped). Then catch up and [`connect`](Self::connect) again with the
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
    /// (The datalogger's own `incarnation`, in `Start`, is what says whether
    /// it restarted.)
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
    fn borrowed_forms_encode_like_the_generated_requests() {
        let batch = AppendBatch { device: DeviceId::new("49163623021729157794").unwrap(), folder: "f".into(), records: vec![], checkpoint: None };
        let a = crate::codec::encode(&BorrowedAppend { batch: &batch }).unwrap();
        let b = crate::codec::encode(&append::Request { batch: batch.clone() }).unwrap();
        assert_eq!(a, b);
        let back: append::Request = crate::codec::decode(&a).unwrap();
        assert_eq!(back.batch, batch);
    }

    #[test]
    fn the_table_matches_the_contract() {
        use crate::Class::*;
        let rows: Vec<(u16, &str, crate::Class)> = METHODS.iter().map(|m| (m.id, m.name, m.class)).collect();
        assert_eq!(
            rows,
            vec![
                (1, "health", Inline),
                (2, "append", OneWay),
                (3, "publish", OneWay),
                (4, "publish_system", OneWay),
                (10, "open", Lane("store")),
                (11, "commit", Lane("store")),
                (12, "open_experiment", Lane("store")),
                (13, "close_experiment", Lane("store")),
                (20, "listen", Listen),
            ]
        );
        assert_eq!(open::DEADLINE, STOP);
        assert_eq!(commit::DEADLINE, STOP);
        assert_eq!(open_experiment::DEADLINE, DEFAULT);
        assert_eq!(close_experiment::DEADLINE, LONG);
        assert_eq!(lanes(), vec!["store"]);
    }
}
