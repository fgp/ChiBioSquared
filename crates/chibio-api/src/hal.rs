//! The HAL contract: types, errors and the [`Controller`], [`Reactor`] and
//! [`HalAdmin`] traits (docs/hal.md, "Interface").
//!
//! # Implementations
//! * `chibio-hal-core::HalCore<B: Backend>` — the one in-process
//!   implementation, generic over a [`crate::backend::Backend`]: the real
//!   hardware (`chibio-hal`) and the simulator (`chibio-sim`).
//! * `chibio-cq`'s `HalClient` — the blocking client over the command queue
//!   that implements the same traits for other processes
//!   (docs/proposal-rpc-redesign.md, section 4).
//!
//! # Common rules for every method
//! * **Blocking.** All methods block the calling thread until the operation is
//!   done. In-process calls have no timeout of their own; over RPC every call
//!   has a deadline (docs/design.md, "Deadlines") and fails with [`HalError::Timeout`] or
//!   [`HalError::Unavailable`].
//! * **Thread-safety.** All traits are `Send + Sync`; any number of threads
//!   may call concurrently. Operations on one reactor run in order on that
//!   reactor's executor and are atomic with respect to each other.
//!   Operations on different reactors run in parallel.
//! * **Routing.** Everything is addressed by [`DeviceId`]; the HAL routes to
//!   the device's current slot. A device that is not present fails with
//!   [`HalError::Absent`], a faulted one with [`HalError::Faulted`].
//! * **Units.** Levels/duties are fractions in `[0, 1]`; temperatures °C;
//!   durations [`Duration`] (seconds as floats in JSON).
//! * **No silent clamping.** Out-of-range arguments fail with
//!   [`HalError::InvalidArgument`]; nothing is clamped.

use std::sync::Arc;
use std::time::Duration;

use chibio_clock::EpochMs;
use serde::{Deserialize, Serialize};

use crate::ids::{Band, DeviceId, Direction, LeaseId, Output, PumpId, Resource, Slot};
use crate::safety::{HeaterLock, HeaterLockReason, SafetyConfig};
use crate::serde_util::{opt_secs, secs};

// ---------------------------------------------------------------------------
// Reactor state and info
// ---------------------------------------------------------------------------

/// The LED board version, detected by the HAL whenever it initialises a
/// reactor's chips (legacy `initialise`: flash LEDH, then LEDG, and look for a
/// response on the `nm583` band).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LedVersion {
    /// V1 board (LEDG responds; LEDH does not). Also the fallback when
    /// detection is ambiguous, as in the legacy code (logged as a warning).
    V1,
    /// V2 board (LEDH responds; LEDG does not).
    V2,
}

/// Why a reactor is `Faulted` (docs/hal.md, "Reactor state machine").
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FaultReason {
    /// The same device ID was read in two or more slots (a bad ID read). All
    /// those slots are faulted until a rescan resolves it.
    DuplicateId { slots: Vec<Slot> },
    /// `consecutive` operations failed in a row (default threshold 5).
    OperationFailures { consecutive: u32, last_error: String },
    /// The internal thermometer (MCP9808 `0x18`, the presence probe) stopped
    /// responding while the slot was otherwise reachable.
    InternalThermometer { detail: String },
    /// Chip initialisation (PWM set-up, all-off, LED detection) failed.
    InitFailed { detail: String },
    /// Selecting this reactor's channel jams the bus (SDA/SCL held low). The
    /// slot is quarantined: no traffic except back-off re-probes (after 30 s,
    /// then 1 min, then every 5 min); other slots are unaffected.
    BusJam { detail: String },
}

impl FaultReason {
    /// Cuts its texts to [`MAX_EVENT_TEXT`](crate::limits::MAX_EVENT_TEXT)
    /// (where a fault is entered).
    pub fn cut_texts(&mut self) {
        use crate::limits::{MAX_EVENT_TEXT, cut_text};
        match self {
            FaultReason::DuplicateId { .. } => {}
            FaultReason::OperationFailures { last_error: t, .. }
            | FaultReason::InternalThermometer { detail: t }
            | FaultReason::InitFailed { detail: t }
            | FaultReason::BusJam { detail: t } => {
                cut_text(t, MAX_EVENT_TEXT);
            }
        }
    }
}

impl std::fmt::Display for FaultReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FaultReason::DuplicateId { slots } => write!(f, "duplicate device id in slots {slots:?}"),
            FaultReason::OperationFailures { consecutive, last_error } => {
                write!(f, "{consecutive} consecutive failed operations (last: {last_error})")
            }
            FaultReason::InternalThermometer { detail } => write!(f, "internal thermometer: {detail}"),
            FaultReason::InitFailed { detail } => write!(f, "initialisation failed: {detail}"),
            FaultReason::BusJam { detail } => write!(f, "bus jam: {detail}"),
        }
    }
}

/// HAL-level state of a known device.
///
/// ```text
///            scan finds it, init ok
///  Absent ─────────────────────────────► Ready ◄─┐
///    ▲  ▲                                 │      │ scan: healthy again
///    │  └──── scan: slot empty ◄──────────┤      │ (re-init, boot_epoch+1)
///    │                                    ▼      │
///    └────────── scan: slot empty ──── Faulted ──┘
/// ```
/// A device the HAL has never seen is not known at all (`devices()` does not
/// list it; operations fail with `Absent`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReactorState {
    /// Present, initialised and usable.
    Ready,
    /// Known, but not found in any slot by the latest scan.
    Absent,
    /// Present but unusable. Every operation except `info` fails with
    /// [`HalError::Faulted`]. Leases were dropped and a best-effort all-off
    /// was attempted when the fault was entered.
    Faulted { reason: FaultReason },
}

/// What a scan found in one slot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "content", rename_all = "snake_case")]
pub enum SlotContent {
    /// The internal thermometer did not answer: nothing plugged in.
    Empty,
    /// A device with a readable, unique ID.
    Device { device_id: DeviceId },
    /// The internal thermometer answers but the ID cannot be read (IR
    /// thermometer missing or failing). Usable for diagnostics only: it has no
    /// [`DeviceId`], so nothing above the HAL can address it (docs/design.md, "Reactor identity").
    Unidentified { detail: String },
    /// This slot reported an ID that another slot also reported; see
    /// [`FaultReason::DuplicateId`].
    Duplicate { device_id: DeviceId },
    /// Selecting this slot jams the bus; quarantined (see
    /// [`FaultReason::BusJam`]). `device_id` is the device last seen here, if
    /// any (that device is then `Faulted (bus jam)`).
    /// `retry_in_s`: seconds until the next automatic re-probe (back-off
    /// 30, 60, 300 s; docs/hal.md, "Jammed slot"). A slot is never
    /// quarantined for good; [`HalAdmin::reprobe_slot`] / `reset_fault` probe
    /// it at once.
    Jammed { device_id: Option<DeviceId>, retry_in_s: u64 },
}

/// One slot's content, as [`HalAdmin::reprobe_slot`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotStatus {
    pub slot: Slot,
    pub content: SlotContent,
}

/// The state of a device without its details: [`ReactorState`] without the
/// fault's reason (that is in [`Reactor::info`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceState {
    Ready,
    Absent,
    Faulted,
}

impl From<&ReactorState> for DeviceState {
    fn from(s: &ReactorState) -> Self {
        match s {
            ReactorState::Ready => DeviceState::Ready,
            ReactorState::Absent => DeviceState::Absent,
            ReactorState::Faulted { .. } => DeviceState::Faulted,
        }
    }
}

/// One device in a slot, as [`Controller::devices`] and
/// [`Controller::scan`] list it (about 50 B; at most one per slot). The
/// live detail (leases, outputs, pumps, pulses, heater lock, counters, the
/// fault's reason) is in [`Reactor::info`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSummary {
    pub device_id: DeviceId,
    pub slot: Slot,
    pub state: DeviceState,
    /// Detected at the last initialisation; `None` if never initialised.
    pub led_version: Option<LedVersion>,
}

/// A lease as reported in [`ReactorInfo`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub id: LeaseId,
    /// Free-form holder name, e.g. `"<device-id>/thermostat"`.
    pub holder: String,
    pub resources: Vec<Resource>,
    /// Time left until expiry (seconds in JSON).
    #[serde(with = "secs")]
    pub expires_in: Duration,
}

/// Returned by [`Reactor::acquire`] and [`Reactor::renew`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseGrant {
    pub lease: LeaseId,
    /// The granted duration from now (seconds in JSON). Renew at a third of
    /// it.
    #[serde(with = "secs")]
    pub duration: Duration,
    /// The reactor's current `boot_epoch`. If it differs from the value the
    /// client saw before, the chips were re-initialised (all outputs are off):
    /// re-apply every desired output (docs/hal.md, "Initialisation, `boot_epoch` and power loss").
    pub boot_epoch: u64,
}

/// Current level of one output, as reported in [`ReactorInfo`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputState {
    pub output: Output,
    /// The level the client asked for (for `STIR` during spin-up: the target).
    pub level: f64,
    /// Remaining TTL, if one is set (seconds in JSON).
    #[serde(with = "opt_secs", default, skip_serializing_if = "Option::is_none")]
    pub ttl_remaining: Option<Duration>,
    /// `true` while the stirrer spin-up sequence is running.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub spinning_up: bool,
}

/// A running pump, as reported in [`ReactorInfo`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PumpRun {
    pub pump: PumpId,
    pub direction: Direction,
    /// Time left until the HAL stops it (seconds in JSON).
    #[serde(with = "secs")]
    pub remaining: Duration,
}

/// A running pulse, as reported in [`ReactorInfo`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PulseRun {
    pub output: Output,
    pub level: f64,
    /// Time left until the HAL switches it off (seconds in JSON).
    #[serde(with = "secs")]
    pub remaining: Duration,
}

/// Everything the HAL knows about one device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReactorInfo {
    pub device_id: DeviceId,
    /// Current slot; `None` while `Absent`. Informational only: never use it
    /// to address the reactor.
    pub slot: Option<Slot>,
    pub state: ReactorState,
    /// Detected at the last initialisation; `None` if never initialised.
    pub led_version: Option<LedVersion>,
    /// Incremented every time the HAL (re)initialises this reactor's chips:
    /// HAL start, not-Ready → Ready, slot change, detected power loss
    /// (docs/hal.md, "Initialisation, `boot_epoch` and power loss"). Starts at 1 for the first initialisation in a HAL process.
    /// Not persistent across HAL restarts: clients compare for *inequality*.
    pub boot_epoch: u64,
    /// Live leases.
    pub leases: Vec<LeaseInfo>,
    /// Outputs that are currently non-zero (all others are 0).
    pub outputs: Vec<OutputState>,
    /// Pumps that are currently running.
    pub pumps: Vec<PumpRun>,
    /// Pulses (`Reactor::pulse`) that are currently running.
    pub pulses: Vec<PulseRun>,
    /// The heater lock, if the thermal interlock has locked the heater.
    pub heater_lock: Option<HeaterLock>,
    /// Consecutive failed operations (reset by any success).
    pub consecutive_failures: u32,
    /// Last successful operation on this device (HAL wall clock).
    pub last_ok: Option<EpochMs>,
}

/// A level for one output.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutputLevel {
    pub output: Output,
    /// Fraction in `[0, 1]`.
    pub level: f64,
}

impl OutputLevel {
    pub fn new(output: Output, level: f64) -> Self {
        OutputLevel { output, level }
    }
}

// ---------------------------------------------------------------------------
// Timed actions and their completions (docs/hal.md, "Timed actions")
// ---------------------------------------------------------------------------

/// Chosen by the client for a timed action; echoed in its completion.
pub type ActionTag = u64;

/// What a timed action did.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TimedAction {
    Pump { pump: PumpId, direction: Direction },
    Pulse { output: Output, level: f64 },
}

/// Why a timed action ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionReason {
    /// Ran to its deadline.
    Completed,
    /// A new `run_pump` / `pulse` / `set_outputs` of the same pump / output.
    Replaced,
    /// `run_pump(.., 0, ..)`, `stop_pumps`, `set_outputs(level 0)`.
    Stopped,
    /// The lease expired or was released.
    LeaseLost,
    /// The device became `Faulted` / `Absent`, or a HAL safety action
    /// (`all_off`, emergency off, watchdog pause, re-initialisation).
    Fault,
}

/// The end of a tagged timed action, recorded after the stop was applied.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionCompletion {
    /// Per device, from 1, +1 each.
    pub seq: u64,
    pub tag: ActionTag,
    pub action: TimedAction,
    /// The duration that was asked for.
    #[serde(with = "secs")]
    pub requested: Duration,
    /// Actual on-time: from the end of the start write to the end of the
    /// stop write.
    #[serde(with = "secs")]
    pub ran: Duration,
    /// Time since it stopped, at the moment the reply was built.
    #[serde(with = "secs")]
    pub age: Duration,
    pub reason: CompletionReason,
}

/// Result of [`Reactor::wait_events`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionEvents {
    /// Random per HAL process (changes on HAL restart).
    pub instance_id: u64,
    /// In `seq` order, all with `seq > after_seq` that are still buffered.
    pub events: Vec<ActionCompletion>,
    /// `true` if some events after `after_seq` were already dropped from the
    /// buffer.
    pub truncated: bool,
}

/// Longest `max_wait` of [`Reactor::wait_events`].
pub const MAX_EVENT_WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// Sensors
// ---------------------------------------------------------------------------

/// The three thermometers of a reactor, in °C. A sensor that failed to read
/// is `None` (the call as a whole still succeeds unless *all* failed).
///
/// Decoding (legacy, with correct two's complement): MCP9808 register `0x05`,
/// 13-bit signed, 1/16 °C; MLX90614 RAM `0x07`, `raw * 0.02 - 273.15`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Temperatures {
    /// MCP9808 at `0x18` (reactor board).
    pub internal: Option<f64>,
    /// MCP9808 at `0x1b` (air / media reference).
    pub external: Option<f64>,
    /// MLX90614 at `0x5a` (the culture). After the legacy glitch filter: a raw
    /// reading above 100 °C is discarded and the previous good value is
    /// returned with `ir_glitch = true`; `None` if there is none.
    pub ir: Option<f64>,
    /// See `ir`.
    pub ir_glitch: bool,
}

/// A spectrometer measurement request (atomic HAL operation, docs/hal.md, "Atomic measurements").
///
/// Validation (else [`HalError::InvalidArgument`]):
/// * `bands`: 1–11 distinct bands. More than 6 are measured in consecutive
///   shots of up to 6, in the given order, under the same illumination.
/// * `gain`: 0–10 (AS7341 `AGAIN`: 0.5×, 1×, 2×, … 512×).
/// * `steps`: 0–255 integration steps of 2.8 ms (`ASTEP` fixed by the
///   driver); one shot takes about `(steps + 1) × 2.8 ms + 200 ms`.
/// * `illumination`: distinct outputs with [`Output::is_illumination`] (LEDs,
///   laser), levels in `[0, 1]`.
///
/// Execution on the reactor's executor: remember the current levels → set the
/// illumination (and, with `exclusive_optics`, set every *other* optical
/// output to 0) → measure → restore every changed output to its remembered
/// level, even if the measurement failed. No lease is needed; the change is
/// invisible to lease holders except as a brief interruption.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SpectrumRequest {
    pub bands: Vec<Band>,
    pub gain: u8,
    pub steps: u8,
    #[serde(default)]
    pub illumination: Vec<OutputLevel>,
    #[serde(default)]
    pub exclusive_optics: bool,
}

/// One band's raw ADC count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BandReading {
    pub band: Band,
    pub counts: u16,
}

/// Result of [`Reactor::measure_spectrum`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Spectrum {
    /// One reading per requested band, in request order.
    pub readings: Vec<BandReading>,
    pub gain: u8,
    pub steps: u8,
    /// Some ADC read 65535 (saturated).
    pub saturated: bool,
    /// The slot the measurement was taken in (for the data record).
    pub slot: Slot,
    /// `boot_epoch` at the time of the measurement.
    pub boot_epoch: u64,
}

impl Spectrum {
    /// The count for `band`, if it was measured.
    pub fn get(&self, band: Band) -> Option<u16> {
        self.readings.iter().find(|r| r.band == band).map(|r| r.counts)
    }
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

/// Which backend the HAL runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendKind {
    Real,
    Sim,
}

/// Bus condition (docs/hal.md, "Faults and recovery").
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BusState {
    Ok,
    /// Recent multiplexer failures or resets; still working.
    Degraded,
    /// Unusable for longer than `bus_fault_after` (10 s): the power of all
    /// reactors is cycled until the bus works again.
    Fault,
}

/// Bus health, reported by the backend and used for watchdog gating.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BusHealth {
    pub state: BusState,
    /// Multiplexer resets through P8_15 since start.
    pub mux_resets: u64,
    /// Transfers that failed at least once (before retries) since start.
    pub transient_errors: u64,
    /// Bursts that failed after all retries since start.
    pub failed_bursts: u64,
    /// How long the bus has been unusable, if it currently is (seconds in
    /// JSON). Not affected by changes of the clock.
    #[serde(with = "opt_secs")]
    pub unusable_for: Option<Duration>,
    pub last_error: Option<String>,
}

impl BusHealth {
    /// A healthy bus with zero counters.
    pub fn ok() -> Self {
        BusHealth {
            state: BusState::Ok,
            mux_resets: 0,
            transient_errors: 0,
            failed_bursts: 0,
            unusable_for: None,
            last_error: None,
        }
    }
}

/// Watchdog thread status (docs/hal.md, "Watchdog").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WatchdogStatus {
    /// Configured on (`false` e.g. for the sim backend).
    pub enabled: bool,
    /// Currently toggling the pin (healthy).
    pub kicking: bool,
    /// Pulses since start.
    pub kicks: u64,
    /// Why kicking stopped, if it did.
    pub stopped_reason: Option<String>,
}

/// An executor that made no progress for longer than
/// `executor_stuck_after` (docs/hal.md, "Executor").
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StuckExecutor {
    /// The operation it is stuck in (its fixed name, e.g. `"measure_spectrum"`).
    pub current_op: Option<String>,
    /// How long that operation has been running (seconds in JSON).
    #[serde(with = "secs")]
    pub busy_for: Duration,
    /// Queued operations.
    pub queue_len: u32,
}

/// One slot in [`HalHealth`]: its content and its executor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SlotHealth {
    pub slot: Slot,
    pub content: SlotContent,
    /// Set while the slot's executor is stuck: its running job made no
    /// progress (no backend call returned, other than with a bus jam or
    /// timeout) for longer than `executor_stuck_after` (5 s). The HAL is
    /// unhealthy meanwhile.
    pub stuck: Option<StuckExecutor>,
}

impl SlotHealth {
    /// An upper bound of its encoded size (MessagePack, named fields), for
    /// [`HalHealth::page`]: the fixed part generously, plus its texts.
    pub fn size_bound(&self) -> usize {
        let content = match &self.content {
            SlotContent::Empty => 0,
            SlotContent::Device { device_id } | SlotContent::Duplicate { device_id } => device_id.as_str().len(),
            SlotContent::Unidentified { detail } => detail.len(),
            SlotContent::Jammed { device_id, .. } => device_id.as_ref().map_or(0, |d| d.as_str().len()),
        };
        let stuck = self.stuck.as_ref().map_or(0, |s| s.current_op.as_ref().map_or(0, String::len));
        160 + content + stuck
    }
}

/// Result of [`Controller::health`]: the HAL's liveness and health, the
/// supervisor's only (its liveness poll and the source of the `hal/…`
/// keys it publishes). Paged by slot: the first page (`from: None`) holds
/// the HAL-wide part, then the slots from `from` on until the message is
/// full; `next` is the first slot not included. Normally one page (about
/// 0.6 KB). The static configuration is in [`Controller::hal_info`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HalHealth {
    /// Overall: all executors progressing, the bus not in `Fault` and no
    /// controlled power cycle. The watchdog toggles while healthy, and during
    /// a bus fault whenever the power is on to try again.
    pub healthy: bool,
    /// The bus, on the first page only.
    pub bus: Option<BusHealth>,
    /// The watchdog, on the first page only.
    pub watchdog: Option<WatchdogStatus>,
    /// Slots in order, from the page's first slot on.
    pub slots: Vec<SlotHealth>,
    /// The first slot not on this page: ask again with `from: next`.
    pub next: Option<Slot>,
}

impl HalHealth {
    /// What a page may hold, by the [`SlotHealth::size_bound`] estimates:
    /// [`MAX_MESSAGE`](crate::limits::MAX_MESSAGE) less the reply header
    /// and a margin.
    pub const PAGE_BUDGET: usize = crate::limits::MAX_MESSAGE - 256;

    /// The page of a `health(from)` reply: with `from: None` the HAL-wide
    /// part and the slots from the first on, else the slots from `from` on;
    /// slots until the page is full ([`PAGE_BUDGET`](Self::PAGE_BUDGET)),
    /// at least one. `slots` are ordered by slot; their texts (and `bus`'s
    /// and `watchdog`'s) are cut to
    /// [`MAX_EVENT_TEXT`](crate::limits::MAX_EVENT_TEXT) already.
    pub fn page(
        healthy: bool,
        bus: BusHealth,
        watchdog: WatchdogStatus,
        slots: Vec<SlotHealth>,
        from: Option<Slot>,
    ) -> HalHealth {
        let first = from.is_none();
        let mut used = if first {
            256 + bus.last_error.as_ref().map_or(0, String::len)
                + watchdog.stopped_reason.as_ref().map_or(0, String::len)
        } else {
            64
        };
        let mut page = Vec::new();
        let mut next = None;
        for s in slots.into_iter().filter(|s| from.is_none_or(|f| s.slot >= f)) {
            let cost = s.size_bound();
            if !page.is_empty() && used + cost > Self::PAGE_BUDGET {
                next = Some(s.slot);
                break;
            }
            used += cost;
            page.push(s);
        }
        HalHealth {
            healthy,
            bus: first.then_some(bus),
            watchdog: first.then_some(watchdog),
            slots: page,
            next,
        }
    }
}

/// Result of [`Controller::hal_info`]: the HAL's static configuration
/// (about 500 B), read once. A changed `started_at` means the HAL
/// restarted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HalInfo {
    pub backend: BackendKind,
    /// `CARGO_PKG_VERSION` of the HAL binary.
    pub version: String,
    /// When the HAL process started (its wall clock then).
    pub started_at: EpochMs,
    /// The active safety configuration.
    pub safety: SafetyConfig,
}

// ---------------------------------------------------------------------------
// HAL process configuration
// ---------------------------------------------------------------------------

/// Watchdog configuration (docs/hal.md, "Watchdog"). Defaults are the legacy timing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct WatchdogConfig {
    /// Toggle P8_11 at all. Default `true` for the real backend; the sim
    /// backend ignores the pin.
    pub enabled: bool,
    /// High time, default 0.05 s.
    #[serde(with = "secs")]
    pub high: Duration,
    /// Low time, default 0.15 s.
    #[serde(with = "secs")]
    pub low: Duration,
    /// Wait after starting to toggle before touching any reactor, default 2 s.
    #[serde(with = "secs")]
    pub boot_wait: Duration,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        use crate::safety::legacy::*;
        WatchdogConfig { enabled: true, high: WATCHDOG_HIGH, low: WATCHDOG_LOW, boot_wait: WATCHDOG_BOOT_WAIT }
    }
}

/// Configuration of the HAL process (`hal.toml`). Every field has a default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HalConfig {
    pub safety: SafetyConfig,
    pub watchdog: WatchdogConfig,
    /// Safety-thread period (lease expiry, TTLs, interlock scheduling).
    /// Default 0.25 s.
    #[serde(with = "secs")]
    pub safety_tick: Duration,
    /// Consecutive failed operations before a reactor becomes `Faulted`.
    /// Default 5.
    pub fault_after_failures: u32,
    /// An executor whose job makes no progress (no backend call returns) for
    /// longer than this makes the HAL unhealthy (watchdog stops). Default
    /// 5 s. Must exceed the longest single backend call (chip init with LED
    /// detection ≈ 2 s; a spectrum shot ≈ 1 s; a jam ≈ 1 s kernel timeout);
    /// a long job with steady progress is not stuck.
    #[serde(with = "secs")]
    pub executor_stuck_after: Duration,
    /// Bus unusable longer than this → `BusState::Fault`. Default 10 s.
    #[serde(with = "secs")]
    pub bus_fault_after: Duration,
    /// Retries per I2C burst after the first attempt. Default 3.
    pub i2c_retries: u32,
    /// Back-off before retry *n* is `i2c_backoff × 2^(n-1)`: 10, 20, 40 ms.
    #[serde(with = "secs")]
    pub i2c_backoff: Duration,
    /// Automatic rescan period of the HAL itself; `None` = only on request
    /// (the supervisor rescans every 60 s). Default `None`.
    #[serde(with = "opt_secs")]
    pub auto_scan: Option<Duration>,
}

impl Default for HalConfig {
    fn default() -> Self {
        HalConfig {
            safety: SafetyConfig::default(),
            watchdog: WatchdogConfig::default(),
            safety_tick: Duration::from_millis(250),
            fault_after_failures: 5,
            executor_stuck_after: Duration::from_secs(5),
            bus_fault_after: Duration::from_secs(10),
            i2c_retries: 3,
            i2c_backoff: Duration::from_millis(10),
            auto_scan: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Every HAL error (docs/hal.md, "Errors"). Serialised as `{"kind": "...", ...}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HalError {
    /// The device is not present in any slot (or was never seen).
    #[error("device {device_id} is absent")]
    Absent { device_id: DeviceId },
    /// The device is `Faulted`.
    #[error("device {device_id} is faulted: {reason}")]
    Faulted { device_id: DeviceId, reason: FaultReason },
    /// A requested resource is held by another live lease.
    #[error("{resource} is leased by {holder:?}")]
    LeaseConflict { resource: Resource, holder: String },
    /// The lease id is not valid (any more): it expired, was released or
    /// force-released, was dropped when the device faulted, or belongs to a
    /// previous HAL process. Re-acquire and re-apply.
    #[error("{lease} expired or unknown")]
    LeaseExpired { lease: LeaseId },
    /// The lease is valid but does not cover `resource`.
    #[error("{lease} does not cover {resource}")]
    NotLeased { lease: LeaseId, resource: Resource },
    /// An argument is outside the permitted envelope or malformed (level not
    /// in range or NaN, missing/too long TTL, duration too long, bad
    /// spectrum request, …). Nothing was changed.
    #[error("invalid argument: {message}")]
    InvalidArgument { message: String },
    /// `set_outputs(HEAT > 0)` while the thermal interlock has locked the
    /// heater (over-temperature; clears by itself once the IR temperature is
    /// below cut-off minus margin). Setting `HEAT = 0` always succeeds.
    #[error("heater locked: {reason:?}")]
    HeaterLocked { reason: HeaterLockReason },
    /// An I2C operation failed after retries (or a PWM read-back mismatched).
    /// Counts towards the device's failure counter.
    #[error("bus error: {message}")]
    Bus { message: String },
    /// The HAL (or the RPC transport to it) is not reachable or is shutting
    /// down. The operation may or may not have happened.
    #[error("HAL unavailable: {message}")]
    Unavailable { message: String },
    /// The call's deadline expired. The operation may still complete.
    #[error("timeout: {message}")]
    Timeout { message: String },
    /// A bug or unexpected internal condition.
    #[error("internal error: {message}")]
    Internal { message: String },
}

impl HalError {
    /// Shorthand for [`HalError::InvalidArgument`].
    pub fn invalid(message: impl Into<String>) -> Self {
        HalError::InvalidArgument { message: message.into() }
    }

    /// The error with its texts cut to
    /// [`MAX_EVENT_TEXT`](crate::limits::MAX_EVENT_TEXT) (a reply's error
    /// text; proposal 4.2).
    pub fn cut_texts(mut self) -> Self {
        use crate::limits::{MAX_EVENT_TEXT, cut_text};
        match &mut self {
            HalError::Faulted { reason, .. } => reason.cut_texts(),
            HalError::LeaseConflict { holder: m, .. }
            | HalError::InvalidArgument { message: m }
            | HalError::Bus { message: m }
            | HalError::Unavailable { message: m }
            | HalError::Timeout { message: m }
            | HalError::Internal { message: m } => {
                cut_text(m, MAX_EVENT_TEXT);
            }
            HalError::Absent { .. }
            | HalError::LeaseExpired { .. }
            | HalError::NotLeased { .. }
            | HalError::HeaterLocked { .. } => {}
        }
        self
    }
}

/// Result alias for HAL operations.
pub type HalResult<T> = Result<T, HalError>;

// ---------------------------------------------------------------------------
// Traits
// ---------------------------------------------------------------------------

/// Device-level entry point of the HAL (used by the supervisor and by
/// reactor processes to obtain their [`Reactor`]).
pub trait Controller: Send + Sync {
    /// The devices in a slot (`Ready` or `Faulted`; at most one per slot),
    /// ordered by slot. A duplicate id is listed in each of its slots
    /// (`Faulted`), a jammed slot with the device it had. Does not touch
    /// the bus. A device known but `Absent` isn't listed;
    /// [`Reactor::info`] still answers for it.
    fn devices(&self) -> HalResult<Vec<DeviceSummary>>;

    /// A handle for `id`, routed to whatever slot the device is in at the time
    /// of each call. Never fails: if the device is not present, the handle's
    /// operations fail with [`HalError::Absent`]. Cheap; handles may be cached.
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor>;

    /// Probes all 8 slots (in parallel on their executors), reads IDs,
    /// updates the routing table and (re)initialises reactors that became
    /// Ready or moved (bumping `boot_epoch`). Duplicate IDs fault all the
    /// slots involved. Takes up to a few seconds (LED detection per newly
    /// initialised reactor). Concurrent calls are coalesced into one scan.
    /// Returns the devices in a slot afterwards, as [`devices`](Self::devices).
    fn scan(&self) -> HalResult<Vec<DeviceSummary>>;

    /// HAL health, the page from `from` on (see [`HalHealth`]); does not
    /// touch the bus.
    fn health(&self, from: Option<Slot>) -> HalResult<HalHealth>;

    /// The HAL's static configuration; does not touch the bus.
    fn hal_info(&self) -> HalResult<HalInfo>;
}

/// One reactor, addressed by device ID (docs/hal.md, "Interface"). Obtained from
/// [`Controller::reactor`].
///
/// # Leases (docs/hal.md, "Leases and TTLs")
/// Actuator calls need a lease covering every resource they touch. When a
/// lease expires or is released, its resources go to their safe value (0 /
/// off; running pumps stop) at once. Sensor calls need no lease.
pub trait Reactor: Send + Sync {
    /// The device this handle addresses.
    fn device_id(&self) -> &DeviceId;

    /// Current info; does not touch the bus. Works for `Absent` and
    /// `Faulted` devices too (fails `Absent` only for a never-seen device).
    fn info(&self) -> HalResult<ReactorInfo>;

    /// Leases `resources` for `holder` for `duration`.
    ///
    /// * `holder`: 1–64 printable characters, e.g. `"<device-id>/thermostat"`.
    /// * `resources`: non-empty, no duplicates.
    /// * `duration`: in `[min_lease, max_lease]` (1–120 s; 30 s recommended).
    ///
    /// Errors: `LeaseConflict` if any resource is held by another live lease
    /// (no partial grant), `InvalidArgument`, `Absent`, `Faulted`.
    fn acquire(&self, holder: &str, resources: &[Resource], duration: Duration) -> HalResult<LeaseGrant>;

    /// Extends `lease` to `duration` from now (same bounds as `acquire`).
    /// Also checks the reactor for power loss (PCA9685 MODE1/prescale back at
    /// their defaults): if found, the chips are re-initialised and
    /// `boot_epoch` bumped before returning — compare
    /// [`LeaseGrant::boot_epoch`].
    ///
    /// Errors: `LeaseExpired`, `InvalidArgument`, `Absent`, `Faulted`, `Bus`.
    fn renew(&self, lease: LeaseId, duration: Duration) -> HalResult<LeaseGrant>;

    /// Ends `lease`; its resources go to their safe values. Releasing an
    /// unknown/expired lease fails with `LeaseExpired` (harmless).
    fn release(&self, lease: LeaseId) -> HalResult<()>;

    /// Sets output levels, all-or-nothing validated, then applied in order.
    ///
    /// * Every output must be covered by `lease` (`NotLeased`).
    /// * Levels in `[0, 1]`, finite; `HEAT ≤ max_heater_duty`;
    ///   `STIR ≤ max_stir` (`InvalidArgument`).
    /// * `ttl` applies to every output in this call: when it runs out the HAL
    ///   sets them to 0. A later `set_outputs` of the same output replaces its
    ///   TTL; level 0 clears it. **`HEAT > 0` and `UV > 0` require a TTL** ≤
    ///   `max_heat_ttl` / `max_uv_ttl` (`InvalidArgument`); for other outputs
    ///   it is optional and uncapped.
    /// * `HEAT > 0` while the heater is locked → `HeaterLocked` (and nothing in
    ///   the call is applied).
    /// * `STIR` going from 0 to > 0 starts the legacy spin-up
    ///   ([`crate::safety::stir_spinup`]); the call returns after the first
    ///   step is applied and the HAL steps through the rest on its own timer.
    ///   A new STIR level during spin-up replaces the final target (0 stops at
    ///   once). Changing a running stirrer's level is applied directly.
    /// * `LASER650` levels are scaled by `sf = 0.303` in the driver.
    fn set_outputs(&self, lease: LeaseId, levels: &[OutputLevel], ttl: Option<Duration>) -> HalResult<()>;

    /// Runs `pump` in `direction` for `duration` (≤ `max_pump_run`, 300 s),
    /// then stops it on the HAL's timer. Returns once the pump is started.
    /// A new call for a running pump replaces its direction and remaining
    /// time; `duration == 0` stops it. Needs a lease covering the pump.
    ///
    /// With a `tag`, the end of the run is recorded as an
    /// [`ActionCompletion`] (see [`wait_events`](Self::wait_events)). A
    /// `tag` with `duration == 0` is accepted and ignored.
    fn run_pump(
        &self,
        lease: LeaseId,
        pump: PumpId,
        direction: Direction,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()>;

    /// Sets `output` to `level` now and back to 0 after `duration`, on the
    /// HAL's precise timer (as pump stops, docs/hal.md, "Timed actions"). Returns once
    /// the output is on.
    ///
    /// * Allowed outputs: `LEDA`..`LEDI`, `UV`, `LASER650` (not `STIR`, not
    ///   `HEAT`: `InvalidArgument`).
    /// * `0 < duration ≤ max_pulse`, `level` in `(0, 1]`, finite.
    /// * Needs a lease covering the output. A pulse is **not** subject to
    ///   `max_uv_ttl` (its own deadline bounds it); losing the lease still
    ///   switches it off.
    /// * A later `set_outputs` or `pulse` of the same output replaces it (the
    ///   old one completes with `Replaced`; level 0 via `set_outputs` →
    ///   `Stopped`).
    fn pulse(
        &self,
        lease: LeaseId,
        output: Output,
        level: f64,
        duration: Duration,
        tag: Option<ActionTag>,
    ) -> HalResult<()>;

    /// Long poll for the completions of tagged timed actions: returns as soon
    /// as this device has completions with `seq > after_seq`, or after
    /// `max_wait` (≤ [`MAX_EVENT_WAIT`] = 30 s, else `InvalidArgument`) with
    /// none. Needs no lease; works for any known device (also `Absent` /
    /// `Faulted`). Over RPC, `max_wait` extends the call's deadline.
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<ActionEvents>;

    /// Stops every pump covered by `lease` at once.
    fn stop_pumps(&self, lease: LeaseId) -> HalResult<()>;

    /// Reads all three thermometers (≈ 10 ms). Fails with `Bus` only if all
    /// three failed. Successful IR reads also feed the thermal interlock.
    fn read_temperatures(&self) -> HalResult<Temperatures>;

    /// Atomic spectrometer measurement with optional illumination; see
    /// [`SpectrumRequest`]. Takes `shots × ((steps+1) × 2.8 ms + 0.2 s)`,
    /// ≤ ≈ 2 s. A failed shot is retried once with a chip reset (legacy);
    /// after that it fails with `Bus` — no fake "unity" values.
    fn measure_spectrum(&self, req: &SpectrumRequest) -> HalResult<Spectrum>;
}

/// Privileged operations for the supervisor and `chibioctl` (never for
/// reactor processes or scripts).
pub trait HalAdmin: Send + Sync {
    /// Releases the device's leases — all of them, or only those whose holder
    /// starts with `holder_prefix` — and safes their resources. Returns how
    /// many were released. Used before respawning a reactor process.
    fn force_release(&self, device: &DeviceId, holder_prefix: Option<&str>) -> HalResult<u32>;

    /// Drops all leases of the device and switches every output and pump off.
    fn all_off(&self, device: &DeviceId) -> HalResult<()>;

    /// Switches every output and pump of every present reactor off and drops
    /// all leases (used on shutdown).
    fn all_off_everywhere(&self) -> HalResult<()>;

    /// Clears a `Faulted` state by probing and re-initialising the device now
    /// (bumps `boot_epoch`). Fails if it is still unhealthy.
    fn reset_fault(&self, device: &DeviceId) -> HalResult<ReactorInfo>;

    /// Clears an over-temperature heater lock early, if the clearing
    /// condition holds right now (a fresh good IR read below cut-off minus
    /// margin). Rarely needed: the lock clears by itself as the HAL keeps
    /// reading IR. Fails with `HeaterLocked` (nothing changed) if the
    /// condition does not hold (e.g. IR still above the cut-off); succeeds
    /// without effect if there is no lock.
    fn reset_heater_lock(&self, device: &DeviceId) -> HalResult<()>;

    /// Re-probes `slot` now ("re-probe now", docs/hal.md, "Scan"): runs the
    /// scan steps for that slot even if it is quarantined (bus jam) and its
    /// back-off has not elapsed. A successful probe re-initialises the reactor
    /// there (`boot_epoch` + 1, all outputs off) unless it was already Ready
    /// in this slot. Returns the slot's new status. Fails with
    /// `InvalidArgument` for a slot the backend does not serve.
    fn reprobe_slot(&self, slot: Slot) -> HalResult<SlotStatus>;

    /// **Simulator only:** sets the true culture density (OD, 0-10) of the
    /// device's simulated vial ("inoculation"), so that tests and demos can
    /// follow the real workflow (calibrate the zero on a blank vial, then
    /// inoculate). On the real backend this always fails with
    /// `InvalidArgument` and changes nothing. Fails with `Absent` if the
    /// device is not in a slot.
    fn sim_set_od(&self, device: &DeviceId, od: f64) -> HalResult<()>;

    /// **Simulator only** (docs/FAULT-TEST-PLAN.md §4.1): installs a fault
    /// into the simulated hardware and returns its id. The spec is validated
    /// ([`crate::fault::FaultSpec::validate`]) and rejected with
    /// `InvalidArgument` if malformed, if the simulator does not support the
    /// kind or schedule, or on the real backend (which has no fault layer).
    /// A `Device` target that is not known fails with `InvalidArgument`.
    fn fault_inject(&self, spec: crate::fault::FaultSpec) -> HalResult<crate::fault::FaultId>;

    /// **Simulator only:** removes the fault `id` (`None`: all faults),
    /// undoing state faults, and returns how many were removed (an unknown id
    /// removes none). `InvalidArgument` on the real backend.
    fn fault_clear(&self, id: Option<crate::fault::FaultId>) -> HalResult<u32>;

    /// **Simulator only:** the installed faults, ordered by id.
    /// `InvalidArgument` on the real backend.
    fn fault_list(&self) -> HalResult<Vec<crate::fault::ActiveFault>>;

    /// **Simulator only:** ground truth of the device's simulated reactor
    /// (true OD and temperatures, output registers, pump drive and on-time
    /// totals), independent of what the sensors report. `Absent` if the
    /// device is not in a slot, `InvalidArgument` on the real backend.
    fn sim_snapshot(&self, device: &DeviceId) -> HalResult<crate::fault::SimSnapshot>;
}
