//! A reactor that jams the bus while HEAT/UV is on (docs/hal.md, "Jammed slot"):
//! emergency off, controlled power cycle, rate limiting, pause.

mod common;

use std::time::{Duration, Instant};

use chibio_api::hal::{
    Controller, FaultReason, HalAdmin, HalError, OutputLevel, ReactorState, SlotContent,
};
use chibio_api::{Output, Resource, Slot};
use common::*;

fn state(r: &Rig, d: &str) -> ReactorState {
    r.hal.reactor(&id(d)).info().unwrap().state
}

fn content(r: &Rig, s: Slot) -> SlotContent {
    r.hal
        .health(None)
        .unwrap()
        .slots
        .into_iter()
        .find(|x| x.slot == s)
        .unwrap()
        .content
}

fn two() -> Rig {
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M1, MockReactor::new(ID1)),
    ]);
    r.w().wd_trip = Some(ms(150));
    r
}

fn heat_on(r: &Rig, out: Output, ttl: Duration) {
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(out)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(out, 0.3)], Some(ttl))
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(out), 0.3);
}

/// Last time the watchdog pin was driven high.
fn last_kick(r: &Rig) -> Instant {
    r.w().pin_log.iter().rev().find(|(_, h)| *h).unwrap().0
}

#[test]
fn jam_without_hot_outputs_makes_no_emergency_attempt() {
    let r = two();
    r.w().r(Slot::M0).jam = true;
    let _ = r.hal.reactor(&id(ID0)).read_temperatures();
    assert!(!r.w().calls(Slot::M0).contains(&Call::EmergencyOff));
}

#[test]
fn jam_with_uv_on_emergency_off_succeeds_no_power_cycle() {
    let r = two();
    heat_on(&r, Output::Uv, Duration::from_secs(10));
    let rc = r.w().recover_calls;
    {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.jam = true;
        m.emergency_ok = true;
    }
    assert!(matches!(
        r.hal.reactor(&id(ID0)).read_temperatures(),
        Err(HalError::Bus { .. })
    ));
    assert_eq!(
        r.w()
            .calls(Slot::M0)
            .iter()
            .filter(|c| **c == Call::EmergencyOff)
            .count(),
        1
    );
    assert!(
        r.w().recover_calls > rc,
        "mux reset after the emergency burst"
    );
    assert_eq!(r.w().r(Slot::M0).out(Output::Uv), 0.0);
    let ReactorState::Faulted {
        reason: FaultReason::BusJam { detail },
    } = state(&r, ID0)
    else {
        panic!()
    };
    assert!(detail.contains("emergency off confirmed"), "{detail}");
    // No power cycle: the watchdog keeps toggling, M1 is not re-initialised.
    std::thread::sleep(ms(800));
    assert!(eventually(ms(1000), || last_kick(&r).elapsed() < ms(100)));
    assert_eq!(r.w().wd_power_losses, 0);
    assert_eq!(r.hal.reactor(&id(ID1)).info().unwrap().boot_epoch, 1);
}

#[test]
fn jam_with_heater_on_and_failed_emergency_off_power_cycles_all_reactors() {
    let r = two();
    let rx1 = r.hal.reactor(&id(ID1));
    let t_jam = Instant::now();
    heat_on(&r, Output::Heat, ms(400));
    r.w().r(Slot::M0).jam = true;
    assert!(matches!(
        r.hal.reactor(&id(ID0)).read_temperatures(),
        Err(HalError::Bus { .. })
    ));
    assert!(r.w().calls(Slot::M0).contains(&Call::EmergencyOff));
    let ReactorState::Faulted {
        reason: FaultReason::BusJam { detail },
    } = state(&r, ID0)
    else {
        panic!()
    };
    assert!(detail.contains("power cycle scheduled"), "{detail}");
    // The heater keeps running in the unreachable reactor (that is the danger).
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.3);
    // Grace = the heater's remaining TTL: M1 keeps working meanwhile.
    rx1.read_temperatures().unwrap();
    assert!(r.hal.health(None).unwrap().healthy);
    // Then the watchdog stops for powercycle_off_s.
    assert!(eventually(ms(1000), || !r.hal.health(None).unwrap().watchdog.unwrap().kicking));
    assert!(
        t_jam.elapsed() >= ms(380),
        "not before the TTL ran out: {:?} {:?}",
        t_jam.elapsed(),
        r.hal.health(None).unwrap().watchdog
    );
    let h = r.hal.health(None).unwrap();
    assert!(
        h.watchdog
            .unwrap()
            .stopped_reason
            .unwrap()
            .contains("controlled power cycle")
    );
    // Paused: no bus traffic to (unpowered) reactors.
    assert!(matches!(
        rx1.read_temperatures(),
        Err(HalError::Unavailable { .. })
    ));
    // Power lost → heater off; then toggling resumes and every reactor is
    // re-initialised (boot_epoch + 1).
    assert!(eventually(ms(2000), || rx1.info().unwrap().boot_epoch == 2));
    assert_eq!(r.w().wd_power_losses, 1);
    assert_eq!(
        r.w().r(Slot::M0).out(Output::Heat),
        0.0,
        "heater off after the power cycle"
    );
    // (Right after the power cycle a call may still be `Unavailable`.)
    assert!(eventually(ms(1000), || rx1.read_temperatures().is_ok()));
    assert_eq!(rx1.info().unwrap().state, ReactorState::Ready);
    // The re-init scan after the watchdog resumed probed the jammed slot
    // too: it is still quarantined, with the normal back-off.
    assert!(
        matches!(content(&r, Slot::M0), SlotContent::Jammed { retry_in_s, .. } if (1..100).contains(&retry_in_s))
    );

    // Jam clears: re-admitted by the back-off re-probe (outputs off).
    r.w().r(Slot::M0).jam = false;
    assert!(eventually(ms(2000), || state(&r, ID0) == ReactorState::Ready));
    assert!(r.hal.reactor(&id(ID0)).info().unwrap().outputs.is_empty());

    // It re-jams while heating: a second power cycle; the slot is never
    // quarantined for good, the back-off re-probe re-admits it.
    heat_on(&r, Output::Heat, ms(300));
    r.w().r(Slot::M0).jam = true;
    let _ = r.hal.reactor(&id(ID0)).read_temperatures();
    assert!(eventually(ms(3000), || r.w().wd_power_losses == 2));
    assert!(eventually(ms(2000), || rx1.info().unwrap().boot_epoch == 3));
    assert!(matches!(
        content(&r, Slot::M0),
        SlotContent::Jammed { retry_in_s, .. } if retry_in_s < 100
    ));
    r.w().r(Slot::M0).jam = false;
    assert!(eventually(ms(5000), || state(&r, ID0) == ReactorState::Ready));
    assert!(r.hal.reprobe_slot(Slot::M0).is_ok());
}

#[test]
fn power_cycle_cancelled_if_jam_clears_within_grace() {
    let r = two();
    heat_on(&r, Output::Heat, ms(800));
    r.w().r(Slot::M0).jam = true;
    let _ = r.hal.reactor(&id(ID0)).read_temperatures();
    r.w().r(Slot::M0).jam = false;
    // Re-probe now succeeds → re-initialised (heater off) → no power cycle.
    assert_eq!(
        r.hal.reprobe_slot(Slot::M0).unwrap().content,
        SlotContent::Device { device_id: id(ID0) }
    );
    assert_eq!(r.w().r(Slot::M0).out(Output::Heat), 0.0);
    std::thread::sleep(ms(1200));
    assert_eq!(r.w().wd_power_losses, 0);
    assert_eq!(r.hal.reactor(&id(ID1)).info().unwrap().boot_epoch, 1);
}
