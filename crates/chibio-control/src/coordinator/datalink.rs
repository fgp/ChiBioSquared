//! The reactor's link to the datastore: [`DatastoreLink`], implemented by
//! the command-queue client ([`ReactorDatastore`]) and, for tests and
//! in-process rigs, by [`LocalDatastore`] (a `Datastore` in the same
//! process). The coordinator's `ds-send` thread
//! ([`DataSink`](super::sink::DataSink)) and its state publisher use it.

use std::sync::Arc;

use chibio_api::control::ControlResult;
use chibio_api::ids::DeviceId;
use chibio_cq::services::datastore::{ReactorDatastore, SendFailure};
use chibio_datastore::Datastore;
use chibio_store_read::{AppendBatch, CommitReport, ForcedCommit, Loaded, StatePublish};

/// What the reactor needs of the datastore (docs/rpc-methods.md,
/// "Datastore"). The one-way sends never wait; the calls block. A link's
/// connection is per thread (as the command queue's clients are): calls on
/// one thread reach the datastore in order.
pub trait DatastoreLink: Send + Sync {
    /// `append` (one-way).
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure>;
    /// `publish` (one-way).
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure>;
    /// `open`: at a join or resume.
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded>;
    /// `commit`: a forced commit.
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport>;
    /// A call on this thread's connection: once it returns, the datastore
    /// has taken in everything this thread sent before.
    fn barrier(&self) -> ControlResult<()>;
    /// The datastore's instance (a change: it restarted and lost the
    /// state; send it whole again). `None` before the first contact.
    fn instance_id(&self) -> Option<u64>;
}

impl DatastoreLink for ReactorDatastore {
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        ReactorDatastore::append(self, batch)
    }
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        ReactorDatastore::publish(self, state)
    }
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        ReactorDatastore::open(self, device, folder)
    }
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        ReactorDatastore::commit(self, commit)
    }
    fn barrier(&self) -> ControlResult<()> {
        self.client().health(None).map(|_| ()).map_err(|e| e.into_domain())
    }
    fn instance_id(&self) -> Option<u64> {
        ReactorDatastore::instance_id(self)
    }
}

/// A datastore in this process, called directly (tests, the in-process
/// rig). Everything is synchronous, so [`barrier`](DatastoreLink::barrier)
/// has nothing to wait for.
#[derive(Clone)]
pub struct LocalDatastore(pub Arc<Datastore>);

impl DatastoreLink for LocalDatastore {
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        self.0.append(batch.clone());
        Ok(())
    }
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        self.0.publish(state.clone());
        Ok(())
    }
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        self.0.open(device, folder).map_err(chibio_datastore::serve::control_error)
    }
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        self.0.commit(commit).map_err(chibio_datastore::serve::control_error)
    }
    fn barrier(&self) -> ControlResult<()> {
        Ok(())
    }
    fn instance_id(&self) -> Option<u64> {
        Some(self.0.incarnation())
    }
}
