//! # chibio-sim
//!
//! The simulator: a [`SimBackend`] implementing
//! [`chibio_api::backend::Backend`] / [`chibio_api::backend::SlotBackend`],
//! with physics running on a [`chibio_clock::Clock`] and fault injection.
//! The HAL core (`chibio-hal-core`) wraps it exactly like the real backend, so
//! leases, TTLs and the safety envelope are those of the real HAL; the
//! simulator itself only provides raw per-chip operations.
//!
//! # Physics ([`physics`])
//! Evaluated lazily on the clock, per reactor:
//! * logistic growth (temperature-dependent rate, optional stirring effect);
//! * dilution from pump run time (inflow adds sterile medium, outflow removes
//!   culture down to the waste tube's end at 20 ml); the vial holds 25 ml,
//!   anything above overflows, which is logged and counted (`overflow_ml`);
//! * OD to laser transmission through the **legacy calibration**
//!   (`OD = r·b + r²·a`, `r = log10(OD0 / counts)`), so a controller using
//!   the legacy formulas recovers the true OD, with seeded noise;
//! * LEDs into the spectrometer bands (V1: LEDG populated, V2: LEDH), and
//!   GFP-like fluorescence from blue/UV excitation;
//! * a first-order thermal model (ambient 25 °C, heater input, time constant
//!   of minutes) with IR, internal and external thermometers (quantised,
//!   noisy, with their own lag).
//!
//! # Fault injection (methods of [`SimBackend`])
//! * topology: [`plug`](SimBackend::plug), [`unplug`](SimBackend::unplug)
//!   (absent), [`move_reactor`](SimBackend::move_reactor),
//!   [`set_device_id`](SimBackend::set_device_id) (duplicate IDs),
//!   [`set_id_unreadable`](SimBackend::set_id_unreadable);
//! * per slot: [`fail_next`](SimBackend::fail_next) (NACK / bus / timeout,
//!   optionally for one operation kind), [`set_bus_jam`](SimBackend::set_bus_jam),
//!   [`set_slow`](SimBackend::set_slow), [`hang`](SimBackend::hang) /
//!   [`release_hangs`](SimBackend::release_hangs);
//! * bus: [`set_bus_unusable`](SimBackend::set_bus_unusable), mux resets in
//!   [`bus_health`](chibio_api::backend::Backend::bus_health);
//! * per reactor: [`power_cycle`](SimBackend::power_cycle) (chip state reset,
//!   `power_lost` true), [`set_powered`](SimBackend::set_powered),
//!   [`set_sensor_fault`](SimBackend::set_sensor_fault) (stuck / garbage /
//!   implausible / failing), [`set_spectrum_fault`](SimBackend::set_spectrum_fault),
//!   [`set_led_detection_ambiguous`](SimBackend::set_led_detection_ambiguous).
//!
//! Ground truth and bookkeeping for tests: [`SimBackend::snapshot`],
//! `output_raw`/`output_level`, `pump_drive`, `op_count`, `watchdog_stats`.
//!
//! # Time
//! With [`SimBuilder::nominal_latency`] operations take their real-hardware
//! durations on the clock, and hangs/slow operations always wait on the clock
//! (through `Clock::wait_until`, so executor threads count as *blocked* on a
//! `VirtualClock`). Everything is deterministic for a seed as long as each
//! reactor is driven by one thread (the HAL core's per-slot executor).
//!
//! ```
//! use chibio_clock::{Clock, EpochMs, VirtualClock};
//! use chibio_api::backend::{Backend, SlotBackend, TempSensor};
//! use chibio_api::ids::Slot;
//! use chibio_sim::SimBuilder;
//!
//! let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
//! let sim = SimBuilder::new(clock.clone()).seed(1).first_n(2).build();
//! let mut slot = sim.open_slot(Slot::M0).unwrap();
//! assert!(slot.probe().unwrap());
//! assert!(!sim.open_slot(Slot::M5).unwrap().probe().unwrap());
//! let t = slot.read_temperature(TempSensor::Ir).unwrap();
//! assert!((t - 25.0).abs() < 1.0);
//! ```

pub mod faults;
mod inject;
pub mod physics;
pub mod rng;
mod sim;

pub use faults::{FailKind, HangSpec, OpKind, SensorFault, SpectrumFault};
pub use physics::{PhysicsParams, PumpRole};
pub use sim::{ReactorConfig, ReactorKey, ReactorSnapshot, SimBackend, SimBuilder, SimSlot, WatchdogStats};
