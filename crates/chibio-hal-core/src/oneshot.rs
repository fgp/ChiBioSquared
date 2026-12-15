//! One-shot hand-off between threads that blocks only through
//! [`Clock::wait_until`] (so it is virtual-time friendly).

use std::sync::{Arc, Mutex};

use chibio_api::hal::{HalError, HalResult};
use chibio_clock::{Clock, Signal};

/// A value that is set once and waited for through the clock.
pub(crate) struct OneShot<T> {
    val: Mutex<Option<T>>,
    sig: Signal,
}

impl<T> OneShot<T> {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(OneShot {
            val: Mutex::new(None),
            sig: Signal::new(),
        })
    }

    /// Sets the value (first set wins) and wakes the waiters.
    pub(crate) fn set(&self, v: T) {
        {
            let mut g = self.val.lock().unwrap_or_else(|e| e.into_inner());
            if g.is_none() {
                *g = Some(v);
            }
        }
        self.sig.raise();
    }

    /// Waits for the value and takes it (single waiter).
    pub(crate) fn wait_take(&self, clock: &dyn Clock) -> T {
        loop {
            if let Some(v) = self.val.lock().unwrap_or_else(|e| e.into_inner()).take() {
                return v;
            }
            clock.wait_until(None, Some(&self.sig));
        }
    }
}

impl<T: Clone> OneShot<T> {
    /// Waits for the value and clones it (many waiters).
    pub(crate) fn wait_clone(&self, clock: &dyn Clock) -> T {
        loop {
            if let Some(v) = self.val.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                return v.clone();
            }
            clock.wait_until(None, Some(&self.sig));
        }
    }
}

/// The sending side of a reply. If it is dropped without sending (executor
/// stopped, job dropped, or a panic unwound through the job), the waiter gets
/// [`HalError::Unavailable`].
pub(crate) struct Reply<T> {
    slot: Option<Arc<OneShot<HalResult<T>>>>,
}

impl<T> Reply<T> {
    pub(crate) fn new() -> (Self, Arc<OneShot<HalResult<T>>>) {
        let o = OneShot::new();
        (
            Reply {
                slot: Some(o.clone()),
            },
            o,
        )
    }

    pub(crate) fn send(mut self, v: HalResult<T>) {
        if let Some(o) = self.slot.take() {
            o.set(v);
        }
    }
}

impl<T> Drop for Reply<T> {
    fn drop(&mut self) {
        if let Some(o) = self.slot.take() {
            o.set(Err(HalError::Unavailable {
                message: "HAL executor stopped or the operation panicked".into(),
            }));
        }
    }
}
