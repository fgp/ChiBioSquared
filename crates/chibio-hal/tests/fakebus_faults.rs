//! Host fault tests (docs/FAULT-TEST-PLAN.md §3.1 B5, §3.4 A1/A2/A4, §4.2): faults only
//! `FakeBus` can produce — a wrong channel answering (`Misroute`) and writes
//! that take effect although the call fails (`AppliedButFail`, "fail after N
//! of 4 register writes") — against the real backend's bus layer, and (second
//! half) under `HalCore<RealBackend>`, where the safety-relevant outcome is
//! asserted: the off is eventually applied, or the slot is quarantined / the
//! watchdog stops.
//!
//! Host-only; test-support code only (nothing here exists in the production
//! path).

#![cfg(target_os = "linux")]

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::backend::{Backend, BackendError, PumpDrive, SlotBackend, TempSensor};
use chibio_api::hal::{Controller, FaultReason, HalConfig, OutputLevel, ReactorState};
use chibio_api::ids::{DeviceId, Output, PumpId, Resource, Slot};
use chibio_hal::fake::{nack, Event, FakeBus, FaultAction, Match, ReactorConfig};
use chibio_hal::i2c::I2cError;
use chibio_hal::RealBackend;
use chibio_hal_core::{HalCore, HalCoreOptions};
use common::*;

const HEAT_ON_L: u8 = 0x3E;
const HEAT_OFF_H: u8 = HEAT_ON_L + 3;
const M2_ID: [u16; 4] = [1, 2, 3, 4];

fn eio() -> I2cError {
    I2cError::Other("EIO".into())
}

fn two_reactors() -> (FakeBus, RealBackend) {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig { internal_c: 25.0, ..ReactorConfig::default() });
    fake.plug(Slot::M2, ReactorConfig { internal_c: 30.0, id_words: M2_ID, ..ReactorConfig::default() });
    let be = backend(&fake);
    for s in [Slot::M0, Slot::M2] {
        be.open_slot(s).unwrap().init().unwrap();
    }
    fake.clear_trace();
    fake.state().sleeps.clear();
    (fake, be)
}

fn heat(fake: &FakeBus, s: Slot) -> f64 {
    fake.with_reactor(s, |r| r.pwm.duty(HEAT_ON_L))
}

// ---------------------------------------------------------------------------
// Bus layer
// ---------------------------------------------------------------------------

#[test]
fn misrouted_read_returns_the_other_reactors_data() {
    // B5: the mux verifies, the chip that answers is another reactor's. The
    // bus layer cannot know (plausible data): only the ID check at scan time
    // detects it (core test below).
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x18).reads(), 2, FaultAction::Misroute(Some(Slot::M2)));
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 30.0);
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 30.0);
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
    assert_eq!(be.bus_health().transient_errors, 0);
}

#[test]
fn no_channel_selected_is_no_device_and_the_mux_ends_deselected() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x18), u32::MAX, FaultAction::Misroute(None));
    let e = m0.read_temperature(TempSensor::Internal).unwrap_err();
    assert!(matches!(e, BackendError::NoDevice { .. }), "{e:?}");
    assert_eq!(fake.state().mux, 0);
    let t = fake.take_trace();
    let selects = t.iter().filter(|r| r.event == Event::MuxWrite(Slot::M0.mux_mask())).count();
    assert_eq!(selects, 4, "first attempt + 3 retries");
    assert!(matches!(t.last().unwrap().event, Event::MuxWrite(0)));
    // Other chips are unaffected; no reset was needed.
    assert_eq!(m0.read_temperature(TempSensor::External).unwrap(), 22.0);
    assert_eq!(fake.state().reset_pulses, 0);
}

#[test]
fn misrouted_writes_with_true_readback_are_retried_but_leave_a_stray_value() {
    // B5: the first attempt's writes land on M2 (reads still go to M0): the
    // read-back mismatches, the retry applies the value to M0. The backend
    // cannot undo what reached M2.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    // MODE1 + ON_L, ON_H, OFF_L, OFF_H of one attempt.
    fake.inject(Match::addr(0x60).writes(), 5, FaultAction::Misroute(Some(Slot::M2)));
    m0.set_output(Output::Heat, 0.3).unwrap();
    assert!((heat(&fake, Slot::M0) - 0.3).abs() < 0.001);
    assert!((heat(&fake, Slot::M2) - 0.3).abs() < 0.001, "stray write on the other reactor");
    assert_eq!(be.bus_health().transient_errors, 1);
}

#[test]
fn misrouted_burst_passes_the_readback_unnoticed() {
    // B5, the case the read-back cannot see: writes and read-back of the same
    // attempt all go to M2.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x60), 10, FaultAction::Misroute(Some(Slot::M2)));
    m0.set_output(Output::Heat, 0.3).unwrap();
    assert_eq!(heat(&fake, Slot::M0), 0.0);
    assert!((heat(&fake, Slot::M2) - 0.3).abs() < 0.001);
}

#[test]
fn misrouted_pump_write_runs_the_other_reactors_pump_undetected() {
    // B5 and no read-back on the pump board: a known limit.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x61), 100, FaultAction::Misroute(Some(Slot::M2)));
    m0.set_pump(PumpId::P1, PumpDrive::Forward).unwrap();
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pumps.duty(0x06)), 0.0);
    assert!(fake.with_reactor(Slot::M2, |r| r.pumps.duty(0x06)) > 0.99);
}

#[test]
fn applied_but_failed_write_is_an_error_while_the_chip_holds_the_value() {
    // A2 (ack lost): every attempt fails, the chip holds the value anyway.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(
        Match::addr(0x60).reg(HEAT_OFF_H).writes(),
        u32::MAX,
        FaultAction::AppliedButFail(I2cError::Other("EIO (ack lost)".into())),
    );
    let e = m0.set_output(Output::Heat, 0.3).unwrap_err();
    assert!(matches!(e, BackendError::Bus { .. }), "{e:?}");
    assert!((heat(&fake, Slot::M0) - 0.3).abs() < 0.001, "on although the call failed");
    assert_eq!(be.bus_health().failed_bursts, 1);
    // An off that fails the same way is still applied (and still reported).
    m0.set_output(Output::Heat, 0.0).unwrap_err();
    assert_eq!(heat(&fake, Slot::M0), 0.0);
}

#[test]
fn transient_partial_write_is_completed_by_the_retry() {
    // A2: the first two register writes land, the next three fail once.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    m0.set_output(Output::Heat, 0.3).unwrap();
    fake.inject_after(Match::addr(0x60).writes(), 2, 1, FaultAction::Fail(eio()));
    m0.set_output(Output::Heat, 0.0).unwrap();
    assert_eq!(heat(&fake, Slot::M0), 0.0);
    assert_eq!(be.bus_health().transient_errors, 1);
}

#[test]
fn off_with_a_register_that_never_takes_leaves_partial_duty_and_reports_it() {
    // A2/A3: OFF_H never takes the value (OFF_L does): a partial duty
    // remains. Every off path reports the failure so the core escalates.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    m0.set_output(Output::Heat, 0.6).unwrap();
    fake.inject(Match::addr(0x60).reg(HEAT_OFF_H).writes(), u32::MAX, FaultAction::Fail(eio()));
    assert!(m0.set_output(Output::Heat, 0.0).is_err());
    assert!(heat(&fake, Slot::M0) > 0.2, "{}", heat(&fake, Slot::M0));
    // all_off reports the failure but its ALL_LED broadcast (a register the
    // failing chip path does not match) brings the duty to zero; the
    // emergency path (one burst, aborts at the failing register) is the
    // weaker one.
    assert!(m0.all_off().is_err());
    assert_eq!(heat(&fake, Slot::M0), 0.0, "ALL_LED broadcast cleared the channel");
    m0.set_output(Output::Heat, 0.6).unwrap_err();
    fake.with_reactor(Slot::M0, |r| r.pwm.regs[HEAT_OFF_H as usize] = 9);
    assert!(m0.emergency_off().is_err());
    assert!(heat(&fake, Slot::M0) > 0.2, "emergency off stops at the failing register");
    fake.clear_faults();
    m0.all_off().unwrap();
    assert_eq!(heat(&fake, Slot::M0), 0.0);
}

#[test]
fn dropped_writes_are_retried_then_a_bus_error() {
    // A1: writes acknowledged but dropped: the read-back mismatches.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x60).writes(), u32::MAX, FaultAction::Drop);
    let e = m0.set_output(Output::Stir, 0.5).unwrap_err();
    assert!(matches!(e, BackendError::Bus { .. }), "{e:?}");
    assert_eq!(fake.state().sleeps.len(), 3, "10/20/40 ms back-off, then give up");
}

#[test]
fn unresponsive_pump_board_is_an_error_for_start_and_stop() {
    // A4.
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x61), u32::MAX, FaultAction::Fail(nack()));
    assert!(matches!(m0.set_pump(PumpId::P1, PumpDrive::Forward), Err(BackendError::NoDevice { .. })));
    assert!(m0.set_pump(PumpId::P1, PumpDrive::Off).is_err());
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pumps.duty(0x06)), 0.0);
}

#[test]
fn misroute_does_not_disturb_jam_handling() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    let mut m2 = be.open_slot(Slot::M2).unwrap();
    fake.set_jam(Slot::M2, true);
    fake.inject(Match::addr(0x18), 1, FaultAction::Misroute(Some(Slot::M2)));
    assert!(matches!(m2.read_temperature(TempSensor::Internal), Err(BackendError::BusJam { .. })));
    assert_eq!(fake.state().reset_pulses, 1);
    // The pending misroute hits M0's first read; the next is normal.
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 30.0);
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
}

// ---------------------------------------------------------------------------
// Under HalCore<RealBackend>: the safety-relevant outcomes
// ---------------------------------------------------------------------------

struct Core {
    fake: FakeBus,
    core: Arc<HalCore<RealBackend>>,
    m0: DeviceId,
    m2: DeviceId,
}

fn core_with(opts: impl FnOnce(&mut HalCoreOptions, &mut HalConfig)) -> Core {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig { internal_c: 25.0, ..ReactorConfig::default() });
    fake.plug(Slot::M2, ReactorConfig { internal_c: 30.0, id_words: M2_ID, ..ReactorConfig::default() });
    fake.state().recording = false;
    let be = Arc::new(backend(&fake));
    let mut cfg = HalConfig::default();
    cfg.watchdog.boot_wait = Duration::from_millis(10);
    cfg.watchdog.high = Duration::from_millis(5);
    cfg.watchdog.low = Duration::from_millis(5);
    cfg.safety_tick = Duration::from_millis(50);
    let mut o = HalCoreOptions {
        scan_confirm_delay: Duration::from_millis(10),
        jam_backoff: vec![Duration::from_millis(200)],
        bus_recover_interval: Duration::from_millis(100),
        ..HalCoreOptions::default()
    };
    opts(&mut o, &mut cfg);
    let core = Arc::new(HalCore::start(be, chibio_clock::SystemClock::shared(), cfg, o).unwrap());
    let devs = core.devices().unwrap();
    assert_eq!(devs.len(), 2);
    let find = |s: Slot| devs.iter().find(|d| d.slot == s).unwrap().device_id.clone();
    let (m0, m2) = (find(Slot::M0), find(Slot::M2));
    Core { fake, core, m0, m2 }
}

fn eventually(limit: Duration, mut f: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed() < limit {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    f()
}

fn heat_on(c: &Core, ttl: Duration) {
    let rx = c.core.reactor(&c.m0);
    let g = rx.acquire("test", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(ttl)).unwrap();
    assert!((heat(&c.fake, Slot::M0) - 0.3).abs() < 0.001);
}

#[test]
fn ttl_off_survives_transient_partial_writes() {
    // A2/A3: the TTL off of the heater hits a failing OFF_H register for a
    // few attempts (more than one burst's retries), then the chip works.
    let c = core_with(|_, _| {});
    heat_on(&c, Duration::from_millis(300));
    c.fake.inject(Match::addr(0x60).reg(HEAT_OFF_H).writes(), 7, FaultAction::Fail(eio()));
    assert!(
        eventually(Duration::from_secs(3), || heat(&c.fake, Slot::M0) == 0.0),
        "off must be applied eventually: duty {}",
        heat(&c.fake, Slot::M0)
    );
    c.core.shutdown();
}

#[test]
fn ttl_off_with_applied_but_failed_writes_is_applied() {
    // A2 on the off path: the chip takes the off, the calls fail.
    let c = core_with(|_, _| {});
    heat_on(&c, Duration::from_millis(300));
    c.fake.inject(Match::addr(0x60).writes(), 20, FaultAction::AppliedButFail(eio()));
    assert!(eventually(Duration::from_secs(3), || heat(&c.fake, Slot::M0) == 0.0));
    c.core.shutdown();
}

#[test]
fn heater_set_with_ack_lost_is_still_switched_off_by_the_ttl() {
    // A2 on the on path: set_outputs fails (value applied on the chip); the
    // output must be treated as possibly on, so TTL / safing still apply.
    let c = core_with(|_, _| {});
    let rx = c.core.reactor(&c.m0);
    let g = rx.acquire("test", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    c.fake.inject(
        Match::addr(0x60).reg(HEAT_OFF_H).writes(),
        4,
        FaultAction::AppliedButFail(eio()),
    );
    let r = rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_millis(300)));
    assert!(r.is_err(), "the call must report the failure");
    assert!(heat(&c.fake, Slot::M0) > 0.2, "applied although reported failed");
    assert!(
        eventually(Duration::from_secs(3), || heat(&c.fake, Slot::M0) == 0.0),
        "an unconfirmed on must still be switched off: duty {}",
        heat(&c.fake, Slot::M0)
    );
    c.core.shutdown();
}

/// Polls the fake watchdog pin: the longest stretch without an edge seen
/// within `limit`, stopping early once it exceeds `want`.
fn longest_watchdog_stall(c: &Core, limit: Duration, want: Duration) -> Duration {
    let t = Instant::now();
    let mut last = c.fake.state().watchdog_edges;
    let mut since = Instant::now();
    let mut longest = Duration::ZERO;
    while t.elapsed() < limit && longest < want {
        std::thread::sleep(Duration::from_millis(10));
        let e = c.fake.state().watchdog_edges;
        if e != last {
            last = e;
            since = Instant::now();
        }
        longest = longest.max(since.elapsed());
    }
    longest
}

#[test]
fn off_that_never_lands_escalates_to_a_power_cycle() {
    // A2/A3: OFF_H never takes the value: the heater stays partly on and the
    // HAL cannot confirm an off. Expected (SAFETY §6.7): a controlled power
    // cycle (the watchdog pin stops for `powercycle_off_s`), not silence.
    let c = core_with(|_, cfg| cfg.safety.powercycle_off_s = Duration::from_millis(600));
    heat_on(&c, Duration::from_millis(300));
    c.fake.inject(Match::addr(0x60).reg(HEAT_OFF_H).writes(), u32::MAX, FaultAction::Fail(eio()));
    let stall = longest_watchdog_stall(&c, Duration::from_secs(8), Duration::from_millis(450));
    assert!(stall >= Duration::from_millis(450), "no power cycle: longest watchdog stall {stall:?}");
    c.core.shutdown();
}

#[test]
fn mux_deaf_for_good_stops_the_watchdog() {
    // B4: the mux never verifies: the bus becomes unusable, after
    // `bus_fault_after` the watchdog stops (all reactors off by hardware).
    let c = core_with(|_, cfg| cfg.bus_fault_after = Duration::from_millis(300));
    c.fake.inject(Match::addr(0x74).reads(), u32::MAX, FaultAction::ReadValue(0x80));
    let _ = c.core.reactor(&c.m0).read_temperatures();
    let edges = |c: &Core| c.fake.state().watchdog_edges;
    assert!(eventually(Duration::from_secs(1), || edges(&c) > 0));
    let stopped = {
        let mut last = edges(&c);
        let mut stable_since = Instant::now();
        eventually(Duration::from_secs(5), || {
            let e = edges(&c);
            if e != last {
                last = e;
                stable_since = Instant::now();
            }
            stable_since.elapsed() > Duration::from_millis(300)
        })
    };
    assert!(stopped, "the watchdog kept toggling with an unusable bus");
    assert!(!c.core.health().unwrap().healthy);
    c.core.shutdown();
}

#[test]
fn misrouted_id_read_is_not_taken_for_a_new_device_silently() {
    // B5 at scan: M0's ID reads are answered by M2: two slots report the same
    // ID. Whatever the core does, it must not end up with two Ready reactors
    // sharing one device id.
    let c = core_with(|_, _| {});
    c.fake.inject(Match::addr(0x5a).slot(Slot::M0), 1000, FaultAction::Misroute(Some(Slot::M2)));
    let _ = c.core.scan();
    let devs = c.core.devices().unwrap();
    assert!(
        devs.iter().any(|d| matches!(
            c.core.reactor(&d.device_id).info().unwrap().state,
            ReactorState::Faulted { reason: FaultReason::DuplicateId { .. } }
        )),
        "{devs:?}"
    );
    let ready: Vec<_> = devs.iter().filter(|d| d.state == chibio_api::hal::DeviceState::Ready).collect();
    let mut ids: Vec<_> = ready.iter().map(|d| d.device_id.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), ready.len(), "duplicate device ids among Ready reactors: {devs:?}");
    c.core.shutdown();
}

#[test]
fn faulted_reason_is_reported_for_a_jam_with_heater_on() {
    // B6 over the real bus: jam while HEAT is on: emergency off (single
    // burst, itself jammed → the slot stays quarantined), reactor Faulted
    // with BusJam, the other reactor keeps working.
    let c = core_with(|_, _| {});
    heat_on(&c, Duration::from_secs(10));
    c.fake.set_jam(Slot::M0, true);
    assert!(c.core.reactor(&c.m0).read_temperatures().is_err());
    let st = c.core.reactor(&c.m0).info().unwrap().state;
    assert!(matches!(st, ReactorState::Faulted { reason: FaultReason::BusJam { .. } }), "{st:?}");
    assert_eq!(c.core.reactor(&c.m2).read_temperatures().unwrap().internal, Some(30.0));
    c.core.shutdown();
}

#[test]
#[ignore = "BUG (openissues.md): a write misrouted to another reactor leaves a stray heater duty there; nothing in the core clears it (no owner, no TTL, no bookkeeping)"]
fn stray_heater_write_on_the_wrong_reactor_is_cleared() {
    // B5: M0's first write attempt lands on M2 (read-back mismatch, the retry
    // fixes M0). M2's heater is now on with no owner, no TTL and no
    // bookkeeping. Plan: "no actuation lands on the wrong reactor for longer
    // than the read-back/retry".
    let c = core_with(|_, _| {});
    let rx = c.core.reactor(&c.m0);
    let g = rx.acquire("test", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    c.fake.inject(Match::addr(0x60).writes(), 5, FaultAction::Misroute(Some(Slot::M2)));
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(1))).unwrap();
    assert!((heat(&c.fake, Slot::M0) - 0.3).abs() < 0.001);
    assert!(
        eventually(Duration::from_secs(3), || heat(&c.fake, Slot::M2) == 0.0),
        "stray heater duty {} on M2 (no owner, no TTL)",
        heat(&c.fake, Slot::M2)
    );
    c.core.shutdown();
}
