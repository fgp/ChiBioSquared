//! Completion events of timed actions (docs/hal.md, "Timed actions"): tagged
//! `run_pump` / `pulse` record an `ActionCompletion` when the stop has been
//! applied; `wait_events` is the long poll. Virtual clock, mock backend.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chibio_api::backend::{BackendError, PumpDrive};
use chibio_api::hal::{
    DEFAULT_START_DEADLINE, ActionCompletion, ActionEvents, CompletionReason, Controller, HalAdmin, HalConfig, HalError,
    OutputLevel, Reactor, SpectrumRequest, TimedAction,
};
use chibio_api::{Band, Direction, LeaseId, Led, Output, PumpId, Resource, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, VirtualClock};
use chibio_hal_core::{HalCore, HalCoreOptions};
use common::*;

/// Allowed lateness of an actuation (see `precise_timing.rs`).
const TOL: Duration = Duration::from_millis(20);
const LEDD: Output = Output::Led(Led::D);
const LEDA: Output = Output::Led(Led::A);

struct V {
    clock: Arc<VirtualClock>,
    be: MockBackend,
    hal: HalCore<MockBackend>,
}

impl V {
    fn new() -> Self {
        Self::with_config(HalConfig::default())
    }

    fn with_config(cfg: HalConfig) -> Self {
        let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
        let be = MockBackend::new(clock.clone(), Slot::ALL.to_vec());
        be.w().reactors.insert(Slot::M0, MockReactor::new(ID0));
        clock.set_auto_advance(true);
        let hal = HalCore::start(Arc::new(be.clone()), clock.clone(), cfg, HalCoreOptions::default()).expect("start");
        clock.set_auto_advance(false);
        V { clock, be, hal }
    }

    fn rx(&self) -> Arc<dyn Reactor> {
        self.hal.reactor(&id(ID0))
    }

    fn run(&self, d: Duration) {
        let t = self.clock.now() + d;
        assert_eq!(self.clock.run_until(t), t, "stalled:\n{}", self.clock.describe());
    }

    fn lease(&self, rx: &dyn Reactor, res: &[Resource], d: Duration) -> LeaseId {
        rx.acquire("dev/t", res, d).unwrap().lease
    }

    fn times(&self, f: impl Fn(&Call) -> bool) -> Vec<MonoTime> {
        self.be
            .w()
            .tlog
            .iter()
            .filter(|(_, s, c)| *s == Slot::M0 && f(c))
            .map(|(t, _, _)| *t)
            .collect()
    }

    /// Everything after `after`, without waiting.
    fn events(&self, after: u64) -> ActionEvents {
        self.rx().wait_events(after, Duration::ZERO).unwrap()
    }

    fn slow(&self, d: Option<Duration>) {
        self.be.w().r(Slot::M0).slow = d;
    }
}

impl Drop for V {
    fn drop(&mut self) {
        // The shutdown all-off needs time to pass.
        self.clock.set_auto_advance(true);
    }
}

fn lv(o: Output, l: f64) -> OutputLevel {
    OutputLevel::new(o, l)
}

fn pump_action(p: PumpId, d: Direction) -> TimedAction {
    TimedAction::Pump { pump: p, direction: d }
}

fn only(ev: &ActionEvents) -> &ActionCompletion {
    assert_eq!(ev.events.len(), 1, "{ev:?}");
    &ev.events[0]
}

fn abs_diff(a: Duration, b: Duration) -> Duration {
    a.abs_diff(b)
}

// ---------------------------------------------------------------------------
// Pumps
// ---------------------------------------------------------------------------

#[test]
fn tagged_pump_completes_with_actual_times() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P1)], Duration::from_secs(60));
    v.slow(Some(ms(3)));
    // (Calls complete at frozen time: only backend calls take virtual time,
    // so drive the clock while the call runs.)
    let t0 = v.clock.now();
    std::thread::scope(|sc| {
        let h = sc.spawn(|| rx.run_pump(g, PumpId::P1, Direction::Reverse, ms(1000), Some(42), DEFAULT_START_DEADLINE));
        while !h.is_finished() {
            v.run(ms(1));
            std::thread::yield_now();
        }
        h.join().unwrap().unwrap();
    });
    // The loop may spin a few more 1 ms steps after the start write; on a
    // slow machine that shifts the pump's start within [t0, t_ret].
    let spin = v.clock.now() - t0;
    assert!(v.events(0).events.is_empty(), "nothing completed yet");
    v.run(ms(1300));
    let ev = v.events(0);
    let c = only(&ev);
    assert_eq!(c.seq, 1);
    assert_eq!(c.tag, 42);
    assert_eq!(c.action, pump_action(PumpId::P1, Direction::Reverse));
    assert_eq!(c.requested, ms(1000));
    assert_eq!(c.reason, CompletionReason::Completed);
    // ran = start write done -> stop write done: the 3 ms stop write counts.
    assert!(abs_diff(c.ran, ms(1003)) <= TOL, "ran {:?}", c.ran);
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
    // age: time since the stop, at the moment of the reply.
    let a1 = c.age;
    assert!(a1 >= ms(250) && a1 <= ms(350) + spin, "age {a1:?} (spin {spin:?})");
    v.run(ms(500));
    let a2 = only(&v.events(0)).age;
    assert!(abs_diff(a2, a1 + ms(500)) <= ms(1), "{a1:?} -> {a2:?}");
    // Nothing after it.
    assert!(v.events(1).events.is_empty());
}

#[test]
fn untagged_actions_produce_no_completion() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P1), Resource::Output(LEDD)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P1, Direction::Forward, ms(300), None, DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, LEDD, 0.5, ms(300), None, DEFAULT_START_DEADLINE).unwrap();
    // A tag on a stop is ignored.
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::ZERO, Some(5), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(800));
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.0);
    assert!(v.events(0).events.is_empty());
}

#[test]
fn replacing_and_stopping_a_pump_complete_with_their_reasons() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P1), Resource::Pump(PumpId::P2)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::from_secs(5), Some(1), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(400));
    rx.run_pump(g, PumpId::P1, Direction::Reverse, Duration::from_secs(5), Some(2), DEFAULT_START_DEADLINE).unwrap();
    let ev = v.events(0);
    let c = only(&ev);
    assert_eq!((c.tag, c.reason), (1, CompletionReason::Replaced));
    assert!(abs_diff(c.ran, ms(400)) <= TOL, "{:?}", c.ran);
    assert_eq!(c.action, pump_action(PumpId::P1, Direction::Forward));

    v.run(ms(250));
    rx.run_pump(g, PumpId::P1, Direction::Reverse, Duration::ZERO, None, DEFAULT_START_DEADLINE).unwrap();
    let ev = v.events(1);
    let c = only(&ev);
    assert_eq!((c.seq, c.tag, c.reason), (2, 2, CompletionReason::Stopped));
    assert!(abs_diff(c.ran, ms(250)) <= TOL);

    // stop_pumps stops every tagged pump of the lease.
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::from_secs(5), Some(3), DEFAULT_START_DEADLINE).unwrap();
    rx.run_pump(g, PumpId::P2, Direction::Forward, Duration::from_secs(5), Some(4), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(100));
    rx.stop_pumps(g).unwrap();
    let ev = v.events(2);
    let mut got: Vec<_> = ev.events.iter().map(|c| (c.seq, c.tag, c.reason)).collect();
    got.sort_by_key(|c| c.0);
    assert_eq!(got, vec![(3, 3, CompletionReason::Stopped), (4, 4, CompletionReason::Stopped)]);
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
}

#[test]
fn releasing_or_losing_the_lease_completes_with_lease_lost() {
    let v = V::new();
    let rx = v.rx();
    let res = [Resource::Pump(PumpId::P1), Resource::Output(LEDD)];
    let g = v.lease(&*rx, &res, Duration::from_secs(60));
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::from_secs(50), Some(1), DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(50), Some(2), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(500));
    rx.release(g).unwrap();
    let ev = v.events(0);
    assert_eq!(ev.events.len(), 2, "{ev:?}");
    for c in &ev.events {
        assert_eq!(c.reason, CompletionReason::LeaseLost, "{c:?}");
        assert!(abs_diff(c.ran, ms(500)) <= TOL, "{c:?}");
    }
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.0);
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);

    // Expiry (not renewed): the safety tick drops the lease.
    let g = v.lease(&*rx, &res, Duration::from_secs(2));
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::from_secs(50), Some(3), DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(50), Some(4), DEFAULT_START_DEADLINE).unwrap();
    v.run(Duration::from_secs(3));
    let ev = v.events(2);
    assert_eq!(ev.events.len(), 2, "{ev:?}");
    for c in &ev.events {
        assert_eq!(c.reason, CompletionReason::LeaseLost, "{c:?}");
        // Expiry is noticed by the 250 ms backstop tick.
        assert!(c.ran >= Duration::from_secs(2) && c.ran <= ms(2300), "{c:?}");
    }
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.0);
    // `force_release` too.
    let g = v.lease(&*rx, &res, Duration::from_secs(60));
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(50), Some(5), DEFAULT_START_DEADLINE).unwrap();
    assert_eq!(v.hal.force_release(&id(ID0), None).unwrap(), 1);
    assert_eq!(only(&v.events(4)).reason, CompletionReason::LeaseLost);
}

#[test]
fn device_fault_and_all_off_complete_with_fault() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P3), Resource::Output(LEDD)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P3, Direction::Forward, Duration::from_secs(50), Some(1), DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(50), Some(2), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(300));
    // all_off (HAL admin)
    v.hal.all_off(&id(ID0)).unwrap();
    let ev = v.events(0);
    assert_eq!(ev.events.len(), 2, "{ev:?}");
    for c in &ev.events {
        assert_eq!(c.reason, CompletionReason::Fault);
        assert!(abs_diff(c.ran, ms(300)) <= TOL);
    }

    // A device fault (internal thermometer dies while the IR answers).
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P3), Resource::Output(LEDD)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P3, Direction::Forward, Duration::from_secs(50), Some(3), DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(50), Some(4), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(700));
    v.be.w().r(Slot::M0).internal = Err(BackendError::Timeout { detail: "x".into() });
    assert!(matches!(rx.read_temperatures(), Err(HalError::Faulted { .. })));
    // Events stay readable on a faulted device.
    let ev = v.events(2);
    assert_eq!(ev.events.len(), 2, "{ev:?}");
    for c in &ev.events {
        assert_eq!(c.reason, CompletionReason::Fault);
        assert!(abs_diff(c.ran, ms(700)) <= TOL);
    }
}

#[test]
fn a_pump_stop_during_a_measurement_is_recorded_at_the_shot_boundary() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P2)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P2, Direction::Forward, ms(700), Some(8), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(500));
    v.be.w().r(Slot::M0).slow_spectrum = Some(ms(300));
    let req = SpectrumRequest {
        bands: Band::ALL.to_vec(),
        gain: 10,
        steps: 10,
        illumination: vec![],
        exclusive_optics: false,
    };
    let h = {
        let rx = rx.clone();
        std::thread::spawn(move || rx.measure_spectrum(&req))
    };
    assert!(eventually(Duration::from_secs(5), || !v.times(|c| matches!(c, Call::Spectrum(..))).is_empty()));
    v.run(Duration::from_secs(2));
    h.join().unwrap().unwrap();
    let ev = v.events(0);
    let c = only(&ev);
    assert_eq!(c.reason, CompletionReason::Completed);
    // The stop write is applied between the two shots (800 ms), after the
    // 700 ms deadline: the event says so.
    assert!(c.ran >= ms(700) && c.ran <= ms(800) + TOL, "ran {:?}", c.ran);
}

// ---------------------------------------------------------------------------
// Pulses
// ---------------------------------------------------------------------------

#[test]
fn pulse_switches_on_and_off_on_the_precise_timer() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(LEDD)], Duration::from_secs(60));
    // Odd phase of the 250 ms tick.
    v.run(ms(137));
    rx.pulse(g, LEDD, 0.4, ms(1500), Some(7), DEFAULT_START_DEADLINE).unwrap();
    let info = rx.info().unwrap();
    assert_eq!(info.pulses.len(), 1);
    assert_eq!((info.pulses[0].output, info.pulses[0].level), (LEDD, 0.4));
    assert!(info.pulses[0].remaining <= ms(1500) && info.pulses[0].remaining >= ms(1490));
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.4);
    v.run(ms(2000));
    let on = v.times(|c| matches!(c, Call::SetOutput(LEDD, x) if *x == 0.4));
    let off = v.times(|c| matches!(c, Call::SetOutput(LEDD, x) if *x == 0.0));
    assert_eq!((on.len(), off.len()), (1, 1), "{on:?} {off:?}");
    let late = (off[0] - on[0]).saturating_sub(ms(1500));
    assert!(late <= TOL, "switched off {late:?} late");
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.0);
    assert!(rx.info().unwrap().pulses.is_empty());
    let ev = v.events(0);
    let c = only(&ev);
    assert_eq!(c.action, TimedAction::Pulse { output: LEDD, level: 0.4 });
    assert_eq!((c.tag, c.reason, c.requested), (7, CompletionReason::Completed, ms(1500)));
    assert!(abs_diff(c.ran, ms(1500)) <= TOL);
}

#[test]
fn pulse_is_not_subject_to_the_uv_ttl_but_to_max_pulse() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(Output::Uv), Resource::Output(LEDA)], Duration::from_secs(120));
    // UV needs a TTL <= 120 s in set_outputs; a pulse may run longer.
    rx.pulse(g, Output::Uv, 1.0, Duration::from_secs(600), None, DEFAULT_START_DEADLINE).unwrap();
    for _ in 0..12 {
        rx.renew(g, Duration::from_secs(120)).unwrap();
        v.run(Duration::from_secs(55));
    }
    assert_eq!(v.be.w().r(Slot::M0).out(Output::Uv), 0.0, "ended at 600 s");
    let ups = v.times(|c| matches!(c, Call::SetOutput(Output::Uv, x) if *x == 1.0));
    let offs = v.times(|c| matches!(c, Call::SetOutput(Output::Uv, x) if *x == 0.0));
    assert_eq!((ups.len(), offs.len()), (1, 1));
    assert!(offs[0] - ups[0] >= Duration::from_secs(600) && offs[0] - ups[0] <= Duration::from_secs(600) + TOL);
}

#[test]
fn pulse_arguments_are_validated() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(
        &*rx,
        &[Resource::Output(LEDD), Resource::Output(Output::Stir), Resource::Output(Output::Heat), Resource::Output(Output::Laser650)],
        Duration::from_secs(60),
    );
    let bad = |r: Result<(), HalError>, what: &str| {
        assert!(matches!(r, Err(HalError::InvalidArgument { .. })), "{what}: {r:?}");
    };
    let s = Duration::from_secs(1);
    bad(rx.pulse(g, Output::Stir, 0.5, s, None, DEFAULT_START_DEADLINE), "stir");
    bad(rx.pulse(g, Output::Heat, 0.5, s, None, DEFAULT_START_DEADLINE), "heat");
    bad(rx.pulse(g, LEDD, 0.5, Duration::ZERO, None, DEFAULT_START_DEADLINE), "zero duration");
    bad(rx.pulse(g, LEDD, 0.5, Duration::from_secs(3601), None, DEFAULT_START_DEADLINE), "> max_pulse");
    bad(rx.pulse(g, LEDD, 0.0, s, None, DEFAULT_START_DEADLINE), "level 0");
    bad(rx.pulse(g, LEDD, 1.5, s, None, DEFAULT_START_DEADLINE), "level > 1");
    bad(rx.pulse(g, LEDD, -0.1, s, None, DEFAULT_START_DEADLINE), "level < 0");
    bad(rx.pulse(g, LEDD, f64::NAN, s, None, DEFAULT_START_DEADLINE), "NaN");
    // Not covered by the lease.
    assert!(matches!(rx.pulse(g, LEDA, 0.5, s, None, DEFAULT_START_DEADLINE), Err(HalError::NotLeased { .. })));
    // Unknown lease.
    assert!(matches!(rx.pulse(LeaseId(1), LEDD, 0.5, s, None, DEFAULT_START_DEADLINE), Err(HalError::LeaseExpired { .. })));
    // Valid boundaries.
    rx.pulse(g, LEDD, 1.0, Duration::from_secs(3600), None, DEFAULT_START_DEADLINE).unwrap();
    rx.pulse(g, Output::Laser650, 0.1, Duration::from_millis(1), None, DEFAULT_START_DEADLINE).unwrap();
    // Nothing was switched on by a rejected call.
    assert_eq!(v.be.w().r(Slot::M0).out(Output::Stir), 0.0);
    // The limit is the configured one.
    let mut cfg = HalConfig::default();
    cfg.safety.max_pulse = Duration::from_secs(5);
    let v2 = V::with_config(cfg);
    let rx2 = v2.rx();
    let g2 = v2.lease(&*rx2, &[Resource::Output(LEDD)], Duration::from_secs(60));
    bad(rx2.pulse(g2, LEDD, 0.5, Duration::from_secs(6), None, DEFAULT_START_DEADLINE), "> configured max_pulse");
    rx2.pulse(g2, LEDD, 0.5, Duration::from_secs(5), None, DEFAULT_START_DEADLINE).unwrap();
}

#[test]
fn a_later_set_outputs_or_pulse_replaces_a_pulse() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(LEDD), Resource::Output(LEDA)], Duration::from_secs(60));
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(30), Some(1), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(200));
    // Another pulse of the same output.
    rx.pulse(g, LEDD, 0.6, Duration::from_secs(30), Some(2), DEFAULT_START_DEADLINE).unwrap();
    let ev = v.events(0);
    let c = only(&ev);
    assert_eq!((c.tag, c.reason), (1, CompletionReason::Replaced));
    assert!(abs_diff(c.ran, ms(200)) <= TOL);
    // set_outputs > 0 replaces it, and the output stays on (no deadline any
    // more).
    rx.set_outputs(g, &[lv(LEDD, 0.2)], None).unwrap();
    assert_eq!(only(&v.events(1)).reason, CompletionReason::Replaced);
    assert!(rx.info().unwrap().pulses.is_empty());
    v.run(Duration::from_secs(40));
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.2, "no deadline survived");
    // A pulse over a plain set_outputs level, then level 0 stops it.
    rx.pulse(g, LEDD, 0.9, Duration::from_secs(30), Some(3), DEFAULT_START_DEADLINE).unwrap();
    rx.set_outputs(g, &[lv(LEDD, 0.0)], None).unwrap();
    let ev = v.events(2);
    let c = only(&ev);
    assert_eq!((c.seq, c.tag, c.reason), (3, 3, CompletionReason::Stopped));
    assert_eq!(v.be.w().r(Slot::M0).out(LEDD), 0.0);
    // Other outputs are not affected.
    rx.pulse(g, LEDD, 0.9, Duration::from_secs(30), Some(4), DEFAULT_START_DEADLINE).unwrap();
    rx.set_outputs(g, &[lv(LEDA, 0.5)], None).unwrap();
    assert!(v.events(3).events.is_empty());
    assert_eq!(rx.info().unwrap().pulses.len(), 1);
}

// ---------------------------------------------------------------------------
// wait_events
// ---------------------------------------------------------------------------

#[test]
fn wait_events_returns_at_once_when_events_are_pending() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(LEDD)], Duration::from_secs(60));
    rx.pulse(g, LEDD, 0.3, ms(100), Some(1), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(300));
    // Frozen virtual time: if this blocked, the test would hang.
    let ev = rx.wait_events(0, Duration::from_secs(30)).unwrap();
    assert_eq!(only(&ev).tag, 1);
    // Events at or before `after_seq` are not repeated.
    assert!(rx.wait_events(1, Duration::ZERO).unwrap().events.is_empty());
}

#[test]
fn wait_events_blocks_until_a_completion_arrives() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(LEDD)], Duration::from_secs(60));
    rx.pulse(g, LEDD, 0.3, Duration::from_secs(5), Some(9), DEFAULT_START_DEADLINE).unwrap();
    let rx2 = rx.clone();
    let h = std::thread::spawn(move || rx2.wait_events(0, Duration::from_secs(30)));
    v.run(Duration::from_secs(4));
    std::thread::sleep(ms(100));
    assert!(!h.is_finished(), "returned before anything completed");
    v.run(Duration::from_secs(2));
    let ev = h.join().unwrap().unwrap();
    let c = only(&ev);
    assert_eq!((c.tag, c.reason), (9, CompletionReason::Completed));
}

#[test]
fn wait_events_times_out_empty() {
    let v = V::new();
    let rx = v.rx();
    let rx2 = rx.clone();
    let h = std::thread::spawn(move || rx2.wait_events(0, Duration::from_secs(2)));
    // Let the waiter take its deadline before virtual time moves: if the
    // thread started after `v.run`, its deadline would be 2 s past that.
    std::thread::sleep(ms(200));
    v.run(ms(1500));
    std::thread::sleep(ms(100));
    assert!(!h.is_finished());
    v.run(ms(600));
    let ev = h.join().unwrap().unwrap();
    assert!(ev.events.is_empty() && !ev.truncated);
}

#[test]
fn wait_events_argument_and_device_checks() {
    let v = V::new();
    let rx = v.rx();
    assert!(matches!(rx.wait_events(0, ms(30_001)), Err(HalError::InvalidArgument { .. })));
    let unknown = v.hal.reactor(&id(ID1));
    assert!(matches!(unknown.wait_events(0, Duration::ZERO), Err(HalError::Absent { .. })));
}

#[test]
fn seq_is_continuous_and_the_buffer_truncates_at_1024() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(LEDD)], Duration::from_secs(120));
    let n = 1100u64;
    for i in 0..n {
        // Each pulse replaces the previous one: one completion per call after
        // the first.
        rx.pulse(g, LEDD, 0.1, Duration::from_secs(50), Some(i), DEFAULT_START_DEADLINE).unwrap();
    }
    // The buffer keeps 1024; an answer carries as many as fit one
    // message, the oldest first.
    let fits = |ev: &chibio_api::hal::ActionEvents| {
        ev.events.iter().map(|c| c.size_bound()).sum::<usize>() <= chibio_api::hal::ActionEvents::EVENTS_BUDGET
    };
    let last = n - 1; // completions with seq 1..=n-1
    let oldest = last - 1023;
    let ev = v.events(0);
    assert!(ev.truncated);
    assert!(ev.events.len() > 1 && fits(&ev));
    assert_eq!(ev.events[0].seq, oldest);
    // Reading on to the end: continuous, never truncated again.
    let mut after = ev.events.last().unwrap().seq;
    let mut seen = ev.events.len();
    while after < last {
        let ev = v.events(after);
        assert!(!ev.truncated);
        assert!(!ev.events.is_empty() && fits(&ev));
        assert_eq!(ev.events[0].seq, after + 1, "seq gap");
        for w in ev.events.windows(2) {
            assert_eq!(w[1].seq, w[0].seq + 1, "seq gap");
        }
        // tags map seq - 1.
        assert!(ev.events.iter().all(|c| c.tag == c.seq - 1));
        after = ev.events.last().unwrap().seq;
        seen += ev.events.len();
    }
    assert_eq!(seen, 1024);
    // A reader that kept up is not truncated.
    let ev = v.events(last - 5);
    assert!(!ev.truncated);
    assert_eq!(ev.events.len(), 5);
    // Exactly at the edge: asking from the oldest-1 is complete.
    let ev = v.events(oldest - 1);
    assert!(!ev.truncated);
    assert_eq!(ev.events[0].seq, oldest);
    let ev = v.events(oldest - 2);
    assert!(ev.truncated);
}

#[test]
fn instance_id_is_stable_in_a_process_and_differs_between_hals() {
    let v = V::new();
    let rx = v.rx();
    let a = rx.wait_events(0, Duration::ZERO).unwrap().instance_id;
    let g = v.lease(&*rx, &[Resource::Output(LEDD)], Duration::from_secs(60));
    rx.pulse(g, LEDD, 0.3, ms(50), Some(1), DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(200));
    let b = rx.wait_events(0, Duration::ZERO).unwrap().instance_id;
    assert_eq!(a, b);
    assert_ne!(a, 0);
    let v2 = V::new();
    assert_ne!(v2.rx().wait_events(0, Duration::ZERO).unwrap().instance_id, a);
}
