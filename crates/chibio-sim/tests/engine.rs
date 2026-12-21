//! The fault engine behind `Backend::fault_inject`: schedules, accounting,
//! the kinds of FAULT-TEST-PLAN.md §4.1, targets, composition and pump on-time totals.
//! All on a virtual clock.

use std::sync::Arc;
use std::time::Duration;

use chibio_api::backend::{Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor};
use chibio_api::fault::{
    Burst, FailKind, FaultId, FaultKind, FaultPhase, FaultSpec, FaultTarget, OpKind, Schedule, SensorFault,
    SpectrumFault,
};
use chibio_api::ids::{Band, Output, PumpId, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, VirtualClock};
use chibio_sim::{ReactorConfig, SimBackend, SimBuilder, SimSlot};

const START: EpochMs = EpochMs(1_800_000_000_000);

fn secs(s: u64) -> Duration {
    Duration::from_secs(s)
}

fn ms(s: u64) -> Duration {
    Duration::from_millis(s)
}

fn setup_seed(n: usize, seed: u64) -> (Arc<VirtualClock>, SimBackend) {
    let clock = VirtualClock::new(START);
    let sim = (0..n)
        .fold(SimBuilder::new(clock.clone()).seed(seed), |b, i| {
            b.reactor(Slot::from_index(i).unwrap(), ReactorConfig { initial_od: 0.5, ..ReactorConfig::default() })
        })
        .build();
    (clock, sim)
}

fn setup(n: usize) -> (Arc<VirtualClock>, SimBackend) {
    setup_seed(n, 7)
}

fn wait(clock: &VirtualClock, d: Duration) {
    clock.advance_to(clock.now() + d);
}

fn open(sim: &SimBackend, slot: Slot) -> SimSlot {
    sim.open_slot(slot).unwrap()
}

fn on_slot(slot: Slot, kind: FaultKind, schedule: Schedule) -> FaultSpec {
    FaultSpec::new(FaultTarget::Slot { slot }, kind).with_schedule(schedule)
}

fn bus_fail(failure: FailKind, only: Option<OpKind>) -> FaultKind {
    FaultKind::Fail { failure, only }
}

fn info(sim: &SimBackend, id: FaultId) -> (FaultPhase, u32) {
    let a = sim.fault_list().unwrap().into_iter().find(|f| f.id == id).expect("listed");
    (a.phase, a.hits)
}

fn shot() -> SpectrumShot {
    SpectrumShot { bands: vec![Band::Clear, Band::Nm550], gain: 1, steps: 255 }
}

// ---------------------------------------------------------------------------
// Schedules
// ---------------------------------------------------------------------------

#[test]
fn start_after_and_duration_window() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let sch = Schedule { start_after: secs(10), duration: Some(secs(5)), ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Bus, None), sch)).unwrap();
    assert_eq!(info(&sim, id), (FaultPhase::Pending, 0));
    assert!(m.probe().unwrap());
    wait(&clock, secs(10));
    assert_eq!(info(&sim, id).0, FaultPhase::Active);
    assert!(matches!(m.probe(), Err(BackendError::Bus { .. })));
    assert!(matches!(m.probe(), Err(BackendError::Bus { .. })));
    assert_eq!(info(&sim, id), (FaultPhase::Active, 2));
    wait(&clock, secs(5));
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 2));
    assert!(m.probe().unwrap());
    // Still listed until cleared; clearing reports how many went.
    assert_eq!(sim.fault_clear(Some(id)).unwrap(), 1);
    assert_eq!(sim.fault_clear(Some(id)).unwrap(), 0);
    assert!(sim.fault_list().unwrap().is_empty());
}

#[test]
fn burst_alternates_on_and_off() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let sch = Schedule { burst: Some(Burst { on: secs(2), off: secs(3) }), ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Bus, None), sch)).unwrap();
    let mut seen = Vec::new();
    for _ in 0..12 {
        seen.push(m.probe().is_err());
        wait(&clock, secs(1));
    }
    // on 0-2, off 2-5, on 5-7, off 7-10, on 10-12.
    let want = [true, true, false, false, false, true, true, false, false, false, true, true];
    assert_eq!(seen, want);
    assert_eq!(info(&sim, id).1, 6, "one hit per failed operation");
}

#[test]
fn burst_phase_reporting() {
    let (clock, sim) = setup(1);
    let sch = Schedule { burst: Some(Burst { on: secs(2), off: secs(3) }), ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Bus, None), sch)).unwrap();
    assert_eq!(info(&sim, id).0, FaultPhase::Active);
    wait(&clock, secs(2));
    assert_eq!(info(&sim, id).0, FaultPhase::Idle);
    wait(&clock, secs(3));
    assert_eq!(info(&sim, id).0, FaultPhase::Active);
}

#[test]
fn count_limits_hits_and_finishes() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let id = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Timeout, Some(OpKind::SetPump)), Schedule::next(2))).unwrap();
    // Other operations pass and are not counted.
    assert!(m.read_temperature(TempSensor::Ir).is_ok());
    assert_eq!(info(&sim, id), (FaultPhase::Active, 0));
    assert!(matches!(m.set_pump(PumpId::P1, PumpDrive::Forward), Err(BackendError::Timeout { .. })));
    assert!(matches!(m.set_pump(PumpId::P1, PumpDrive::Forward), Err(BackendError::Timeout { .. })));
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 2));
    assert!(m.set_pump(PumpId::P1, PumpDrive::Forward).is_ok());
    assert_eq!(sim.pump_drive(Slot::M0, PumpId::P1), Some(PumpDrive::Forward));
}

fn failure_pattern(seed: u64, with_other_fault: bool) -> (Vec<bool>, Vec<f64>) {
    let (clock, sim) = setup_seed(1, seed);
    let mut m = open(&sim, Slot::M0);
    let sch = Schedule::with_probability(0.3);
    let id = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Bus, Some(OpKind::ReadSpectrum)), sch)).unwrap();
    if with_other_fault {
        // Installing more faults must not disturb the physics noise.
        sim.fault_inject(on_slot(Slot::M0, FaultKind::Slow { delay: Duration::ZERO }, Schedule::with_probability(0.5))).unwrap();
    }
    let mut hits = Vec::new();
    let mut temps = Vec::new();
    for _ in 0..200 {
        hits.push(m.read_spectrum(&shot()).is_err());
        temps.push(m.read_temperature(TempSensor::Ir).unwrap());
        wait(&clock, secs(1));
    }
    let n = hits.iter().filter(|h| **h).count() as u32;
    assert_eq!(info(&sim, id).1, n);
    (hits, temps)
}

#[test]
fn probability_is_seeded_and_separate_from_physics_noise() {
    let (a, ta) = failure_pattern(1, false);
    let (b, _) = failure_pattern(1, false);
    let (c, _) = failure_pattern(2, false);
    assert_eq!(a, b, "same seed, same hits");
    assert_ne!(a, c, "different seed, different hits");
    let n = a.iter().filter(|h| **h).count();
    assert!((30..=90).contains(&n), "{n} of 200 at p = 0.3");
    let (_, tb) = failure_pattern(1, true);
    assert_eq!(ta, tb, "physics noise is unaffected by the faults' randomness");
}

#[test]
fn probability_applies_per_phase_for_state_faults() {
    let (clock, sim) = setup(1);
    let sch = Schedule { burst: Some(Burst { on: secs(1), off: secs(1) }), probability: 0.5, ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, FaultKind::Jam, sch)).unwrap();
    wait(&clock, secs(200));
    let (_, hits) = info(&sim, id);
    assert!((30..=70).contains(&hits), "{hits} switch-ons in 100 on-phases");
}

#[test]
fn state_fault_count_finishes_after_the_last_phase() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let sch = Schedule { burst: Some(Burst { on: secs(1), off: secs(1) }), count: Some(2), ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, FaultKind::Jam, sch)).unwrap();
    assert!(matches!(m.probe(), Err(BackendError::BusJam { .. })));
    wait(&clock, secs(2)); // second on-phase
    assert_eq!(info(&sim, id), (FaultPhase::Active, 2));
    assert!(matches!(m.probe(), Err(BackendError::BusJam { .. })));
    wait(&clock, secs(1));
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 2));
    wait(&clock, secs(10));
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 2));
    assert!(m.probe().unwrap());
}

// ---------------------------------------------------------------------------
// New kinds
// ---------------------------------------------------------------------------

#[test]
fn applied_but_failed_takes_effect_but_reports_failure() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let id = sim
        .fault_inject(on_slot(Slot::M0, FaultKind::AppliedButFailed { only: Some(OpKind::SetOutput) }, Schedule::next(1)))
        .unwrap();
    assert!(m.set_pump(PumpId::P2, PumpDrive::Forward).is_ok(), "other ops are not touched");
    assert!(matches!(m.set_output(Output::Stir, 0.5), Err(BackendError::Bus { .. })));
    assert!(sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.49, "the write happened");
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 1));
    assert!(m.set_output(Output::Stir, 0.25).is_ok());
    // Without `only` it matches the writes, not the reads.
    sim.fault_inject(on_slot(Slot::M0, FaultKind::AppliedButFailed { only: None }, Schedule::always())).unwrap();
    assert!(m.read_temperature(TempSensor::Ir).is_ok());
    assert!(m.set_pump(PumpId::P1, PumpDrive::Reverse).is_err());
    assert_eq!(sim.pump_drive(Slot::M0, PumpId::P1), Some(PumpDrive::Reverse));
}

#[test]
fn sensor_offset_and_noise() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let t0 = m.read_temperature(TempSensor::Ir).unwrap();
    let off = sim.fault_inject(on_slot(Slot::M0, FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Offset { delta: 5.0 } }, Schedule::always())).unwrap();
    let t1 = m.read_temperature(TempSensor::Ir).unwrap();
    assert!((t1 - t0 - 5.0).abs() < 0.5, "{t0} {t1}");
    // Other sensors are untouched.
    let b = m.read_temperature(TempSensor::Internal).unwrap();
    assert!((b - t0).abs() < 3.0);
    sim.fault_clear(Some(off)).unwrap();
    let t2 = m.read_temperature(TempSensor::Ir).unwrap();
    assert!((t2 - t0).abs() < 0.5);
    sim.fault_inject(on_slot(Slot::M0, FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Noise { sd: 2.0 } }, Schedule::always())).unwrap();
    let xs: Vec<f64> = (0..400).map(|_| m.read_temperature(TempSensor::Ir).unwrap()).collect();
    let mean = xs.iter().sum::<f64>() / xs.len() as f64;
    let sd = (xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / xs.len() as f64).sqrt();
    assert!((sd - 2.0).abs() < 0.4, "sd {sd}");
    assert!((mean - t0).abs() < 0.5);
}

#[test]
fn sensor_faults_compose_replace_then_add() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let k = |f| FaultKind::Sensor { sensor: TempSensor::Ir, fault: f };
    let fixed = sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Fixed { value: 40.0 }), Schedule::always())).unwrap();
    sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Offset { delta: 1.0 }), Schedule::always())).unwrap();
    assert!((m.read_temperature(TempSensor::Ir).unwrap() - 41.0).abs() < 0.03);
    // A later replacing fault wins over an earlier one.
    sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Fixed { value: 50.0 }), Schedule::always())).unwrap();
    assert!((m.read_temperature(TempSensor::Ir).unwrap() - 51.0).abs() < 0.03);
    // Fail beats everything, and clearing one fault leaves the others.
    let fail = sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Fail { failure: FailKind::Bus }), Schedule::always())).unwrap();
    assert!(m.read_temperature(TempSensor::Ir).is_err());
    sim.fault_clear(Some(fail)).unwrap();
    sim.fault_clear(Some(fixed)).unwrap();
    assert!((m.read_temperature(TempSensor::Ir).unwrap() - 51.0).abs() < 0.03);
}

#[test]
fn stuck_sensor_does_not_accumulate_an_offset() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let k = |f| FaultKind::Sensor { sensor: TempSensor::Ir, fault: f };
    let t0 = m.read_temperature(TempSensor::Ir).unwrap();
    sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Stuck), Schedule::always())).unwrap();
    sim.fault_inject(on_slot(Slot::M0, k(SensorFault::Offset { delta: 2.0 }), Schedule::always())).unwrap();
    for _ in 0..5 {
        assert!((m.read_temperature(TempSensor::Ir).unwrap() - (t0 + 2.0)).abs() < 0.05);
    }
}

#[test]
fn spectrum_scale_and_dark() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    m.set_output(Output::Laser650, 1.0).unwrap();
    let base = m.read_spectrum(&shot()).unwrap();
    assert!(base.counts[0] > 1000, "{base:?}");
    let half = sim.fault_inject(on_slot(Slot::M0, FaultKind::Spectrum { fault: SpectrumFault::Scale { factor: 0.5 } }, Schedule::always())).unwrap();
    let r = m.read_spectrum(&shot()).unwrap();
    let ratio = r.counts[0] as f64 / base.counts[0] as f64;
    assert!((ratio - 0.5).abs() < 0.05, "{ratio}");
    let big = sim.fault_inject(on_slot(Slot::M0, FaultKind::Spectrum { fault: SpectrumFault::Scale { factor: 1.0e6 } }, Schedule::always())).unwrap();
    let r = m.read_spectrum(&shot()).unwrap();
    assert!(r.saturated && r.counts.iter().all(|c| *c == u16::MAX), "{r:?}");
    sim.fault_clear(Some(big)).unwrap();
    sim.fault_clear(Some(half)).unwrap();
    let dark = sim.fault_inject(on_slot(Slot::M0, FaultKind::Spectrum { fault: SpectrumFault::Dark }, Schedule::always())).unwrap();
    let r = m.read_spectrum(&shot()).unwrap();
    assert!(r.counts.iter().all(|c| *c == 0) && !r.saturated);
    sim.fault_clear(Some(dark)).unwrap();
    assert!(m.read_spectrum(&shot()).unwrap().counts[0] > 1000);
    // The old kinds, through the engine.
    sim.fault_inject(on_slot(Slot::M0, FaultKind::Spectrum { fault: SpectrumFault::Saturated }, Schedule::always())).unwrap();
    assert!(m.read_spectrum(&shot()).unwrap().saturated);
}

// ---------------------------------------------------------------------------
// Targets
// ---------------------------------------------------------------------------

#[test]
fn device_target_follows_a_moved_reactor_slot_target_stays() {
    let (_c, sim) = setup(2);
    let id0 = sim.snapshot(Slot::M0).unwrap().id;
    let dev = sim.fault_inject(FaultSpec::new(FaultTarget::Device { device: id0.clone() }, bus_fail(FailKind::Bus, None))).unwrap();
    let slotf = sim.fault_inject(FaultSpec::new(FaultTarget::Slot { slot: Slot::M1 }, FaultKind::Jam)).unwrap();
    let mut m0 = open(&sim, Slot::M0);
    let mut m1 = open(&sim, Slot::M1);
    let mut m5 = open(&sim, Slot::M5);
    assert!(m0.probe().is_err());
    assert!(m1.probe().is_err());
    assert!(!m5.probe().unwrap());
    sim.move_reactor(Slot::M0, Slot::M5);
    assert!(!m0.probe().unwrap(), "slot M0 is empty now");
    assert!(m5.probe().is_err(), "the fault moved with the device");
    // The slot fault stays with its connector: a reactor moved in suffers it.
    sim.fault_clear(Some(dev)).unwrap();
    sim.move_reactor(Slot::M5, Slot::M2);
    sim.move_reactor(Slot::M1, Slot::M5);
    assert!(m5.probe().unwrap());
    sim.move_reactor(Slot::M2, Slot::M1);
    assert!(matches!(m1.probe(), Err(BackendError::BusJam { .. })));
    sim.fault_clear(Some(slotf)).unwrap();
    assert!(m1.probe().unwrap());
    // Unknown device.
    let bad = FaultSpec::new(FaultTarget::Device { device: chibio_api::ids::DeviceId::new("nope").unwrap() }, FaultKind::Jam);
    assert!(matches!(sim.fault_inject(bad), Err(BackendError::InvalidArgument { .. })));
}

#[test]
fn bus_target_covers_every_slot_and_validation_applies() {
    let (_c, sim) = setup(3);
    sim.fault_inject(FaultSpec::new(FaultTarget::Bus, FaultKind::Jam)).unwrap();
    for s in [Slot::M0, Slot::M1, Slot::M2, Slot::M7] {
        assert!(matches!(open(&sim, s).probe(), Err(BackendError::BusJam { .. })), "{s}");
    }
    let bad = FaultSpec::new(FaultTarget::Bus, FaultKind::Unpowered);
    assert!(matches!(sim.fault_inject(bad), Err(BackendError::InvalidArgument { .. })));
}

// ---------------------------------------------------------------------------
// Reactor-level state
// ---------------------------------------------------------------------------

#[test]
fn unpowered_window_stops_heater_at_the_start_and_resets_chips_at_the_end() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    m.init().unwrap();
    m.set_output(Output::Heat, 1.0).unwrap();
    let sch = Schedule { start_after: secs(100), duration: Some(secs(50)), ..Schedule::always() };
    let id = sim.fault_inject(on_slot(Slot::M0, FaultKind::Unpowered, sch)).unwrap();
    wait(&clock, secs(100));
    // Nobody called the sim during the 100 s: the physics of the first 100 s
    // ran with the heater on, the heater switched off at t = 100 exactly.
    let hot = sim.snapshot(Slot::M0).unwrap();
    assert!(!hot.powered);
    assert_eq!(sim.output_raw(Slot::M0, Output::Heat), Some(0));
    assert!(matches!(m.probe(), Err(BackendError::BusJam { .. })));
    assert_eq!(info(&sim, id), (FaultPhase::Active, 1));
    wait(&clock, secs(50));
    let later = sim.snapshot(Slot::M0).unwrap();
    assert!(later.powered);
    // The heater's lag keeps warming the vial a little after the switch-off,
    // but far less than a heater that stayed on.
    let (clock_on, sim_on) = setup(1);
    let mut m_on = open(&sim_on, Slot::M0);
    m_on.init().unwrap();
    m_on.set_output(Output::Heat, 1.0).unwrap();
    wait(&clock_on, secs(150));
    let heated = sim_on.snapshot(Slot::M0).unwrap().temp_c;
    assert!(
        later.temp_c < heated - 0.5,
        "unpowered {} -> {}, heater on throughout {heated}",
        hot.temp_c,
        later.temp_c
    );
    assert_eq!(m.power_lost(), Ok(true));
    assert_eq!(info(&sim, id).0, FaultPhase::Finished);
    // The moment of the heater switching off is the fault start, not the
    // first call after it: temperature at t=100 is the same as when ticked
    // there.
    let (clock2, sim2) = setup(1);
    let mut m2 = open(&sim2, Slot::M0);
    m2.init().unwrap();
    m2.set_output(Output::Heat, 1.0).unwrap();
    let sch = Schedule { start_after: secs(100), duration: Some(secs(50)), ..Schedule::always() };
    sim2.fault_inject(on_slot(Slot::M0, FaultKind::Unpowered, sch)).unwrap();
    wait(&clock2, secs(100));
    let at100 = sim2.snapshot(Slot::M0).unwrap().temp_c;
    wait(&clock2, secs(1000));
    let (clock3, sim3) = setup(1);
    let mut m3 = open(&sim3, Slot::M0);
    m3.init().unwrap();
    m3.set_output(Output::Heat, 1.0).unwrap();
    sim3.fault_inject(on_slot(Slot::M0, FaultKind::Unpowered, Schedule { start_after: secs(100), duration: Some(secs(50)), ..Schedule::always() })).unwrap();
    wait(&clock3, secs(50));
    wait(&clock3, secs(50)); // two calls straddling the same instant
    assert!((sim3.snapshot(Slot::M0).unwrap().temp_c - at100).abs() < 1e-9);
}

#[test]
fn unplugged_window_replugs_into_the_same_slot() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let key = sim.reactor_in(Slot::M0).unwrap();
    let sch = Schedule { start_after: secs(5), duration: Some(secs(10)), ..Schedule::always() };
    sim.fault_inject(on_slot(Slot::M0, FaultKind::Unplugged, sch)).unwrap();
    assert!(m.probe().unwrap());
    wait(&clock, secs(5));
    assert!(!m.probe().unwrap());
    assert_eq!(sim.reactor_in(Slot::M0), None);
    wait(&clock, secs(10));
    assert!(m.probe().unwrap());
    assert_eq!(sim.reactor_in(Slot::M0), Some(key));
    // Clearing while unplugged plugs it back.
    let id = sim.fault_inject(on_slot(Slot::M0, FaultKind::Unplugged, Schedule::always())).unwrap();
    assert!(!m.probe().unwrap());
    sim.fault_clear(Some(id)).unwrap();
    assert!(m.probe().unwrap());
}

#[test]
fn power_cycle_is_one_shot_and_repeats_with_bursts() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    m.init().unwrap();
    m.set_output(Output::Stir, 0.5).unwrap();
    let id = sim.fault_inject(on_slot(Slot::M0, FaultKind::PowerCycle, Schedule { start_after: secs(3), ..Schedule::always() })).unwrap();
    assert_eq!(m.power_lost(), Ok(false));
    wait(&clock, secs(3));
    assert_eq!(m.power_lost(), Ok(true));
    assert_eq!(sim.output_raw(Slot::M0, Output::Stir), Some(0));
    assert_eq!(info(&sim, id), (FaultPhase::Finished, 1));
    m.init().unwrap();
    wait(&clock, secs(100));
    assert_eq!(m.power_lost(), Ok(false), "does not repeat");
    // With a burst pattern: every on-phase.
    let b = sim.fault_inject(on_slot(Slot::M0, FaultKind::PowerCycle, Schedule { burst: Some(Burst { on: secs(1), off: secs(9) }), ..Schedule::always() })).unwrap();
    m.init().unwrap();
    wait(&clock, secs(10));
    assert_eq!(m.power_lost(), Ok(true));
    assert_eq!(info(&sim, b).1, 2);
}

#[test]
fn overlapping_faults_of_one_kind_compose() {
    let (clock, sim) = setup(2);
    let mut m = open(&sim, Slot::M0);
    let a = sim.fault_inject(on_slot(Slot::M0, FaultKind::Jam, Schedule::for_duration(secs(10)))).unwrap();
    let b = sim.fault_inject(on_slot(Slot::M0, FaultKind::Jam, Schedule::for_duration(secs(20)))).unwrap();
    wait(&clock, secs(12)); // a is over, b is not
    assert!(matches!(m.probe(), Err(BackendError::BusJam { .. })));
    sim.fault_clear(Some(b)).unwrap();
    assert!(m.probe().unwrap());
    let _ = a;
    // Bus unusable twice, then one cleared.
    let u1 = sim.fault_inject(FaultSpec::new(FaultTarget::Bus, FaultKind::BusUnusable)).unwrap();
    let u2 = sim.fault_inject(FaultSpec::new(FaultTarget::Bus, FaultKind::BusUnusable)).unwrap();
    assert!(matches!(m.probe(), Err(BackendError::Mux { .. })));
    assert!(sim.recover_bus().is_err());
    sim.fault_clear(Some(u1)).unwrap();
    assert!(matches!(m.probe(), Err(BackendError::Mux { .. })));
    sim.fault_clear(Some(u2)).unwrap();
    assert!(m.probe().unwrap());
    assert!(sim.recover_bus().is_ok());
    // Two unpowered faults: power returns only when both are gone.
    let p1 = sim.fault_inject(on_slot(Slot::M0, FaultKind::Unpowered, Schedule::always())).unwrap();
    let p2 = sim.fault_inject(on_slot(Slot::M0, FaultKind::Unpowered, Schedule::always())).unwrap();
    sim.fault_clear(Some(p1)).unwrap();
    assert!(!sim.snapshot(Slot::M0).unwrap().powered);
    sim.fault_clear(Some(p2)).unwrap();
    assert!(sim.snapshot(Slot::M0).unwrap().powered);
    // Two failing faults: each counts its own hits only when it is reached.
    let f1 = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Bus, None), Schedule::next(1))).unwrap();
    let f2 = sim.fault_inject(on_slot(Slot::M0, bus_fail(FailKind::Timeout, None), Schedule::next(1))).unwrap();
    assert!(matches!(m.probe(), Err(BackendError::Bus { .. })));
    assert!(matches!(m.probe(), Err(BackendError::Timeout { .. })));
    assert!(m.probe().unwrap());
    assert_eq!((info(&sim, f1).1, info(&sim, f2).1), (1, 1));
}

#[test]
fn id_unreadable_and_led_ambiguous_through_the_engine() {
    let (_c, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let a = sim.fault_inject(on_slot(Slot::M0, FaultKind::IdUnreadable, Schedule::always())).unwrap();
    let b = sim.fault_inject(on_slot(Slot::M0, FaultKind::LedAmbiguous, Schedule::always())).unwrap();
    assert!(m.probe().unwrap());
    assert!(matches!(m.read_device_id(), Err(BackendError::Bus { .. })));
    assert!(m.init().unwrap().led_version_guessed);
    sim.fault_clear(None).unwrap();
    let _ = (a, b);
    assert!(m.read_device_id().is_ok());
    assert!(!m.init().unwrap().led_version_guessed);
}

// ---------------------------------------------------------------------------
// Slow and hang with schedules (on a participant thread)
// ---------------------------------------------------------------------------

fn on_participant<T: Send + 'static>(clock: &Arc<VirtualClock>, f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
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
fn slow_with_count_and_hang_with_timeout() {
    let (clock, sim) = setup(1);
    let slow = sim.fault_inject(on_slot(Slot::M0, FaultKind::Slow { delay: secs(3) }, Schedule::next(2))).unwrap();
    let mut s = open(&sim, Slot::M0);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let t0 = c.now();
        s.probe().unwrap();
        s.probe().unwrap();
        s.probe().unwrap();
        c.now() - t0
    });
    clock.run_until(MonoTime::ZERO + secs(100));
    assert_eq!(h.join().unwrap(), secs(6));
    assert_eq!(info(&sim, slow), (FaultPhase::Finished, 2));

    let hang = sim.fault_inject(on_slot(Slot::M0, FaultKind::Hang { timeout: Some(secs(4)) }, Schedule::next(1))).unwrap();
    let mut s = open(&sim, Slot::M0);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let t0 = c.now();
        let r = s.probe();
        (r, c.now() - t0, s.probe())
    });
    clock.run_until(clock.now() + secs(100));
    let (r, took, next) = h.join().unwrap();
    assert!(matches!(r, Err(BackendError::Timeout { .. })), "{r:?}");
    assert_eq!(took, secs(4));
    assert_eq!(next, Ok(true));
    assert_eq!(info(&sim, hang).1, 1);
}

#[test]
fn hang_ends_with_its_window_and_with_clear() {
    let (clock, sim) = setup(2);
    // Ends with the window: the op then proceeds normally (no timeout).
    sim.fault_inject(on_slot(Slot::M0, FaultKind::Hang { timeout: None }, Schedule::for_duration(secs(7)))).unwrap();
    let mut s = open(&sim, Slot::M0);
    let c = clock.clone();
    let h = on_participant(&clock, move || {
        let r = s.probe();
        (r, c.now())
    });
    clock.run_until(MonoTime::ZERO + secs(100));
    let (r, at) = h.join().unwrap();
    assert_eq!(r, Ok(true));
    assert_eq!(at, MonoTime::ZERO + secs(7));
    // Ends with clear.
    let id = sim.fault_inject(on_slot(Slot::M1, FaultKind::Hang { timeout: None }, Schedule::always())).unwrap();
    let mut s1 = open(&sim, Slot::M1);
    let h = on_participant(&clock, move || s1.probe());
    clock.run_until(clock.now() + secs(5));
    assert!(clock.is_stalled());
    sim.fault_clear(Some(id)).unwrap();
    assert_eq!(h.join().unwrap(), Ok(true));
}

// ---------------------------------------------------------------------------
// Pump totals and snapshot
// ---------------------------------------------------------------------------

#[test]
fn pump_on_time_totals_in_the_snapshot() {
    let (clock, sim) = setup(1);
    let mut m = open(&sim, Slot::M0);
    let snap = |sim: &SimBackend| sim.sim_snapshot(Slot::M0).unwrap();
    assert!(snap(&sim).pumps.iter().all(|p| p.on_total_s == 0.0));
    m.set_pump(PumpId::P1, PumpDrive::Forward).unwrap();
    m.set_pump(PumpId::P3, PumpDrive::Reverse).unwrap();
    wait(&clock, secs(4));
    m.set_pump(PumpId::P1, PumpDrive::Off).unwrap();
    wait(&clock, secs(6)); // P3 keeps running
    m.set_pump(PumpId::P3, PumpDrive::Off).unwrap();
    wait(&clock, secs(100));
    m.set_pump(PumpId::P1, PumpDrive::Forward).unwrap();
    wait(&clock, ms(2500));
    let s = snap(&sim);
    let t = |p| s.pump(p).unwrap().on_total_s;
    assert!((t(PumpId::P1) - 6.5).abs() < 1e-6, "{}", t(PumpId::P1));
    assert!((t(PumpId::P3) - 10.0).abs() < 1e-6);
    assert_eq!(t(PumpId::P2), 0.0);
    assert_eq!(s.pump(PumpId::P1).unwrap().drive, PumpDrive::Forward);
    assert_eq!(s.slot, Slot::M0);
    assert!(s.powered);
}
