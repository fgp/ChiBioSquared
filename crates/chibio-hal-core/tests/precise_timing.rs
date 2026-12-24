//! Actuation timing (docs/hal.md, "Timed actions"): pump stops and stirrer spin-up steps
//! happen at their deadline, not at the next 250 ms safety tick, also while a
//! long measurement runs on the same slot. Virtual clock, default
//! configuration (`safety_tick` = 250 ms), mock backend with a call log
//! stamped with virtual time.

mod common;

use std::sync::Arc;
use std::time::Duration;

use chibio_api::backend::PumpDrive;
use chibio_api::hal::{DEFAULT_START_DEADLINE, Controller, HalConfig, OutputLevel, Reactor, SpectrumRequest};
use chibio_api::{Band, Direction, LeaseId, Output, PumpId, Resource, Slot};
use chibio_clock::{Clock, EpochMs, MonoTime, VirtualClock};
use chibio_hal_core::{HalCore, HalCoreOptions};
use common::*;

/// Latency allowed for an actuation in the normal case. The virtual clock is
/// exact, so only the (virtual) duration of backend calls shows up; this is
/// the budget for a couple of them.
const TOL: Duration = Duration::from_millis(20);

struct V {
    clock: Arc<VirtualClock>,
    be: MockBackend,
    hal: HalCore<MockBackend>,
}

impl V {
    fn new() -> Self {
        let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
        let be = MockBackend::new(clock.clone(), Slot::ALL.to_vec());
        be.w().reactors.insert(Slot::M0, MockReactor::new(ID0));
        clock.set_auto_advance(true);
        let hal = HalCore::start(
            Arc::new(be.clone()),
            clock.clone(),
            HalConfig::default(),
            HalCoreOptions::default(),
        )
        .expect("start");
        clock.set_auto_advance(false);
        assert_eq!(HalConfig::default().safety_tick, ms(250));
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

    /// Entry times of calls matching `f` from the clock-stamped log.
    fn times(&self, f: impl Fn(&Call) -> bool) -> Vec<MonoTime> {
        self.be
            .w()
            .tlog
            .iter()
            .filter(|(_, s, c)| *s == Slot::M0 && f(c))
            .map(|(t, _, _)| *t)
            .collect()
    }

    fn pump_calls(&self, p: PumpId, drive: PumpDrive) -> Vec<MonoTime> {
        self.times(|c| *c == Call::SetPump(p, drive))
    }

    /// Runs a blocking HAL call on another thread while virtual time moves
    /// in 1 ms steps (needed when backend calls take virtual time).
    fn timed<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
        std::thread::scope(|sc| {
            let h = sc.spawn(f);
            while !h.is_finished() {
                self.run(ms(1));
                std::thread::yield_now();
            }
            h.join().unwrap()
        })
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

/// A pump run of `dur` stops `dur` after the write that switched it on
/// returned (every backend call takes 3 ms of virtual time here).
fn stop_latency(dur: Duration, offset: Duration) -> Duration {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P1)], Duration::from_secs(60));
    // Start at an arbitrary phase of the 250 ms tick.
    v.run(offset);
    v.slow(Some(ms(3)));
    v.timed(|| rx.run_pump(g, PumpId::P1, Direction::Forward, dur, None, DEFAULT_START_DEADLINE)).unwrap();
    v.run(dur + Duration::from_secs(1));
    let on = v.pump_calls(PumpId::P1, PumpDrive::Forward);
    let off = v.pump_calls(PumpId::P1, PumpDrive::Off);
    assert_eq!((on.len(), off.len()), (1, 1), "{on:?} {off:?}");
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
    (off[0] - on[0]) - ms(3) - dur
}

#[test]
fn pump_runs_stop_at_their_deadline_not_at_the_tick() {
    for dur in [ms(200), ms(1000), ms(30)] {
        for offset in [ms(1), ms(100), ms(249)] {
            let late = stop_latency(dur, offset);
            assert!(late <= TOL, "{dur:?} at +{offset:?}: stopped {late:?} late");
        }
    }
}

#[test]
fn spinup_steps_at_their_legacy_times() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(Output::Stir)], Duration::from_secs(60));
    v.run(ms(120));
    v.slow(Some(ms(3)));
    v.timed(|| rx.set_outputs(g, &[lv(Output::Stir, 0.9)], None)).unwrap();
    v.run(Duration::from_secs(5));
    let is = |lvl: f64| move |c: &Call| matches!(c, Call::SetOutput(Output::Stir, x) if (*x - lvl).abs() < 1e-9);
    let kick = v.times(is(1.0));
    let step2 = v.times(is(0.5));
    let step3 = v.times(is(0.7));
    let target = v.times(is(0.9));
    assert_eq!((kick.len(), step2.len(), step3.len(), target.len()), (1, 1, 1, 1));
    // Legacy: 1.0 for 1.5 s, 0.5 for 0.75 s, 0.7 for 0.75 s, then the target.
    let d1 = (step2[0] - kick[0]) - ms(3) - ms(1500);
    let d2 = (step3[0] - step2[0]) - ms(750);
    let d3 = (target[0] - step3[0]) - ms(750);
    for d in [d1, d2, d3] {
        assert!(d <= TOL, "spin-up step {d:?} late");
    }
    assert_eq!(v.be.w().r(Slot::M0).out(Output::Stir), 0.9);
}

#[test]
fn pump_stop_during_a_multi_shot_measurement_waits_at_most_one_shot() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P2)], Duration::from_secs(60));
    // Pump (until 0.7 s) ends during the first of two 300 ms shots that start
    // at 0.5 s: it must stop at the shot boundary (0.8 s), not after the
    // whole job (1.1 s).
    let t_pump = v.clock.now();
    rx.run_pump(g, PumpId::P2, Direction::Forward, ms(700), None, DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(500));
    v.be.w().r(Slot::M0).slow_spectrum = Some(ms(300));
    let req = SpectrumRequest {
        bands: Band::ALL.to_vec(),
        gain: 10,
        steps: 10,
        illumination: vec![],
        exclusive_optics: false,
    };
    let t0 = v.clock.now();
    let h = {
        let rx = rx.clone();
        std::thread::spawn(move || rx.measure_spectrum(&req))
    };
    assert!(eventually(Duration::from_secs(5), || !v.times(|c| matches!(c, Call::Spectrum(..))).is_empty()));
    v.run(Duration::from_secs(2));
    h.join().unwrap().unwrap();
    let shots = v.times(|c| matches!(c, Call::Spectrum(..)));
    let off = v.pump_calls(PumpId::P2, PumpDrive::Off);
    assert_eq!(shots.len(), 2, "{shots:?}");
    assert_eq!(off.len(), 1, "{off:?}");
    assert_eq!(shots[1] - t0, ms(300));
    // Stopped between the shots: at the boundary, one shot's worth late at
    // most, and well before the job ended.
    assert!(off[0] >= shots[1], "stopped inside a shot?");
    assert!(off[0] - shots[1] <= TOL, "{:?}", off[0] - shots[1]);
    let late = off[0] - (t_pump + ms(700));
    assert!(late <= ms(300) + TOL, "stopped {late:?} after its deadline");
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P2), PumpDrive::Off);
}

#[test]
fn spinup_steps_continue_through_a_measurement() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(Output::Stir)], Duration::from_secs(60));
    let t_kick = v.clock.now();
    rx.set_outputs(g, &[lv(Output::Stir, 0.5)], None).unwrap();
    v.run(ms(1000));
    // Two 700 ms shots (1.0-1.7 s, 1.7-2.4 s). The step to 0.5 is due at
    // 1.5 s, inside shot 1: it must be written at the shot boundary (1.7 s).
    v.be.w().r(Slot::M0).slow_spectrum = Some(ms(700));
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
    v.run(Duration::from_secs(3));
    h.join().unwrap().unwrap();
    let shots = v.times(|c| matches!(c, Call::Spectrum(..)));
    let writes = v.times(|c| matches!(c, Call::SetOutput(Output::Stir, x) if *x == 0.5));
    assert_eq!((shots.len(), writes.len()), (2, 2), "{shots:?} {writes:?}");
    assert!(writes[0] >= shots[1] && writes[0] - shots[1] <= TOL, "{:?}", writes[0] - shots[1]);
    let late = (writes[0] - t_kick) - ms(1500);
    assert!(late <= ms(700) + TOL, "{late:?}");
    // The final step (to the target, due at 2.25 s) lands after the job.
    assert!(writes[1] >= shots[1] + ms(700));
    assert_eq!(v.be.w().r(Slot::M0).out(Output::Stir), 0.5);
}

#[test]
fn a_new_pump_run_replaces_the_old_one_and_wakes_the_timer() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P3)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P3, Direction::Forward, Duration::from_secs(30), None, DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(1010));
    // The timer sleeps towards 30 s (or the next tick); a shorter run must
    // wake it.
    let t1 = v.clock.now();
    rx.run_pump(g, PumpId::P3, Direction::Reverse, ms(120), None, DEFAULT_START_DEADLINE).unwrap();
    v.run(Duration::from_secs(1));
    let off = v.pump_calls(PumpId::P3, PumpDrive::Off);
    assert_eq!(off.len(), 1, "{off:?}");
    let late = (off[0] - t1) - ms(120);
    assert!(late <= TOL, "{late:?}");
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P3), PumpDrive::Off);
    // The replaced 30 s run does not stop anything later.
    v.run(Duration::from_secs(40));
    assert_eq!(v.pump_calls(PumpId::P3, PumpDrive::Off).len(), 1);
}

#[test]
fn zero_duration_stops_the_pump_at_once() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P4)], Duration::from_secs(60));
    rx.run_pump(g, PumpId::P4, Direction::Forward, Duration::from_secs(10), None, DEFAULT_START_DEADLINE).unwrap();
    v.run(ms(300));
    rx.run_pump(g, PumpId::P4, Direction::Forward, Duration::ZERO, None, DEFAULT_START_DEADLINE).unwrap();
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P4), PumpDrive::Off);
    assert!(rx.info().unwrap().pumps.is_empty());
    v.run(Duration::from_secs(12));
    // No second (late) stop for the cancelled run.
    assert_eq!(v.pump_calls(PumpId::P4, PumpDrive::Off).len(), 1);
}

#[test]
fn lease_expiry_still_stops_a_running_pump() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Pump(PumpId::P1)], Duration::from_secs(1));
    let t0 = v.clock.now();
    rx.run_pump(g, PumpId::P1, Direction::Forward, Duration::from_secs(100), None, DEFAULT_START_DEADLINE).unwrap();
    v.run(Duration::from_secs(3));
    let off = v.pump_calls(PumpId::P1, PumpDrive::Off);
    assert_eq!(off.len(), 1, "{off:?}");
    // Lease expiry is enforced by the tick: at most one tick + slack late.
    let late = (off[0] - t0).saturating_sub(Duration::from_secs(1));
    assert!(late <= ms(250) + TOL, "{late:?}");
    assert_eq!(v.be.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
}

/// A busy executor (one 1.6 s shot across the 1.5 s step boundary) delays a
/// step's write, but never skips a level; every hold counts from the end of
/// the previous write and is at least its legacy duration.
#[test]
fn spinup_never_skips_a_step_when_the_executor_is_late() {
    let v = V::new();
    let rx = v.rx();
    let g = v.lease(&*rx, &[Resource::Output(Output::Stir)], Duration::from_secs(60));
    rx.set_outputs(g, &[lv(Output::Stir, 0.9)], None).unwrap();
    v.run(ms(1000));
    v.be.w().r(Slot::M0).slow_spectrum = Some(ms(1600));
    let req = SpectrumRequest {
        bands: Band::ALL[..6].to_vec(),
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
    v.run(Duration::from_secs(6));
    h.join().unwrap().unwrap();
    let writes: Vec<(MonoTime, f64)> = v
        .be
        .w()
        .tlog
        .iter()
        .filter_map(|(t, s, c)| match c {
            Call::SetOutput(Output::Stir, x) if *s == Slot::M0 => Some((*t, *x)),
            _ => None,
        })
        .collect();
    let levels: Vec<f64> = writes.iter().map(|w| w.1).collect();
    assert_eq!(levels, vec![1.0, 0.5, 0.7, 0.9]);
    let holds = [ms(1500), ms(750), ms(750)];
    for i in 0..3 {
        assert!(writes[i + 1].0 - writes[i].0 >= holds[i], "hold {i}: {:?}", writes[i + 1].0 - writes[i].0);
    }
}
