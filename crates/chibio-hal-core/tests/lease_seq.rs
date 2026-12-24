//! The per-lease sequence number (hal.md 2.10): an output request older
//! than one applied on its lease is refused as stale without being
//! applied; a switch-off never is, and raises the highest number applied;
//! `seq` 0 is never refused and changes nothing. Also the join counter of
//! `all_off_everywhere`, the event hub's long polls and its limit per
//! answer, and scans joined on `hal-maint`.

mod common;

use std::time::Duration;

use chibio_api::backend::PumpDrive;
use chibio_api::hal::{DEFAULT_START_DEADLINE, ActionEvents, Controller, HalAdmin, HalResult, OutputLevel};
use chibio_api::{Direction, LeaseId, Led, Output, PumpId, Resource, Slot};
use chibio_hal_core::{ReactorHandle, Stale};
use common::*;

const LEDA: Output = Output::Led(Led::A);

fn lv(o: Output, l: f64) -> OutputLevel {
    OutputLevel::new(o, l)
}

/// `set_outputs` with `seq`, no deadline.
fn set(h: &ReactorHandle<MockBackend>, lease: LeaseId, o: Output, level: f64, seq: u64) -> Result<HalResult<()>, Stale> {
    answer(|d| h.set_outputs_then(lease, vec![lv(o, level)], None, seq, None, d))
}

fn pump(h: &ReactorHandle<MockBackend>, lease: LeaseId, p: PumpId, secs: u64, seq: u64) -> Result<HalResult<()>, Stale> {
    answer(|d| h.run_pump_then(lease, p, Direction::Forward, Duration::from_secs(secs), None, seq, None, d))
}

#[test]
fn an_older_switch_on_is_refused_as_stale_without_being_applied() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let h = r.hal.handle(&id(ID0));
    let g = h.acquire_now("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30)).unwrap();
    assert_eq!(set(&h, g.lease, LEDA, 0.5, 5), Ok(Ok(())));
    assert_eq!(set(&h, g.lease, LEDA, 0.2, 3), Err(Stale));
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.5, "the stale request was not applied");
    // `seq` 0 is never refused and leaves the highest number alone.
    assert_eq!(set(&h, g.lease, LEDA, 0.3, 0), Ok(Ok(())));
    assert_eq!(set(&h, g.lease, LEDA, 0.4, 4), Err(Stale));
    // A newer one goes through.
    assert_eq!(set(&h, g.lease, LEDA, 0.6, 6), Ok(Ok(())));
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.6);
}

#[test]
fn a_switch_off_is_never_refused_as_stale_and_raises_the_number() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let h = r.hal.handle(&id(ID0));
    let res = [Resource::Output(LEDA), Resource::Pump(PumpId::P1), Resource::Pump(PumpId::P2)];
    let g = h.acquire_now("dev/a", &res, Duration::from_secs(30)).unwrap();

    // set_outputs all 0, older than the last applied: applied.
    assert_eq!(set(&h, g.lease, LEDA, 0.5, 10), Ok(Ok(())));
    assert_eq!(set(&h, g.lease, LEDA, 0.0, 2), Ok(Ok(())));
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0, "a stale off still switches off");

    // run_pump with duration 0, older: applied.
    assert_eq!(pump(&h, g.lease, PumpId::P1, 5, 11), Ok(Ok(())));
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Forward);
    assert_eq!(pump(&h, g.lease, PumpId::P1, 0, 3), Ok(Ok(())));
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);

    // stop_pumps, older: applied.
    assert_eq!(pump(&h, g.lease, PumpId::P2, 5, 12), Ok(Ok(())));
    assert_eq!(answer(|d| h.stop_pumps_then(g.lease, 4, d)), Ok(Ok(())));
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P2), PumpDrive::Off);

    // A pulse is a switch-on: checked.
    assert_eq!(answer(|d| h.pulse_then(g.lease, LEDA, 0.5, Duration::from_secs(1), None, 5, None, d)), Err(Stale));

    // An off newer than every on raises the number: an older on that
    // arrives after it is refused.
    assert_eq!(set(&h, g.lease, LEDA, 0.0, 20), Ok(Ok(())));
    assert_eq!(set(&h, g.lease, LEDA, 0.7, 15), Err(Stale));
    assert_eq!(pump(&h, g.lease, PumpId::P1, 5, 16), Err(Stale));
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0);
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);

    // release (no number) is applied, and the number goes with the lease.
    assert_eq!(answer(|d| h.release_then(g.lease, d)), Ok(()));
    let g2 = h.acquire_now("dev/b", &res, Duration::from_secs(30)).unwrap();
    assert_eq!(set(&h, g2.lease, LEDA, 0.5, 1), Ok(Ok(())));
}

#[test]
fn the_blocking_interface_has_no_number() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let h = r.hal.handle(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30)).unwrap();
    assert_eq!(set(&h, g.lease, LEDA, 0.5, 100), Ok(Ok(())));
    // In-process callers send no number: never stale.
    rx.set_outputs(g.lease, &[lv(LEDA, 0.2)], None).unwrap();
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.2);
}

#[test]
fn all_off_everywhere_answers_once_every_slot_is_off() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0)), (Slot::M2, MockReactor::new(ID1))]);
    for d in [ID0, ID1] {
        let rx = r.hal.reactor(&id(d));
        let g = rx.acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30)).unwrap();
        rx.set_outputs(g.lease, &[lv(LEDA, 0.5)], None).unwrap();
    }
    r.w().r(Slot::M2).slow = Some(ms(200));
    let t = std::time::Instant::now();
    assert_eq!(answer(|d| r.hal.all_off_everywhere_then(d)), Ok(()));
    assert!(t.elapsed() >= ms(150), "answered before the slow slot's job ran");
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0);
    assert_eq!(r.w().r(Slot::M2).out(LEDA), 0.0);
    // The blocking form, again.
    r.w().r(Slot::M2).slow = None;
    r.hal.all_off_everywhere().unwrap();
}

#[test]
fn wait_events_answers_what_fits_and_the_rest_at_once() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/p", &[Resource::Pump(PumpId::P1)], Duration::from_secs(60)).unwrap();
    let n = 60;
    for tag in 0..n as u64 {
        // Each run replaces the previous one: a completion each.
        rx.run_pump(g.lease, PumpId::P1, Direction::Forward, Duration::from_secs(10), Some(tag), DEFAULT_START_DEADLINE).unwrap();
    }
    rx.stop_pumps(g.lease).unwrap();
    // As many as fit one message per answer; the next call continues
    // after the last.
    let (mut after, mut seen, mut answers) = (0, 0, 0);
    while seen < n {
        let ev = rx.wait_events(after, Duration::from_secs(1)).unwrap();
        assert!(!ev.truncated && !ev.events.is_empty());
        // The HAL takes each one's bound when it is recorded (age 0); the
        // bound holds for any age (a number is at most 9 bytes encoded).
        let at_record = |c: &chibio_api::hal::ActionCompletion| {
            chibio_api::hal::ActionCompletion { age: Duration::ZERO, ..c.clone() }.size_bound()
        };
        assert!(ev.events.iter().map(at_record).sum::<usize>() <= ActionEvents::EVENTS_BUDGET);
        assert_eq!(ev.events[0].seq, after + 1);
        after = ev.events.last().unwrap().seq;
        seen += ev.events.len();
        answers += 1;
    }
    assert_eq!(seen, n);
    assert!(answers > 1, "{n} completions in one answer");
}

#[test]
fn a_long_poll_is_answered_by_a_completion_or_its_deadline() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let h = r.hal.handle(&id(ID0));
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/p", &[Resource::Pump(PumpId::P1)], Duration::from_secs(60)).unwrap();
    // Nothing happens: empty after max_wait.
    let t = std::time::Instant::now();
    let ev = answer(|d| h.wait_events_then(0, ms(300), d)).unwrap();
    assert!(ev.events.is_empty());
    assert!(t.elapsed() >= ms(250), "{:?}", t.elapsed());
    // A completion answers a waiting poll at once.
    let (tx, rxc) = std::sync::mpsc::channel();
    h.wait_events_then(
        0,
        Duration::from_secs(20),
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    let t = std::time::Instant::now();
    rx.run_pump(g.lease, PumpId::P1, Direction::Forward, ms(100), Some(7), DEFAULT_START_DEADLINE).unwrap();
    let ev = rxc.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(ev.events.len(), 1);
    assert_eq!(ev.events[0].tag, 7);
    assert!(t.elapsed() < Duration::from_secs(2));
    // Shutdown answers waiting polls.
    let (tx, rxc) = std::sync::mpsc::channel();
    h.wait_events_then(
        1,
        Duration::from_secs(20),
        Box::new(move |r| {
            let _ = tx.send(r);
        }),
    );
    r.hal.shutdown();
    assert!(rxc.recv_timeout(Duration::from_secs(5)).unwrap().is_err());
}

#[test]
fn scans_requested_together_run_once_on_hal_maint() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let a = std::sync::mpsc::channel();
    let b = std::sync::mpsc::channel();
    r.w().r(Slot::M0).slow = Some(ms(50));
    for tx in [a.0, b.0] {
        r.hal.scan_then(
            None,
            Box::new(move |r| {
                let _ = tx.send(r);
            }),
        );
    }
    let ra = a.1.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    let rb = b.1.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(ra, rb);
    assert_eq!(ra.len(), 1);
    assert_eq!(ra[0].slot, Slot::M0);
    assert_eq!(r.hal.devices().unwrap(), ra);
}
