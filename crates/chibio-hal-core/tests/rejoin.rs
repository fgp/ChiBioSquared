//! Rejoin rules (docs/hal.md, "Jammed slot", "Watchdog"): a power loss
//! caused by the HAL's own watchdog (stop, stalled process) is not a slot
//! fault, everything is re-initialised afterwards, quarantined slots
//! included, and nothing is quarantined for good.

mod common;

use std::time::Duration;

use chibio_api::hal::{Controller, OutputLevel, ReactorState, SlotContent};
use chibio_api::{Output, Resource, Slot};
use chibio_hal_core::HalCoreOptions;
use common::*;

fn two_with(opts: HalCoreOptions) -> Rig {
    let r = rig_with(
        vec![
            (Slot::M0, MockReactor::new(ID0)),
            (Slot::M1, MockReactor::new(ID1)),
        ],
        fast_config(),
        opts,
    );
    r.w().wd_trip = Some(ms(150));
    r
}

fn state(r: &Rig, dev: &str) -> ReactorState {
    r.hal.reactor(&id(dev)).info().unwrap().state
}

fn content(r: &Rig, slot: Slot) -> SlotContent {
    r.hal
        .health(None)
        .unwrap()
        .slots
        .into_iter()
        .find(|s| s.slot == slot)
        .unwrap()
        .content
}

fn heat_on(r: &Rig, ttl: Duration) {
    let rx = r.hal.reactor(&id(ID0));
    // (Right after a power cycle a call may still be `Unavailable`.)
    assert!(eventually(Duration::from_secs(1), || {
        let Ok(g) = rx.acquire("dev/a", &[Resource::Output(Output::Heat)], Duration::from_secs(30)) else {
            return false;
        };
        let on = rx.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(ttl)).is_ok();
        if !on {
            let _ = rx.release(g.lease);
        }
        on
    }));
}

/// Starts a temperature read on `slot` that takes `d` (the executor is then
/// "stuck" after `executor_stuck_after`: the HAL stops its watchdog). Only
/// that call is slow; `after` runs right after it started (e.g. to make the
/// reactor jam when the call finally reaches it).
fn stall_op(
    r: &Rig,
    slot: Slot,
    dev: &str,
    d: Duration,
    after: impl FnOnce(&mut MockReactor),
) -> std::thread::JoinHandle<()> {
    r.w().r(slot).slow = Some(d);
    let rx = r.hal.reactor(&id(dev));
    let h = std::thread::spawn(move || {
        let _ = rx.read_temperatures();
    });
    std::thread::sleep(ms(80));
    let mut w = r.w();
    w.r(slot).slow = None;
    after(w.r(slot));
    drop(w);
    h
}

#[test]
fn jam_while_the_watchdog_is_stopped_is_not_a_slot_fault() {
    let r = two_with(fast_options());
    // M0's call is still running when the HAL stops its watchdog (stuck
    // executor); it reaches the (by then unpowered, jamming) reactor only
    // afterwards.
    let h = stall_op(&r, Slot::M0, ID0, ms(1200), |m| m.jam = true);
    h.join().unwrap();
    // The jam was reported while stopped / paused: no quarantine, no fault.
    assert!(
        !matches!(content(&r, Slot::M0), SlotContent::Jammed { .. }),
        "{:?}",
        content(&r, Slot::M0)
    );
    r.w().r(Slot::M0).jam = false; // power is back
    assert!(eventually(ms(3000), || state(&r, ID0) == ReactorState::Ready
        && r.hal.reactor(&id(ID0)).info().unwrap().boot_epoch >= 2));
    assert_eq!(
        content(&r, Slot::M0),
        SlotContent::Device { device_id: id(ID0) }
    );
}

#[test]
fn quarantined_slot_is_probed_again_at_re_initialisation() {
    // A long back-off: only the re-init after a watchdog stop can re-admit
    // the slot early.
    let mut opts = fast_options();
    opts.jam_backoff = vec![Duration::from_secs(60)];
    let r = two_with(opts);
    r.w().r(Slot::M0).jam = true;
    let _ = r.hal.reactor(&id(ID0)).read_temperatures();
    assert!(eventually(ms(1000), || matches!(
        content(&r, Slot::M0),
        SlotContent::Jammed { .. }
    )));
    r.w().r(Slot::M0).jam = false;
    std::thread::sleep(ms(300));
    assert!(matches!(content(&r, Slot::M0), SlotContent::Jammed { .. }));
    // Watchdog stop (M1's executor stuck) and resume.
    stall_op(&r, Slot::M1, ID1, ms(1000), |_| {});
    assert!(eventually(ms(4000), || state(&r, ID0) == ReactorState::Ready));
    assert_eq!(
        content(&r, Slot::M0),
        SlotContent::Device { device_id: id(ID0) }
    );
}

#[test]
fn toggle_gap_beyond_the_drop_out_time_pauses_and_re_initialises() {
    let r = two_with(fast_options());
    heat_on(&r, Duration::from_secs(20));
    // The process is stopped for 1.8 s: the reactors lose power.
    r.w().pin_stall = Some(ms(1800));
    assert!(eventually(ms(4000), || r.w().wd_power_losses == 1));
    // Re-initialised: boot_epoch + 1 for both, Ready again.
    assert!(eventually(ms(3000), || {
        [ID0, ID1].iter().all(|d| {
            let i = r.hal.reactor(&id(d)).info().unwrap();
            i.state == ReactorState::Ready && i.boot_epoch == 2
        })
    }));
    // The power loss was the power cycle: no further one.
    std::thread::sleep(ms(500));
    assert_eq!(r.w().wd_power_losses, 1);
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.0);
}

#[test]
fn power_off_long_enough_counts_as_the_controlled_power_cycle() {
    let r = two_with(fast_options());
    heat_on(&r, ms(1500));
    // M0 jams with the heater on and the emergency off fails: a power cycle
    // is due when the TTL ran out (~1.5 s).
    r.w().r(Slot::M0).jam = true;
    let _ = r.hal.reactor(&id(ID0)).read_temperatures();
    // Meanwhile the watchdog stops (M1 stuck) for longer than the TTL.
    let h = stall_op(&r, Slot::M1, ID1, ms(2300), |_| {});
    let t = std::time::Instant::now();
    while t.elapsed() < ms(2100) {
        if let Some(why) = r.hal.health(None).unwrap().watchdog.unwrap().stopped_reason {
            assert!(
                !why.contains("controlled power cycle"),
                "an extra power cycle although the power was off already: {why}"
            );
        }
        std::thread::sleep(ms(10));
    }
    h.join().unwrap();
    r.w().r(Slot::M0).jam = false;
    assert!(eventually(ms(5000), || state(&r, ID0) == ReactorState::Ready));
    assert_eq!(r.w().wd_power_losses, 1);
}

#[test]
fn repeated_power_cycles_never_make_a_slot_manual_only() {
    let r = two_with(fast_options());
    let rx0 = r.hal.reactor(&id(ID0));
    for round in 1..=3u32 {
        heat_on(&r, ms(300));
        r.w().r(Slot::M0).jam = true;
        let _ = rx0.read_temperatures();
        assert!(eventually(ms(4000), || r.w().wd_power_losses == round));
        r.w().r(Slot::M0).jam = false;
        // Re-admitted by the back-off re-probe, however often it happened.
        assert!(eventually(ms(6000), || state(&r, ID0) == ReactorState::Ready));
    }
}
