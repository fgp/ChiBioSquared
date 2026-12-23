//! The adapters' step lock: a mutex that may be held across HAL calls and
//! therefore waits for it **through the clock**.
//!
//! With an in-process HAL ([`SyncHalOps`](super::ops::SyncHalOps)) the step
//! lock is held by `step` (adapter thread; `start_action` and `apply_now`
//! without it) across its HAL calls, and a HAL call may wait on
//! virtual time (a slow or hanging bus in the simulator, a pump run on the
//! executor). A thread blocked on a plain `std::sync::Mutex` is "running" for
//! a `VirtualClock`, so if one participant blocked on the lock while another
//! held it across such a HAL call, virtual time could never advance and the
//! HAL call never finish (finding F-CLOCK-STALL). Here a contended
//! acquisition waits with [`Clock::wait_until`] on a [`Signal`] that every
//! release raises, so the waiter counts as blocked and the holder's HAL call
//! can complete. On the system clock it is an ordinary (if slightly slower)
//! mutex.

use std::ops::{Deref, DerefMut};
use std::sync::{Mutex, MutexGuard, TryLockError};

use chibio_clock::{Clock, Signal};

pub(super) struct StepLock<T> {
    m: Mutex<T>,
    /// Raised on every release; waiters clear it before trying the lock.
    released: Signal,
}

impl<T> StepLock<T> {
    pub(super) fn new(v: T) -> Self {
        StepLock {
            m: Mutex::new(v),
            released: Signal::new(),
        }
    }

    /// Takes the lock; while it is held elsewhere, waits on `clock`.
    ///
    /// No release is lost: the signal is cleared *before* the attempt, so a
    /// release after a failed attempt leaves it raised and the wait returns
    /// at once. (Another waiter may clear it meanwhile, but only to try the
    /// lock itself; whoever then holds it raises it again on release.)
    pub(super) fn lock(&self, clock: &dyn Clock) -> StepGuard<'_, T> {
        loop {
            self.released.clear();
            match self.m.try_lock() {
                Ok(g) => {
                    return StepGuard {
                        g: Some(g),
                        released: &self.released,
                    };
                }
                Err(TryLockError::Poisoned(e)) => {
                    return StepGuard {
                        g: Some(e.into_inner()),
                        released: &self.released,
                    };
                }
                Err(TryLockError::WouldBlock) => {
                    clock.wait_until(None, Some(&self.released));
                }
            }
        }
    }
}

pub(super) struct StepGuard<'a, T> {
    g: Option<MutexGuard<'a, T>>,
    released: &'a Signal,
}

impl<T> Deref for StepGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.g.as_ref().expect("guard present until drop")
    }
}

impl<T> DerefMut for StepGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.g.as_mut().expect("guard present until drop")
    }
}

impl<T> Drop for StepGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.g.take());
        self.released.raise();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    use chibio_clock::{EpochMs, MonoTime, VirtualClock};

    /// Regression test for F-CLOCK-STALL: one participant holds the lock
    /// across a wait on virtual time, another participant wants the lock
    /// meanwhile. With a plain mutex the second participant counted as
    /// running, so virtual time never reached the first one's deadline.
    #[test]
    fn contended_lock_does_not_stall_virtual_time() {
        let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
        clock.set_quiesce_timeout(Duration::from_secs(10));
        let lock = Arc::new(StepLock::new(0u32));
        let holder_in = Signal::new();
        fn spawn(
            clock: &Arc<VirtualClock>,
            name: &'static str,
            f: impl FnOnce(&dyn Clock) + Send + 'static,
        ) -> std::thread::JoinHandle<()> {
            let c = clock.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            let h = std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    let _p = c.participant(name);
                    tx.send(()).unwrap();
                    f(&*c);
                })
                .unwrap();
            rx.recv().unwrap();
            h
        }
        // The holder takes the lock and keeps it across a 10 s "HAL call".
        let (l, hi) = (lock.clone(), holder_in.clone());
        let holder = spawn(&clock, "holder", move |c| {
            let mut g = l.lock(c);
            hi.raise();
            c.sleep(Duration::from_secs(10));
            *g += 1;
        });
        // The contender wants the lock once the holder has it.
        let (l, hi) = (lock.clone(), holder_in.clone());
        let contender = spawn(&clock, "contender", move |c| {
            c.wait_until(None, Some(&hi));
            let mut g = l.lock(c);
            assert_eq!(*g, 1, "the contender ran after the holder");
            assert_eq!(c.now(), MonoTime::ZERO + Duration::from_secs(10));
            *g += 1;
        });
        // Panics (quiesce timeout) if the contender is counted as running
        // while it waits for the lock.
        let t = clock.run_until(MonoTime::ZERO + Duration::from_secs(60));
        assert_eq!(t, MonoTime::ZERO + Duration::from_secs(60));
        holder.join().unwrap();
        contender.join().unwrap();
        assert_eq!(*lock.lock(&*clock), 2);
    }

    /// Many threads hammering the lock on the system clock: mutual exclusion
    /// and no lost wake-up (the test would hang).
    #[test]
    fn many_contenders_on_the_system_clock() {
        let clock = chibio_clock::SystemClock::shared();
        let lock = Arc::new(StepLock::new((0u64, false)));
        let hs: Vec<_> = (0..8)
            .map(|_| {
                let (l, c) = (lock.clone(), clock.clone());
                std::thread::spawn(move || {
                    for _ in 0..2000 {
                        let mut g = l.lock(&*c);
                        assert!(!g.1, "two holders at once");
                        g.1 = true;
                        g.0 += 1;
                        std::thread::yield_now();
                        g.1 = false;
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(lock.lock(&*clock).0, 16_000);
    }
}
