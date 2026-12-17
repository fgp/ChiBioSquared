//! # chibio-api — the Phase 1 contracts of Chi.Bio OS
//!
//! Shared types and traits that every other crate builds on
//! (docs/design.md, "Crates"). This crate holds the shared types, the HAL
//! traits and the service traits, so that all other crates depend on one
//! crate. It contains **no
//! implementations** of the traits (only constructors, validation and small
//! pure helpers that pin formats).
//!
//! | Module | Contents | Spec |
//! |---|---|---|
//! | [`ids`] | `DeviceId`, `Slot`, `Output`, `Led`, `PumpId`, `Direction`, `Resource`, `Band`, `LeaseId` | docs/hal.md, "Interface"; docs/design.md, "Reactor identity" |
//! | [`hal`] | HAL DTOs, `HalError`, `HalConfig`, traits `Controller`, `Reactor`, `HalAdmin` | docs/hal.md, "Interface" |
//! | [`fault`] | simulator-only fault injection: `FaultSpec`, `Schedule`, `SimSnapshot` | docs/hal.md, "Interface"; docs/FAULT-TEST-PLAN.md |
//! | [`backend`] | `Backend` / `SlotBackend`: what real hardware and the simulator provide to `chibio-hal-core` | docs/hal.md, "The backend traits" |
//! | [`safety`] | `SafetyConfig`, legacy constants, heater lock | docs/hal.md, "Safety limits and actuator envelope" |
//! | [`vars`] | variable names, values, metadata, owners, snapshots | docs/design.md, "The variable store"; docs/controlscripts.md, "Device variables" |
//! | [`control`] | `ReactorControl`, `ControlService`, their DTOs, `ControlError` | docs/design.md, "Supervisor", "Reactor process" |
//! | [`data`] | records, checkpoint, experiment metadata | docs/design.md, "Experiments and data" |
//! | [`time`] | `ClockTrust`, `TimeStatus`, folder timestamps | docs/design.md, "Time" |
//! | [`limits`] | the message size (`MAX_MESSAGE`), text cut, buffer bounds | docs/design.md, "Limits" |
//! | [`logs`] | the stack's journal for clients: `LogQuery`, `LogEntry`, `LogPage` | docs/rpc-methods.md, "Manager", `logs` |
//! | [`watch`] | the manager's live data for clients: `WatchCursor`, `WatchFilter`, `WatchItem`, `WatchReply` | docs/proposal-rpc-redesign.md 6.6 |
//! | [`stream`] | phase B data stream: `Entry`, `Meta`, keys, batches, stored `Record`, stream items | docs/proposal-rpc-redesign.md 5.1–5.2; docs/rpc-methods.md, "Datalogger" |
//!
//! Time values come from [`chibio_clock`] (re-exported as [`clock`]).
//!
//! Changes to this crate need the user's sign-off (CLAUDE.md).

/// Implements `Serialize`/`Deserialize` through `Display`/`FromStr`.
macro_rules! string_serde {
    ($t:ty) => {
        impl serde::Serialize for $t {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.collect_str(self)
            }
        }
        impl<'de> serde::Deserialize<'de> for $t {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                s.parse::<$t>().map_err(serde::de::Error::custom)
            }
        }
    };
}

pub mod backend;
pub mod control;
pub mod data;
pub mod error;
pub mod fault;
pub mod hal;
pub mod ids;
pub mod limits;
pub mod logs;
pub mod safety;
pub mod serde_util;
pub mod stream;
pub mod time;
pub mod vars;
pub mod watch;

pub use chibio_clock as clock;
pub use chibio_clock::EpochMs;

pub use error::ParseError;
pub use ids::{Band, DeviceId, Direction, LeaseId, Led, ManualSession, Output, PumpId, Resource, Slot};

/// Namespaces defined by the runtime (the device's `hw`, the script's own
/// `state`, ...). A script may not use one of these as its name
/// (docs/controlscripts.md, "Namespaces").
pub const RESERVED_NAMESPACES: &[&str] = &[
    vars::DEVICE_NAMESPACE, "state", "persist", "info", "manual", "runtime", "hal",
    "global", "experiment",
    // The sources of the records the stack itself writes (a script of
    // that name would make a record's source ambiguous).
    "system", "datalogger",
];

/// Raw resources that scripts can `own` (their variables are
/// `hw.<resource>.*`), with the HAL resources
/// they map to (docs/controlscripts.md, "Raw variables"). `led_v` is virtual and
/// requires owning `led_b` and `led_i` as well.
pub const RAW_RESOURCES: &[(&str, &[Resource])] = {
    use ids::{Led::*, Output::*, PumpId::*, Resource::*};
    &[
        ("heater", &[Output(Heat)]),
        ("stir", &[Output(Stir)]),
        ("uv", &[Output(Uv)]),
        ("laser", &[Output(Laser650)]),
        ("led_a", &[Output(Led(A))]),
        ("led_b", &[Output(Led(B))]),
        ("led_c", &[Output(Led(C))]),
        ("led_d", &[Output(Led(D))]),
        ("led_e", &[Output(Led(E))]),
        ("led_f", &[Output(Led(F))]),
        ("led_g", &[Output(Led(G))]),
        ("led_h", &[Output(Led(H))]),
        ("led_i", &[Output(Led(I))]),
        ("led_v", &[]),
        ("pump1", &[Pump(P1)]),
        ("pump2", &[Pump(P2)]),
        ("pump3", &[Pump(P3)]),
        ("pump4", &[Pump(P4)]),
    ]
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_resources_are_reserved_and_cover_all_hal_resources() {
        for (ns, _) in RAW_RESOURCES {
            assert!(vars::is_identifier(ns));
        }
        let mut covered: Vec<Resource> = RAW_RESOURCES.iter().flat_map(|(_, r)| r.iter().copied()).collect();
        covered.sort();
        let mut all: Vec<Resource> = Resource::all().collect();
        all.sort();
        assert_eq!(covered, all);
        assert!(!data::is_valid_script_name("hw"));
        assert!(data::is_valid_script_name("heater"));
        assert!(data::is_valid_script_name("thermostat"));
    }
}
