//! Routing, scans, the fault state machine, bus-jam quarantine, bus faults,
//! the watchdog and executor liveness (docs/hal.md, "Faults and recovery"
//! and "Watchdog").

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::backend::BackendError;
use chibio_api::hal::{
    Controller, DeviceState, FaultReason, HalAdmin, HalError, OutputLevel, ReactorState, SlotContent,
};
use chibio_api::{Led, Output, Resource, Slot};
use chibio_clock::SystemClock;
use chibio_hal_core::HalCore;
use common::*;

const LEDA: Output = Output::Led(Led::A);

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

fn state(r: &Rig, d: &str) -> ReactorState {
    r.hal.reactor(&id(d)).info().unwrap().state
}

fn probes(r: &Rig, s: Slot) -> usize {
    r.w().calls(s).iter().filter(|c| **c == Call::Probe).count()
}

#[test]
fn startup_toggles_watchdog_and_waits_before_scanning() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let w = r.w();
    let first_pin = w.pin_log.first().expect("watchdog toggled").0;
    let first_probe = w
        .log
        .iter()
        .find(|(_, _, c)| *c == Call::Probe)
        .expect("scanned")
        .0;
    assert!(
        // (100 ms, less the time the watchdog thread takes to start.)
        first_probe - first_pin >= ms(50),
        "boot wait between watchdog start and first probe"
    );
    drop(w);
    let k = r.w().kicks();
    std::thread::sleep(ms(200));
    assert!(r.w().kicks() >= k + 3, "keeps toggling (40 ms period)");
    let h = r.hal.health(None).unwrap();
    assert!(h.healthy && h.watchdog.as_ref().unwrap().kicking && h.watchdog.as_ref().unwrap().enabled);
}

#[test]
fn invalid_config_refuses_to_start() {
    let mut cfg = fast_config();
    cfg.safety.heater_cutoff_c = 75.0;
    let clock = SystemClock::shared();
    let be = MockBackend::new(clock.clone(), Slot::ALL.to_vec());
    assert!(matches!(
        HalCore::start(Arc::new(be), clock, cfg, fast_options()),
        Err(HalError::InvalidArgument { .. })
    ));
}

#[test]
fn scan_routes_by_device_id_and_reports_slots() {
    let mut un = MockReactor::new("x");
    un.id = None;
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M2, MockReactor::new(ID1)),
        (Slot::M5, un),
    ]);
    r.hal.scan().unwrap();
    let res = r.hal.health(None).unwrap();
    assert_eq!(res.slots.len(), 8);
    assert_eq!(
        res.slots[0].content,
        SlotContent::Device { device_id: id(ID0) }
    );
    assert_eq!(res.slots[1].content, SlotContent::Empty);
    assert_eq!(
        res.slots[2].content,
        SlotContent::Device { device_id: id(ID1) }
    );
    assert!(matches!(
        res.slots[5].content,
        SlotContent::Unidentified { .. }
    ));
    let devs = r.hal.devices().unwrap();
    assert_eq!(devs.len(), 2, "unidentified slots are not addressable");
    for d in &devs {
        assert_eq!(d.state, DeviceState::Ready);
        assert_eq!(r.hal.reactor(&d.device_id).info().unwrap().boot_epoch, 1);
    }
    assert_eq!(r.hal.reactor(&id(ID1)).info().unwrap().slot, Some(Slot::M2));
    // A rescan of healthy reactors does not re-initialise them.
    r.hal.scan().unwrap();
    assert_eq!(r.hal.reactor(&id(ID0)).info().unwrap().boot_epoch, 1);
    assert_eq!(r.w().r(Slot::M0).inits, 1);
    // Never-seen device.
    let ghost = r.hal.reactor(&id("123"));
    assert!(matches!(ghost.info(), Err(HalError::Absent { .. })));
    assert!(matches!(
        ghost.read_temperatures(),
        Err(HalError::Absent { .. })
    ));
}

#[test]
fn duplicate_ids_fault_all_slots_until_resolved() {
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M3, MockReactor::new(ID0)),
    ]);
    assert_eq!(
        content(&r, Slot::M0),
        SlotContent::Duplicate { device_id: id(ID0) }
    );
    assert_eq!(
        content(&r, Slot::M3),
        SlotContent::Duplicate { device_id: id(ID0) }
    );
    assert_eq!(
        state(&r, ID0),
        ReactorState::Faulted {
            reason: FaultReason::DuplicateId {
                slots: vec![Slot::M0, Slot::M3]
            }
        }
    );
    assert!(matches!(
        r.hal.reactor(&id(ID0)).read_temperatures(),
        Err(HalError::Faulted { .. })
    ));
    assert!(
        r.w().calls(Slot::M0).contains(&Call::AllOff)
            && r.w().calls(Slot::M3).contains(&Call::AllOff)
    );
    r.w().reactors.remove(&Slot::M3);
    r.hal.scan().unwrap();
    let info = r.hal.reactor(&id(ID0)).info().unwrap();
    assert_eq!(
        (info.state, info.slot, info.boot_epoch),
        (ReactorState::Ready, Some(Slot::M0), 1)
    );
}

#[test]
fn moved_device_is_rerouted_reinitialised_and_keeps_leases() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None)
        .unwrap();
    let m = r.w().reactors.remove(&Slot::M0).unwrap();
    r.w().reactors.insert(
        Slot::M4,
        MockReactor {
            outputs: Default::default(),
            ..m
        },
    );
    r.hal.scan().unwrap();
    let info = rx.info().unwrap();
    assert_eq!(
        (info.slot, info.state, info.boot_epoch),
        (Some(Slot::M4), ReactorState::Ready, 2)
    );
    assert_eq!(info.leases.len(), 1, "leases survive a move");
    assert!(
        info.outputs.is_empty(),
        "outputs are off after re-init; client re-applies"
    );
    rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None)
        .unwrap();
    assert_eq!(r.w().r(Slot::M4).out(LEDA), 0.5);
    // Unplugged → Absent; operations fail Absent; info still works.
    r.w().reactors.clear();
    r.hal.scan().unwrap();
    let info = rx.info().unwrap();
    assert_eq!((info.state, info.slot), (ReactorState::Absent, None));
    assert!(matches!(
        rx.read_temperatures(),
        Err(HalError::Absent { .. })
    ));
    assert!(matches!(
        rx.renew(g.lease, Duration::from_secs(30)),
        Err(HalError::Absent { .. })
    ));
}

#[test]
fn consecutive_failures_fault_then_scan_recovers() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    rx.read_temperatures().unwrap();
    {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.ir = Err(BackendError::Timeout { detail: "x".into() });
        m.internal = Err(BackendError::Timeout { detail: "x".into() });
        m.external = Err(BackendError::Timeout { detail: "x".into() });
    }
    for k in 1..=3 {
        assert!(
            matches!(rx.read_temperatures(), Err(HalError::Bus { .. })),
            "failure {k}"
        );
    }
    assert_eq!(rx.info().unwrap().consecutive_failures, 3);
    r.w().r(Slot::M0).internal = Ok(22.0);
    rx.read_temperatures().unwrap();
    assert_eq!(
        rx.info().unwrap().consecutive_failures,
        0,
        "any success resets the counter"
    );
    r.w().r(Slot::M0).internal = Err(BackendError::Timeout { detail: "x".into() });
    for k in 1..=5 {
        assert!(
            matches!(rx.read_temperatures(), Err(HalError::Bus { .. })),
            "failure {k}"
        );
        if k < 5 {
            assert_eq!(rx.info().unwrap().consecutive_failures, k);
        }
    }
    let info = rx.info().unwrap();
    assert!(matches!(
        info.state,
        ReactorState::Faulted {
            reason: FaultReason::OperationFailures { consecutive: 5, .. }
        }
    ));
    assert!(info.leases.is_empty(), "leases dropped");
    assert!(r.w().calls(Slot::M0).contains(&Call::AllOff));
    assert!(matches!(
        rx.read_temperatures(),
        Err(HalError::Faulted { .. })
    ));
    assert!(matches!(
        rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None),
        Err(HalError::Faulted { .. })
    ));
    // A success resets the counter (shown via a healthy reactor after scan).
    {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.ir = Ok(25.0);
        m.internal = Ok(22.0);
        m.external = Ok(21.0);
    }
    r.hal.scan().unwrap();
    let info = rx.info().unwrap();
    assert_eq!(
        (info.state, info.boot_epoch, info.consecutive_failures),
        (ReactorState::Ready, 2, 0)
    );
    assert!(matches!(
        rx.renew(g.lease, Duration::from_secs(5)),
        Err(HalError::LeaseExpired { .. })
    ));
}

#[test]
fn init_failure_faults_and_reset_fault_retries() {
    let mut m = MockReactor::new(ID0);
    m.init_fail = Some(BackendError::Bus {
        detail: "PCA9685 read-back mismatch".into(),
    });
    let r = rig(vec![(Slot::M0, m)]);
    assert!(matches!(
        state(&r, ID0),
        ReactorState::Faulted {
            reason: FaultReason::InitFailed { .. }
        }
    ));
    assert!(
        matches!(r.hal.reset_fault(&id(ID0)), Err(HalError::Faulted { .. })),
        "still unhealthy"
    );
    r.w().r(Slot::M0).init_fail = None;
    let info = r.hal.reset_fault(&id(ID0)).unwrap();
    assert_eq!((info.state, info.boot_epoch), (ReactorState::Ready, 1));
}

#[test]
fn power_loss_detected_on_renew_reinitialises() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None)
        .unwrap();
    assert_eq!(
        rx.renew(g.lease, Duration::from_secs(30))
            .unwrap()
            .boot_epoch,
        1
    );
    {
        let mut w = r.w();
        let m = w.r(Slot::M0);
        m.power_lost = true;
        m.outputs.clear();
    }
    let g2 = rx.renew(g.lease, Duration::from_secs(30)).unwrap();
    assert_eq!(g2.boot_epoch, 2);
    let info = rx.info().unwrap();
    assert!(info.outputs.is_empty() && info.leases.len() == 1);
    assert_eq!(r.w().r(Slot::M0).inits, 2);
}

#[test]
fn slow_slot_does_not_block_another_slot() {
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M1, MockReactor::new(ID1)),
    ]);
    r.w().r(Slot::M0).slow = Some(ms(150));
    let rx0 = r.hal.reactor(&id(ID0));
    let rx1 = r.hal.reactor(&id(ID1));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let h = std::thread::spawn(move || {
        let mut n = 0;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            rx0.read_temperatures().unwrap(); // ≈ 450 ms each
            n += 1;
        }
        n
    });
    std::thread::sleep(ms(50));
    for _ in 0..50 {
        rx1.read_temperatures().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let n = h.join().unwrap();
    assert!(n < 25, "M1 unaffected by M0: {n} slow reads of M0 during 50 of M1");
}

#[test]
fn bus_jam_quarantines_slot_others_continue_backoff_reprobe_recovers() {
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M1, MockReactor::new(ID1)),
    ]);
    let rx0 = r.hal.reactor(&id(ID0));
    let rx1 = r.hal.reactor(&id(ID1));
    let g = rx0
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    r.w().r(Slot::M0).jam = true;
    // M1 streams concurrently the whole time.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (s2, rx1c) = (stop.clone(), rx1.clone());
    let streamer = std::thread::spawn(move || {
        let mut n = 0;
        while !s2.load(std::sync::atomic::Ordering::Relaxed) {
            rx1c.read_temperatures().expect("M1 keeps working");
            n += 1;
            std::thread::sleep(ms(5));
        }
        n
    });
    let t_jam = Instant::now();
    assert!(matches!(rx0.read_temperatures(), Err(HalError::Bus { .. })));
    let info = rx0.info().unwrap();
    assert!(matches!(
        info.state,
        ReactorState::Faulted {
            reason: FaultReason::BusJam { .. }
        }
    ));
    assert!(info.leases.is_empty());
    assert!(matches!(
        rx0.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None),
        Err(HalError::Faulted { .. })
    ));
    assert!(
        !r.w().calls(Slot::M0).contains(&Call::AllOff),
        "a jammed slot is not selected for all-off"
    );
    assert!(matches!(
        content(&r, Slot::M0),
        SlotContent::Jammed {
            device_id: Some(_),
            retry_in_s: 1
        }
    ));
    // Quarantine: an explicit scan skips the slot until the back-off elapsed.
    let p0 = probes(&r, Slot::M0);
    r.hal.scan().unwrap();
    assert_eq!(probes(&r, Slot::M0), p0, "no traffic to a quarantined slot");
    let calls_after_jam = r.w().calls(Slot::M0).len();
    // Back-off re-probes at ≈ 0.3 s and ≈ 0.9 s (0.3 + 0.6), nothing else.
    assert!(eventually(ms(1000), || r.w().calls(Slot::M0).len() >= calls_after_jam + 2));
    assert!(t_jam.elapsed() >= ms(850), "back-off: {:?}", t_jam.elapsed());
    let new: Vec<Call> = r.w().calls(Slot::M0)[calls_after_jam..].to_vec();
    assert!(
        new.iter().all(|c| *c == Call::Probe),
        "only backed-off probes: {new:?}"
    );
    assert!(
        r.hal.health(None).unwrap().healthy,
        "a per-slot fault never affects the watchdog"
    );
    assert!(eventually(ms(1000), || r.w().pin_log.last().unwrap().0.elapsed() < ms(100)));
    // Jam gone: the next re-probe (≈ 2.1 s) restores the reactor.
    r.w().r(Slot::M0).jam = false;
    assert!(eventually(ms(2000), || state(&r, ID0) == ReactorState::Ready));
    assert!(t_jam.elapsed() >= ms(1900));
    assert_eq!(rx0.info().unwrap().boot_epoch, 2);
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(streamer.join().unwrap() > 20);
}

#[test]
fn reprobe_now_and_reset_fault_bypass_backoff() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx0 = r.hal.reactor(&id(ID0));
    r.w().r(Slot::M0).jam = true;
    let _ = rx0.read_temperatures();
    let st = r.hal.reprobe_slot(Slot::M0).unwrap();
    assert!(
        matches!(st.content, SlotContent::Jammed { .. }),
        "still jammed: stays quarantined"
    );
    r.w().r(Slot::M0).jam = false;
    let info = r.hal.reset_fault(&id(ID0)).unwrap();
    assert_eq!((info.state, info.boot_epoch), (ReactorState::Ready, 2));
    // Jammed slot with no known device: re-probe now finds the device.
    r.w().r(Slot::M0).jam = true;
    let _ = rx0.read_temperatures();
    r.w().r(Slot::M0).jam = false;
    assert_eq!(
        r.hal.reprobe_slot(Slot::M0).unwrap().content,
        SlotContent::Device { device_id: id(ID0) }
    );
    assert_eq!(state(&r, ID0), ReactorState::Ready);
}

#[test]
fn bus_fault_stops_watchdog_and_recovery_resumes_and_reinitialises() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    r.w().mux_broken = true;
    assert!(matches!(rx.read_temperatures(), Err(HalError::Bus { .. })));
    assert_eq!(
        rx.info().unwrap().consecutive_failures,
        0,
        "Mux errors are not the reactor's fault"
    );
    assert!(eventually(ms(1000), || !r.hal.health(None).unwrap().healthy));
    // The watchdog notices within one period.
    assert!(eventually(ms(100), || !r.hal.health(None).unwrap().watchdog.unwrap().kicking));
    let h = r.hal.health(None).unwrap();
    assert!(!h.watchdog.as_ref().unwrap().kicking && h.watchdog.as_ref().unwrap().stopped_reason.is_some());
    assert_eq!(h.bus.as_ref().unwrap().state, chibio_api::hal::BusState::Fault);
    // Off for `powercycle_off_s` (300 ms), without using the dead bus ...
    std::thread::sleep(ms(100));
    let k = r.w().kicks();
    let rc = r.w().recover_calls;
    std::thread::sleep(ms(100));
    assert_eq!(r.w().kicks(), k, "no toggling while the power is cut");
    assert_eq!(r.w().recover_calls, rc, "no recovery without power");
    // ... then the power returns, and after the boot wait (100 ms) the bus
    // is tried again ...
    assert!(eventually(ms(500), || r.w().kicks() > k));
    assert_eq!(r.w().recover_calls, rc, "no recovery before the boot wait");
    assert!(eventually(ms(500), || r.w().recover_calls > rc));
    assert!(!r.hal.health(None).unwrap().healthy, "still a bus fault");
    assert!(matches!(rx.read_temperatures(), Err(HalError::Unavailable { .. })), "still paused");
    // ... and as it stays unusable, the power is cut again, and so on.
    let kicking = || r.hal.health(None).unwrap().watchdog.as_ref().unwrap().kicking;
    for _ in 0..2 {
        assert!(eventually(ms(1000), || !kicking()));
        assert!(eventually(ms(1000), kicking));
    }
    r.w().mux_broken = false;
    assert!(eventually(ms(2000), || r.hal.health(None).unwrap().healthy));
    std::thread::sleep(ms(100));
    assert!(kicking());
    // Reactors lost power: re-initialised after the boot wait.
    assert!(eventually(ms(1000), || rx.info().unwrap().boot_epoch == 2));
    assert_eq!(rx.info().unwrap().state, ReactorState::Ready);
}

#[test]
fn stuck_executor_stops_watchdog_until_it_progresses() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    r.w().r(Slot::M0).slow = Some(ms(1000));
    let rx2 = rx.clone();
    let h = std::thread::spawn(move || rx2.renew(g.lease, Duration::from_secs(30)));
    std::thread::sleep(ms(200));
    let hh = r.hal.health(None).unwrap();
    assert!(hh.slots.iter().all(|s| s.stuck.is_none()), "not stuck yet");
    assert!(hh.healthy);
    assert!(eventually(ms(800), || !r.hal.health(None).unwrap().healthy));
    assert!(eventually(ms(100), || !r.hal.health(None).unwrap().watchdog.unwrap().kicking));
    let hh = r.hal.health(None).unwrap();
    let stuck = hh.slots.iter().find(|s| s.slot == Slot::M0).and_then(|s| s.stuck.clone()).expect("M0 stuck");
    assert_eq!(stuck.current_op.as_deref(), Some("renew"));
    assert!(!hh.watchdog.as_ref().unwrap().kicking);
    r.w().r(Slot::M0).slow = None;
    h.join().unwrap().unwrap();
    assert!(eventually(ms(500), || r.hal.health(None).unwrap().healthy));
    assert!(
        eventually(ms(1000), || rx.info().unwrap().boot_epoch == 2),
        "re-init after the watchdog stopped"
    );
}

#[test]
fn concurrent_scans_are_coalesced() {
    // Scan requests queue on `hal-maint`; the ones waiting together get
    // one scan, a request made while a scan runs gets a new one. So a first
    // (slow) scan keeps `hal-maint` busy while the two requests queue up:
    // started together on an idle HAL, a busy CI runner may queue the
    // second only after the first was taken, and then it rightly scans
    // again.
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    r.w().r(Slot::M0).slow = Some(ms(300));
    let p0 = probes(&r, Slot::M0);
    let hal = &r.hal;
    std::thread::scope(|s| {
        let first = s.spawn(|| hal.scan().unwrap());
        assert!(eventually(ms(2000), || probes(&r, Slot::M0) > p0), "first scan probing");
        let a = s.spawn(|| hal.scan().unwrap());
        let b = s.spawn(|| hal.scan().unwrap());
        first.join().unwrap();
        assert_eq!(a.join().unwrap(), b.join().unwrap());
    });
    assert_eq!(probes(&r, Slot::M0), p0 + 2, "{:?}", r.w().calls(Slot::M0));
}

#[test]
fn admin_all_off_and_shutdown() {
    let r = rig(vec![
        (Slot::M0, MockReactor::new(ID0)),
        (Slot::M1, MockReactor::new(ID1)),
    ]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None)
        .unwrap();
    r.hal.all_off(&id(ID0)).unwrap();
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0);
    assert!(rx.info().unwrap().leases.is_empty());
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(30))
        .unwrap();
    rx.set_outputs(g.lease, &[OutputLevel::new(LEDA, 0.5)], None)
        .unwrap();
    let be = r.be.clone();
    r.hal.shutdown();
    assert_eq!(be.w().r(Slot::M0).out(LEDA), 0.0, "all-off on shutdown");
    assert!(be.w().calls(Slot::M1).contains(&Call::AllOff));
    assert!(!be.w().pin_log.last().unwrap().1, "pin left low");
    let k = be.w().kicks();
    std::thread::sleep(ms(100));
    assert_eq!(be.w().kicks(), k, "watchdog stopped");
    assert!(matches!(
        rx.read_temperatures(),
        Err(HalError::Unavailable { .. })
    ));
    assert!(matches!(r.hal.scan(), Err(HalError::Unavailable { .. })));
}

#[test]
fn a_misread_device_id_does_not_replace_the_reactor() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let boot_epoch = || r.hal.reactor(&id(ID0)).info().unwrap().boot_epoch;
    // One or two misreads: still the same reactor, not re-initialised.
    for n in 1..=2 {
        r.w().r(Slot::M0).id_script = vec![id("999"); n].into();
        let s = r.hal.scan().unwrap();
        assert_eq!(s.len(), 1, "{n} misread(s): {s:?}");
        assert_eq!(r.hal.reactor(&id(ID0)).info().unwrap().state, ReactorState::Ready);
        assert_eq!(boot_epoch(), 1);
        assert!(r.w().r(Slot::M0).id_script.is_empty());
    }
    // Three times the same: it is another reactor.
    r.w().r(Slot::M0).id = Some(id("999"));
    r.hal.scan().unwrap();
    assert_eq!(r.hal.reactor(&id(ID0)).info().unwrap().state, ReactorState::Absent);
    assert_eq!(r.hal.reactor(&id("999")).info().unwrap().state, ReactorState::Ready);
}
