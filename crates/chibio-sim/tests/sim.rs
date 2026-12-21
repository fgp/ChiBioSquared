//! Physics sanity, determinism, the closed-loop reference test and one test
//! per fault-injection hook, all against the `Backend` / `SlotBackend` API.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::backend::{Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor};
use chibio_api::hal::{BackendKind, BusState, LedVersion};
use chibio_api::ids::{Band, DeviceId, Led, Output, PumpId, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, VirtualClock};
use chibio_sim::{
    FailKind, HangSpec, OpKind, PhysicsParams, ReactorConfig, SensorFault, SimBackend, SimBuilder, SimSlot,
    SpectrumFault,
};

const START: EpochMs = EpochMs(1_800_000_000_000);

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

/// Reactors with a growing culture (the simulator's default is a blank vial).
fn growing(b: SimBuilder, n: usize) -> SimBuilder {
    (0..n).fold(b, |b, i| {
        b.reactor(Slot::from_index(i).unwrap(), ReactorConfig { initial_od: 0.05, ..ReactorConfig::default() })
    })
}

fn setup(n: usize) -> (Arc<VirtualClock>, SimBackend) {
    let clock = VirtualClock::new(START);
    let sim = growing(SimBuilder::new(clock.clone()).seed(42), n).build();
    (clock, sim)
}

fn open(sim: &SimBackend, slot: Slot) -> SimSlot {
    sim.open_slot(slot).unwrap()
}

fn ir(s: &mut SimSlot) -> f64 {
    s.read_temperature(TempSensor::Ir).unwrap()
}

/// What the turbidostat of the legacy code measures: laser on, one CLEAR
/// shot at gain 1 / 255 steps, laser off, calibrated through the legacy
/// formula.
fn measure_od(s: &mut SimSlot, p: &PhysicsParams) -> f64 {
    s.set_output(Output::Laser650, 1.0).unwrap();
    let shot = SpectrumShot { bands: vec![Band::Clear], gain: 1, steps: 255 };
    let r = s.read_spectrum(&shot).unwrap();
    s.set_output(Output::Laser650, 0.0).unwrap();
    p.od_from_counts(r.counts[0] as f64, p.od0_counts)
}

// ---------------------------------------------------------------------------
// Backend basics
// ---------------------------------------------------------------------------

#[test]
fn backend_basics() {
    let (_c, sim) = setup(3);
    assert_eq!(sim.kind(), BackendKind::Sim);
    assert_eq!(sim.slots().len(), 8);
    let mut m0 = open(&sim, Slot::M0);
    assert_eq!(m0.slot(), Slot::M0);
    assert!(m0.probe().unwrap());
    assert!(!open(&sim, Slot::M7).probe().unwrap());
    let id = m0.read_device_id().unwrap();
    assert!(id.as_str().len() >= 16 && id.as_str().bytes().all(|b| b.is_ascii_digit()), "{id}");
    // Generated IDs differ between slots and are stable.
    let id1 = open(&sim, Slot::M1).read_device_id().unwrap();
    assert_ne!(id, id1);
    assert_eq!(id, m0.read_device_id().unwrap());
    // Argument checks.
    assert!(matches!(m0.set_output(Output::Stir, 1.5), Err(BackendError::InvalidArgument { .. })));
    assert!(matches!(m0.set_output(Output::Stir, f64::NAN), Err(BackendError::InvalidArgument { .. })));
    let seven = SpectrumShot { bands: Band::ALL[..7].to_vec(), gain: 1, steps: 10 };
    assert!(matches!(m0.read_spectrum(&seven), Err(BackendError::InvalidArgument { .. })));
    let dup = SpectrumShot { bands: vec![Band::Clear, Band::Clear], gain: 1, steps: 10 };
    assert!(matches!(m0.read_spectrum(&dup), Err(BackendError::InvalidArgument { .. })));
    let hi_gain = SpectrumShot { bands: vec![Band::Clear], gain: 11, steps: 10 };
    assert!(matches!(m0.read_spectrum(&hi_gain), Err(BackendError::InvalidArgument { .. })));
    assert_eq!(sim.op_count(Slot::M0, OpKind::Probe), 1);
}

#[test]
fn watchdog_pin_is_recorded() {
    let (c, sim) = setup(1);
    assert_eq!(sim.watchdog_stats().rising_edges, 0);
    sim.set_watchdog_pin(true).unwrap();
    c.advance(Duration::from_millis(50));
    sim.set_watchdog_pin(false).unwrap();
    sim.set_watchdog_pin(false).unwrap();
    sim.set_watchdog_pin(true).unwrap();
    let w = sim.watchdog_stats();
    assert_eq!((w.rising_edges, w.falling_edges, w.calls, w.level), (2, 1, 4, true));
    assert!(w.last_edge.is_some());
}

#[test]
fn outputs_and_pumps_are_stored_with_legacy_quantisation() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    s.set_output(Output::Led(Led::B), 0.5).unwrap();
    assert_eq!(sim.output_raw(Slot::M0, Output::Led(Led::B)), Some(2047)); // int(0.5 * 4095.99)
    s.set_output(Output::Laser650, 1.0).unwrap();
    assert_eq!(sim.output_raw(Slot::M0, Output::Laser650), Some(1241)); // int(0.303 * 4095.9)
    assert!((sim.output_level(Slot::M0, Output::Laser650).unwrap() - 1.0).abs() < 1e-3);
    s.set_pump(PumpId::P2, PumpDrive::Reverse).unwrap();
    assert_eq!(sim.pump_drive(Slot::M0, PumpId::P2), Some(PumpDrive::Reverse));
    s.all_off().unwrap();
    assert_eq!(sim.output_raw(Slot::M0, Output::Led(Led::B)), Some(0));
    assert_eq!(sim.pump_drive(Slot::M0, PumpId::P2), Some(PumpDrive::Off));
    assert_eq!(sim.op_count(Slot::M0, OpKind::AllOff), 1);
}

// ---------------------------------------------------------------------------
// Physics sanity
// ---------------------------------------------------------------------------

#[test]
fn temperature_rises_with_heater_and_falls_without() {
    let (c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let t0 = ir(&mut s);
    assert!((t0 - 25.0).abs() < 0.5);
    // Device-like vial: 70 K per unit duty, time constant 2200 s.
    s.set_output(Output::Heat, 0.15).unwrap();
    c.advance(secs(300));
    let t1 = ir(&mut s);
    assert!(t1 > t0 + 1.0, "{t0} -> {t1}");
    c.advance(secs(8 * 2200));
    let hot = ir(&mut s);
    assert!((hot - 35.5).abs() < 0.5, "steady state {hot}");
    // The other thermometers follow, more slowly and less far.
    let board = s.read_temperature(TempSensor::Internal).unwrap();
    let ext = s.read_temperature(TempSensor::External).unwrap();
    assert!(board > 25.5 && board < hot, "{board}");
    assert!(ext > 25.0 && ext < board, "{ext}");
    s.set_output(Output::Heat, 0.0).unwrap();
    c.advance(secs(600));
    let t2 = ir(&mut s);
    assert!(t2 < hot - 1.5, "{hot} -> {t2}");
    c.advance(secs(8 * 2200));
    assert!((ir(&mut s) - 25.0).abs() < 0.5);
}

#[test]
fn od_grows_logistically() {
    let (c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let p = PhysicsParams::default();
    let od0 = measure_od(&mut s, &p);
    assert!((od0 - 0.05).abs() < 0.02, "{od0}");
    c.advance(secs(4 * 3600));
    let od1 = measure_od(&mut s, &p);
    assert!(od1 > 4.0 * od0, "{od0} -> {od1}");
    c.advance(secs(48 * 3600));
    let od2 = measure_od(&mut s, &p);
    let k = p.carrying_capacity_od;
    assert!(od2 > 0.9 * k && od2 < 1.05 * k, "{od2}");
    // Warmer is faster.
    let (c2, sim2) = setup(1);
    sim2.set_temp(Slot::M0, 37.0);
    sim2.set_ambient(Slot::M0, 37.0);
    c2.advance(secs(4 * 3600));
    let warm = sim2.snapshot(Slot::M0).unwrap().od;
    let (c3, sim3) = setup(1);
    c3.advance(secs(4 * 3600));
    assert!(warm > sim3.snapshot(Slot::M0).unwrap().od);
}

#[test]
fn dilution_lowers_od_in_proportion_to_pump_time() {
    let (c, sim) = setup(2);
    for slot in [Slot::M0, Slot::M1] {
        sim.set_od(slot, 1.0);
    }
    let mut a = open(&sim, Slot::M0);
    let mut b = open(&sim, Slot::M1);
    // 1 s vs 2 s of medium inflow (4 ml/s into 20 ml), with waste out.
    for s in [&mut a, &mut b] {
        s.set_pump(PumpId::P1, PumpDrive::Forward).unwrap();
        s.set_pump(PumpId::P2, PumpDrive::Forward).unwrap();
    }
    c.advance(secs(1));
    a.set_pump(PumpId::P1, PumpDrive::Off).unwrap();
    a.set_pump(PumpId::P2, PumpDrive::Off).unwrap();
    c.advance(secs(1));
    b.set_pump(PumpId::P1, PumpDrive::Off).unwrap();
    b.set_pump(PumpId::P2, PumpDrive::Off).unwrap();
    let oa = sim.snapshot(Slot::M0).unwrap();
    let ob = sim.snapshot(Slot::M1).unwrap();
    // Growth is negligible; 4 ml in 20 ml -> ~0.82, 8 ml -> ~0.67.
    assert!(oa.od < 0.9 && oa.od > 0.75, "{}", oa.od);
    assert!(ob.od < oa.od - 0.05 && ob.od > 0.6, "{}", ob.od);
    assert!(oa.volume_ml <= 20.0 + 1e-9 && ob.volume_ml >= 19.0 - 1e-9);
    // Pump drive is part of the truth snapshot.
    assert_eq!(oa.pumps, [PumpDrive::Off; 4]);
}

#[test]
fn laser_calibration_recovers_the_true_od() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let p = PhysicsParams::default();
    for od in [0.02, 0.1, 0.3, 0.6, 1.0, 2.0] {
        sim.set_od(Slot::M0, od);
        let mean: f64 = (0..20).map(|_| measure_od(&mut s, &p)).sum::<f64>() / 20.0;
        assert!((mean - od).abs() < 0.02 + 0.02 * od, "true {od}, measured {mean}");
    }
    // Counts shrink with OD and have noise.
    sim.set_od(Slot::M0, 0.0);
    let shot = SpectrumShot { bands: vec![Band::Clear], gain: 1, steps: 255 };
    s.set_output(Output::Laser650, 1.0).unwrap();
    let r1 = s.read_spectrum(&shot).unwrap().counts[0];
    let r2 = s.read_spectrum(&shot).unwrap().counts[0];
    assert_ne!(r1, r2, "noise expected");
    assert!((r1 as f64 - p.od0_counts).abs() < 600.0);
    // Laser at half level: half the counts.
    s.set_output(Output::Laser650, 0.5).unwrap();
    let half = s.read_spectrum(&shot).unwrap().counts[0] as f64;
    assert!((half / p.od0_counts - 0.5).abs() < 0.02, "{half}");
}

#[test]
fn spectrometer_gain_steps_saturation_and_darkness() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let dark = SpectrumShot { bands: vec![Band::Dark, Band::Clear, Band::Nm583], gain: 1, steps: 255 };
    let r = s.read_spectrum(&dark).unwrap();
    assert!(r.counts.iter().all(|c| *c < 40), "{:?}", r.counts);
    assert!(!r.saturated);
    s.set_output(Output::Led(Led::G), 0.1).unwrap();
    let lo = s.read_spectrum(&SpectrumShot { bands: vec![Band::Nm583], gain: 7, steps: 100 }).unwrap().counts[0] as f64;
    let hi = s.read_spectrum(&SpectrumShot { bands: vec![Band::Nm583], gain: 9, steps: 100 }).unwrap().counts[0] as f64;
    assert!((hi / lo - 4.0).abs() < 0.3, "gain 7 -> 9 is x4: {lo} {hi}");
    s.set_output(Output::Led(Led::G), 0.0).unwrap();
    s.set_output(Output::Laser650, 1.0).unwrap();
    let sat = s.read_spectrum(&SpectrumShot { bands: vec![Band::Clear], gain: 10, steps: 255 }).unwrap();
    assert!(sat.saturated && sat.counts[0] == 65535);
}

#[test]
fn fluorescence_scales_with_excitation_and_od() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let shot = SpectrumShot { bands: vec![Band::Nm550], gain: 4, steps: 255 };
    sim.set_od(Slot::M0, 0.2);
    let off = s.read_spectrum(&shot).unwrap().counts[0] as f64;
    s.set_output(Output::Led(Led::B), 0.3).unwrap();
    let a = s.read_spectrum(&shot).unwrap().counts[0] as f64;
    sim.set_od(Slot::M0, 0.4);
    let b = s.read_spectrum(&shot).unwrap().counts[0] as f64;
    assert!(a > off + 100.0, "{off} {a}");
    assert!(b > a * 1.4, "{a} {b}");
}

#[test]
fn led_version_detection_matches_board() {
    let clock = VirtualClock::new(START);
    let v2 = ReactorConfig { led_version: LedVersion::V2, ..Default::default() };
    let sim = SimBuilder::new(clock).seed(3).reactor(Slot::M0, ReactorConfig::default()).reactor(Slot::M1, v2).build();
    let shot = SpectrumShot { bands: vec![Band::Nm583], gain: 10, steps: 10 };
    for (slot, version) in [(Slot::M0, LedVersion::V1), (Slot::M1, LedVersion::V2)] {
        let mut s = open(&sim, slot);
        let init = s.init().unwrap();
        assert_eq!(init.led_version, version);
        assert!(!init.led_version_guessed);
        // The legacy detection: flash LEDH, then LEDG, look at nm583.
        s.set_output(Output::Led(Led::H), 0.1).unwrap();
        let h = s.read_spectrum(&shot).unwrap().counts[0];
        s.set_output(Output::Led(Led::H), 0.0).unwrap();
        s.set_output(Output::Led(Led::G), 0.1).unwrap();
        let g = s.read_spectrum(&shot).unwrap().counts[0];
        match version {
            LedVersion::V1 => assert!(g > 150 && h < 50, "g={g} h={h}"),
            LedVersion::V2 => assert!(h > 150 && g < 50, "g={g} h={h}"),
        }
    }
}

#[test]
fn deterministic_for_a_seed() {
    fn run(seed: u64) -> (Vec<u16>, Vec<u64>) {
        let clock = VirtualClock::new(START);
        let sim = SimBuilder::new(clock.clone()).seed(seed).first_n(2).build();
        let mut s = open(&sim, Slot::M1);
        sim.set_od(Slot::M1, 0.7);
        s.set_output(Output::Laser650, 1.0).unwrap();
        let shot = SpectrumShot { bands: vec![Band::Clear], gain: 1, steps: 255 };
        let counts = (0..10).map(|_| s.read_spectrum(&shot).unwrap().counts[0]).collect();
        let t = (0..5).map(|_| s.read_temperature(TempSensor::Ir).unwrap().to_bits()).collect();
        (counts, t)
    }
    assert_eq!(run(5), run(5));
    assert_ne!(run(5), run(6));
}

// ---------------------------------------------------------------------------
// Reference closed loop: hold OD near the target for a simulated 24 h
// ---------------------------------------------------------------------------

/// A bare-bones turbidostat working directly against the backend: measure the
/// OD every 10 s with the legacy calibration; above target, pulse medium in
/// and waste out. Thermostat: proportional heating towards 30 °C.
#[test]
fn closed_loop_turbidostat_holds_od_for_24_hours() {
    let clock = VirtualClock::new(START);
    let sim = growing(SimBuilder::new(clock.clone()).seed(7), 2).build();
    let p = PhysicsParams::default();
    // The test thread is the one virtual-time participant; sleeping lets the
    // clock jump.
    let _me = clock.participant("controller");
    clock.set_auto_advance(true);
    let real = Instant::now();

    let mut slot = open(&sim, Slot::M0);
    slot.init().unwrap();
    let target = 0.5;
    let target_temp = 30.0;
    sim.set_od(Slot::M0, 0.1);
    let mut max_temp = 0.0f64;
    let mut worst_dev = 0.0f64;
    let mut pulses = 0u32;
    let end = MonoTime::ZERO + secs(24 * 3600);
    while clock.now() < end {
        // Thermostat (heater capped at 0.4 -> 35 degC at most).
        let t = ir(&mut slot);
        max_temp = max_temp.max(t);
        let duty = ((target_temp - t) * 0.5).clamp(0.0, 0.4);
        slot.set_output(Output::Heat, duty).unwrap();
        // Turbidostat.
        let od = measure_od(&mut slot, &p);
        if od > target {
            pulses += 1;
            slot.set_pump(PumpId::P1, PumpDrive::Forward).unwrap();
            slot.set_pump(PumpId::P2, PumpDrive::Forward).unwrap();
            clock.sleep(Duration::from_millis(250)); // 1 ml
            slot.set_pump(PumpId::P1, PumpDrive::Off).unwrap();
            slot.set_pump(PumpId::P2, PumpDrive::Off).unwrap();
        }
        clock.sleep(secs(10));
        // After the initial 3 h of start-up growth, the true OD must hug the target.
        if clock.now() > MonoTime::ZERO + secs(3 * 3600) {
            let truth = sim.snapshot(Slot::M0).unwrap().od;
            worst_dev = worst_dev.max((truth - target).abs());
        }
    }
    slot.all_off().unwrap();
    let snap = sim.snapshot(Slot::M0).unwrap();
    assert!(worst_dev < 0.06, "worst deviation from the target: {worst_dev}");
    assert!((snap.od - target).abs() < 0.06, "final OD {}", snap.od);
    assert!(pulses > 100, "controller never worked: {pulses} pulses");
    assert!(max_temp < 31.5 && (snap.temp_c - target_temp).abs() < 1.0, "temperature {} (max {max_temp})", snap.temp_c);
    // The untouched neighbour just grew.
    assert!(sim.snapshot(Slot::M1).unwrap().od > 3.0);
    assert!(clock.now() >= end);
    assert!(real.elapsed() < Duration::from_secs(20), "took {:?} of real time", real.elapsed());
}

// ---------------------------------------------------------------------------
// Fault injection: one test per hook
// ---------------------------------------------------------------------------

#[test]
fn fault_absent_and_moved_device() {
    let (_c, sim) = setup(2);
    let mut m0 = open(&sim, Slot::M0);
    let mut m4 = open(&sim, Slot::M4);
    let id = m0.read_device_id().unwrap();
    // Unplugged: probe says empty, everything else NoDevice.
    let key = sim.unplug(Slot::M0).unwrap();
    assert!(!m0.probe().unwrap());
    assert!(matches!(m0.read_device_id(), Err(BackendError::NoDevice { .. })));
    assert!(matches!(m0.set_output(Output::Stir, 0.5), Err(BackendError::NoDevice { .. })));
    assert!(matches!(m0.read_temperature(TempSensor::Ir), Err(BackendError::NoDevice { .. })));
    assert_eq!(sim.slot_of(key), None);
    // Plugged in elsewhere: the device (and its state) travels.
    sim.set_od(Slot::M1, 0.9);
    sim.plug_existing(key, Slot::M4);
    assert!(m4.probe().unwrap());
    assert_eq!(m4.read_device_id().unwrap(), id);
    assert_eq!(sim.slot_of(key), Some(Slot::M4));
    sim.move_reactor(Slot::M4, Slot::M6);
    assert!(!m4.probe().unwrap());
    assert!(open(&sim, Slot::M6).probe().unwrap());
    assert_eq!(sim.reactor_in(Slot::M6), Some(key));
    // New hardware appears.
    sim.plug(Slot::M7, ReactorConfig::with_id("12345"));
    assert_eq!(open(&sim, Slot::M7).read_device_id().unwrap().as_str(), "12345");
}

#[test]
fn fault_duplicate_and_unreadable_ids() {
    let (_c, sim) = setup(2);
    let mut m0 = open(&sim, Slot::M0);
    let mut m1 = open(&sim, Slot::M1);
    let id0 = m0.read_device_id().unwrap();
    sim.set_device_id(Slot::M1, id0.clone());
    assert_eq!(m1.read_device_id().unwrap(), id0);
    sim.set_id_unreadable(Slot::M1, true);
    assert!(m1.probe().unwrap(), "probe still works");
    assert!(matches!(m1.read_device_id(), Err(BackendError::Bus { .. })));
    sim.set_id_unreadable(Slot::M1, false);
    assert_eq!(m1.read_device_id().unwrap(), id0);
    // Duplicates can also be configured up front.
    let clock = VirtualClock::new(START);
    let sim2 = SimBuilder::new(clock)
        .reactor(Slot::M2, ReactorConfig::with_id("777"))
        .reactor(Slot::M3, ReactorConfig::with_id("777"))
        .build();
    assert_eq!(open(&sim2, Slot::M2).read_device_id().unwrap(), open(&sim2, Slot::M3).read_device_id().unwrap());
    assert_eq!(DeviceId::new("777").unwrap().as_str(), "777");
}

#[test]
fn fault_fail_next_n_operations() {
    let (_c, sim) = setup(2);
    let mut m0 = open(&sim, Slot::M0);
    let mut m1 = open(&sim, Slot::M1);
    // Bus failures: exactly N, other slots unaffected.
    sim.fail_next(Slot::M0, 2, FailKind::Bus, None);
    assert!(matches!(m0.read_temperature(TempSensor::Ir), Err(BackendError::Bus { .. })));
    assert!(m1.read_temperature(TempSensor::Ir).is_ok());
    assert!(matches!(m0.set_output(Output::Stir, 0.5), Err(BackendError::Bus { .. })));
    assert!(m0.read_temperature(TempSensor::Ir).is_ok());
    // The failed set_output did not take effect.
    assert_eq!(sim.output_raw(Slot::M0, Output::Stir), Some(0));
    // Timeouts.
    sim.fail_next(Slot::M0, 1, FailKind::Timeout, None);
    assert!(matches!(m0.power_lost(), Err(BackendError::Timeout { .. })));
    assert_eq!(m0.power_lost(), Ok(false));
    // NACKs: NoDevice; a probe reads them as "empty".
    sim.fail_next(Slot::M0, 2, FailKind::Nack, None);
    assert!(!m0.probe().unwrap());
    assert!(matches!(m0.read_device_id(), Err(BackendError::NoDevice { .. })));
    assert!(m0.probe().unwrap());
    // Targeted at one operation kind: others pass and do not consume.
    sim.fail_next(Slot::M0, 1, FailKind::Bus, Some(OpKind::SetPump));
    assert!(m0.read_temperature(TempSensor::Ir).is_ok());
    assert!(m0.set_output(Output::Stir, 0.1).is_ok());
    assert!(m0.set_pump(PumpId::P1, PumpDrive::Forward).is_err());
    assert!(m0.set_pump(PumpId::P1, PumpDrive::Forward).is_ok());
    // Cancel.
    sim.fail_next(Slot::M0, 5, FailKind::Bus, None);
    sim.fail_next(Slot::M0, 0, FailKind::Bus, None);
    assert!(m0.probe().unwrap());
    // Failures are visible in the bus counters.
    let h = sim.bus_health();
    assert!(h.failed_bursts >= 5 && h.last_error.is_some());
    assert_eq!(h.state, BusState::Ok);
}

#[test]
fn fault_bus_jam_is_slot_scoped() {
    let (c, sim) = setup(2);
    let mut m0 = open(&sim, Slot::M0);
    let mut m1 = open(&sim, Slot::M1);
    sim.set_bus_jam(Slot::M0, true);
    for _ in 0..2 {
        assert!(matches!(m0.probe(), Err(BackendError::BusJam { .. })));
    }
    assert!(matches!(m0.set_output(Output::Heat, 0.0), Err(BackendError::BusJam { .. })));
    // The neighbour keeps working.
    assert!(m1.probe().unwrap());
    assert!(m1.read_temperature(TempSensor::Ir).is_ok());
    let h = sim.bus_health();
    assert_eq!(h.mux_resets, 3);
    assert_eq!(h.state, BusState::Degraded);
    assert!(h.last_error.unwrap().contains("M0"));
    sim.set_bus_jam(Slot::M0, false);
    assert!(m0.probe().unwrap());
    c.advance(secs(6));
    assert_eq!(sim.bus_health().state, BusState::Ok);
    assert_eq!(sim.bus_health().mux_resets, 3);
}

#[test]
fn emergency_off_switches_pwm_outputs_off_and_fails_when_jammed() {
    let (_c, sim) = setup(1);
    let mut m0 = open(&sim, Slot::M0);
    m0.set_output(Output::Heat, 0.4).unwrap();
    m0.set_output(Output::Uv, 0.2).unwrap();
    m0.emergency_off().unwrap();
    assert_eq!(sim.output_level(Slot::M0, Output::Heat), Some(0.0));
    assert_eq!(sim.output_level(Slot::M0, Output::Uv), Some(0.0));
    assert_eq!(sim.op_count(Slot::M0, OpKind::EmergencyOff), 1);
    m0.set_output(Output::Heat, 0.4).unwrap();
    sim.set_bus_jam(Slot::M0, true);
    assert!(matches!(m0.emergency_off(), Err(BackendError::BusJam { .. })));
    sim.set_bus_jam(Slot::M0, false);
    let h = sim.output_level(Slot::M0, Output::Heat).unwrap();
    assert!((h - 0.4).abs() < 1e-3, "unreachable: still heating ({h})");
}

#[test]
fn watchdog_power_model_cuts_and_restores_power() {
    let clock = VirtualClock::new(START);
    let sim = SimBuilder::new(clock.clone())
        .seed(1)
        .first_n(1)
        .watchdog_powers_reactors(Duration::from_millis(1500))
        .build();
    let mut m0 = open(&sim, Slot::M0);
    sim.set_watchdog_pin(true).unwrap();
    m0.set_output(Output::Heat, 1.0).unwrap();
    clock.advance(Duration::from_millis(1400));
    assert!(sim.snapshot(Slot::M0).unwrap().powered);
    sim.set_watchdog_pin(false).unwrap();
    clock.advance(Duration::from_millis(1600));
    assert!(!sim.snapshot(Slot::M0).unwrap().powered);
    assert_eq!(sim.output_level(Slot::M0, Output::Heat), Some(0.0), "heater off without power");
    assert!(matches!(m0.probe(), Err(BackendError::BusJam { .. })));
    sim.set_watchdog_pin(true).unwrap();
    assert!(sim.snapshot(Slot::M0).unwrap().powered);
    assert!(m0.power_lost().unwrap());
    m0.init().unwrap();
    assert!(!m0.power_lost().unwrap());
}

#[test]
fn fault_bus_unusable_and_recovery() {
    let (c, sim) = setup(1);
    let mut m0 = open(&sim, Slot::M0);
    sim.set_bus_unusable(true);
    assert!(matches!(m0.probe(), Err(BackendError::Mux { .. })));
    assert!(matches!(sim.recover_bus(), Err(BackendError::Mux { .. })));
    let h = sim.bus_health();
    assert_eq!(h.state, BusState::Degraded);
    assert_eq!(h.unusable_for, Some(Duration::ZERO));
    c.advance(secs(11));
    assert_eq!(sim.bus_health().unusable_for, Some(secs(11)));
    assert_eq!(sim.bus_health().state, BusState::Fault);
    sim.set_bus_unusable(false);
    assert!(sim.recover_bus().is_ok());
    assert!(m0.probe().unwrap());
    let h = sim.bus_health();
    assert_eq!((h.state, h.unusable_for), (BusState::Ok, None));
    assert!(h.mux_resets >= 2);
}

#[test]
fn fault_power_cycle_resets_chips() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    s.init().unwrap();
    assert_eq!(s.power_lost(), Ok(false));
    s.set_output(Output::Led(Led::A), 0.7).unwrap();
    s.set_output(Output::Heat, 0.2).unwrap();
    s.set_pump(PumpId::P3, PumpDrive::Forward).unwrap();
    sim.power_cycle(Slot::M0);
    assert_eq!(s.power_lost(), Ok(true));
    assert_eq!(s.power_lost(), Ok(true), "sticky until init");
    assert_eq!(sim.output_raw(Slot::M0, Output::Led(Led::A)), Some(0));
    assert_eq!(sim.output_raw(Slot::M0, Output::Heat), Some(0));
    assert_eq!(sim.pump_drive(Slot::M0, PumpId::P3), Some(PumpDrive::Off));
    s.init().unwrap();
    assert_eq!(s.power_lost(), Ok(false));
}

#[test]
fn fault_unpowered_reactor_jams_the_bus() {
    let (_c, sim) = setup(2);
    let mut m0 = open(&sim, Slot::M0);
    let mut m1 = open(&sim, Slot::M1);
    m0.set_output(Output::Heat, 0.3).unwrap();
    sim.set_powered(Slot::M0, false);
    assert!(matches!(m0.probe(), Err(BackendError::BusJam { .. })));
    assert!(m1.probe().unwrap());
    assert!(!sim.snapshot(Slot::M0).unwrap().powered);
    assert_eq!(sim.output_raw(Slot::M0, Output::Heat), Some(0), "heater is dead");
    sim.set_powered(Slot::M0, true);
    assert!(m0.probe().unwrap());
    assert_eq!(m0.power_lost(), Ok(true));
}

#[test]
fn fault_sensor_stuck_fixed_garbage_and_failing() {
    let (c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    s.set_output(Output::Heat, 0.4).unwrap();
    c.advance(secs(60));
    let before = ir(&mut s);
    // Stuck (stale): the value freezes while the truth moves on.
    sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Stuck));
    c.advance(secs(600));
    let frozen = ir(&mut s);
    assert!((frozen - before).abs() < 0.2, "{before} {frozen}");
    c.advance(secs(600));
    assert_eq!(ir(&mut s), frozen);
    assert!(sim.snapshot(Slot::M0).unwrap().temp_c > frozen + 3.0);
    // The other sensors are unaffected.
    assert!(s.read_temperature(TempSensor::Internal).unwrap() > 26.0);
    // Implausible constants.
    sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Fixed(150.0)));
    assert_eq!(ir(&mut s), 150.0);
    sim.set_sensor_fault(Slot::M0, TempSensor::External, Some(SensorFault::Fixed(-40.0)));
    assert_eq!(s.read_temperature(TempSensor::External).unwrap(), -40.0);
    // Garbage.
    sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Garbage { min: -50.0, max: 200.0 }));
    let xs: Vec<f64> = (0..20).map(|_| ir(&mut s)).collect();
    assert!(xs.iter().all(|x| (-50.0..200.0).contains(x)));
    assert!(xs.iter().any(|x| *x != xs[0]));
    // Failing reads.
    sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Fail(FailKind::Bus)));
    assert!(matches!(s.read_temperature(TempSensor::Ir), Err(BackendError::Bus { .. })));
    sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Fail(FailKind::Timeout)));
    assert!(matches!(s.read_temperature(TempSensor::Ir), Err(BackendError::Timeout { .. })));
    // Healthy again.
    for sensor in [TempSensor::Ir, TempSensor::External] {
        sim.set_sensor_fault(Slot::M0, sensor, None);
    }
    let t = ir(&mut s);
    assert!(t > 28.0 && t < 40.0, "{t}");
}

#[test]
fn fault_spectrum_faults() {
    let (_c, sim) = setup(1);
    let mut s = open(&sim, Slot::M0);
    let shot = SpectrumShot { bands: vec![Band::Clear, Band::Nm410], gain: 1, steps: 100 };
    sim.set_spectrum_fault(Slot::M0, Some(SpectrumFault::Stuck(1234)));
    let r = s.read_spectrum(&shot).unwrap();
    assert_eq!((r.counts, r.saturated), (vec![1234, 1234], false));
    sim.set_spectrum_fault(Slot::M0, Some(SpectrumFault::Saturated));
    let r = s.read_spectrum(&shot).unwrap();
    assert_eq!((r.counts, r.saturated), (vec![65535, 65535], true));
    sim.set_spectrum_fault(Slot::M0, Some(SpectrumFault::Garbage));
    let a = s.read_spectrum(&shot).unwrap().counts;
    let b = s.read_spectrum(&shot).unwrap().counts;
    assert_ne!(a, b);
    sim.set_spectrum_fault(Slot::M0, Some(SpectrumFault::Fail(FailKind::Bus)));
    assert!(matches!(s.read_spectrum(&shot), Err(BackendError::Bus { .. })));
    sim.set_spectrum_fault(Slot::M0, None);
    assert!(s.read_spectrum(&shot).unwrap().counts[0] < 100);
}

#[test]
fn fault_led_detection_ambiguous() {
    let clock = VirtualClock::new(START);
    let cfg = ReactorConfig { led_version: LedVersion::V2, ..Default::default() };
    let sim = SimBuilder::new(clock).reactor(Slot::M0, cfg).build();
    let mut s = open(&sim, Slot::M0);
    sim.set_led_detection_ambiguous(Slot::M0, true);
    let i = s.init().unwrap();
    assert_eq!((i.led_version, i.led_version_guessed), (LedVersion::V1, true));
    sim.set_led_detection_ambiguous(Slot::M0, false);
    let i = s.init().unwrap();
    assert_eq!((i.led_version, i.led_version_guessed), (LedVersion::V2, false));
}

/// Runs `f` on a virtual-time participant thread that is registered before
/// this function returns.
fn on_participant<T: Send + 'static>(
    clock: &Arc<VirtualClock>,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    let c = clock.clone();
    let h = std::thread::spawn(move || {
        let _p = c.participant("executor");
        tx.send(()).unwrap();
        f()
    });
    rx.recv().unwrap();
    h
}

#[test]
fn fault_slow_operations_take_clock_time() {
    let (clock, sim) = setup(1);
    sim.set_slow(Slot::M0, secs(3), Some(2));
    let c = clock.clone();
    let mut s = open(&sim, Slot::M0);
    let h = on_participant(&clock, move || {
        let t0 = c.now();
        s.probe().unwrap();
        let d1 = c.now() - t0;
        s.probe().unwrap();
        let d2 = c.now() - t0;
        s.probe().unwrap(); // the slow phase is over
        (d1, d2, c.now() - t0)
    });
    clock.run_until(MonoTime::ZERO + secs(100));
    let (d1, d2, d3) = h.join().unwrap();
    assert_eq!((d1, d2, d3), (secs(3), secs(6), secs(6)));
    // Until cleared.
    sim.set_slow(Slot::M0, secs(1), None);
    sim.set_slow(Slot::M0, Duration::ZERO, None);
    let mut s = open(&sim, Slot::M0);
    let t0 = clock.now();
    s.probe().unwrap();
    assert_eq!(clock.now(), t0);
}

#[test]
fn fault_hang_until_timeout_or_release() {
    let (clock, sim) = setup(2);
    // (a) Hang with a timeout: the op fails with Timeout after 4 s.
    sim.hang(Slot::M0, HangSpec { ops: Some(1), timeout: Some(secs(4)) });
    let mut s = open(&sim, Slot::M0);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let t0 = c.now();
        let r = s.read_temperature(TempSensor::Ir);
        let took = c.now() - t0;
        // Only one op was hung; the next one is fine.
        let next = s.read_temperature(TempSensor::Ir).is_ok();
        (r, took, next)
    });
    clock.run_until(MonoTime::ZERO + secs(10));
    let (r, took, next) = h.join().unwrap();
    assert!(matches!(r, Err(BackendError::Timeout { .. })), "{r:?}");
    assert_eq!(took, secs(4));
    assert!(next);

    // (b) Hang until released: the op completes, normally, after the release.
    sim.hang(Slot::M1, HangSpec { ops: None, timeout: None });
    let mut s1 = open(&sim, Slot::M1);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let r = s1.probe();
        (r, c.now())
    });
    // With nothing else going on the participant sits blocked forever: a
    // stall, not a time jump.
    let t = clock.run_until(MonoTime::ZERO + secs(1000));
    assert_eq!(t, MonoTime::ZERO + secs(10), "time must not jump while an op hangs");
    assert!(clock.is_stalled());
    sim.release_hangs(Slot::M1);
    let (r, at) = h.join().unwrap();
    assert_eq!(r, Ok(true));
    assert_eq!(at, MonoTime::ZERO + secs(10));
}

#[test]
fn nominal_latency_makes_operations_take_hardware_time() {
    let clock = VirtualClock::new(START);
    let sim = SimBuilder::new(clock.clone()).first_n(1).nominal_latency(true).build();
    let mut s = open(&sim, Slot::M0);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let t0 = c.now();
        s.init().unwrap();
        let init = c.now() - t0;
        let t1 = c.now();
        s.read_spectrum(&SpectrumShot { bands: vec![Band::Clear], gain: 1, steps: 255 }).unwrap();
        (init, c.now() - t1)
    });
    clock.run_until(MonoTime::ZERO + secs(100));
    let (init, spectrum) = h.join().unwrap();
    assert_eq!(init, Duration::from_millis(1500));
    // (255 + 1) * 2.78 ms + 0.2 s = 0.91168 s
    assert!((spectrum.as_secs_f64() - 0.91168).abs() < 1e-3, "{spectrum:?}");
}

#[test]
fn many_reactors_on_many_threads_are_deterministic() {
    fn run() -> Vec<(usize, u64)> {
        let clock = VirtualClock::new(START);
        let sim = SimBuilder::new(clock.clone()).seed(11).first_n(4).build();
        let p = PhysicsParams::default();
        let mut hs = Vec::new();
        for i in 0..4 {
            let mut s = open(&sim, Slot::from_index(i).unwrap());
            let c = clock.clone();
            let p = p.clone();
            sim.set_od(Slot::from_index(i).unwrap(), 0.2 + 0.1 * i as f64);
            hs.push(on_participant(&clock, move || {
                let mut last = 0.0;
                for _ in 0..50 {
                    last = measure_od(&mut s, &p);
                    c.sleep(secs(60));
                }
                (i, last.to_bits())
            }));
        }
        clock.run_until(MonoTime::ZERO + secs(100_000));
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    }
    assert_eq!(run(), run());
}

#[test]
fn a_blank_vial_stays_blank_and_can_be_inoculated() {
    use chibio_api::backend::Backend;
    let (c, sim) = {
        let clock = VirtualClock::new(START);
        let sim = SimBuilder::new(clock.clone()).seed(5).first_n(1).build();
        (clock, sim)
    };
    let mut s = open(&sim, Slot::M0);
    let p = PhysicsParams::default();
    s.init().unwrap();
    assert_eq!(sim.snapshot(Slot::M0).unwrap().od, 0.0);
    c.advance(secs(24 * 3600));
    assert_eq!(sim.snapshot(Slot::M0).unwrap().od, 0.0, "no growth from 0");
    let od = measure_od(&mut s, &p);
    assert!(od.abs() < 0.02, "{od}");
    sim.sim_set_od(Slot::M0, 0.2).unwrap();
    assert_eq!(sim.snapshot(Slot::M0).unwrap().od, 0.2);
    assert!(sim.sim_set_od(Slot::M0, -1.0).is_err());
    assert!(sim.sim_set_od(Slot::M3, 0.2).is_err());
}
