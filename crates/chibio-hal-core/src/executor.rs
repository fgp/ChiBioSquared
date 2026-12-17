//! Per-slot executors (docs/hal.md, "Executor").
//!
//! One thread per slot owns that slot's [`SlotBackend`] and runs jobs from a
//! FIFO queue, one at a time, so operations on a reactor are atomic with
//! respect to each other. Safety jobs (safe-off, interlock reads) are pushed
//! to the **front** of the queue. The thread blocks only through
//! [`Clock::wait_until`] and registers as a virtual-time participant.
//!
//! **Stuck means no progress, not a long job**.
//! The backend handed to jobs is a [`Beat`] wrapper: every backend call that
//! returns (and is not a jam / mux / timeout symptom) is a heartbeat. The
//! executor is stuck when a job is running and the last heartbeat (or the job
//! start) is older than `executor_stuck_after`. A job that makes many slow
//! calls is healthy; one hung call, or a job that keeps selecting a jammed
//! slot (every call fails with `BusJam`/`Mux`/`Timeout`), is stuck.
//!
//! **Urgent work between backend calls.** A long job (a multi-shot spectrum)
//! may call [`Beat::service_urgent`] at call boundaries: safety passes queued
//! at the front (pump stops, spin-up steps, safe-offs) then run at once, on
//! the executor thread, between two backend calls of the long job. Each
//! backend call stays atomic and no bus lock is held across the boundary.
//!
//! A panicking job is caught; its reply is dropped (→ `Unavailable`) and the
//! executor carries on.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::Slot;
use chibio_api::backend::{
    BackendError, PumpDrive, ShotResult, SlotBackend, SlotInit, SpectrumShot, TempSensor,
};
use chibio_api::{DeviceId, Output, PumpId};
use chibio_clock::{Clock, MonoTime, Signal};

/// A unit of work for one slot.
pub(crate) type Job<S> = Box<dyn FnOnce(&mut Beat<S>) + Send + 'static>;

/// The last sign of progress of the running job.
struct Heart {
    last: Mutex<Option<MonoTime>>,
}

impl Heart {
    fn set(&self, t: Option<MonoTime>) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = t;
    }
}

/// A slot backend that reports every completed call as a heartbeat of its
/// executor. Calls that end in `BusJam`, `Mux` or `Timeout` are the symptoms
/// of the hang this check looks for and do not count: a job that keeps
/// selecting a jammed slot gets no credit for it.
pub(crate) struct Beat<S> {
    inner: S,
    heart: Arc<Heart>,
    clock: Arc<dyn Clock>,
    exec: Arc<Exec<S>>,
}

impl<S: SlotBackend> Beat<S> {
    /// Runs the safety passes that are waiting at the front of the queue and
    /// returns how many ran. Call only at a point where a backend write may
    /// legally happen (between two backend calls of the running job).
    pub(crate) fn service_urgent(&mut self) -> usize {
        let exec = self.exec.clone();
        let mut n = 0;
        loop {
            let q = {
                let mut st = exec.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.stopped || !st.queue.front().is_some_and(|q| q.urgent) {
                    break;
                }
                st.queue.pop_front()
            };
            let Some(q) = q else { break };
            let job = q.job;
            if catch_unwind(AssertUnwindSafe(|| job(self))).is_err() {
                tracing::error!(slot = %exec.slot, op = q.name, "HAL executor job panicked");
            }
            n += 1;
        }
        n
    }
}

impl<S> Beat<S> {
    fn beat<T>(&self, r: Result<T, BackendError>) -> Result<T, BackendError> {
        if !matches!(
            r,
            Err(BackendError::BusJam { .. } | BackendError::Mux { .. } | BackendError::Timeout { .. })
        ) {
            self.heart.set(Some(self.clock.now()));
        }
        r
    }
}

impl<S: SlotBackend> SlotBackend for Beat<S> {
    fn slot(&self) -> Slot {
        self.inner.slot()
    }
    fn probe(&mut self) -> Result<bool, BackendError> {
        let r = self.inner.probe();
        self.beat(r)
    }
    fn read_device_id(&mut self) -> Result<DeviceId, BackendError> {
        let r = self.inner.read_device_id();
        self.beat(r)
    }
    fn init(&mut self) -> Result<SlotInit, BackendError> {
        let r = self.inner.init();
        self.beat(r)
    }
    fn power_lost(&mut self) -> Result<bool, BackendError> {
        let r = self.inner.power_lost();
        self.beat(r)
    }
    fn set_output(&mut self, output: Output, level: f64) -> Result<(), BackendError> {
        let r = self.inner.set_output(output, level);
        self.beat(r)
    }
    fn set_pump(&mut self, pump: PumpId, drive: PumpDrive) -> Result<(), BackendError> {
        let r = self.inner.set_pump(pump, drive);
        self.beat(r)
    }
    fn read_temperature(&mut self, sensor: TempSensor) -> Result<f64, BackendError> {
        let r = self.inner.read_temperature(sensor);
        self.beat(r)
    }
    fn read_spectrum(&mut self, shot: &SpectrumShot) -> Result<ShotResult, BackendError> {
        let r = self.inner.read_spectrum(shot);
        self.beat(r)
    }
    fn emergency_off(&mut self) -> Result<(), BackendError> {
        let r = self.inner.emergency_off();
        self.beat(r)
    }
    fn all_off(&mut self) -> Result<(), BackendError> {
        let r = self.inner.all_off();
        self.beat(r)
    }
}

struct Queued<S> {
    name: &'static str,
    /// May run between the backend calls of a long job.
    urgent: bool,
    job: Job<S>,
}

struct ExecState<S> {
    queue: VecDeque<Queued<S>>,
    current: Option<(&'static str, MonoTime)>,
    stopped: bool,
}

/// An executor's state, for the health and the watchdog gate.
#[derive(Clone, Debug)]
pub(crate) struct ExecutorStatus {
    pub slot: Slot,
    /// The operation running now, if any.
    pub current_op: Option<&'static str>,
    /// How long the current operation has been running.
    pub busy_for: Duration,
    pub queue_len: u32,
    /// The running job made no progress for longer than
    /// `executor_stuck_after`.
    pub stuck: bool,
}

/// The shared side of an executor (the thread owns the backend).
pub(crate) struct Exec<S> {
    pub(crate) slot: Slot,
    state: Mutex<ExecState<S>>,
    heart: Arc<Heart>,
    signal: Signal,
}

impl<S: SlotBackend> Exec<S> {
    pub(crate) fn new(slot: Slot) -> Arc<Self> {
        Arc::new(Exec {
            slot,
            state: Mutex::new(ExecState {
                queue: VecDeque::new(),
                current: None,
                stopped: false,
            }),
            heart: Arc::new(Heart {
                last: Mutex::new(None),
            }),
            signal: Signal::new(),
        })
    }

    /// Queues a job (at the front for safety work). Returns `false` (and
    /// drops the job, which answers its reply with `Unavailable`) if the
    /// executor has stopped.
    pub(crate) fn push(&self, name: &'static str, front: bool, job: Job<S>) -> bool {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stopped {
                drop(st);
                drop(job);
                return false;
            }
            let urgent = front && name == "safety_pass";
            let q = Queued { name, urgent, job };
            if front {
                st.queue.push_front(q)
            } else {
                st.queue.push_back(q)
            }
        }
        self.signal.raise();
        true
    }

    /// How many jobs are queued (not counting the running one).
    pub(crate) fn queue_len(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).queue.len()
    }

    /// Stops the executor: queued jobs are dropped (their callers get
    /// `Unavailable`), the thread exits after the current job.
    pub(crate) fn stop(&self) {
        let dropped: Vec<_> = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.stopped = true;
            st.queue.drain(..).collect()
        };
        drop(dropped);
        self.signal.raise();
    }

    pub(crate) fn status(&self, now: MonoTime, stuck_after: Duration) -> ExecutorStatus {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (current_op, busy_for, quiet_for) = match st.current {
            Some((n, since)) => {
                let beat = self
                    .heart
                    .last
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unwrap_or(since)
                    .max(since);
                (Some(n), now - since, now - beat)
            }
            None => (None, Duration::ZERO, Duration::ZERO),
        };
        ExecutorStatus {
            slot: self.slot,
            current_op,
            busy_for,
            queue_len: st.queue.len() as u32,
            stuck: quiet_for > stuck_after,
        }
    }

    /// The executor thread's main loop.
    pub(crate) fn run(self: Arc<Self>, backend: S, clock: Arc<dyn Clock>) {
        let mut backend = Beat {
            inner: backend,
            heart: self.heart.clone(),
            clock: clock.clone(),
            exec: self.clone(),
        };
        loop {
            self.signal.take();
            loop {
                let next = {
                    let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.stopped {
                        return;
                    }
                    let q = st.queue.pop_front();
                    if let Some(q) = &q {
                        let t = clock.now();
                        st.current = Some((q.name, t));
                        self.heart.set(Some(t));
                    }
                    q
                };
                let Some(q) = next else { break };
                let name = q.name;
                let job = q.job;
                if catch_unwind(AssertUnwindSafe(|| job(&mut backend))).is_err() {
                    tracing::error!(slot = %self.slot, op = name, "HAL executor job panicked");
                }
                self.state.lock().unwrap_or_else(|e| e.into_inner()).current = None;
            }
            clock.wait_until(None, Some(&self.signal));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_clock::SystemClock;

    /// Every `probe` takes 200 ms (real time), then answers or reports a jam.
    struct Slow {
        jam: bool,
    }

    impl SlotBackend for Slow {
        fn slot(&self) -> Slot {
            Slot::M0
        }
        fn probe(&mut self) -> Result<bool, BackendError> {
            std::thread::sleep(Duration::from_millis(200));
            if self.jam {
                Err(BackendError::BusJam { detail: "SDA low".into() })
            } else {
                Ok(true)
            }
        }
        fn read_device_id(&mut self) -> Result<DeviceId, BackendError> {
            unimplemented!()
        }
        fn init(&mut self) -> Result<SlotInit, BackendError> {
            unimplemented!()
        }
        fn power_lost(&mut self) -> Result<bool, BackendError> {
            unimplemented!()
        }
        fn set_output(&mut self, _: Output, _: f64) -> Result<(), BackendError> {
            unimplemented!()
        }
        fn set_pump(&mut self, _: PumpId, _: PumpDrive) -> Result<(), BackendError> {
            unimplemented!()
        }
        fn read_temperature(&mut self, _: TempSensor) -> Result<f64, BackendError> {
            unimplemented!()
        }
        fn read_spectrum(&mut self, _: &SpectrumShot) -> Result<ShotResult, BackendError> {
            unimplemented!()
        }
        fn all_off(&mut self) -> Result<(), BackendError> {
            unimplemented!()
        }
    }

    /// Runs one job of 8 x 200 ms calls with a 600 ms threshold and reports
    /// whether the executor was ever seen stuck meanwhile.
    fn ever_stuck(jam: bool) -> bool {
        use std::sync::atomic::{AtomicBool, Ordering};
        let clock = SystemClock::shared();
        let ex = Exec::<Slow>::new(Slot::M0);
        let (e2, c2) = (ex.clone(), clock.clone());
        let th = std::thread::spawn(move || e2.run(Slow { jam }, c2));
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        ex.push(
            "burst_loop",
            false,
            Box::new(move |sb| {
                for _ in 0..8 {
                    let _ = sb.probe();
                }
                d2.store(true, Ordering::SeqCst);
            }),
        );
        let mut stuck = false;
        while !done.load(Ordering::SeqCst) {
            stuck |= ex.status(clock.now(), Duration::from_millis(600)).stuck;
            std::thread::sleep(Duration::from_millis(10));
        }
        ex.stop();
        th.join().unwrap();
        stuck
    }

    #[test]
    fn long_job_with_progress_is_not_stuck() {
        assert!(!ever_stuck(false));
    }

    #[test]
    fn job_that_keeps_hitting_a_jam_is_stuck_although_calls_return() {
        assert!(ever_stuck(true));
    }
}
