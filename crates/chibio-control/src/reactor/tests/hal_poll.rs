//! The reactor's HAL poll (the adapters thread's): one failed `info()`
//! does not pause the run; three in a row, or a refused connection, do. A HAL
//! restart seen through `hal_info().started_at` still re-applies the outputs
//! once.
//!
//! A hung HAL (it answers nothing, the connection stays open) has the
//! adapters drop their HAL connection, which ends a script's outstanding
//! timed-action start with `Unavailable` (the script is not wedged).
//!
//! Virtual clock and a scripted failure queue: no wall-clock windows.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use chibio_api::hal::{
    HalError, DeviceSummary, HalHealth, HalInfo, HalResult, LeaseGrant, Reactor as HalReactor, ReactorInfo, Spectrum,
    SpectrumRequest, Temperatures,
};
use chibio_api::ids::{Direction, LeaseId, PumpId, Resource};
use chibio_api::safety::{HeaterLock, HeaterLockReason};

use super::*;
use crate::adapters::ops::{Done, HalOps, Op, call_blocking};

/// What the HAL poll's next `info()` calls return.
#[derive(Default)]
struct Script {
    info_errors: Mutex<VecDeque<HalError>>,
    /// Added to `started_at`: a different value looks like a HAL restart.
    restart_offset_ms: Mutex<i64>,
    /// The heater lock `info()` reports.
    heater_lock: Mutex<Option<HeaterLock>>,
    /// The HAL is hung: every poll fails (as by its deadline).
    hung: AtomicBool,
}

fn timeout() -> HalError {
    HalError::Timeout {
        message: "scripted".into(),
    }
}

fn refused() -> HalError {
    HalError::Unavailable {
        message: "connection refused (scripted)".into(),
    }
}

struct FlakyHal {
    inner: Arc<dyn Controller>,
    script: Arc<Script>,
    /// The HAL poll's: `info()` fails as scripted.
    polls: bool,
}

struct FlakyReactor {
    inner: Arc<dyn HalReactor>,
    script: Arc<Script>,
    polls: bool,
}

impl Controller for FlakyHal {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        self.inner.devices()
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn HalReactor> {
        Arc::new(FlakyReactor {
            inner: self.inner.reactor(id),
            script: self.script.clone(),
            polls: self.polls,
        })
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        self.inner.scan()
    }
    fn health(&self) -> HalResult<HalHealth> {
        self.inner.health()
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        let mut h = self.inner.hal_info()?;
        h.started_at = EpochMs(h.started_at.0 + *self.script.restart_offset_ms.lock().unwrap());
        Ok(h)
    }
}

impl HalReactor for FlakyReactor {
    fn device_id(&self) -> &DeviceId {
        self.inner.device_id()
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        // Only the HAL poll fails on the script's schedule (the adapters
        // call `info()` too).
        if self.polls {
            if self.script.hung.load(Ordering::SeqCst) {
                return Err(timeout());
            }
            if let Some(e) = self.script.info_errors.lock().unwrap().pop_front() {
                return Err(e);
            }
        }
        let mut info = self.inner.info()?;
        info.heater_lock = self.script.heater_lock.lock().unwrap().clone();
        Ok(info)
    }
    fn acquire(&self, h: &str, r: &[Resource], d: Duration) -> HalResult<LeaseGrant> {
        self.inner.acquire(h, r, d)
    }
    fn renew(&self, l: LeaseId, d: Duration) -> HalResult<LeaseGrant> {
        self.inner.renew(l, d)
    }
    fn release(&self, l: LeaseId) -> HalResult<()> {
        self.inner.release(l)
    }
    fn set_outputs(
        &self,
        l: LeaseId,
        v: &[chibio_api::hal::OutputLevel],
        t: Option<Duration>,
    ) -> HalResult<()> {
        self.inner.set_outputs(l, v, t)
    }
    fn run_pump(
        &self,
        l: LeaseId,
        p: PumpId,
        d: Direction,
        t: Duration,
        tag: Option<chibio_api::hal::ActionTag>,
        by: Duration,
    ) -> HalResult<()> {
        self.inner.run_pump(l, p, d, t, tag, by)
    }
    fn pulse(
        &self,
        l: LeaseId,
        o: chibio_api::Output,
        level: f64,
        t: Duration,
        tag: Option<chibio_api::hal::ActionTag>,
        by: Duration,
    ) -> HalResult<()> {
        self.inner.pulse(l, o, level, t, tag, by)
    }
    fn wait_events(&self, after_seq: u64, max_wait: Duration) -> HalResult<chibio_api::hal::ActionEvents> {
        self.inner.wait_events(after_seq, max_wait)
    }
    fn stop_pumps(&self, l: LeaseId) -> HalResult<()> {
        self.inner.stop_pumps(l)
    }
    fn read_temperatures(&self) -> HalResult<Temperatures> {
        self.inner.read_temperatures()
    }
    fn measure_spectrum(&self, r: &SpectrumRequest) -> HalResult<Spectrum> {
        self.inner.measure_spectrum(r)
    }
}

fn flaky_run(rig: &Rig) -> (Arc<Reactor>, Arc<Script>) {
    let script = Arc::new(Script::default());
    let flaky = |polls| Arc::new(FlakyHal { inner: rig.hal.clone(), script: script.clone(), polls });
    let mut cfg = rig.config();
    cfg.hal_poll = Some(crate::reactor::SyncHalPoll::factory(flaky(true), rig.id.clone()));
    let c = Reactor::new(cfg, rig.clock.clone(), flaky(false), rig.link()).unwrap();
    rig.settle();
    rig.start(&c, &[("probe", PROBE)]);
    (c, script)
}

fn unavailable_events(rig: &Rig, c: &Reactor) -> usize {
    events(&all_records(rig, c), "device_unavailable").len()
}

/// Fails on the old code: one failed poll paused the run.
#[test]
fn failed_hal_polls_below_the_limit_do_not_pause() {
    let rig = Rig::new();
    let (c, script) = flaky_run(&rig);
    for _ in 0..2 {
        script.info_errors.lock().unwrap().push_back(timeout());
    }
    rig.run_for(10.0);
    assert!(script.info_errors.lock().unwrap().is_empty(), "polled");
    assert_eq!(unavailable_events(&rig, &c), 0);
    assert!(
        matches!(c.status().unwrap().run_state, RunState::Running),
        "{:?}",
        c.status().unwrap().run_state
    );
    // The count restarts after a success: two more are still fine.
    for _ in 0..2 {
        script.info_errors.lock().unwrap().push_back(timeout());
    }
    rig.run_for(10.0);
    assert_eq!(unavailable_events(&rig, &c), 0);
    rig.crash(c);
}

#[test]
fn three_failed_hal_polls_pause_and_the_run_resumes() {
    let rig = Rig::new();
    let (c, script) = flaky_run(&rig);
    for _ in 0..3 {
        script.info_errors.lock().unwrap().push_back(timeout());
    }
    rig.run_for(10.0);
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "device_unavailable").len(), 1);
    assert_eq!(events(&recs, "device_ready").len(), 1);
    assert!(matches!(c.status().unwrap().run_state, RunState::Running));
    rig.crash(c);
}

/// A refused connection means the HAL process is gone: pause at once.
#[test]
fn a_refused_connection_pauses_at_once() {
    let rig = Rig::new();
    let (c, script) = flaky_run(&rig);
    script.info_errors.lock().unwrap().push_back(refused());
    rig.run_for(10.0);
    assert_eq!(unavailable_events(&rig, &c), 1);
    rig.crash(c);
}

/// A HAL restart seen through `started_at` while polls are failing (with and
/// without a pause) re-applies the outputs exactly once.
#[test]
fn a_hal_restart_is_reapplied_once_with_or_without_a_pause() {
    for failures in [1, 3] {
        let rig = Rig::new();
        let (c, script) = flaky_run(&rig);
        for _ in 0..failures {
            script.info_errors.lock().unwrap().push_back(timeout());
        }
        *script.restart_offset_ms.lock().unwrap() = 12_345;
        rig.run_for(10.0);
        rig.run_for(10.0);
        let recs = all_records(&rig, &c);
        let reapplied: Vec<_> = events(&recs, "outputs_reapplied")
            .into_iter()
            .filter(|r| event_data(r)["hal_restarted"] == true)
            .collect();
        assert_eq!(reapplied.len(), 1, "{failures} failed polls");
        assert_eq!(unavailable_events(&rig, &c), usize::from(failures >= 3));
        assert!(matches!(c.status().unwrap().run_state, RunState::Running));
        rig.crash(c);
    }
}

/// The heater lock's alert goes with the lock (the old code kept it, seen
/// on the device, 2026-12-10).
#[test]
fn the_heater_lock_alert_goes_with_the_lock() {
    let rig = Rig::new();
    let (c, script) = flaky_run(&rig);
    let lock_alerts = || {
        let a = c.status().unwrap().alerts;
        a.iter().filter(|a| a.contains("heater locked")).count()
    };
    // (The alerts are computed from the state, docs/datasink.md 2: the
    // heater lock and a pause. A pause needs failing polls, which report
    // no lock, so the two are not combined here.)
    let others = c.status().unwrap().alerts;
    assert!(others.is_empty(), "{others:?}");

    for _ in 0..2 {
        *script.heater_lock.lock().unwrap() = Some(HeaterLock {
            reason: HeaterLockReason::OverTemperature { ir_c: 36.09, cutoff_c: 36.0 },
            since: EpochMs(1),
        });
        rig.run_for(10.0);
        assert_eq!(lock_alerts(), 1);
        *script.heater_lock.lock().unwrap() = None;
        rig.run_for(10.0);
        assert_eq!(c.status().unwrap().alerts, others);
    }
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "heater_locked").len(), 2);
    assert_eq!(events(&recs, "heater_unlocked").len(), 2);
    rig.crash(c);
}

/// The adapters' HAL calls as split calls on a connection to a HAL that
/// can hang: while `hung`, a call gets no answer (it is held, the
/// connection stays open); once the HAL answers again, the held calls are
/// answered (late), unless the connection was dropped meanwhile: then
/// they end with `Unavailable`, as on a lost connection, and are never
/// answered (with `runs_dropped`, the HAL still makes them once it
/// answers again, as it reads the old connection's requests: their
/// answers go nowhere). With `hold_acquires`, only the acquires hang.
struct HangOps {
    reactor: Arc<dyn HalReactor>,
    clock: Arc<dyn Clock>,
    hang: Arc<Hang>,
    next: u64,
    held: Vec<(u64, Op, chibio_clock::MonoTime)>,
    /// Calls of a dropped connection the HAL still makes.
    dropped: Vec<Op>,
    done: Vec<(u64, HalResult<Done>)>,
}

#[derive(Default)]
struct Hang {
    hung: AtomicBool,
    /// Only the acquires hang.
    hold_acquires: AtomicBool,
    /// The HAL makes the calls of a dropped connection once it answers
    /// again.
    runs_dropped: AtomicBool,
    /// Acquires that were out when the connection was dropped.
    dropped_acquires: Mutex<u32>,
    /// The connection drops.
    drops: Mutex<u32>,
    /// Timed-action starts that ended with `Unavailable` at a drop, with
    /// how long they had waited.
    dropped_starts: Mutex<Vec<Duration>>,
    /// Timed-action starts the HAL answered with success.
    started: Mutex<u32>,
}

impl HangOps {
    fn holds(&self, op: &Op) -> bool {
        self.hang.hung.load(Ordering::SeqCst) || (self.hang.hold_acquires.load(Ordering::SeqCst) && matches!(op, Op::Acquire { .. }))
    }

    fn answer(&mut self, t: u64, op: Op) {
        let start = matches!(op, Op::RunPump { deadline: Some(_), .. } | Op::Pulse { deadline: Some(_), .. });
        let r = call_blocking(&*self.reactor, op);
        if start && r.is_ok() {
            *self.hang.started.lock().unwrap() += 1;
        }
        self.done.push((t, r));
    }
}

impl HalOps for HangOps {
    fn start(&mut self, op: Op) -> u64 {
        self.next += 1;
        let t = self.next;
        if self.holds(&op) {
            self.held.push((t, op, self.clock.now()));
        } else {
            self.answer(t, op);
        }
        t
    }
    fn collect(&mut self) -> Vec<(u64, HalResult<Done>)> {
        // The old connection's requests first: they were sent first.
        for op in std::mem::take(&mut self.dropped) {
            if self.holds(&op) {
                self.dropped.push(op);
            } else {
                let _ = call_blocking(&*self.reactor, op);
            }
        }
        for (t, op, at) in std::mem::take(&mut self.held) {
            if self.holds(&op) {
                self.held.push((t, op, at));
            } else {
                self.answer(t, op);
            }
        }
        std::mem::take(&mut self.done)
    }
    fn fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }
    fn is_split(&self) -> bool {
        true
    }
    fn drop_connection(&mut self, why: &str) {
        *self.hang.drops.lock().unwrap() += 1;
        let now = self.clock.now();
        for (t, op, at) in std::mem::take(&mut self.held) {
            if matches!(op, Op::RunPump { deadline: Some(_), .. } | Op::Pulse { deadline: Some(_), .. }) {
                self.hang.dropped_starts.lock().unwrap().push(now.saturating_duration_since(at));
            }
            if matches!(op, Op::Acquire { .. }) {
                *self.hang.dropped_acquires.lock().unwrap() += 1;
            }
            if self.hang.runs_dropped.load(Ordering::SeqCst) {
                self.dropped.push(op);
            }
            self.done.push((t, Err(HalError::Unavailable { message: why.into() })));
        }
    }
}


const PUMPER: &str = r#"
own(["pump1"]);
on(every(20.0), "dose");
fn dose(info) { pump_run("pump1", 1.0); }
"#;

/// A HAL that hangs for 60 s while a script's pump start is out: the
/// three failed polls find it hung, the adapters drop the HAL connection
/// and the start ends with `Unavailable` within about the detection time,
/// so the script is not wedged (the old code waited for the HAL's answer
/// past the 30 s stall limit, and the reactor process restarted). Once
/// the HAL answers again, the run resumes and the starts succeed.
#[test]
fn a_hung_hal_ends_a_waiting_start_by_dropping_the_connection() {
    let rig = Rig::new();
    let script = Arc::new(Script::default());
    let hang = Arc::new(Hang::default());
    let flaky = |polls| Arc::new(FlakyHal { inner: rig.hal.clone(), script: script.clone(), polls });
    let mut cfg = rig.config();
    cfg.hal_poll = Some(crate::reactor::SyncHalPoll::factory(flaky(true), rig.id.clone()));
    let (h, r, clock) = (hang.clone(), rig.hal.reactor(&rig.id), rig.clock.clone() as Arc<dyn Clock>);
    cfg.hal_ops = Some(Arc::new(move || {
        Box::new(HangOps {
            reactor: r.clone(),
            clock: clock.clone(),
            hang: h.clone(),
            next: 0,
            held: Vec::new(),
            dropped: Vec::new(),
            done: Vec::new(),
        }) as Box<dyn HalOps>
    }));
    let wedged: Arc<Mutex<Vec<String>>> = Arc::default();
    let w = wedged.clone();
    cfg.on_wedged = Some(Arc::new(move |what| w.lock().unwrap().push(what.to_string())));
    let c = Reactor::new(cfg, rig.clock.clone(), flaky(false), rig.link()).unwrap();
    rig.settle();
    rig.start(&c, &[("pumper", PUMPER)]);
    // `dose` ran at the activation; the next run is 20 s later. The HAL
    // hangs just before it.
    rig.run_for(19.5);
    assert_eq!(*hang.started.lock().unwrap(), 1, "the first start");
    hang.hung.store(true, Ordering::SeqCst);
    script.hung.store(true, Ordering::SeqCst);
    rig.run_for(60.0);
    assert!(wedged.lock().unwrap().is_empty(), "{:?}", wedged.lock().unwrap());
    let dropped = hang.dropped_starts.lock().unwrap().clone();
    assert!(!dropped.is_empty(), "the start was out when the connection was dropped");
    // Three failed polls (2 s apart) and the step that drops: well under
    // the 30 s stall limit.
    assert!(dropped[0] < Duration::from_secs(10), "{dropped:?}");
    assert!(*hang.drops.lock().unwrap() >= 2, "dropped again while the HAL stays hung");
    assert!(matches!(c.status().unwrap().run_state, RunState::Paused { .. }));
    // The HAL answers again: the run resumes, the lease (expired at the
    // HAL meanwhile) is taken again, and the next starts succeed.
    hang.hung.store(false, Ordering::SeqCst);
    script.hung.store(false, Ordering::SeqCst);
    rig.run_for(45.0);
    assert!(matches!(c.status().unwrap().run_state, RunState::Running));
    assert!(*hang.started.lock().unwrap() >= 2, "{}", *hang.started.lock().unwrap());
    assert!(wedged.lock().unwrap().is_empty(), "{:?}", wedged.lock().unwrap());
    let recs = all_records(&rig, &c);
    assert_eq!(events(&recs, "device_unavailable").len(), 1);
    assert_eq!(events(&recs, "device_ready").len(), 1);
    rig.crash(c);
}

const STIRRER: &str = r#"
own(["stir"]);
on(every(60.0), "c");
fn c(info) { hw.stir.level = 0.5; }
"#;

/// The stirrer's level at the HAL, and the leases there of the
/// `stirrer` script.
fn stir_at_hal(rig: &Rig) -> (f64, usize) {
    let info = rig.hal.reactor(&rig.id).info().unwrap();
    let level = info.outputs.iter().find(|o| o.output == chibio_api::Output::Stir).map_or(0.0, |o| o.level);
    (level, info.leases.iter().filter(|l| l.holder.ends_with("/stirrer")).count())
}

/// An acquire out when the hung HAL's connection is dropped, which the HAL
/// still grants once it answers again: the adapters never learn of that
/// lease, and their re-acquire conflicts with it. They find it, theirs by
/// its holder, in the HAL poll's `info` and release it, so the stirrer is
/// back within a few seconds of the HAL answering (on the old code: once
/// the orphan expired, 30 s after its grant).
#[test]
fn an_acquire_granted_after_its_connection_was_dropped_does_not_block_the_reacquire() {
    let rig = Rig::new();
    let script = Arc::new(Script::default());
    let hang = Arc::new(Hang::default());
    let flaky = |polls| Arc::new(FlakyHal { inner: rig.hal.clone(), script: script.clone(), polls });
    let mut cfg = rig.config();
    cfg.hal_poll = Some(crate::reactor::SyncHalPoll::factory(flaky(true), rig.id.clone()));
    let (h, r, clock) = (hang.clone(), rig.hal.reactor(&rig.id), rig.clock.clone() as Arc<dyn Clock>);
    cfg.hal_ops = Some(Arc::new(move || {
        Box::new(HangOps {
            reactor: r.clone(),
            clock: clock.clone(),
            hang: h.clone(),
            next: 0,
            held: Vec::new(),
            dropped: Vec::new(),
            done: Vec::new(),
        }) as Box<dyn HalOps>
    }));
    let c = Reactor::new(cfg, rig.clock.clone(), flaky(false), rig.link()).unwrap();
    rig.settle();
    rig.start(&c, &[("stirrer", STIRRER)]);
    rig.run_for(5.0);
    assert_eq!(stir_at_hal(&rig), (0.5, 1));
    // The HAL hangs long enough for the lease to expire there.
    hang.hung.store(true, Ordering::SeqCst);
    script.hung.store(true, Ordering::SeqCst);
    rig.run_for(40.0);
    assert_eq!(stir_at_hal(&rig), (0.0, 0), "expired");
    // It answers the adapters' calls again but holds their acquires (the
    // polls still fail): the renewal finds the lease gone, the acquire
    // that follows is out when the connection is dropped; the HAL makes
    // it later.
    hang.runs_dropped.store(true, Ordering::SeqCst);
    hang.hold_acquires.store(true, Ordering::SeqCst);
    hang.hung.store(false, Ordering::SeqCst);
    rig.run_for(10.0);
    assert!(*hang.dropped_acquires.lock().unwrap() >= 1, "an acquire was out at a drop");
    // The HAL answers everything again: it grants the old connection's
    // acquire (the orphan); the adapters' own acquire conflicts with it.
    hang.hold_acquires.store(false, Ordering::SeqCst);
    script.hung.store(false, Ordering::SeqCst);
    rig.run_for(8.0);
    assert_eq!(stir_at_hal(&rig), (0.5, 1), "the stirrer is back, under one lease");
    assert!(matches!(c.status().unwrap().run_state, RunState::Running));
    rig.crash(c);
}
