//! An unconfirmed switch-off of HEAT, UV or a pump (its safe value still to
//! be written) counts its failed writes on its own, so other operations
//! that succeed don't keep the device Ready for ever; and HEAT counts as
//! heating until its off is confirmed, so the IR reads and the interlock go
//! on (final correctness review, item 5).

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_api::backend::PumpDrive;
use chibio_api::hal::{DEFAULT_START_DEADLINE, Controller, FaultReason, OutputLevel, ReactorState};
use chibio_api::{Direction, Led, Output, PumpId, Resource, Slot};
use chibio_api::backend::TempSensor;
use common::*;

/// Writes LED A every 5 ms on `lease` until `stop`: operations on the
/// device that succeed (and reset its ordinary failure counter).
fn keep_writing_leds(
    rx: Arc<dyn chibio_api::hal::Reactor>,
    lease: chibio_api::LeaseId,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<u32> {
    std::thread::spawn(move || {
        let mut ok = 0;
        let mut level = 0.1;
        while !stop.load(Ordering::Relaxed) {
            level = if level == 0.1 { 0.2 } else { 0.1 };
            if rx.set_outputs(lease, &[OutputLevel::new(Output::Led(Led::A), level)], None).is_ok() {
                ok += 1;
            }
            std::thread::sleep(ms(5));
        }
        ok
    })
}

fn faulted_by_failures(state: &ReactorState) -> bool {
    matches!(state, ReactorState::Faulted { reason: FaultReason::OperationFailures { .. } })
}

#[test]
fn a_refused_heater_off_faults_the_reactor_although_other_writes_succeed() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(Output::Heat), Resource::Output(Output::Led(Led::A))],
            Duration::from_secs(30),
        )
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.8)], Some(Duration::from_secs(60)))
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let leds = keep_writing_leds(r.hal.reactor(&id(ID0)), g.lease, stop.clone());
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).out(Output::Led(Led::A)) > 0.0));
    // Only the heater's off-write is refused from now on.
    r.w().r(Slot::M0).refuse_off.insert(Resource::Output(Output::Heat));
    assert!(rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.0)], None).is_err());
    let faulted = eventually(ms(2000), || faulted_by_failures(&rx.info().unwrap().state));
    stop.store(true, Ordering::Relaxed);
    let ok = leds.join().unwrap();
    assert!(faulted, "not faulted: {:?}", rx.info().unwrap());
    assert!(ok > 0, "the other writes did not succeed");
    // The fault's all-off (not refused) switched the heater off.
    assert!(r.w().calls(Slot::M0).contains(&Call::AllOff));
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.0);
}

#[test]
fn a_refused_pump_stop_faults_the_reactor_although_other_writes_succeed() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Pump(PumpId::P1), Resource::Output(Output::Led(Led::A))],
            Duration::from_secs(30),
        )
        .unwrap();
    rx.run_pump(g.lease, PumpId::P1, Direction::Forward, Duration::from_secs(30), None, DEFAULT_START_DEADLINE).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let leds = keep_writing_leds(r.hal.reactor(&id(ID0)), g.lease, stop.clone());
    r.w().r(Slot::M0).refuse_off.insert(Resource::Pump(PumpId::P1));
    assert!(rx.run_pump(g.lease, PumpId::P1, Direction::Forward, Duration::ZERO, None, DEFAULT_START_DEADLINE).is_err());
    let faulted = eventually(ms(2000), || faulted_by_failures(&rx.info().unwrap().state));
    stop.store(true, Ordering::Relaxed);
    leds.join().unwrap();
    assert!(faulted, "not faulted: {:?}", rx.info().unwrap());
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
}

#[test]
fn a_successful_write_of_the_output_resets_its_count() {
    // Four refused offs, then one that gets through: the count starts over,
    // so four more refusals don't fault the reactor.
    let mut cfg = fast_config();
    // Retries only when the test says so: a long tick, no reads.
    cfg.safety_tick = Duration::from_secs(5);
    let r = rig_with(vec![(Slot::M0, MockReactor::new(ID0))], cfg, fast_options());
    let rx = r.hal.reactor(&id(ID0));
    let uv = Output::Uv;
    let g = rx.acquire("dev/a", &[Resource::Output(uv)], Duration::from_secs(60)).unwrap();
    r.w().r(Slot::M0).refuse_off.insert(Resource::Output(uv));
    for round in 0..2 {
        rx.set_outputs(g.lease, &[OutputLevel::new(uv, 0.5)], Some(Duration::from_secs(30))).unwrap();
        for _ in 0..4 {
            assert!(rx.set_outputs(g.lease, &[OutputLevel::new(uv, 0.0)], None).is_err());
        }
        let info = rx.info().unwrap();
        assert_eq!(info.state, ReactorState::Ready, "round {round}: {info:?}");
        assert_eq!(info.consecutive_failures, 4, "round {round}");
        if round == 0 {
            // The off gets through once: confirmed, the count is reset.
            r.w().r(Slot::M0).refuse_off.clear();
            rx.set_outputs(g.lease, &[OutputLevel::new(uv, 0.0)], None).unwrap();
            assert_eq!(rx.info().unwrap().consecutive_failures, 0);
            r.w().r(Slot::M0).refuse_off.insert(Resource::Output(uv));
        }
    }
    // The fifth refusal in a row faults it.
    assert!(rx.set_outputs(g.lease, &[OutputLevel::new(uv, 0.0)], None).is_err());
    assert!(faulted_by_failures(&rx.info().unwrap().state), "{:?}", rx.info().unwrap());
}

fn ir_reads_between(r: &Rig, from: Instant, to: Instant) -> usize {
    r.w().log
        .iter()
        .filter(|(t, s, c)| *s == Slot::M0 && *t >= from && *t < to && *c == Call::ReadTemp(TempSensor::Ir))
        .count()
}

#[test]
fn the_ir_reads_go_on_until_the_heater_off_is_confirmed() {
    let mut cfg = fast_config();
    // No fault: this test is about the reads.
    cfg.fault_after_failures = 1000;
    let r = rig_with(vec![(Slot::M0, MockReactor::new(ID0))], cfg, fast_options());
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(Output::Heat)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.8)], Some(Duration::from_secs(60)))
        .unwrap();
    r.w().r(Slot::M0).refuse_off.insert(Resource::Output(Output::Heat));
    assert!(rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.0)], None).is_err());
    // HEAT is off in the bookkeeping, but its off is not confirmed: the
    // interlock reads every `interlock_read_interval` (100 ms).
    let t0 = Instant::now();
    std::thread::sleep(ms(600));
    let t1 = Instant::now();
    let unconfirmed = ir_reads_between(&r, t0, t1);
    assert!(unconfirmed >= 3, "only {unconfirmed} IR reads while the off is unconfirmed");
    assert_eq!(rx.info().unwrap().state, ReactorState::Ready);
    // The off gets through: no more reads.
    r.w().r(Slot::M0).refuse_off.clear();
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).out(Output::Heat) == 0.0));
    std::thread::sleep(ms(200));
    let t2 = Instant::now();
    std::thread::sleep(ms(600));
    let confirmed = ir_reads_between(&r, t2, Instant::now());
    assert_eq!(confirmed, 0, "IR reads after the off was confirmed");
}
