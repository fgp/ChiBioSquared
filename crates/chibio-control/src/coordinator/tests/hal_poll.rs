//! The coordinator's HAL poll: one failed `info()`
//! does not pause the run; three in a row, or a refused connection, do. A HAL
//! restart seen through `hal_info().started_at` still re-applies the outputs
//! once.
//!
//! Virtual clock and a scripted failure queue: no wall-clock windows.

use std::collections::VecDeque;
use std::sync::Mutex;

use chibio_api::hal::{
    HalError, DeviceSummary, HalHealth, HalInfo, HalResult, LeaseGrant, Reactor, ReactorInfo, Spectrum,
    SpectrumRequest, Temperatures,
};
use chibio_api::ids::{Direction, LeaseId, PumpId, Resource};
use chibio_api::safety::{HeaterLock, HeaterLockReason};

use super::*;

/// What the maintenance thread's next `info()` calls return.
#[derive(Default)]
struct Script {
    info_errors: Mutex<VecDeque<HalError>>,
    /// Added to `started_at`: a different value looks like a HAL restart.
    restart_offset_ms: Mutex<i64>,
    /// The heater lock `info()` reports.
    heater_lock: Mutex<Option<HeaterLock>>,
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
}

struct FlakyReactor {
    inner: Arc<dyn Reactor>,
    script: Arc<Script>,
}

impl Controller for FlakyHal {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        self.inner.devices()
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(FlakyReactor {
            inner: self.inner.reactor(id),
            script: self.script.clone(),
        })
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        self.inner.scan()
    }
    fn health(&self, from: Option<chibio_api::Slot>) -> HalResult<HalHealth> {
        self.inner.health(from)
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        let mut h = self.inner.hal_info()?;
        h.started_at = EpochMs(h.started_at.0 + *self.script.restart_offset_ms.lock().unwrap());
        Ok(h)
    }
}

impl Reactor for FlakyReactor {
    fn device_id(&self) -> &DeviceId {
        self.inner.device_id()
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        // Only the coordinator's maintenance thread polls on the script's
        // schedule (the adapters call `info()` too).
        if std::thread::current().name() == Some("coordinator") {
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
    ) -> HalResult<()> {
        self.inner.run_pump(l, p, d, t, tag)
    }
    fn pulse(
        &self,
        l: LeaseId,
        o: chibio_api::Output,
        level: f64,
        t: Duration,
        tag: Option<chibio_api::hal::ActionTag>,
    ) -> HalResult<()> {
        self.inner.pulse(l, o, level, t, tag)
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

fn flaky_run(rig: &Rig) -> (Arc<Coordinator>, Arc<Script>) {
    let script = Arc::new(Script::default());
    let hal = Arc::new(FlakyHal {
        inner: rig.hal.clone(),
        script: script.clone(),
    });
    let c = Coordinator::new(rig.config(), rig.clock.clone(), hal, rig.trust.clone(), rig.link()).unwrap();
    c.join_current().unwrap();
    rig.settle();
    rig.start(&c, &[("probe", PROBE)]);
    (c, script)
}

fn unavailable_events(rig: &Rig, c: &Coordinator) -> usize {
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
        matches!(c.status().unwrap().run_state, RunState::Joined),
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
    assert!(matches!(c.status().unwrap().run_state, RunState::Joined));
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
        assert!(matches!(c.status().unwrap().run_state, RunState::Joined));
        rig.crash(c);
    }
}

/// Fails on the old code: the alert stayed after the heater was unlocked
/// (seen on the device, 2026-12-10).
#[test]
fn the_heater_lock_alert_goes_with_the_lock() {
    let rig = Rig::new();
    let (c, script) = flaky_run(&rig);
    let lock_alerts = || {
        let a = c.status().unwrap().alerts;
        a.iter().filter(|a| a.contains("heater locked")).count()
    };
    // An alert about something else, which must stay.
    script.info_errors.lock().unwrap().push_back(refused());
    rig.run_for(10.0);
    let others = c.status().unwrap().alerts;
    assert!(others.iter().any(|a| a.contains("paused")), "{others:?}");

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
