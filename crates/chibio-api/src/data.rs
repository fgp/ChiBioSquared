//! Persisted data formats (docs/design.md, "Experiments and data"):
//! data records, timers, experiment metadata and the current-experiment
//! pointer.
//!
//! The pointer is UTF-8 JSON and carries `"schema"`; readers reject
//! versions they do not know. Field order in the structs is
//! the serialised order.

use std::collections::BTreeMap;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::control::RunConfig;
use crate::ids::{DeviceId, Slot};
use crate::time::ClockTrust;
use crate::vars::{Value, is_identifier};

/// Schema version of the current-experiment pointer
/// ([`CurrentExperimentFile::schema`]), the only file of this module that
/// carries one (the database has its own, `chibio_store_read::SCHEMA_VERSION`).
pub const SCHEMA_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// Records
// ---------------------------------------------------------------------------

/// One entry of a reactor's data stream (docs/design.md, "Records").
///
/// ```json
/// { "seq": 18342, "kind": "sample", "values": {"cycle.od": 0.512, "hw.temp.ir": 37.02},
///   "source": "cycle", "slot": "M0", "t_exp": 86400.12, "t_real": 1765180800123 }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Strictly increasing within the stream (per experiment and device),
    /// starting at 1, never duplicated; the datalogger numbers what it
    /// stores. Items the datalogger read but could not store (a failed
    /// commit, its memory bound, an unclean stop) leave a gap in `seq`: an
    /// [`events::RECORDS_LOST`] event says so. Updates a sender dropped
    /// never got a `seq`; they are counted in `datalogger/dropped_updates`.
    pub seq: u64,
    /// The kind and its payload; serialised flattened, with `"kind"` as tag.
    #[serde(flatten)]
    pub body: RecordBody,
    /// Producer: a script name, `"runtime"`, `"manual"`, `"hal"`.
    pub source: String,
    /// Slot the reactor was plugged into when the record was produced; `None`
    /// if it was absent. The only place the slot is persisted (docs/design.md, "Reactor identity").
    pub slot: Option<Slot>,
    /// Experiment time in seconds (the only time stored; docs/design.md,
    /// "Experiment time and the time base").
    pub t_exp: f64,
    /// Real time of `t_exp` (epoch ms), translated by the reader from the
    /// experiment's `time_base` table; `None` where it can't be.
    pub t_real: Option<EpochMs>,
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
}

impl Record {
    /// The record's kind name (`"sample"`, `"event"`).
    pub fn kind(&self) -> &'static str {
        match self.body {
            RecordBody::Sample { .. } => "sample",
            RecordBody::Event { .. } => "event",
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
    /// A script was added to the running reactor (`add_script`; `data`:
    /// script, path, sha256). It starts switched off.
    pub const SCRIPT_ADDED: &str = "script_added";
    /// A script was switched off (`data`: script, by: "user" | "self" |
    /// "resume" (not re-activated after a restart: a resource is taken) |
    /// "experiment_end").
    pub const SCRIPT_DEACTIVATED: &str = "script_deactivated";
    /// Resumed after a restart (`data`: checkpoint_seq, data_seq, gap_s or
    /// null if unconfirmed).
    pub const RESUME: &str = "resume";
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
    /// Stands in for a record the database cannot store (a non-finite
    /// number), with the same `seq` (`data`: error).
    pub const RECORD_DROPPED: &str = "record_dropped";
    /// Records were lost in the datalogger: events and history rows beyond
    /// its memory bound, those of a failed commit, or what a datalogger
    /// that died had not committed (`data`:
    /// [`RecordsLostData`](crate::stream::RecordsLostData); `source`:
    /// [`SOURCE_DATALOGGER`](crate::stream::SOURCE_DATALOGGER)). What a
    /// sender dropped is counted in `datalogger/dropped_updates` instead.
    pub const RECORDS_LOST: &str = "records_lost";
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

// ---------------------------------------------------------------------------
// Experiment metadata
// ---------------------------------------------------------------------------

/// The metadata of an experiment (the `experiment` and `devices` tables of
/// `experiments/<folder>/experiment.sqlite`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExperimentFile {
    /// The experiment's id (random, drawn at the creation): what the
    /// reactors running it tag their values and events with (design.md
    /// 6.10). Unlike the folder name, never repeated. 0 in the listing of
    /// a half-created experiment's temporary folder (its database is not
    /// read).
    pub id: crate::ids::ExperimentId,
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
    /// The "ending" mark (design.md 7.12): set first by `end_experiment`;
    /// from then on no reactor joins the experiment.
    pub ending: Option<EpochMs>,
    /// Set when the experiment was ended.
    pub ended: Option<EpochMs>,
    /// Free-text notes. Empty if none.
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
    fn the_stack_s_record_sources_are_no_script_names() {
        assert!(is_valid_script_name("thermostat"));
        for n in ["system", "datalogger", "hw", "manual", "runtime"] {
            assert!(!is_valid_script_name(n), "{n}");
        }
    }

    #[test]
    fn record_json_shape() {
        let r = Record {
            seq: 18342,
            body: RecordBody::Sample { values: [("cycle.od".to_string(), Value::Float(0.512))].into() },
            source: "cycle".into(),
            slot: Some(Slot::M0),
            t_exp: 86400.12,
            t_real: Some(EpochMs(1765180800123)),
        };
        let j = serde_json::to_value(&r).unwrap();
        assert_eq!(j["kind"], "sample");
        assert_eq!(j["values"]["cycle.od"], 0.512);
        assert_eq!(j["slot"], "M0");
        assert_eq!(serde_json::from_value::<Record>(j).unwrap(), r);

        let e = Record {
            body: RecordBody::Event { event: events::SCRIPT_DEACTIVATED.into(), data: serde_json::json!({"script": "light"}) },
            ..r.clone()
        };
        let j = serde_json::to_value(&e).unwrap();
        assert_eq!(j["kind"], "event");
        assert_eq!(j["event"], "script_deactivated");
        assert_eq!(serde_json::from_value::<Record>(j).unwrap(), e);
    }

    #[test]
    fn folder_names() {
        assert_eq!(sanitise_experiment_name("glucose pulse"), "glucose-pulse");
        assert_eq!(sanitise_experiment_name("  ../Ä ö//x  "), "x");
        assert_eq!(sanitise_experiment_name("///"), "experiment");
        assert_eq!(experiment_folder_name(EpochMs(0), "a b"), "1970-01-01T00-00-00_a-b");
    }
}
