//! Regression tests for HAL timing findings: a stuck executor is
//! judged by progress, not by the length of one job, and a periodic
//! scan does not demote a Ready reactor on one failed probe.
//!
//! Timings are generous; assertions are about order and counts.

mod common;

use std::time::Duration;

use chibio_api::hal::{Controller, HalAdmin, OutputLevel, ReactorState, SpectrumRequest};
use chibio_api::{Band, Led, Output, Resource, Slot};
use common::*;

fn one() -> Rig {
    rig(vec![(Slot::M0, MockReactor::new(ID0))])
}

fn probes(r: &Rig, from: usize) -> usize {
    r.w().calls(Slot::M0).into_iter().skip(from).filter(|c| matches!(c, Call::Probe)).count()
}

// ---------------------------------------------------------------------------
// A stuck executor is judged by progress
// ---------------------------------------------------------------------------

/// One job of ~17 calls x 150 ms (~2.5 s) is far longer than the 600 ms
/// stuck threshold of the rig, but every call is progress: the executor is
/// healthy, the watchdog keeps kicking and nothing is re-initialised.
#[test]
fn t11_long_job_with_steady_progress_is_not_stuck() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let epoch = rx.info().unwrap().boot_epoch;
    r.w().r(Slot::M0).slow = Some(ms(150));
    let req = SpectrumRequest {
        bands: vec![Band::Clear],
        gain: 10,
        steps: 10,
        illumination: Led::ALL.iter().take(8).map(|l| OutputLevel::new(Output::Led(*l), 0.5)).collect(),
        exclusive_optics: false,
    };
    std::thread::scope(|s| {
        let h = s.spawn(|| rx.measure_spectrum(&req));
        // Wait until the job is well past the threshold, then check.
        // (The health shows an executor's operation only while it is stuck.)
        std::thread::sleep(ms(1000));
        let health = r.hal.health(None).unwrap();
        assert!(health.slots.iter().all(|s| s.stuck.is_none()), "{:?}", health.slots);
        assert!(health.watchdog.as_ref().unwrap().kicking);
        let res = h.join().unwrap();
        assert!(res.is_ok(), "{res:?}");
    });
    assert_eq!(rx.info().unwrap().boot_epoch, epoch, "the reactor was re-initialised");
}

/// A single call that hangs is still caught (no heartbeat for the threshold).
#[test]
fn t11_single_hung_call_is_still_stuck() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(Output::Stir)], Duration::from_secs(30)).unwrap();
    r.w().r(Slot::M0).slow = Some(Duration::from_millis(2000));
    std::thread::scope(|s| {
        let h = s.spawn(|| rx.set_outputs(g.lease, &[OutputLevel::new(Output::Stir, 0.5)], None));
        assert!(
            eventually(Duration::from_secs(5), || !r.hal.health(None).unwrap().watchdog.as_ref().unwrap().kicking),
            "a hung call must stop the watchdog"
        );
        let _ = h.join().unwrap();
    });
}

// ---------------------------------------------------------------------------
// A periodic scan does not demote a Ready reactor on one failed probe
// ---------------------------------------------------------------------------

/// One silent probe during a scan does not make a Ready reactor Absent: it
/// is probed again, answers, and stays Ready with the same boot epoch.
#[test]
fn t16_one_failed_probe_does_not_demote_a_ready_reactor() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let epoch = rx.info().unwrap().boot_epoch;
    let from = r.w().calls(Slot::M0).len();
    r.w().r(Slot::M0).probe_nack_next = 1;
    r.hal.scan().unwrap();
    let info = rx.info().unwrap();
    assert_eq!(info.state, ReactorState::Ready, "{info:?}");
    assert_eq!(info.slot, Some(Slot::M0));
    assert_eq!(info.boot_epoch, epoch);
    assert_eq!(r.w().r(Slot::M0).inits, 1, "re-initialised");
    assert_eq!(probes(&r, from), 2, "the silent probe must be followed by a confirming one");
}

/// A reactor that stays silent for the first probe and every confirming
/// probe is still declared gone.
#[test]
fn t16_reactor_silent_on_every_probe_is_still_absent() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(Output::Stir)], Duration::from_secs(30)).unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Stir, 0.5)], None).unwrap();
    let from = r.w().calls(Slot::M0).len();
    r.w().r(Slot::M0).present = false;
    r.hal.scan().unwrap();
    assert_eq!(rx.info().unwrap().state, ReactorState::Absent);
    assert_eq!(probes(&r, from), 3, "first probe + two confirming ones");
}

/// An explicit re-probe of a slot trusts the first probe.
#[test]
fn t16_reprobe_slot_stays_immediate() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let from = r.w().calls(Slot::M0).len();
    r.w().r(Slot::M0).present = false;
    r.hal.reprobe_slot(Slot::M0).unwrap();
    assert_eq!(rx.info().unwrap().state, ReactorState::Absent);
    assert_eq!(probes(&r, from), 1);
}
