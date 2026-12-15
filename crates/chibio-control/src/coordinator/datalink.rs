//! The reactor's link to the datalogger: [`DataloggerLink`], implemented by
//! the command-queue client ([`ReactorDatalogger`]) and, for tests and
//! in-process rigs, by [`LocalDatalogger`] (a `Datalogger` in the same
//! process). The coordinator's `ds-send` thread
//! ([`DataSink`](super::sink::DataSink)) and its state publisher use it.

use std::sync::Arc;

use chibio_api::control::ControlResult;
use chibio_api::ids::DeviceId;
use chibio_cq::services::datalogger::{ReactorDatalogger, SendFailure};
use chibio_datalogger::Datalogger;
use chibio_store_read::{AppendBatch, CommitReport, ForcedCommit, Loaded, StatePublish};

/// What the reactor needs of the datalogger (docs/rpc-methods.md,
/// "Datalogger"). The one-way sends never wait; the calls block. A link's
/// connection is per thread (as the command queue's clients are): calls on
/// one thread reach the datalogger in order.
pub trait DataloggerLink: Send + Sync {
    /// `append` (one-way).
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure>;
    /// `publish` (one-way).
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure>;
    /// `open`: at a join or resume.
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded>;
    /// `commit`: a forced commit.
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport>;
    /// A call on this thread's connection: once it returns, the datalogger
    /// has taken in everything this thread sent before.
    fn barrier(&self) -> ControlResult<()>;
    /// The datalogger's instance (a change: it restarted and lost the
    /// state; send it whole again). `None` before the first contact.
    fn instance_id(&self) -> Option<u64>;
}

impl DataloggerLink for ReactorDatalogger {
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        ReactorDatalogger::append(self, batch)
    }
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        ReactorDatalogger::publish(self, state)
    }
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        ReactorDatalogger::open(self, device, folder)
    }
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        ReactorDatalogger::commit(self, commit)
    }
    fn barrier(&self) -> ControlResult<()> {
        self.client().health(None).map(|_| ()).map_err(|e| e.into_domain())
    }
    fn instance_id(&self) -> Option<u64> {
        ReactorDatalogger::instance_id(self)
    }
}

/// A datalogger in this process, called directly (tests, the in-process
/// rig). Everything is synchronous, so [`barrier`](DataloggerLink::barrier)
/// has nothing to wait for.
#[derive(Clone)]
pub struct LocalDatalogger(pub Arc<Datalogger>);

impl DataloggerLink for LocalDatalogger {
    fn append(&self, batch: &AppendBatch) -> Result<(), SendFailure> {
        self.0.append(batch.clone());
        Ok(())
    }
    fn publish(&self, state: &StatePublish) -> Result<(), SendFailure> {
        self.0.publish(state.clone());
        Ok(())
    }
    fn open(&self, device: &DeviceId, folder: &str) -> ControlResult<Loaded> {
        self.0.open(device, folder).map_err(chibio_datalogger::serve::control_error)
    }
    fn commit(&self, commit: ForcedCommit) -> ControlResult<CommitReport> {
        self.0.commit(commit).map_err(chibio_datalogger::serve::control_error)
    }
    fn barrier(&self) -> ControlResult<()> {
        Ok(())
    }
    fn instance_id(&self) -> Option<u64> {
        Some(self.0.incarnation())
    }
}
