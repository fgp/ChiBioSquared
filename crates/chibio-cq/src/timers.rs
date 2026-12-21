//! Per-thread one-shot timers on real time (docs/datasink.md 4,
//! "Scheduling"): the run loop of a thread that has no clock of its own
//! (a lane, [`crate::server`]) registers the timers of its
//! [`DataSink`](crate::services::datalogger::DataSink)s here, waits until
//! [`next_due`] and calls [`run_due`].
//!
//! One list per thread, no lock: [`schedule`] runs on the thread itself
//! (the closures need not be `Send`). Timers are one-shot and not
//! cancellable; a timer whose thread ends is dropped with it.

use std::cell::RefCell;
use std::time::{Duration, Instant};

type Timer = (Instant, Box<dyn FnOnce()>);

thread_local! {
    static TIMERS: RefCell<Vec<Timer>> = const { RefCell::new(Vec::new()) };
}

/// Registers `f` to run on this thread `delay` from now, at the thread's
/// next [`run_due`] after that. Does nothing while the thread ends.
pub fn schedule(delay: Duration, f: Box<dyn FnOnce()>) {
    let at = Instant::now() + delay;
    let _ = TIMERS.try_with(|t| t.borrow_mut().push((at, f)));
}

/// When this thread's earliest timer is due (`None`: no timer).
pub fn next_due() -> Option<Instant> {
    TIMERS.try_with(|t| t.borrow().iter().map(|(at, _)| *at).min()).ok().flatten()
}

/// Runs this thread's timers that are due now (a timer they register is
/// left for the next call). Returns how many ran.
pub fn run_due() -> usize {
    let now = Instant::now();
    let due: Vec<Timer> = TIMERS
        .try_with(|t| {
            let mut t = t.borrow_mut();
            let (due, rest) = std::mem::take(&mut *t).into_iter().partition(|(at, _)| *at <= now);
            *t = rest;
            due
        })
        .unwrap_or_default();
    let n = due.len();
    for (_, f) in due {
        f();
    }
    n
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    #[test]
    fn timers_run_once_when_due_on_their_thread() {
        let n = Rc::new(Cell::new(0));
        let n2 = n.clone();
        schedule(Duration::ZERO, Box::new(move || n2.set(n2.get() + 1)));
        let n3 = n.clone();
        schedule(Duration::from_secs(3600), Box::new(move || n3.set(n3.get() + 10)));
        assert!(next_due().is_some());
        assert_eq!(run_due(), 1);
        assert_eq!(run_due(), 0);
        assert_eq!(n.get(), 1);
        assert!(next_due().unwrap() > Instant::now());
        // Another thread has its own list.
        std::thread::spawn(|| assert_eq!(next_due(), None)).join().unwrap();
    }
}
