//! Concurrency regressions of the coordinator.
//!
//! No wall-clock-tight assertions: blocking is shown by ordering (a gate that
//! the test opens) and generous bounds.

use std::sync::{Condvar, Mutex};
use std::time::Instant;

use chibio_api::control::ControlError;
use chibio_api::hal::{
    Controller, HalHealth, HalResult, LeaseGrant, Reactor, ReactorInfo, ScanResult, Spectrum,
    SpectrumRequest, Temperatures,
};
use chibio_api::ids::{DeviceId, Direction, LeaseId, PumpId, Resource};
use chibio_api::vars::VarName;

use super::*;

// ---- a HAL whose `acquire` can be held --------------------------------------

#[derive(Default)]
struct Gate {
    st: Mutex<(bool, usize)>, // (closed, callers inside)
    cv: Condvar,
}

impl Gate {
    fn close(&self) {
        self.st.lock().unwrap().0 = true;
    }
    fn open(&self) {
        self.st.lock().unwrap().0 = false;
        self.cv.notify_all();
    }
    /// Blocks while closed.
    fn pass(&self) {
        let mut g = self.st.lock().unwrap();
        g.1 += 1;
        self.cv.notify_all();
        while g.0 {
            g = self.cv.wait(g).unwrap();
        }
    }
    /// Waits (up to a generous bound) until a caller is inside.
    fn wait_entered(&self) {
        let mut g = self.st.lock().unwrap();
        let t0 = Instant::now();
        while g.1 == 0 {
            let (n, _) = self
                .cv
                .wait_timeout(g, Duration::from_millis(100))
                .unwrap();
            g = n;
            assert!(t0.elapsed() < Duration::from_secs(30), "nobody entered");
        }
    }
}

struct GatedHal {
    inner: Arc<dyn Controller>,
    gate: Arc<Gate>,
}

struct GatedReactor {
    inner: Arc<dyn Reactor>,
    gate: Arc<Gate>,
}

impl Controller for GatedHal {
    fn devices(&self) -> HalResult<Vec<ReactorInfo>> {
        self.inner.devices()
    }
    fn reactor(&self, id: &DeviceId) -> Arc<dyn Reactor> {
        Arc::new(GatedReactor {
            inner: self.inner.reactor(id),
            gate: self.gate.clone(),
        })
    }
    fn scan(&self) -> HalResult<ScanResult> {
        self.inner.scan()
    }
    fn health(&self) -> HalResult<HalHealth> {
        self.inner.health()
    }
}

impl Reactor for GatedReactor {
    fn device_id(&self) -> &DeviceId {
        self.inner.device_id()
    }
    fn info(&self) -> HalResult<ReactorInfo> {
        self.inner.info()
    }
    fn acquire(&self, h: &str, r: &[Resource], d: Duration) -> HalResult<LeaseGrant> {
        self.gate.pass();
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

/// `status()` (the supervisor's liveness poll) and the other API reads do
/// not wait for the adapter thread, which sits inside a slow HAL call.
#[test]
fn status_does_not_wait_for_a_hal_call() {
    let rig = Rig::new();
    let gate = Arc::new(Gate::default());
    let hal = Arc::new(GatedHal {
        inner: rig.hal.clone(),
        gate: gate.clone(),
    });
    let c = Coordinator::new(rig.config(), rig.clock.clone(), hal, rig.trust.clone()).unwrap();
    c.join_current().unwrap();
    rig.settle();

    gate.close();
    // Manual control claims `stir`; the adapter thread wakes and blocks in
    // `acquire`, holding its step lock.
    c.manual_set(
        &chibio_api::ids::ManualSession::new("s1").unwrap(),
        &VarName::new("hw.stir.level").unwrap(),
        Value::Float(0.5),
    )
    .unwrap();
    gate.wait_entered();

    let (tx, rx) = std::sync::mpsc::channel();
    let c2 = c.clone();
    std::thread::spawn(move || {
        for _ in 0..20 {
            c2.status().unwrap();
            c2.history(Default::default()).unwrap();
        }
        c2.measure(chibio_api::control::MeasureRequest::Temperatures)
            .unwrap();
        // A writer of the status cell must not be starved either.
        c2.inner.set_run_state(c2.inner.run_state());
        let _ = tx.send(());
    });
    let ok = rx.recv_timeout(Duration::from_secs(20)).is_ok();
    gate.open();
    assert!(ok, "status() waited for the adapter thread's HAL call");
    rig.settle();
    rig.crash(c);
}

/// `stop` while a resume is pending cancels it; the run does not start
/// when the device becomes Ready, nor after a restart.
#[test]
fn stop_cancels_a_pending_resume() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(70.0);
    rig.shutdown(c); // the run stays `running` on disk

    // The device is gone when the process comes back.
    let key = rig.sim.unplug(Slot::M0).unwrap();
    rig.hal.scan().unwrap();
    let c = rig.coordinator();
    assert_eq!(
        c.status().unwrap().run_state,
        RunState::WaitingForReactor {
            resume_pending: true
        }
    );
    // Deactivation is accepted while waiting: the resume starts nothing.
    c.deactivate_all().unwrap();

    rig.sim.plug_existing(key, Slot::M2);
    rig.drive(|| rig.hal.scan().unwrap());
    rig.run_for(10.0);
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    assert!(c.host().active_scripts().is_empty());
    assert_eq!(n_ran(&c), 2, "the probe did not run again");

    // The checkpoint has the empty active set: a restart resumes nothing.
    rig.crash(c);
    let c = rig.coordinator();
    rig.run_for(10.0);
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
    assert!(c.host().active_scripts().is_empty());
    // And it can be activated by hand.
    c.activate_script("probe").unwrap();
    rig.settle();
    assert!(c.host().active_scripts().contains(&"probe".to_string()));
}

/// A shutdown behind a busy lifecycle lock is bounded, and queued
/// lifecycle calls that run afterwards do nothing (the checkpoint stays
/// `running`).
#[test]
fn shutdown_is_bounded_and_refuses_queued_lifecycle_calls() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(5.0);

    let guard = c.inner.life.lock().unwrap(); // a long `join` / `stop`
    let (stop, start) = std::thread::scope(|s| {
        let t_stop = s.spawn(|| c.deactivate_all());
        let t_start = s.spawn(|| c.activate_script("probe"));
        let t0 = Instant::now();
        c.inner.shutdown_run(Duration::from_millis(100));
        assert!(t0.elapsed() < Duration::from_secs(30));
        drop(guard);
        (t_stop.join().unwrap(), t_start.join().unwrap())
    });
    assert!(
        matches!(stop, Err(ControlError::Unavailable { .. })),
        "{stop:?}"
    );
    assert!(
        matches!(start, Err(ControlError::Unavailable { .. })),
        "{start:?}"
    );
    assert!(
        c.host().active_scripts().contains(&"probe".to_string()),
        "the queued deactivation did not act"
    );
    rig.crash(c);
    let c = rig.coordinator();
    assert!(running(&c), "the checkpoint still says running");
}

/// No lifecycle operation acts after the final checkpoint.
#[test]
fn no_lifecycle_call_after_the_final_checkpoint() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(5.0);
    rig.drive(|| c.shutdown());
    assert!(matches!(
        c.deactivate_all(),
        Err(ControlError::Unavailable { .. })
    ));
    assert!(matches!(
        c.activate_script("probe"),
        Err(ControlError::Unavailable { .. })
    ));
    assert!(matches!(
        c.leave_experiment(),
        Err(ControlError::Unavailable { .. })
    ));
    rig.crash(c);
    // The final checkpoint was not overwritten with an idle one.
    let c = rig.coordinator();
    assert!(running(&c), "{:?}", c.status().unwrap().run_state);
}

/// A lifecycle call whose deadline passed while it waited for the lock
/// does nothing when it finally gets it.
#[test]
fn expired_lifecycle_calls_do_nothing() {
    let rig = Rig::new();
    let c = rig.coordinator();
    let cfg = inline(&[("probe", PROBE)]);

    let guard = c.inner.life.lock().unwrap();
    let by = Instant::now() + Duration::from_millis(50);
    let res = std::thread::scope(|s| {
        let t = s.spawn(|| c.join_run_by(cfg.clone(), by));
        while Instant::now() < by {
            std::thread::sleep(Duration::from_millis(10));
        }
        drop(guard); // the deadline has passed: the start must not run
        t.join().unwrap()
    });
    assert!(matches!(res, Err(ControlError::Timeout { .. })), "{res:?}");
    rig.settle();
    assert!(!running(&c));
    assert!(!c.status().unwrap().joined, "nothing was joined");

    // A call within its deadline works as before.
    c.join_run_by(cfg, Instant::now() + Duration::from_secs(600)).unwrap();
    c.activate_script("probe").unwrap();
    rig.settle();
    assert!(running(&c));
    // A deactivation is never dropped, however long it waited.
    let guard = c.inner.life.lock().unwrap();
    let res = std::thread::scope(|s| {
        let t = s.spawn(|| ReactorControl::deactivate_all(&*c));
        std::thread::sleep(Duration::from_millis(100));
        drop(guard);
        t.join().unwrap()
    });
    assert!(res.is_ok(), "{res:?}");
    rig.settle();
    assert!(c.host().active_scripts().is_empty());
}

/// A reactor process reading the current-experiment pointer never writes
/// it: neither the recovery rewrite nor the deletion for an ended experiment.
#[test]
fn reactor_does_not_touch_the_current_pointer() {
    let rig = Rig::new();
    let pointer = rig.exps.layout().current_pointer();
    // Pointer missing: the experiment is found by scan, the pointer not rewritten.
    std::fs::remove_file(&pointer).unwrap();
    let cur = rig.exps.peek_current_experiment().unwrap().unwrap();
    assert!(cur.recovered);
    assert!(!pointer.exists(), "peek must not repair the pointer");
    let c = rig.coordinator();
    assert!(!pointer.exists(), "join_current must not repair the pointer");
    rig.crash(c);
    // The supervisor's own call still repairs it.
    assert!(rig.exps.current_experiment().unwrap().unwrap().recovered);
    assert!(pointer.exists());
    // Ended experiment: the pointer stays for the supervisor to clear.
    rig.exps.end_experiment(&rig.exp.folder, T0).unwrap();
    assert_eq!(rig.exps.peek_current_experiment().unwrap(), None);
    assert!(pointer.exists());
}

/// A record the writer refuses does not take the rest of the batch with
/// it, and the stream stays in step with the writer.
#[test]
fn flush_keeps_the_batch_when_a_record_is_refused() {
    let rig = Rig::new();
    let c = rig.coordinator();
    rig.start(&c, &[("probe", PROBE)]);
    rig.run_for(5.0);
    let sink = &c.inner.sink;
    sink.flush().unwrap();
    let before = sink.last_seq();
    // Three records; the middle one can never be written (NaN time).
    sink.event("test", "a", serde_json::json!({}));
    sink.push_unwritable();
    sink.event("test", "c", serde_json::json!({}));
    let last = sink.last_seq();
    assert_eq!(last, before + 3);
    assert_eq!(sink.flush().unwrap(), last, "all three were written");
    let recs = all_records(&c);
    assert_eq!(events(&recs, "a").len(), 1);
    assert_eq!(events(&recs, "c").len(), 1);
    assert_eq!(events(&recs, "record_dropped").len(), 0, "the tail is memory: only the file has it");
    let on_disk = db_records(&rig);
    assert_gaps_marked(&on_disk);
    assert_eq!(on_disk.last().unwrap().seq, last);
    assert_eq!(events(&on_disk, "record_dropped").len(), 1);
    assert_eq!(events(&on_disk, "c").len(), 1);
}

fn n_ran(c: &Coordinator) -> i64 {
    c.script_state("probe").unwrap()["n"].as_i64().unwrap_or(0)
}
