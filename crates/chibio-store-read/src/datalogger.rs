//! The datalogger's protocol types (docs/rpc-methods.md, "Datalogger";
//! docs/proposal-rpc-redesign.md, section 6). They live here, beside
//! [`RunConfig`], [`CheckpointData`] and [`SegmentInfo`] which they use, so
//! that the reactor, the supervisor, the web and `chibioctl` share them
//! without linking the datalogger.
//!
//! `seq` per device is strictly increasing and may have gaps; every gap
//! starts with a `records_lost` marker ([`chibio_api::data::RecordsLost`]).

use std::collections::BTreeMap;

use chibio_api::control::{ReactorEntry, ReactorStatus, SystemHealth};
use chibio_api::data::Record;
use chibio_api::ids::DeviceId;
use chibio_api::vars::VarEntry;
use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::{CheckpointData, RunConfig, SegmentInfo};

/// A script's committed `state` map.
pub type ScriptStateMap = serde_json::Map<String, serde_json::Value>;

/// A checkpoint as loaded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoadedCheckpoint {
    pub written_at: EpochMs,
    /// Every record with `seq ≤ last_record_seq` (or its gap marker) was
    /// committed with it or before.
    pub last_record_seq: u64,
    pub data: CheckpointData,
}

/// Everything a reactor needs to resume (the answer of `open`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Loaded {
    /// `None`: the device never started in this experiment.
    pub joined_at: Option<EpochMs>,
    pub run_config: Option<RunConfig>,
    /// `None`: no checkpoint (the device has not joined; a run cannot be
    /// resumed without one).
    pub checkpoint: Option<LoadedCheckpoint>,
    /// The highest `seq` accounted for (0 = none): the next record gets a
    /// higher one. From the database, the highest committed one (a
    /// `records_lost` marker accounts for its whole gap); from the datalogger,
    /// the highest it has seen for the device, committed or not.
    pub last_seq: u64,
    pub segments: Vec<SegmentInfo>,
}

/// Result of a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitReport {
    /// The highest `seq` the database accounts for after the commit.
    pub last_seq: u64,
    /// `Some(last_record_seq)` of the checkpoint if this commit wrote one
    /// (there is one row per device, overwritten: no sequence of its own).
    pub checkpoint_seq: Option<u64>,
}

/// `append`: new records of one device, sent without acknowledgement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppendBatch {
    pub device: DeviceId,
    /// The experiment the records belong to; a batch for another experiment
    /// than the open one is dropped.
    pub folder: String,
    /// In `seq` order.
    pub records: Vec<Record>,
    /// The newest checkpoint, if one is due. Its `run.last_flushed_seq` is
    /// the last record the reactor produced before it.
    pub checkpoint: Option<CheckpointData>,
}

/// `publish`: a reactor's current state, latest value wins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StatePublish {
    pub device: DeviceId,
    /// The store version of the reactor.
    pub version: u64,
    /// The whole state (after a (re)connect): replaces what was held.
    /// Otherwise only what changed.
    pub full: bool,
    /// Changed variables (all if `full`).
    pub variables: Vec<VarEntry>,
    pub status: Option<ReactorStatus>,
    /// Scripts whose committed `state` changed (all if `full`).
    pub script_states: Vec<(String, ScriptStateMap)>,
}

/// `publish_system`: the supervisor's health and its reactor list
/// (decision Q3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SystemPublish {
    pub health: SystemHealth,
    pub reactors: Vec<ReactorEntry>,
}

/// `commit`: the forced points (join, resume, leave, clean shutdown). The
/// answer comes after the commit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ForcedCommit {
    pub device: DeviceId,
    pub folder: String,
    /// Records not sent yet, in `seq` order.
    pub records: Vec<Record>,
    pub checkpoint: Option<CheckpointData>,
    /// Only at the join; with it, a failed commit leaves nothing behind.
    pub run_config: Option<RunConfig>,
    /// Wall time of the commit (`written_at` of the checkpoint, `joined_at`).
    pub now: EpochMs,
}

/// `listen`: the one command of a subscription.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ListenRequest {
    /// `None`: every device.
    pub devices: Option<Vec<DeviceId>>,
    /// Per device, the last `seq` the client has; the backlog starts above
    /// it (0 or absent: everything the datalogger holds).
    pub after: BTreeMap<DeviceId, u64>,
    /// Send the state snapshot after `Start`.
    pub state: bool,
}

/// One device in [`StreamItem::Start`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceStart {
    pub device: DeviceId,
    /// The lowest `seq` the datalogger holds (`last_seq + 1` if none).
    pub first_seq_held: u64,
    /// The highest `seq` it has seen, committed or not.
    pub last_seq: u64,
    /// Everything up to it is in the database.
    pub committed_seq: u64,
    /// The reactor's link is up (else its state is stale).
    pub connected: bool,
    /// The datalogger holds everything above the client's `after`. If not,
    /// read the database up to `committed_seq` first.
    pub covered: bool,
}

/// What a subscription receives, in order: `Start`, the state snapshot (if
/// asked for), the backlog, then live items. (The large variants are boxed;
/// the encoding is the same.)
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum StreamItem {
    /// First and once. A different `incarnation` than before means the
    /// datalogger restarted: reload from the database.
    Start { incarnation: u64, devices: Vec<DeviceStart> },
    /// A state delta (or the whole state, `full`) and its version.
    State(Box<StatePublish>),
    /// The supervisor's health and reactor list.
    System(Box<SystemPublish>),
    /// Records of one device in `seq` order.
    Records { device: DeviceId, records: Vec<Record> },
    /// Everything up to `committed_seq` is in the database.
    Committed { device: DeviceId, committed_seq: u64 },
    /// The reactor's link dropped (`false`: its state is stale) or came back.
    Connection { device: DeviceId, connected: bool },
    /// The device is no longer in the supervisor's list.
    Gone { device: DeviceId },
}

/// One device in [`DataloggerHealth`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceHealth {
    pub device: DeviceId,
    pub connected: bool,
    /// The highest `seq` seen.
    pub last_seq: u64,
    pub committed_seq: u64,
    /// Records held that are not committed yet.
    pub uncommitted: usize,
}

/// `health`: what the supervisor's health includes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DataloggerHealth {
    pub incarnation: u64,
    /// The open experiment's folder.
    pub experiment: Option<String>,
    /// Wall time of the last successful commit.
    pub last_commit: Option<EpochMs>,
    /// Current problems (a commit that keeps failing, ...). Empty when all
    /// is well.
    pub alerts: Vec<String>,
    pub devices: Vec<DeviceHealth>,
    pub subscribers: usize,
}
