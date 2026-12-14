//! Fault injection on `FakeBus`: retries, multiplexer failures, slot jams
//! and global jams, recovery, power loss, concurrency (docs/hal.md,
//! "Faults and recovery"; docs/research/FORK-ROBUSTNESS.md §6.8).

#![cfg(target_os = "linux")]

mod common;

use std::sync::Arc;
use std::time::Duration;

use chibio_api::backend::{Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor};
use chibio_api::hal::BusState;
use chibio_api::ids::{Band, Led, Output, PumpId, Slot};
use chibio_hal::bus::{BusConfig, Retry};
use chibio_hal::fake::{nack, timeout, Event, FakeBus, FaultAction, Match, ReactorConfig};
use chibio_hal::i2c::I2cError;
use chibio_hal::RealBackend;
use common::*;

fn two_reactors() -> (FakeBus, RealBackend) {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig { internal_c: 25.0, ..ReactorConfig::default() });
    fake.plug(
        Slot::M2,
        ReactorConfig { internal_c: 30.0, id_words: [1, 2, 3, 4], ..ReactorConfig::default() },
    );
    let be = backend(&fake);
    for s in [Slot::M0, Slot::M2] {
        let mut h = be.open_slot(s).unwrap();
        h.init().unwrap();
    }
    fake.clear_trace();
    fake.state().sleeps.clear();
    (fake, be)
}

fn gpio_events(fake: &FakeBus) -> Vec<bool> {
    fake.take_trace()
        .into_iter()
        .filter_map(|r| match r.event {
            Event::Gpio { pin: "P8_15", high } => Some(high),
            _ => None,
        })
        .collect()
}

#[test]
fn transient_device_errors_are_retried_with_backoff() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x18), 3, FaultAction::Fail(nack()));
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
    assert_eq!(
        fake.state().sleeps,
        vec![Duration::from_millis(10), Duration::from_millis(20), Duration::from_millis(40)]
    );
    let h = be.bus_health();
    assert_eq!((h.transient_errors, h.failed_bursts), (3, 0));
}

#[test]
fn exhausted_retries_nack_is_no_device_other_is_bus() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x1b), 4, FaultAction::Fail(nack()));
    assert!(matches!(m0.read_temperature(TempSensor::External), Err(BackendError::NoDevice { .. })));
    fake.inject(Match::addr(0x1b), 4, FaultAction::Fail(I2cError::Other("EIO".into())));
    assert!(matches!(m0.read_temperature(TempSensor::External), Err(BackendError::Bus { .. })));
    assert_eq!(be.bus_health().failed_bursts, 2);
    // The bus itself is fine.
    assert_eq!(m0.read_temperature(TempSensor::External).unwrap(), 22.0);
    assert_eq!(be.bus_health().mux_resets, 0);
}

#[test]
fn slot_jam_is_busjam_for_that_slot_only() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    let mut m2 = be.open_slot(Slot::M2).unwrap();
    fake.set_jam(Slot::M2, true);
    let e = m2.read_temperature(TempSensor::Ir).unwrap_err();
    assert!(matches!(e, BackendError::BusJam { .. }), "{e:?}");
    // No retry of the jammed slot: one select, then the reset pulse.
    let t = fake.take_trace();
    let selects = t.iter().filter(|r| r.event == Event::MuxWrite(Slot::M2.mux_mask())).count();
    assert_eq!(selects, 1);
    assert!(t.iter().any(|r| r.event == Event::Gpio { pin: "P8_15", high: false }));
    assert_eq!(fake.state().reset_pulses, 1);
    // Other slots keep working immediately.
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
    // The jammed slot keeps reporting BusJam (the core quarantines it).
    assert!(matches!(m2.probe(), Err(BackendError::BusJam { .. })));
    let s = be.bus().stats();
    assert_eq!((s.jams, s.mux_resets), (2, 2));
    assert_eq!(be.bus_health().state, BusState::Degraded);
    assert!(be.bus_health().unusable_for.is_none());
    // Fixed (re-plugged): the back-off re-probe succeeds.
    fake.set_jam(Slot::M2, false);
    assert!(m2.probe().unwrap());
}

#[test]
fn two_jammed_slots_and_a_healthy_one() {
    let fake = FakeBus::new();
    for s in [Slot::M0, Slot::M1, Slot::M2] {
        fake.plug(s, ReactorConfig::default());
    }
    fake.set_jam(Slot::M1, true);
    fake.set_jam(Slot::M2, true);
    let be = backend(&fake);
    let mut results = Vec::new();
    for s in [Slot::M0, Slot::M1, Slot::M2, Slot::M3] {
        results.push(be.open_slot(s).unwrap().probe());
    }
    assert_eq!(results[0], Ok(true));
    assert!(matches!(results[1], Err(BackendError::BusJam { .. })));
    assert!(matches!(results[2], Err(BackendError::BusJam { .. })));
    assert_eq!(results[3], Ok(false));
}

#[test]
fn timeout_mid_burst_is_a_jam_without_retry() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x60).reg(0x40), 1, FaultAction::Fail(timeout()));
    assert!(matches!(m0.set_output(Output::Heat, 0.2), Err(BackendError::BusJam { .. })));
    assert_eq!(fake.state().reset_pulses, 1);
    assert!(fake.state().sleeps.iter().all(|d| *d == Duration::from_millis(100)), "only the reset pulse sleeps");
}

#[test]
fn deselect_timeout_is_a_jam() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    // Mux writes: select ok, deselect times out.
    fake.inject_after(Match::addr(0x74).writes(), 1, 1, FaultAction::Fail(timeout()));
    let r = m0.read_temperature(TempSensor::Internal);
    assert!(matches!(r, Err(BackendError::BusJam { .. })), "{r:?}");
}

#[test]
fn global_jam_is_mux_error_and_recovers() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    let mut m2 = be.open_slot(Slot::M2).unwrap();
    fake.set_global_jam(true);
    let e = m0.read_temperature(TempSensor::Internal).unwrap_err();
    assert!(matches!(e, BackendError::Mux { .. }), "{e:?}");
    assert!(matches!(m2.probe(), Err(BackendError::Mux { .. })));
    let h = be.bus_health();
    assert!(h.unusable_for.is_some());
    assert_eq!(h.state, BusState::Degraded);
    assert!(be.recover_bus().is_err());
    // Power back (watchdog toggling again): recover_bus succeeds, chips have
    // lost their configuration.
    fake.set_global_jam(false);
    fake.with_reactor(Slot::M0, |r| r.power_cycle());
    be.recover_bus().unwrap();
    assert!(be.bus_health().unusable_for.is_none());
    assert!(m0.power_lost().unwrap());
    m0.init().unwrap();
    assert!(!m0.power_lost().unwrap());
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
}

#[test]
fn bus_fault_state_after_fault_after() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig::default());
    let cfg = BusConfig { fault_after: Duration::from_millis(1), ..BusConfig::default() };
    let be = RealBackend::new(
        Box::new(fake.clone()),
        Box::new(fake.watchdog_pin()),
        Box::new(fake.reset_pin()),
        Arc::new(fake.sleeper()),
        cfg,
    )
    .unwrap();
    fake.set_global_jam(true);
    assert!(be.open_slot(Slot::M0).unwrap().probe().is_err());
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(be.bus_health().state, BusState::Fault);
    fake.set_global_jam(false);
    assert!(be.open_slot(Slot::M0).unwrap().probe().unwrap());
    assert_ne!(be.bus_health().state, BusState::Fault);
}

fn quick_backend(fake: &FakeBus, cfg: BusConfig) -> RealBackend {
    fake.plug(Slot::M0, ReactorConfig::default());
    RealBackend::new(
        Box::new(fake.clone()),
        Box::new(fake.watchdog_pin()),
        Box::new(fake.reset_pin()),
        Arc::new(fake.sleeper()),
        cfg,
    )
    .unwrap()
}

#[test]
fn no_bus_traffic_while_the_power_is_off_or_only_just_back() {
    let fake = FakeBus::new();
    let ms = Duration::from_millis;
    let cfg = BusConfig { power_drop_after: ms(100), power_up: ms(100), ..BusConfig::default() };
    let be = quick_backend(&fake, cfg);
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    be.set_watchdog_pin(true).unwrap();
    assert!(m0.probe().unwrap());
    std::thread::sleep(ms(150));
    let quiet = |m0: &mut <RealBackend as Backend>::Slot| {
        let n = fake.state().transfers;
        assert!(matches!(m0.probe(), Err(BackendError::BusJam { .. })));
        assert!(be.recover_bus().is_err());
        assert_eq!(fake.state().transfers, n, "the dead bus was used");
        assert_eq!(fake.state().reset_pulses, 0);
    };
    quiet(&mut m0);
    be.set_watchdog_pin(true).unwrap();
    quiet(&mut m0);
    for _ in 0..4 {
        std::thread::sleep(ms(40));
        be.set_watchdog_pin(true).unwrap();
    }
    assert!(m0.probe().unwrap());
    let h = be.bus_health();
    assert!(h.unusable_for.is_none() && h.mux_resets == 0, "{h:?}");
}

#[test]
fn crashed_driver_is_reloaded_after_some_failed_recoveries() {
    let fake = FakeBus::new();
    let be = quick_backend(&fake, BusConfig { reload_after: 3, ..BusConfig::default() });
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.state().driver_crashed = true;
    // The burst's own recovery is the first failure.
    assert!(matches!(m0.probe(), Err(BackendError::Mux { .. })));
    assert!(be.recover_bus().is_err());
    assert_eq!(be.bus().stats().driver_reloads, 0);
    // The reload (the third failure). Others fail at once meanwhile.
    fake.state().reload_takes = Duration::from_millis(500);
    let be = Arc::new(be);
    let be2 = be.clone();
    let reload = std::thread::spawn(move || be2.recover_bus());
    std::thread::sleep(Duration::from_millis(100));
    let t0 = std::time::Instant::now();
    assert!(matches!(m0.probe(), Err(BackendError::Mux { .. })));
    assert!(be.recover_bus().is_err());
    assert!(be.bus_health().unusable_for.is_some());
    assert!(t0.elapsed() < Duration::from_millis(200), "{:?}", t0.elapsed());
    reload.join().unwrap().unwrap();
    assert!(be.bus_health().unusable_for.is_none());
    assert_eq!(be.bus().stats().driver_reloads, 1);
    assert!(m0.probe().unwrap());
}

#[test]
fn stuck_bus_with_nothing_selected_is_reset_and_retried() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.state().stuck = true;
    assert_eq!(m0.read_temperature(TempSensor::Internal).unwrap(), 25.0);
    assert_eq!(gpio_events(&fake), vec![false, true]);
    assert_eq!(be.bus().stats().jams, 0);
}

#[test]
fn timeout_of_the_first_select_is_only_retried() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig::default());
    let be = backend(&fake);
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x74), 1, FaultAction::Fail(timeout()));
    assert!(m0.probe().unwrap());
    let h = be.bus_health();
    assert_eq!((h.state, h.mux_resets, h.transient_errors), (BusState::Ok, 0, 1));
    // Later ones reset the multiplexer.
    fake.inject(Match::addr(0x74), 1, FaultAction::Fail(timeout()));
    assert!(m0.probe().unwrap());
    let h = be.bus_health();
    assert_eq!((h.state, h.mux_resets), (BusState::Degraded, 1));
}

#[test]
fn second_timeout_at_the_start_resets_the_multiplexer() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig::default());
    let be = backend(&fake);
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x74), 2, FaultAction::Fail(timeout()));
    assert!(m0.probe().unwrap());
    let h = be.bus_health();
    assert_eq!((h.state, h.mux_resets), (BusState::Degraded, 1));
}

#[test]
fn mux_never_verifies_is_mux_error() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.inject(Match::addr(0x74).reads(), u32::MAX, FaultAction::ReadValue(0x80));
    assert!(matches!(m0.read_temperature(TempSensor::Internal), Err(BackendError::Mux { .. })));
    // Retries, then one reset, whose verification fails too.
    assert_eq!(be.bus().stats().mux_resets, 1);
    assert_eq!(be.bus().stats().mux_errors, 4);
    assert!(be.bus_health().unusable_for.is_some());
}

#[test]
fn reset_pin_failure_means_mux_error() {
    struct BrokenPin;
    impl chibio_hal::gpio::OutputPin for BrokenPin {
        fn set(&mut self, high: bool) -> std::io::Result<()> {
            if high { Ok(()) } else { Err(std::io::Error::other("no RESET line (control board < V1.2)")) }
        }
    }
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig::default());
    let be = RealBackend::new(
        Box::new(fake.clone()),
        Box::new(fake.watchdog_pin()),
        Box::new(BrokenPin),
        Arc::new(fake.sleeper()),
        BusConfig::default(),
    )
    .unwrap();
    fake.set_jam(Slot::M0, true);
    let e = be.open_slot(Slot::M0).unwrap().probe().unwrap_err();
    assert!(matches!(e, BackendError::Mux { .. }), "{e:?}");
}

#[test]
#[should_panic(expected = "while holding the bus lock")]
fn sleeping_inside_a_burst_panics() {
    let (fake, be) = two_reactors();
    let sleeper = fake.sleeper();
    let _ = be.bus().burst(Slot::M0, Retry::Once, |_d| {
        chibio_hal::gpio::sleep(&sleeper, Duration::from_millis(1));
        Ok(())
    });
}

#[test]
fn power_loss_detection() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    assert!(!m0.power_lost().unwrap());
    fake.with_reactor(Slot::M0, |r| r.pwm.power_on());
    assert!(m0.power_lost().unwrap());
    m0.init().unwrap();
    fake.with_reactor(Slot::M0, |r| r.pumps.power_on());
    assert!(m0.power_lost().unwrap());
}

#[test]
fn watchdog_pin_is_driven() {
    let (fake, be) = two_reactors();
    for i in 0..10 {
        be.set_watchdog_pin(i % 2 == 0).unwrap();
    }
    assert_eq!(fake.state().watchdog_edges, 10);
}

#[test]
fn all_off_tries_every_chip() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    m0.set_output(Output::Heat, 0.3).unwrap();
    m0.set_pump(PumpId::P2, PumpDrive::Forward).unwrap();
    fake.inject(Match::addr(0x48), u32::MAX, FaultAction::Fail(nack()));
    assert!(matches!(m0.all_off(), Err(BackendError::NoDevice { .. })));
    let (heat, pump) = fake.with_reactor(Slot::M0, |r| (r.pwm.duty(0x3E), r.pumps.duty(0x0E)));
    assert_eq!((heat, pump), (0.0, 0.0));
}

#[test]
fn all_off_stops_on_jam() {
    let (fake, be) = two_reactors();
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    fake.set_jam(Slot::M0, true);
    assert!(matches!(m0.all_off(), Err(BackendError::BusJam { .. })));
    let selects = fake.take_trace().iter().filter(|r| r.event == Event::MuxWrite(1)).count();
    assert_eq!(selects, 1, "a jammed slot is selected once only");
}

#[test]
fn init_failure_leaves_outputs_off() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig::default());
    let be = backend(&fake);
    let mut m0 = be.open_slot(Slot::M0).unwrap();
    // The spectrometer dies during LED detection (after LEDH was switched on).
    fake.inject(Match::addr(0x39).reg(0x94), u32::MAX, FaultAction::Fail(I2cError::Other("EIO".into())));
    assert!(m0.init().is_err());
    let (g, h) = fake.with_reactor(Slot::M0, |r| (r.pwm.duty(0x12), r.pwm.duty(0x26)));
    assert_eq!((g, h), (0.0, 0.0));
}

#[test]
fn outputs_and_pumps_reach_the_chips() {
    let (fake, be) = two_reactors();
    let mut m2 = be.open_slot(Slot::M2).unwrap();
    m2.set_output(Output::Led(Led::C), 0.25).unwrap();
    m2.set_output(Output::Stir, 0.5).unwrap();
    m2.set_output(Output::Laser650, 1.0).unwrap();
    m2.set_pump(PumpId::P3, PumpDrive::Reverse).unwrap();
    let (c, stir, dac, p_in1, p_in2) = fake.with_reactor(Slot::M2, |r| {
        (r.pwm.duty(0x0A), r.pwm.duty(0x06), r.dac.last_word(), r.pumps.duty(0x16), r.pumps.duty(0x1A))
    });
    assert_eq!((c * 4096.0) as u16, 1023);
    assert_eq!((stir * 4096.0) as u16, 2047);
    assert_eq!(dac, 1241);
    assert_eq!((p_in1, (p_in2 * 4096.0) as u16), (0.0, 4095));
    // M0 untouched.
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.duty(0x0A)), 0.0);
    let spec = m2.read_spectrum(&SpectrumShot { bands: vec![Band::Nm670], gain: 1, steps: 100 }).unwrap();
    assert!(spec.counts[0] > 1000, "laser seen: {spec:?}");
}

#[test]
fn concurrent_slots_do_not_interfere() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig { internal_c: 25.0, ir_c: 20.0, ..ReactorConfig::default() });
    fake.plug(Slot::M2, ReactorConfig { internal_c: 30.0, ir_c: 40.0, ..ReactorConfig::default() });
    fake.state().recording = false;
    let be = Arc::new(
        RealBackend::new(
            Box::new(fake.clone()),
            Box::new(fake.watchdog_pin()),
            Box::new(fake.reset_pin()),
            Arc::new(fake.real_sleeper()),
            BusConfig::default(),
        )
        .unwrap(),
    );
    let mut threads = Vec::new();
    for (slot, t_int, duty) in [(Slot::M0, 25.0, 0.25), (Slot::M2, 30.0, 0.75)] {
        let be = be.clone();
        threads.push(std::thread::spawn(move || {
            let mut s = be.open_slot(slot).unwrap();
            s.init().unwrap();
            for i in 0..500 {
                assert_eq!(s.read_temperature(TempSensor::Internal).unwrap(), t_int);
                let l = if i % 2 == 0 { duty } else { 0.0 };
                s.set_output(Output::Led(Led::A), l).unwrap();
            }
            s.all_off().unwrap();
        }));
    }
    let wd = {
        let be = be.clone();
        std::thread::spawn(move || {
            for i in 0..200 {
                be.set_watchdog_pin(i % 2 == 0).unwrap();
            }
        })
    };
    for t in threads {
        t.join().unwrap();
    }
    wd.join().unwrap();
    let st = be.bus().stats();
    assert_eq!((st.transient_errors, st.failed_bursts), (0, 0));
}

#[test]
fn emergency_off_is_one_burst_without_readback() {
    let (fake, be) = two_reactors();
    let mut m0 = be.slot(Slot::M0);
    m0.set_output(Output::Heat, 0.4).unwrap();
    m0.set_output(Output::Uv, 0.2).unwrap();
    m0.set_output(Output::Led(Led::B), 0.3).unwrap();
    fake.clear_trace();
    m0.emergency_off().unwrap();
    let t = fake.take_trace();
    assert_eq!(t.iter().filter(|r| matches!(r.event, Event::MuxWrite(m) if m != 0)).count(), 1);
    assert!(!t.iter().any(|r| matches!(r.event, Event::Read8 { .. })));
    let d = fake.with_reactor(Slot::M0, |r| (r.pwm.duty(0x3E), r.pwm.duty(0x42), r.pwm.duty(0x16)));
    assert_eq!(d, (0.0, 0.0, 0.0));
    // The trait method (what hal-core calls) is the same burst.
    m0.set_output(Output::Heat, 0.4).unwrap();
    SlotBackend::emergency_off(&mut m0).unwrap();
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.duty(0x3E)), 0.0);
    // On a jammed slot: one attempt, reported as BusJam.
    fake.set_jam(Slot::M0, true);
    assert!(matches!(m0.emergency_off(), Err(BackendError::BusJam { .. })));
}

#[test]
fn an_all_ones_device_id_word_is_a_faulty_read() {
    let (fake, be) = two_reactors();
    let mut m2 = be.open_slot(Slot::M2).unwrap();
    for reg in 0x3C..=0x3F {
        fake.inject(Match::addr(0x5a).reg(reg), 1, FaultAction::ReadValue(0xFFFF));
        assert_eq!(m2.read_device_id().unwrap().as_str(), "1234", "register {reg:#x}");
    }
    // It never becomes an ID, even if it persists.
    fake.inject(Match::addr(0x5a).reg(0x3F), 100, FaultAction::ReadValue(0xFFFF));
    assert!(m2.read_device_id().is_err());
}

/// `chibio-hal-diag pwm-sweep`: the prescale changes on a running chip (the
/// chip's write protection needs sleep), the stirrer keeps working, the
/// change counts as a power loss, and `init` restores the legacy prescale.
#[test]
fn diag_prescale_change_and_restore() {
    let (fake, be) = two_reactors();
    let mut m0 = be.slot(Slot::M0);
    m0.diag_set_reactor_prescale(0x79).unwrap();
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.regs[0xFE]), 0x79);
    m0.set_output(Output::Stir, 0.5).unwrap();
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.regs[0x00] & 0x10), 0, "awake");
    assert!(m0.power_lost().unwrap());
    m0.diag_set_reactor_prescale(0).unwrap();
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.regs[0xFE]), 3, "clamped to the chip's minimum");
    m0.init().unwrap();
    assert!(!m0.power_lost().unwrap());
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.regs[0xFE]), 0x03);
}
