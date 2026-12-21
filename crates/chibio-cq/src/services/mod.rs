//! The stack's services on the command queue: their method tables
//! (docs/rpc-methods.md, the contract), the wire layer generated from them
//! by [`service!`](crate::service!), and the hand-written adapters onto the
//! `chibio-api` traits (design.md 3.2).
//!
//! | Module | Table | Adapter (client) | Synchronous `Ops` |
//! |---|---|---|---|
//! | [`hal`] | [`hal_methods!`](crate::hal_methods!) | [`hal::HalClient`] (`Controller`, `HalAdmin`, `Reactor` via `device`) | [`hal::SyncHal`] |
//! | [`reactor`] | [`reactor_methods!`](crate::reactor_methods!) | [`reactor::ReactorClient`] (`ReactorControl`) | [`reactor::SyncReactor`] |
//! | [`supervisor`] | [`supervisor_methods!`](crate::supervisor_methods!) | [`supervisor::SupervisorClient`] (`ControlService`) | [`supervisor::SyncSupervisor`] |
//! | [`manager`] | [`manager_methods!`](crate::manager_methods!) | the generated [`manager::Client`] | the manager's (WP7) |
//! | `datalogger` (feature `datalogger`) | [`datalogger_methods!`](crate::datalogger_methods!) | `datalogger::DataSink` (an owner's sender), `datalogger::DataStream` (the senders), `datalogger::DataloggerClient`, `datalogger::DataloggerListen` | served by `chibio-datalogger` |
//!
//! # The tables
//!
//! Each table is a macro that takes a callback macro and invokes it with
//! the table in the grammar of [`service!`](crate::service!):
//!
//! ```
//! macro_rules! names {
//!     (service $svc:ident { $($header:tt)* }
//!      $( $(#[$m:meta])* $id:literal $name:ident ($($args:tt)*) -> $out:ty [$($attrs:tt)*]; )*) => {
//!         pub const NAMES: &[(u16, &str)] = &[$(($id, stringify!($name))),*];
//!     };
//! }
//! chibio_cq::hal_methods!(names);
//! assert_eq!(NAMES[0], (1, "devices"));
//! ```
//!
//! Extra tokens after the callback (`hal_methods!(cb, extra tokens)`) are
//! passed first, so a callback can take parameters of its own.
//!
//! Type names in the tables are resolved in [`prelude`], which the
//! table's header names (`types: [...]`) and every callback glob-imports.

#[cfg(feature = "datalogger")]
pub mod datalogger;
pub mod hal;
pub mod manager;
pub mod reactor;
pub mod supervisor;

/// Every name the tables use: argument and result types, deadline groups
/// and the predicates of the `switch(...)` kinds. Glob-imported by every
/// expansion of a table.
pub mod prelude {
    pub use std::time::Duration;

    pub use chibio_api::clock::EpochMs;
    pub use chibio_api::control::{
        ConfigCheck, ControlError, CreateExperiment, ExperimentInfo, ExperimentRef, ExperimentState, ExportRequest, ExportResult,
        JoinRequest, LibraryEntry, LifecycleState, MeasureRequest, MeasureResult, PingInfo, PresenceNotice, ReactorStatus, ResumeChunk,
        RunConfig, RunRequest, ScriptInfo, ScriptRow,
    };
    pub use chibio_api::fault::{ActiveFault, FaultId, FaultSpec, SimSnapshot};
    pub use chibio_api::hal::{
        ActionEvents, ActionTag, DeviceSummary, HalError, HalHealth, HalInfo, LeaseGrant, OutputLevel, ReactorInfo, SlotStatus, Spectrum,
        SpectrumRequest, Temperatures,
    };
    pub use chibio_api::ids::{DeviceId, Direction, LeaseId, ManualSession, Output, PumpId, Resource, Slot};
    pub use chibio_api::stream::{ClearPattern, DataloggerLiveness, EventBatch, ListenRequest, PlainValue, StreamItem, ValueBatch};
    pub use chibio_api::time::TimeStatus;
    pub use chibio_api::vars::{Value, VarName, VarSnapshot};

    pub use crate::service::deadlines::*;

    /// `switch` predicate of HAL `set_outputs`: a request whose levels are
    /// all 0 only switches off (`safety`), as today (an empty list too).
    pub fn levels_all_zero(levels: &[OutputLevel]) -> bool {
        levels.iter().all(|l| l.level == 0.0)
    }

    /// `switch` predicate of HAL `run_pump`: a zero duration stops the pump
    /// (`safety`), as today.
    pub fn duration_is_zero(duration: &Duration) -> bool {
        duration.is_zero()
    }
}

/// The HAL's method table (docs/rpc-methods.md, "HAL"; sockets `hal.sock`,
/// `hal.ext.sock`). See the [module docs](crate::services) for how to
/// expand it.
#[macro_export]
macro_rules! hal_methods {
    ($callback:path $(, $($extra:tt)*)?) => {
        $callback! {
            $($($extra)*)?
            service hal {
                name: "hal",
                error: HalError,
                types: [$crate::services::prelude],
            }
            // Controller
            /// The devices in a slot, by slot.
            1 devices() -> Vec<DeviceSummary> [Inline, read, DEFAULT];
            /// A full scan of the slots; the devices in a slot after it.
            2 scan() -> Vec<DeviceSummary> [Deferred(hal_maint), mutate, SCAN];
            /// The HAL's health.
            3 health() -> HalHealth [Inline, read, LIVENESS];
            /// What the HAL is: backend, version, start time, safety limits.
            4 hal_info() -> HalInfo [Inline, read, DEFAULT];
            // Reactor (the device as first argument)
            /// `Reactor::info`.
            10 info(device: DeviceId) -> ReactorInfo [Inline, read, DEFAULT];
            /// `Reactor::acquire`.
            11 acquire(device: DeviceId, holder: String, resources: Vec<Resource>, duration: Duration) -> LeaseGrant
                [Inline, mutate, DEFAULT];
            /// `Reactor::renew`.
            12 renew(device: DeviceId, lease: LeaseId, duration: Duration) -> LeaseGrant [Deferred(executor), mutate, DEFAULT];
            /// `Reactor::release`.
            13 release(device: DeviceId, lease: LeaseId) -> () [Deferred(executor, join counter), safety, DEFAULT];
            /// `Reactor::set_outputs`; all levels 0 is a switch-off.
            14 set_outputs(device: DeviceId, lease: LeaseId, levels: Vec<OutputLevel>, ttl: Option<Duration>) -> ()
                [Deferred(executor), switch(levels_all_zero(levels)), DEFAULT, seq(lease)];
            /// `Reactor::run_pump`; duration 0 is a stop.
            15 run_pump(device: DeviceId, lease: LeaseId, pump: PumpId, direction: Direction, duration: Duration, tag: Option<ActionTag>) -> ()
                [Deferred(executor), switch(duration_is_zero(duration)), DEFAULT, seq(lease)];
            /// `Reactor::pulse`.
            16 pulse(device: DeviceId, lease: LeaseId, output: Output, level: f64, duration: Duration, tag: Option<ActionTag>) -> ()
                [Deferred(executor), mutate, DEFAULT, seq(lease)];
            /// `Reactor::wait_events`, a long poll.
            17 wait_events(device: DeviceId, after_seq: u64, max_wait: Duration) -> ActionEvents
                [Deferred(event hub; expiry on hal_safety), read, max_wait + EVENT_WAIT_MARGIN];
            /// `Reactor::stop_pumps`.
            18 stop_pumps(device: DeviceId, lease: LeaseId) -> () [Deferred(executor), safety, DEFAULT, seq(lease)];
            /// `Reactor::read_temperatures`.
            19 read_temperatures(device: DeviceId) -> Temperatures [Deferred(executor), read, DEFAULT];
            /// `Reactor::measure_spectrum`.
            20 measure_spectrum(device: DeviceId, request: SpectrumRequest) -> Spectrum [Deferred(executor), read, DEFAULT];
            // HalAdmin
            /// `HalAdmin::force_release`.
            30 force_release(device: DeviceId, holder_prefix: Option<String>) -> u32 [Deferred(executor, join counter), safety, DEFAULT];
            /// `HalAdmin::all_off`.
            31 all_off(device: DeviceId) -> () [Deferred(executor, join counter), safety, DEFAULT];
            /// `HalAdmin::all_off_everywhere`.
            32 all_off_everywhere() -> () [Deferred(executors, join counter), safety, DEFAULT];
            /// `HalAdmin::reset_fault`.
            33 reset_fault(device: DeviceId) -> ReactorInfo [Deferred(hal_maint), mutate, SCAN];
            /// `HalAdmin::reset_heater_lock`.
            34 reset_heater_lock(device: DeviceId) -> () [Deferred(executor), mutate, DEFAULT];
            /// `HalAdmin::reprobe_slot`.
            35 reprobe_slot(slot: Slot) -> SlotStatus [Deferred(hal_maint), mutate, SCAN];
            /// `HalAdmin::sim_set_od` (simulator; sim state only).
            40 sim_set_od(device: DeviceId, od: f64) -> () [Inline, mutate, DEFAULT];
            /// `HalAdmin::fault_inject` (simulator).
            41 fault_inject(spec: FaultSpec) -> FaultId [Deferred(hal_maint), mutate, DEFAULT];
            /// `HalAdmin::fault_clear` (simulator).
            42 fault_clear(id: Option<FaultId>) -> u32 [Deferred(hal_maint), mutate, DEFAULT];
            /// `HalAdmin::fault_list` (simulator).
            43 fault_list() -> Vec<ActiveFault> [Inline, read, DEFAULT];
            /// `HalAdmin::sim_snapshot` (simulator).
            44 sim_snapshot(device: DeviceId) -> SimSnapshot [Inline, read, DEFAULT];
        }
    };
}

/// A reactor process's method table (docs/rpc-methods.md, "Reactor",
/// phase B; sockets `reactor-<id>.sock`, `reactor-<id>.ext.sock`).
/// Removed, ids free: `history`, `variable_updates`, `records`, `library`,
/// `status`, `variables`, `script_state`, `validate_config` (21),
/// `join_experiment` (25), `leave_experiment` (26).
#[macro_export]
macro_rules! reactor_methods {
    ($callback:path $(, $($extra:tt)*)?) => {
        $callback! {
            $($($extra)*)?
            service reactor {
                name: "reactor",
                error: ControlError,
                types: [$crate::services::prelude],
            }
            /// Liveness. The supervisor calls it with `LIVENESS`.
            1 ping() -> PingInfo [Inline, read, DEFAULT];
            /// The phase, experiment and generation (a snapshot under a
            /// leaf lock, never the lifecycle lock).
            4 lifecycle_state() -> LifecycleState [Inline, read, DEFAULT];
            /// Sets any key but the actuator variables and `status/` keys.
            10 set_value(key: String, value: PlainValue) -> PlainValue [Lane(api), always, DEFAULT];
            /// Manual control of a raw variable.
            11 manual_set(session: ManualSession, name: VarName, value: Value) -> Value [Lane(api), mutate, DEFAULT];
            /// Gives a raw resource back from a manual session.
            12 release_manual(session: ManualSession, resource: String) -> () [Lane(api), always, DEFAULT];
            /// Renews a manual session.
            13 manual_keepalive(session: ManualSession) -> Vec<String> [Inline, always, DEFAULT];
            /// `idle` → `loaded`: reads, checks and compiles the scripts
            /// (keeps its own deadline check while it waits for the
            /// lifecycle lock).
            20 join(request: JoinRequest) -> () [Lane(lifecycle), always, DEFAULT];
            /// Manager: adds a script to the running reactor, inactive
            /// (reads, checks and compiles it like `join`).
            31 add_script(experiment: String, generation: u64, script: ScriptRow) -> () [Lane(lifecycle), always, DEFAULT];
            /// Switches a script on.
            22 activate_script(name: String) -> () [Lane(lifecycle), always, DEFAULT];
            /// Switches a script off.
            23 deactivate_script(name: String) -> () [Lane(lifecycle), always, STOP];
            /// Switches every script off.
            24 deactivate_all() -> () [Lane(lifecycle), always, STOP];
            /// One chunk of the stored state, in `loaded`.
            27 resume(chunk: ResumeChunk) -> () [Lane(lifecycle), always, DEFAULT];
            /// `loaded` → `running`: a first start or a resume.
            28 run(request: RunRequest) -> () [Lane(lifecycle), always, STOP];
            /// Any phase → `idle`.
            29 stop(experiment: String, generation: u64) -> () [Lane(lifecycle), always, STOP];
            /// A manual measurement (up to 60 s: a lane of its own).
            30 measure(request: MeasureRequest) -> MeasureResult [Lane(measure), always, MEASURE];
        }
    };
}

/// The supervisor's method table (docs/rpc-methods.md, "Supervisor";
/// sockets `control.sock`, `control.ext.sock`). Removed, ids free:
/// `experiment_history`, `list_reactors` (1), `health` (3).
#[macro_export]
macro_rules! supervisor_methods {
    ($callback:path $(, $($extra:tt)*)?) => {
        $callback! {
            $($($extra)*)?
            service supervisor {
                name: "supervisor",
                error: ControlError,
                types: [$crate::services::prelude],
            }
            /// HAL scan now.
            2 rescan() -> Vec<DeviceSummary> [Lane(api), always, SCAN];
            /// Restarts a reactor process.
            4 restart_reactor(device: DeviceId) -> () [Lane(api), always, DEFAULT];
            /// The clock's trust.
            5 time_status() -> TimeStatus [Lane(api), read, DEFAULT];
            /// Sets and confirms the clock.
            6 confirm_time(now: EpochMs) -> TimeStatus [Lane(api), always, DEFAULT];
            /// Passes through `HalAdmin::reset_fault`.
            20 reset_fault(device: DeviceId) -> () [Lane(api), always, SCAN];
            /// Passes through `HalAdmin::reset_heater_lock`.
            21 reset_heater_lock(device: DeviceId) -> () [Lane(api), always, DEFAULT];
            /// Manager: send every running reactor's presence once more.
            40 presence_ping() -> () [OneWay, always, DEFAULT];
        }
    };
}

/// The manager's command-queue listener (docs/rpc-methods.md, "Manager";
/// socket `manager.sock`): what the supervisor sends it.
#[macro_export]
macro_rules! manager_methods {
    ($callback:path $(, $($extra:tt)*)?) => {
        $callback! {
            $($($extra)*)?
            service manager {
                name: "manager",
                error: ControlError,
                types: [$crate::services::prelude],
            }
            /// Supervisor: a reactor process started, restarted or ended
            /// (newest state per device; retried until it goes through).
            1 reactor_presence(notice: PresenceNotice) -> () [OneWay, always, DEFAULT];
            /// Supervisor: liveness (long timeout: the manager isn't real time).
            2 ping() -> PingInfo [Inline, read, LIVENESS];
        }
    };
}

/// The datalogger's method table (docs/rpc-methods.md, "Datalogger"; sockets
/// `datalogger.sock`, `datalogger.ext.sock`). One lane, `store`; the
/// committer and the shutdown writer are the datalogger's own threads. The
/// one-way rows' kind and deadline are unused (the grammar needs them).
/// Removed, ids free: `publish_system` (4), `open` (10), `commit` (11).
#[macro_export]
macro_rules! datalogger_methods {
    ($callback:path $(, $($extra:tt)*)?) => {
        $callback! {
            $($($extra)*)?
            service datalogger {
                name: "datalogger",
                error: ControlError,
                types: [$crate::services::prelude],
            }
            /// Liveness only (the supervisor, with a long timeout); the
            /// health data are `datalogger/…` keys in its stream.
            1 health() -> DataloggerLiveness [Inline, read, DEFAULT];
            /// Event records of the connection's sender, without number,
            /// device or times.
            2 event(batch: EventBatch) -> () [OneWay, always, DEFAULT];
            /// Changed keyed entries of the connection's sender, each with
            /// its source stamp; per key the last received wins.
            3 value(batch: ValueBatch) -> () [OneWay, always, DEFAULT];
            /// A checkpoint of the connection it is sent on, with its
            /// source stamp and the updates the sender dropped since its
            /// last checkpoint (docs/datasink.md 5.4, 5.5).
            5 checkpoint(stamp: u64, dropped: u64) -> () [OneWay, always, DEFAULT];
            /// Removes the keys of the sender's device that match
            /// `pattern` and whose last update is stamped at or before
            /// `stamp` from the live view (never from the stored state),
            /// at the connection's next checkpoint, before its values
            /// (docs/datasink.md, review G2).
            6 clear(pattern: ClearPattern, stamp: u64) -> () [OneWay, always, DEFAULT];
            /// Manager: starts taking data for an experiment (idempotent).
            12 open_experiment(folder: String) -> () [Lane(store), always, DEFAULT];
            /// Manager: commits, runs a `TRUNCATE` WAL checkpoint and closes.
            13 close_experiment(folder: String) -> () [Lane(store), always, LONG];
            /// Manager: a barrier; answers once everything received before
            /// it is committed, with `sync` also forced to flash
            /// (`synchronous=FULL`, docs/datasink.md 5.3).
            14 flush(sync: bool) -> () [Deferred(cq-dispatch, committer), always, LONG];
            /// Manager: from now on store what `device` sends (its keys,
            /// events and history rows) in the open experiment; kept in the
            /// experiment's database (docs/datasink.md 5.2).
            15 record(device: DeviceId) -> () [Lane(store), always, DEFAULT];
            /// Manager: stop storing what `device` sends (it is still
            /// relayed to the live view).
            16 stop_recording(device: DeviceId) -> () [Lane(store), always, DEFAULT];
            /// Manager: a subscription (`Reset`, `Start`, the state, the
            /// backlog, then live items).
            20 listen(request: ListenRequest) -> StreamItem [Listen, read, DEFAULT];
        }
    };
}
