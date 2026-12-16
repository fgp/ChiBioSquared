//! Persisted data formats (docs/design.md, "Experiments and data"):
//! data records, the controller checkpoint, experiment metadata and the
//! current-experiment pointer.
//!
//! The checkpoint parts and the pointer are UTF-8 JSON and carry `"schema"`;
//! readers reject versions they do not know. Field order in the structs is
//! the serialised order.

use std::collections::BTreeMap;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::control::RunConfig;
use crate::ids::{DeviceId, Slot};
use crate::time::ClockTrust;
use crate::vars::{VarName, Value, is_identifier};

/// Schema version of every file defined in this module.
pub const SCHEMA_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// One entry of a reactor's data stream (docs/design.md, "Records").
///
/// ```json
/// { "seq": 18342, "kind": "sample", "values": {"cycle.od": 0.512, "hw.temp.ir": 37.02},
///   "source": "cycle", "slot": "M0", "t_wall": 1765180800123, "t_exp": 86400.12,
///   "t_tentative": false, "segment": 3 }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Strictly increasing within the stream (per experiment and device),
    /// starting at 1, never duplicated. It may have gaps: records that were
    /// produced but lost on the way to the database. Every gap starts with a
    /// [`events::RECORDS_LOST`] event whose own `seq` is the first missing one
    /// ([`RecordsLost`]). Readers must not assume contiguity.
    pub seq: u64,
    /// The kind and its payload; serialised flattened, with `"kind"` as tag.
    #[serde(flatten)]
    pub body: RecordBody,
    /// Producer: a script name, `"runtime"`, `"manual"`, `"hal"`, or, for
    /// `clock_confirmed`, the [`TimeSource`] (`"ntp"` / `"user"`).
    pub source: String,
    /// Slot the reactor was plugged into when the record was produced; `None`
    /// if it was absent. The only place the slot is persisted (docs/design.md, "Reactor identity").
    pub slot: Option<Slot>,
    /// Wall time (epoch ms) when the record was produced; tentative if
    /// `t_tentative`.
    pub t_wall: EpochMs,
    /// Elapsed experiment time in seconds (accumulated across resumes; see
    /// docs/design.md, "Experiment time and segments").
    pub t_exp: f64,
    /// `true` while the clock was unconfirmed: add the `gap_s` of the
    /// `clock_confirmed` record of the same `segment` to `t_wall` and `t_exp`.
    pub t_tentative: bool,
    /// Resume counter of this reactor run: 0 for the first start in the
    /// experiment, +1 for every later start or resume (each opens a new
    /// segment).
    pub segment: u32,
}

/// The kind-specific part of a [`Record`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordBody {
    /// Recorded values: the `record`-flagged variables (written by the
    /// recorder after each successful handler run of a script), or a script's own `record(#{..})` (keys
    /// prefixed with `<script>.`).
    Sample { values: BTreeMap<String, Value> },
    /// Something happened; see [`events`] for the names and their `data`.
    Event {
        event: String,
        #[serde(default)]
        data: serde_json::Value,
    },
    /// The clock became trusted. `segment` (of the record) is the segment the
    /// correction applies to; `source` is `"ntp"` or `"user"`.
    ClockConfirmed {
        /// Correction in seconds to add to `t_wall`/`t_exp` of every tentative
        /// record of that segment. May be negative.
        gap_s: f64,
        /// The true wall time at the last resume in the segment.
        true_resume_wall: EpochMs,
    },
    /// An earlier segment whose gap can never be computed (several reboots
    /// before the clock was confirmed). Its timestamps stay tentative;
    /// the export makes it an epoch of its own. `segment` is that segment.
    ClockUnresolved {},
}

impl Record {
    /// The record's kind name (`"sample"`, `"event"`, `"clock_confirmed"`,
    /// `"clock_unresolved"`).
    pub fn kind(&self) -> &'static str {
        match self.body {
            RecordBody::Sample { .. } => "sample",
            RecordBody::Event { .. } => "event",
            RecordBody::ClockConfirmed { .. } => "clock_confirmed",
            RecordBody::ClockUnresolved {} => "clock_unresolved",
        }
    }
}

/// Event names used in [`RecordBody::Event`] (docs/design.md, "Records", lists the
/// `data` fields of each). Producers must use these constants.
pub mod events {
    /// The reactor joined the experiment (`data`: scripts with hashes,
    /// `info`: their titles and variables).
    pub const JOINED: &str = "joined";
    /// A script was switched on (`data`: script, by: "user").
    pub const SCRIPT_ACTIVATED: &str = "script_activated";
    /// A script was switched off (`data`: script, by: "user" | "self" |
    /// "resume" (not re-activated after a restart: a resource is taken) |
    /// "experiment_end").
    pub const SCRIPT_DEACTIVATED: &str = "script_deactivated";
    /// Resumed after a restart (`data`: checkpoint_seq, data_seq, gap_s or
    /// null if unconfirmed).
    pub const RESUME: &str = "resume";
    /// A handler run failed, or a wedged script was restarted (`data`:
    /// script, handler, error). Raises an alert; the script stays active.
    pub const SCRIPT_ERROR: &str = "script_error";
    /// A restored `state` field is no longer declared and was dropped
    /// (`data`: script, field).
    pub const STATE_FIELD_DROPPED: &str = "state_field_dropped";
    /// Manual resources were given back (`data`: session, resources, by:
    /// "user" | "expired").
    pub const MANUAL_RELEASED: &str = "manual_released";
    /// A resource changed owner (`data`: resource, from, to).
    pub const OWNERSHIP_CHANGED: &str = "ownership_changed";
    /// The HAL reported the device Faulted / Absent (`data`: state, reason);
    /// scripts pause.
    pub const DEVICE_UNAVAILABLE: &str = "device_unavailable";
    /// The device is Ready again (`data`: slot, boot_epoch).
    pub const DEVICE_READY: &str = "device_ready";
    /// The device appeared in another slot (`data`: from, to).
    pub const SLOT_CHANGED: &str = "slot_changed";
    /// `boot_epoch` changed; outputs were re-applied (`data`: boot_epoch).
    pub const OUTPUTS_REAPPLIED: &str = "outputs_reapplied";
    /// The HAL's thermal interlock locked the heater (`data`: the
    /// `HeaterLock`).
    pub const HEATER_LOCKED: &str = "heater_locked";
    /// The heater lock cleared (`data`: {}).
    pub const HEATER_UNLOCKED: &str = "heater_unlocked";
    /// A variable was written through the API (`data`: name, value, old).
    pub const VARIABLE_SET: &str = "variable_set";
    /// A script `log(...)` at level warn or error (`data`: script, level,
    /// message). Info logs go to the process log only.
    pub const SCRIPT_LOG: &str = "script_log";
    /// Stands in for a record the database cannot store (a non-finite
    /// number), with the same `seq` (`data`: error).
    pub const RECORD_DROPPED: &str = "record_dropped";
    /// Records were lost before they reached the database: a gap in `seq`
    /// (`data`: [`RecordsLost`](super::RecordsLost); `source`:
    /// [`SOURCE_DATALOGGER`](super::SOURCE_DATALOGGER)). Its own `seq` is the
    /// first missing one.
    pub const RECORDS_LOST: &str = "records_lost";
}

/// `source` of the records the datalogger writes itself (the
/// [`events::RECORDS_LOST`] markers).
pub const SOURCE_DATALOGGER: &str = "datalogger";

/// Why records were lost ([`RecordsLost::reason`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordsLostReason {
    /// The datalogger restarted and lost what it had not committed yet: the
    /// first gap of a device after the datalogger's start.
    DataloggerRestart,
    /// The datalogger was not reachable (or too slow) and the reactor dropped
    /// records it could not send: a later gap while the datalogger runs.
    DataloggerUnreachable,
    /// Found by the database writer itself, without an explanation.
    Unknown,
}

/// The `data` of a [`events::RECORDS_LOST`] event: the records `from..=to`
/// (both inclusive) never reached the database. The event itself carries
/// `seq = from`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordsLost {
    pub from: u64,
    pub to: u64,
    pub reason: RecordsLostReason,
}

impl RecordsLost {
    /// The marker record of this gap. It takes its times, segment and slot
    /// from `next`, the record that revealed the gap (so experiment time
    /// stays monotonic in the stream).
    pub fn marker(&self, next: &Record) -> Record {
        Record {
            seq: self.from,
            body: RecordBody::Event {
                event: events::RECORDS_LOST.into(),
                data: serde_json::to_value(self).unwrap_or(serde_json::Value::Null),
            },
            source: SOURCE_DATALOGGER.into(),
            slot: next.slot,
            t_wall: next.t_wall,
            t_exp: next.t_exp,
            t_tentative: next.t_tentative,
            segment: next.segment,
        }
    }

    /// The gap a record marks, if it is a `records_lost` marker.
    pub fn of(r: &Record) -> Option<RecordsLost> {
        match &r.body {
            RecordBody::Event { event, data } if event == events::RECORDS_LOST => {
                serde_json::from_value(data.clone()).ok()
            }
            _ => None,
        }
    }

    /// The last `seq` a record accounts for: `to` of a marker, else its own
    /// `seq`. The next record of the stream has a higher `seq`.
    pub fn covered_by(r: &Record) -> u64 {
        RecordsLost::of(r).map_or(r.seq, |g| g.to.max(r.seq))
    }
}

/// A timer of a script, persisted so `info.dt` / `info.missed` survive restarts.
/// Times are experiment time (`t_exp`, seconds).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TimerState {
    pub handler: String,
    /// `every(period)` timers have a period; `after()` one-shots do not.
    pub period_s: Option<f64>,
    /// Experiment time of this handler's last completed run, if any.
    pub last_run_exp_s: Option<f64>,
    /// When it is next due.
    pub next_due_exp_s: f64,
    /// A queued named event (`<source>.<name>`) to deliver to `handler` at
    /// `next_due_exp_s` (docs/controlscripts.md, "Event sources"); `None` for a timer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// The handler's arguments after `info`: what the one-shot or event carries.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<serde_json::Value>,
}

/// A time since the controller's boot. Two of them with the same `id` can be
/// compared, whichever process took them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootTime {
    /// The kernel's boot ID (changes at every boot).
    pub id: String,
    pub uptime_ms: u64,
}

/// The `run` part of a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunCheckpoint {
    pub schema: u32,
    /// The active scripts, restored without running their activation check
    /// (a checkpoint exists only for a joined reactor).
    pub active: Vec<String>,
    /// Accumulated experiment time at `last_commit_wall`, seconds.
    pub elapsed_s: f64,
    /// Wall time of the commit (used for the gap and the clock sanity check).
    pub last_commit_wall: EpochMs,
    /// The time since boot at `last_commit_wall`, if known: gives the exact
    /// gap when the process restarts without a reboot.
    pub boot: Option<BootTime>,
    /// Current segment and whether its timestamps are tentative.
    pub segment: u32,
    pub segment_tentative: bool,
    /// Earlier tentative segments that can no longer be resolved.
    pub unresolved_segments: Vec<u32>,
    /// Highest data `seq` committed when the checkpoint was taken.
    pub last_flushed_seq: u64,
    /// Per script: timers.
    pub timers: BTreeMap<String, Vec<TimerState>>,
    /// Per script and handler: experiment time of its last run (also of
    /// inactive scripts, so `info.first` / `info.dt` survive a re-activation).
    pub last_runs: BTreeMap<String, BTreeMap<String, f64>>,
}

/// The committed `state` map of one script, in a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptStateFile {
    pub schema: u32,
    pub script: String,
    /// Plain data only (numbers, bools, strings, arrays and maps of those).
    pub state: serde_json::Map<String, serde_json::Value>,
}

/// The `vars` part of a checkpoint.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VarsFile {
    pub schema: u32,
    /// What a resume restores: the `persist`-flagged variables, and the
    /// scripts' outputs (those with `persist: false` only if the script was
    /// active).
    pub values: BTreeMap<VarName, Value>,
    /// What the variables that a script owns go back to when it is switched off.
    #[serde(default)]
    pub saved: BTreeMap<VarName, Value>,
    /// All others, for looking at the experiment later; never restored.
    #[serde(default)]
    pub other: BTreeMap<VarName, Value>,
}

// ---------------------------------------------------------------------------
// Experiment metadata
// ---------------------------------------------------------------------------

/// The metadata of an experiment (the `experiment` and `devices` tables of
/// `experiments/<folder>/experiment.sqlite`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentFile {
    /// The name exactly as the user typed it.
    pub name: String,
    /// The folder name (`<created>_<sanitised name>[-n]`).
    pub folder: String,
    /// Creation time (trusted: experiments are only created with a trusted
    /// or just-confirmed clock).
    pub created: EpochMs,
    /// How the creation time was trusted.
    pub created_clock: ClockTrust,
    /// The member devices (the `members` table), in the order they were
    /// added; a device stays a member until the end (no leave).
    pub devices: Vec<DeviceId>,
    /// Optional readable names. UI and CSV only; never used in paths.
    pub reactor_names: BTreeMap<DeviceId, String>,
    /// The "ending" mark (proposal 6.2): set first by `end_experiment`;
    /// from then on no reactor joins the experiment.
    pub ending: Option<EpochMs>,
    /// Set when the experiment was ended.
    pub ended: Option<EpochMs>,
    /// Free-text notes (at most 64 KiB). Empty if none.
    pub notes: String,
    /// The scripts offered first when a reactor is added to the experiment;
    /// `None` = the standard set. Only a suggestion: `join` takes any.
    pub default_config: Option<RunConfig>,
}

/// `state/current_experiment.json`: pointer to the current experiment.
/// Absent file = no current experiment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentExperimentFile {
    pub schema: u32,
    /// Folder name under `experiments/`.
    pub folder: String,
    pub set_at: EpochMs,
}

/// Reduces a user-typed experiment name to `[A-Za-z0-9._-]` for the folder
/// name: each run of other characters becomes one `-`; leading/trailing `-`
/// and `.` are trimmed; at most 64 characters; empty → `"experiment"`.
pub fn sanitise_experiment_name(name: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c);
        } else {
            pending_dash = true;
        }
    }
    let trimmed: String = out.trim_matches(['-', '.']).chars().take(64).collect();
    let trimmed = trimmed.trim_end_matches(['-', '.']).to_string();
    if trimmed.is_empty() { "experiment".to_string() } else { trimmed }
}

/// The folder name for an experiment created at `created`:
/// `2026-12-08T15-30-00_glucose-pulse`. On collision the supervisor appends
/// `-2`, `-3`, ….
pub fn experiment_folder_name(created: EpochMs, name: &str) -> String {
    format!("{}_{}", crate::time::folder_timestamp(created), sanitise_experiment_name(name))
}

/// Whether `s` is a valid script name (`[a-z][a-z0-9_]{0,31}`, not a reserved
/// namespace; see docs/controlscripts.md, "Namespaces").
pub fn is_valid_script_name(s: &str) -> bool {
    is_identifier(s) && !crate::RESERVED_NAMESPACES.contains(&s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::Slot;

    #[test]
    fn record_json_shape() {
        let r = Record {
            seq: 18342,
            body: RecordBody::Sample { values: [("cycle.od".to_string(), Value::Float(0.512))].into() },
            source: "cycle".into(),
            slot: Some(Slot::M0),
            t_wall: EpochMs(1765180800123),
            t_exp: 86400.12,
            t_tentative: false,
            segment: 3,
        };
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["kind"], "sample");
        assert_eq!(j["values"]["cycle.od"], 0.512);
        assert_eq!(j["slot"], "M0");
        assert_eq!(serde_json::from_value::<Record>(j).unwrap(), r);

        let e = Record {
            body: RecordBody::Event { event: events::SCRIPT_ERROR.into(), data: serde_json::json!({"script": "light"}) },
            ..r.clone()
        };
        let j = serde_json::to_value(&e).unwrap();
        assert_eq!(j["kind"], "event");
        assert_eq!(j["event"], "script_error");
        assert_eq!(serde_json::from_value::<Record>(j).unwrap(), e);

        let c = Record { body: RecordBody::ClockConfirmed { gap_s: -3.5, true_resume_wall: EpochMs(5) }, ..r };
        let j = serde_json::to_value(&c).unwrap();
        assert_eq!(j["kind"], "clock_confirmed");
        assert_eq!(serde_json::from_value::<Record>(j).unwrap(), c);
    }

    #[test]
    fn folder_names() {
        assert_eq!(sanitise_experiment_name("glucose pulse"), "glucose-pulse");
        assert_eq!(sanitise_experiment_name("  ../Ä ö//x  "), "x");
        assert_eq!(sanitise_experiment_name("///"), "experiment");
        assert_eq!(experiment_folder_name(EpochMs(0), "a b"), "1970-01-01T00-00-00_a-b");
    }
}
