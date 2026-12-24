//! A switch-off whose write fails on the bus is never dropped: the
//! bookkeeping becomes off at once, so the safety pass retries the off and
//! never re-writes the old level (final review, finding 1).

mod common;

use std::time::Duration;

use chibio_api::backend::{BackendError, PumpDrive};
use chibio_api::hal::{DEFAULT_START_DEADLINE, Controller, OutputLevel};
use chibio_api::{Direction, Led, Output, PumpId, Resource, Slot};
use common::*;

fn one() -> Rig {
    rig(vec![(Slot::M0, MockReactor::new(ID0))])
}

fn fail_once(r: &Rig) {
    let mut w = r.w();
    let m = w.r(Slot::M0);
    m.fail_next = 1;
    m.fail_with = BackendError::Bus { detail: "NACK".into() };
}

fn log_len(r: &Rig) -> usize {
    r.w().calls(Slot::M0).len()
}

#[test]
fn failed_heater_off_is_retried_and_never_switched_back_on() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(Output::Heat)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.8)], Some(Duration::from_secs(60)))
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.8);
    let from = log_len(&r);
    fail_once(&r);
    let res = rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.0)], None);
    assert!(res.is_err(), "the failed write is still reported: {res:?}");
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).out(Output::Heat) == 0.0));
    std::thread::sleep(ms(600));
    let calls: Vec<Call> = r.w().calls(Slot::M0).into_iter().skip(from).collect();
    assert!(
        !calls.iter().any(|c| matches!(c, Call::SetOutput(Output::Heat, v) if *v > 0.0)),
        "the heater was switched on again: {calls:?}"
    );
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.0);
    let info = rx.info().unwrap();
    assert!(
        info.outputs.iter().all(|o| o.output != Output::Heat || o.level == 0.0),
        "HEAT still booked on: {:?}",
        info.outputs
    );
}

#[test]
fn off_items_after_a_failed_write_are_switched_off_too() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let a = Output::Led(Led::A);
    let b = Output::Led(Led::B);
    let g = rx
        .acquire("dev/a", &[Resource::Output(a), Resource::Output(b)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(a, 0.1), OutputLevel::new(b, 0.1)], None)
        .unwrap();
    let from = log_len(&r);
    fail_once(&r);
    let res = rx.set_outputs(g.lease, &[OutputLevel::new(a, 0.0), OutputLevel::new(b, 0.0)], None);
    assert!(res.is_err(), "{res:?}");
    assert!(eventually(ms(1000), || {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.out(a) == 0.0 && m.out(b) == 0.0
    }));
    std::thread::sleep(ms(600));
    let calls: Vec<Call> = r.w().calls(Slot::M0).into_iter().skip(from).collect();
    assert!(
        !calls.iter().any(|c| matches!(c, Call::SetOutput(_, v) if *v > 0.0)),
        "an output was switched on again: {calls:?}"
    );
}

#[test]
fn failed_pump_stop_is_retried_and_never_restarted() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Pump(PumpId::P1)], Duration::from_secs(30))
        .unwrap();
    rx.run_pump(g.lease, PumpId::P1, Direction::Forward, Duration::from_secs(30), None, DEFAULT_START_DEADLINE)
        .unwrap();
    assert_ne!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
    let from = log_len(&r);
    fail_once(&r);
    let res = rx.run_pump(g.lease, PumpId::P1, Direction::Forward, Duration::ZERO, None, DEFAULT_START_DEADLINE);
    assert!(res.is_err(), "the failed write is still reported: {res:?}");
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).pump(PumpId::P1) == PumpDrive::Off));
    std::thread::sleep(ms(600));
    let calls: Vec<Call> = r.w().calls(Slot::M0).into_iter().skip(from).collect();
    assert!(
        !calls.iter().any(|c| matches!(c, Call::SetPump(PumpId::P1, d) if *d != PumpDrive::Off)),
        "the pump was started again: {calls:?}"
    );
    assert!(rx.info().unwrap().pumps.is_empty(), "the run is still booked");
}
