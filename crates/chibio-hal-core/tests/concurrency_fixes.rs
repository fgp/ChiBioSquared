//! Regression tests for HAL concurrency findings:
//! requests that timed out must not act later; no further select of a jammed
//! slot; pause: no record steps, no all-off without a write; quarantine checked
//! when a job runs, all-off sees the jam, shutdown flag first.
//!
//! Timings are generous; assertions are about order and counts.

mod common;

use std::time::{Duration, Instant};

use chibio_api::hal::{
    Controller, HalAdmin, HalError, OutputLevel, SlotContent, SpectrumRequest,
};
use chibio_api::{Band, Led, Output, PumpId, Resource, Slot};
use common::*;

fn one() -> Rig {
    rig(vec![(Slot::M0, MockReactor::new(ID0))])
}

fn content(r: &Rig, s: Slot) -> SlotContent {
    r.hal.health(None).unwrap().slots.into_iter().find(|x| x.slot == s).unwrap().content
}

fn n_calls(r: &Rig, from: usize, f: impl Fn(&Call) -> bool) -> usize {
    r.w().calls(Slot::M0).into_iter().skip(from).filter(|c| f(c)).count()
}

fn log_len(r: &Rig) -> usize {
    r.w().calls(Slot::M0).len()
}

// ---------------------------------------------------------------------------
// Requests that timed out must not act later
// ---------------------------------------------------------------------------

#[test]
fn c4_set_outputs_whose_request_deadline_passed_in_the_queue_never_runs() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(Output::Stir)], Duration::from_secs(30)).unwrap();
    // 3 reads x 150 ms: the executor is busy for ~450 ms (below the 600 ms
    // stuck threshold).
    r.w().r(Slot::M0).slow = Some(ms(150));
    std::thread::scope(|s| {
        let a = s.spawn(|| rx.read_temperatures());
        assert!(eventually(Duration::from_secs(3), || n_calls(&r, 0, |c| matches!(c, Call::ReadTemp(_))) > 0));
        let h = r.hal.handle(&id(ID0));
        let res = answer(|d| {
            h.set_outputs_then(g.lease, vec![OutputLevel::new(Output::Stir, 0.5)], None, 0, Some(Instant::now() + ms(100)), d)
        });
        assert!(matches!(res, Ok(Err(HalError::Timeout { .. }))), "{res:?}");
        let _ = a.join().unwrap();
    });
    // The executor has had every chance to run the queued job by now.
    std::thread::sleep(ms(400));
    let stir = n_calls(&r, 0, |c| matches!(c, Call::SetOutput(Output::Stir, _)));
    assert_eq!(stir, 0, "a request that timed out switched the stirrer: {:?}", r.w().calls(Slot::M0));
    // Without a request deadline the same call works.
    r.w().r(Slot::M0).slow = None;
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Stir, 0.5)], None).unwrap();
}

// ---------------------------------------------------------------------------
// No further select of a jammed slot
// ---------------------------------------------------------------------------

#[test]
fn c10_read_temperatures_selects_a_jammed_slot_once() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let from = log_len(&r);
    r.w().r(Slot::M0).jam = true;
    assert!(rx.read_temperatures().is_err());
    let reads = n_calls(&r, from, |c| matches!(c, Call::ReadTemp(_)));
    assert!(reads <= 1, "{reads} reads after the jam: {:?}", r.w().calls(Slot::M0));
}

#[test]
fn c10_stop_pumps_selects_a_jammed_slot_once() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/p",
            &[Resource::Pump(PumpId::P1), Resource::Pump(PumpId::P2), Resource::Pump(PumpId::P3)],
            Duration::from_secs(30),
        )
        .unwrap();
    let from = log_len(&r);
    r.w().r(Slot::M0).jam = true;
    assert!(rx.stop_pumps(g.lease).is_err());
    let writes = n_calls(&r, from, |c| matches!(c, Call::SetPump(..)));
    assert!(writes <= 1, "{writes} pump writes after the jam: {:?}", r.w().calls(Slot::M0));
    assert!(matches!(content(&r, Slot::M0), SlotContent::Jammed { .. }), "{:?}", content(&r, Slot::M0));
}

#[test]
fn c10_measure_spectrum_does_not_restore_on_a_jammed_slot() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let from = log_len(&r);
    r.w().r(Slot::M0).jam = true;
    let req = SpectrumRequest {
        bands: vec![Band::Clear],
        gain: 10,
        steps: 10,
        illumination: vec![OutputLevel::new(Output::Led(Led::B), 0.8)],
        exclusive_optics: false,
    };
    assert!(rx.measure_spectrum(&req).is_err());
    let writes = n_calls(&r, from, |c| matches!(c, Call::SetOutput(..)));
    assert!(writes <= 1, "{writes} output writes after the jam: {:?}", r.w().calls(Slot::M0));
}

// ---------------------------------------------------------------------------
// Pause: no record steps, no all-off without a write
// ---------------------------------------------------------------------------

/// A heater write that is still in flight (and keeps the executor busy for
/// longer than `executor_stuck_after`) while the watchdog gate fails.
const SLOW_WRITE: Duration = Duration::from_millis(2000);

#[test]
fn c11_write_completing_during_the_pause_is_not_recorded() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    r.w().r(Slot::M0).slow_heat_write = Some(SLOW_WRITE);
    let epoch = rx.info().unwrap().boot_epoch;
    std::thread::scope(|s| {
        let h = s.spawn(|| rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(5))));
        assert!(
            eventually(Duration::from_secs(5), || !r.hal.health(None).unwrap().watchdog.as_ref().unwrap().kicking),
            "the stuck executor should stop the watchdog"
        );
        let _ = h.join().unwrap();
        // Right after the write: the pause has not ended yet (re-init follows
        // `boot_wait` after the watchdog resumes).
        let info = rx.info().unwrap();
        if info.boot_epoch == epoch {
            assert!(info.outputs.is_empty(), "outputs recorded during the pause: {:?}", info.outputs);
        }
    });
    // The re-initialisation confirms the off; nothing stays on.
    assert!(eventually(Duration::from_secs(10), || rx.info().unwrap().boot_epoch > epoch));
    assert!(eventually(Duration::from_secs(5), || r.w().r(Slot::M0).out(Output::Heat) == 0.0));
}

#[test]
fn c11_all_off_during_the_pause_does_not_claim_success() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/a", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    r.w().r(Slot::M0).slow_heat_write = Some(SLOW_WRITE);
    std::thread::scope(|s| {
        let h = s.spawn(|| rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(5))));
        assert!(eventually(Duration::from_secs(5), || !r.hal.health(None).unwrap().watchdog.as_ref().unwrap().kicking));
        let a = r.hal.all_off(&id(ID0));
        assert!(matches!(a, Err(HalError::Unavailable { .. })), "all_off: {a:?}");
        let e = r.hal.all_off_everywhere();
        assert!(matches!(e, Err(HalError::Unavailable { .. })), "all_off_everywhere: {e:?}");
        let _ = h.join().unwrap();
    });
    // After the pause an all-off writes again.
    r.w().r(Slot::M0).slow_heat_write = None;
    assert!(eventually(Duration::from_secs(10), || r.hal.all_off(&id(ID0)).is_ok()));
}

// ---------------------------------------------------------------------------
// Quarantine checked when a job runs, all-off sees the jam
// ---------------------------------------------------------------------------

#[test]
fn c16_an_all_off_that_is_first_to_see_a_jam_quarantines_the_slot_and_runs_the_emergency_off() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    let g = rx.acquire("dev/h", &[Resource::Output(Output::Heat)], Duration::from_secs(30)).unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(5))).unwrap();
    {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.jam = true;
        m.emergency_ok = true;
    }
    // The admin all-off is the first operation to hit the jam.
    let _ = r.hal.all_off(&id(ID0));
    // Immediately, not eventually: without the fix the safety pass finds the
    // jam a tick later.
    assert!(matches!(content(&r, Slot::M0), SlotContent::Jammed { .. }), "{:?}", content(&r, Slot::M0));
    assert!(r.w().calls(Slot::M0).contains(&Call::EmergencyOff), "{:?}", r.w().calls(Slot::M0));
}

#[test]
fn c16_all_off_queued_behind_the_job_that_jams_the_slot_does_not_select_it() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    r.w().r(Slot::M0).slow = Some(ms(150));
    let from = log_len(&r);
    std::thread::scope(|s| {
        let a = s.spawn(|| rx.read_temperatures());
        assert!(eventually(Duration::from_secs(3), || n_calls(&r, from, |c| matches!(c, Call::ReadTemp(_))) > 0));
        // Queued behind the running read, which will find the jam.
        let b = s.spawn(|| r.hal.all_off(&id(ID0)));
        std::thread::sleep(ms(30));
        r.w().r(Slot::M0).jam = true;
        assert!(a.join().unwrap().is_err());
        let _ = b.join().unwrap();
    });
    let offs = n_calls(&r, from, |c| *c == Call::AllOff);
    assert_eq!(offs, 0, "an all-off selected the quarantined slot: {:?}", r.w().calls(Slot::M0));
    assert!(matches!(content(&r, Slot::M0), SlotContent::Jammed { .. }));
}

#[test]
fn c16_no_operation_starts_while_the_all_off_of_a_shutdown_runs() {
    let r = one();
    let rx = r.hal.reactor(&id(ID0));
    // The all-off of the shutdown takes a while.
    r.w().r(Slot::M0).slow = Some(ms(400));
    std::thread::scope(|s| {
        let sd = s.spawn(|| r.hal.shutdown());
        std::thread::sleep(ms(150));
        // Mid-shutdown: this must not be granted.
        let res = rx.acquire("dev/late", &[Resource::Output(Output::Stir)], Duration::from_secs(30));
        assert!(matches!(res, Err(HalError::Unavailable { .. })), "{res:?}");
        sd.join().unwrap();
    });
}
