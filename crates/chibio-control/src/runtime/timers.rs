//! Time events of one script (docs/controlscripts.md, "Events and handlers"):
//! `every` timers on a `t0 + k·p` grid, `after` one-shots, the missed-run
//! rule and the `info` values. All times are experiment time (seconds).
//!
//! Named events delivered to this script (docs/controlscripts.md, "Event sources") queue here too, as
//! one-shots due at the event's time and tagged with its name, so timers and
//! events run in one time order and persist the same way. So do the results of
//! measurements, with their data; they are not persisted.

use std::collections::BTreeMap;

use chibio_api::control::TimerStatus;
use chibio_api::data::TimerState;
use chibio_clock::Signal;
use serde_json::Value as Json;

use super::measure::Measured;

/// Float slack when comparing times.
pub(crate) const EPS: f64 = 1e-6;

#[derive(Clone, Debug)]
pub(crate) struct Timer {
    pub handler: String,
    /// `Some` for `every`, `None` for an `after` one-shot.
    pub period: Option<f64>,
    pub next_due: f64,
    /// An `every` timer whose runs first drop the script's older events
    /// (docs/controlscripts.md, "Starting afresh").
    pub clear_events: bool,
    /// Tie-breaker: declaration order, then scheduling order.
    pub seq: u64,
    /// A delivered named event (its full name); `None` for a timer.
    pub event: Option<String>,
    /// The handler's arguments after `info`.
    pub args: Vec<Json>,
    /// The result of a measurement: the arguments of its handler.
    pub measured: Option<Measured>,
}

/// What a due timer turns into (the fields of `info`).
#[derive(Clone, Debug)]
pub(crate) struct Fire {
    pub handler: String,
    pub now: f64,
    pub scheduled: f64,
    pub dt: f64,
    pub missed: i64,
    pub first: bool,
    /// A named event (full name); then `scheduled` is the event's time.
    pub event: Option<String>,
    pub args: Vec<Json>,
    /// The result of a measurement; `scheduled` is when it ended.
    pub measured: Option<Measured>,
}

/// A condition that has been emitted and not released yet.
#[derive(Clone, Debug)]
pub(crate) struct Emitted {
    pub time: f64,
    /// The handlers to run when it is released.
    pub handlers: Vec<String>,
    /// When to look at it again if nothing happens before (a hold expires).
    pub check_at: Option<f64>,
}

/// The timers of one script plus per-handler run history.
#[derive(Clone, Default)]
pub(crate) struct Timers {
    pub timers: Vec<Timer>,
    /// Start time of each handler's previous run.
    pub last_run: BTreeMap<String, f64>,
    /// The measurement in flight for each handler: the signal that cancels
    /// it. Raised only with the lock on these timers held.
    measuring: BTreeMap<String, Signal>,
    /// The named event that the script is handling now.
    pub handling: Option<String>,
    /// The conditions (full names) that the script holds, and until when.
    pub holds: BTreeMap<String, f64>,
    /// This script's conditions (full names) that are not released yet.
    pub emitted: BTreeMap<String, Emitted>,
    next_seq: u64,
}

impl Timers {
    pub fn add(&mut self, handler: &str, period: Option<f64>, due: f64) {
        self.push(handler, period, due, None, None, Vec::new());
    }

    /// An `every` timer.
    pub fn add_every(&mut self, handler: &str, period: f64, due: f64, clear_events: bool) {
        self.add(handler, Some(period), due);
        if let Some(t) = self.timers.last_mut() {
            t.clear_events = clear_events;
        }
    }

    /// The timer with `clear_events` that is due at `now`.
    pub fn due_clearing(&self, now: f64) -> Option<usize> {
        self.timers.iter().position(|t| t.clear_events && t.next_due <= now + EPS)
    }

    /// Drops everything but the `every` timers: one-shots, events, and the results of
    /// measurements, also of those in flight.
    pub fn drop_events(&mut self) {
        self.timers.retain(|t| t.period.is_some());
        self.cancel_measurements();
    }

    /// An `after` one-shot that carries arguments.
    pub fn add_after(&mut self, handler: &str, due: f64, args: Vec<Json>) {
        self.push(handler, None, due, None, None, args);
    }

    /// Queues named event `name` (full name) for `handler`, occurring at
    /// `time`.
    pub fn add_event(&mut self, handler: &str, name: &str, time: f64, args: Vec<Json>) {
        self.push(handler, None, time, Some(name.to_string()), None, args);
    }

    /// A measurement for `handler` starts. It replaces an earlier one: that is
    /// cancelled, or its result removed if it has not been handled yet.
    /// Returns the signal that cancels the new one.
    pub fn start_measuring(&mut self, handler: &str) -> Signal {
        self.timers.retain(|t| t.measured.is_none() || t.handler != handler);
        let cancel = Signal::new();
        if let Some(old) = self.measuring.insert(handler.to_string(), cancel.clone()) {
            old.raise();
        }
        cancel
    }

    /// The measurement for `handler` has ended at `time` (it was not cancelled).
    pub fn add_result(&mut self, handler: &str, m: Measured, time: f64) {
        self.measuring.remove(handler);
        self.push(handler, None, time, None, Some(m), Vec::new());
    }

    /// Cancels every measurement in flight.
    pub fn cancel_measurements(&mut self) {
        for cancel in std::mem::take(&mut self.measuring).into_values() {
            cancel.raise();
        }
    }

    /// When the script's conditions need a check (`conditions::check`).
    pub fn next_check(&self) -> Option<f64> {
        self.emitted.values().filter_map(|e| e.check_at).min_by(f64::total_cmp)
    }

    fn push(
        &mut self,
        handler: &str,
        period: Option<f64>,
        due: f64,
        event: Option<String>,
        measured: Option<Measured>,
        args: Vec<Json>,
    ) {
        self.timers.push(Timer {
            handler: handler.to_string(),
            period,
            next_due: due,
            clear_events: false,
            seq: self.next_seq,
            event,
            args,
            measured,
        });
        self.next_seq += 1;
    }

    /// The earliest due timer: `(index, due)`; ties in `seq` order.
    pub fn earliest(&self) -> Option<(usize, f64)> {
        self.timers
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                a.next_due
                    .total_cmp(&b.next_due)
                    .then(a.seq.cmp(&b.seq))
            })
            .map(|(i, t)| (i, t.next_due))
    }

    /// Fires timer `idx` at experiment time `now` (≥ its due time): computes
    /// `info`, advances an `every` timer to the next grid point after `now`
    /// (missed due times run once) and removes an `after` timer.
    pub fn fire(&mut self, idx: usize, now: f64) -> Fire {
        let t = self.timers[idx].clone();
        let scheduled = t.next_due;
        if t.event.is_some() || t.measured.is_some() {
            // Not a timer: no run history, no missed-run rule.
            self.timers.remove(idx);
            self.handling = t.event.clone();
            return Fire {
                handler: t.handler,
                now,
                scheduled,
                dt: 0.0,
                missed: 0,
                first: false,
                event: t.event,
                args: t.args,
                measured: t.measured,
            };
        }
        let mut missed = 0i64;
        match t.period {
            Some(p) => {
                let late = (now - scheduled).max(0.0);
                missed = ((late + EPS) / p).floor() as i64;
                self.timers[idx].next_due = scheduled + (missed as f64 + 1.0) * p;
            }
            None => {
                self.timers.remove(idx);
            }
        }
        let prev = self.last_run.insert(t.handler.clone(), now);
        Fire {
            handler: t.handler,
            now,
            scheduled,
            dt: prev.map(|p| (now - p).max(0.0)).unwrap_or(0.0),
            missed,
            first: prev.is_none(),
            event: None,
            args: t.args,
            measured: None,
        }
    }

    /// Pending one-shots and queued events (named events, released
    /// conditions): bounded by `MAX_PENDING_PER_SCRIPT`, memory only
    /// (proposal 8).
    pub fn pending(&self) -> usize {
        self.timers.iter().filter(|t| t.period.is_none() && t.measured.is_none()).count()
    }

    /// The timers as saved (tests; the keyed view keeps only the `every`
    /// timers, [`ScriptHost::script_keys`](super::ScriptHost::script_keys)). `last_run_exp_s` is the start of the handler's
    /// previous run. (The run history of a handler without a pending timer,
    /// e.g. a completed one-shot, is not persisted, nor are the results of
    /// measurements, nor holds: after a restart an emitted condition is
    /// released at once.)
    pub fn persist(&self) -> Vec<TimerState> {
        let mut v: Vec<&Timer> = self.timers.iter().filter(|t| t.measured.is_none()).collect();
        v.sort_by_key(|t| t.seq);
        let released = self.emitted.iter().flat_map(|(name, e)| {
            e.handlers.iter().map(|h| TimerState {
                handler: h.clone(),
                period_s: None,
                last_run_exp_s: None,
                next_due_exp_s: e.time,
                event: Some(super::conditions::released_event(name)),
                args: Vec::new(),
            })
        });
        v.into_iter()
            .map(|t| TimerState {
                handler: t.handler.clone(),
                period_s: t.period,
                last_run_exp_s: match t.event {
                    Some(_) => None,
                    None => self.last_run.get(&t.handler).copied(),
                },
                next_due_exp_s: t.next_due,
                event: t.event.clone(),
                args: t.args.clone(),
            })
            .chain(released)
            .collect()
    }

    /// For the status API.
    pub fn status(&self) -> Vec<TimerStatus> {
        let mut v: Vec<&Timer> = self.timers.iter().collect();
        v.sort_by(|a, b| a.next_due.total_cmp(&b.next_due).then(a.seq.cmp(&b.seq)));
        v.into_iter()
            .map(|t| TimerStatus {
                handler: t.handler.clone(),
                period_s: t.period,
                next_due_exp_s: t.next_due,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runs_once_for_missed_and_stays_on_grid() {
        let mut t = Timers::default();
        t.add("a", Some(10.0), 0.0);
        let f = t.fire(0, 0.0);
        assert!(f.first);
        assert_eq!((f.dt, f.missed, t.timers[0].next_due), (0.0, 0, 10.0));
        // 35 s late: due at 10 → missed 20 and 30 (and 40 is next).
        let f = t.fire(0, 35.0);
        assert_eq!((f.scheduled, f.missed, f.dt), (10.0, 2, 35.0));
        assert!(!f.first);
        assert_eq!(t.timers[0].next_due, 40.0);
        // Exactly on time.
        let f = t.fire(0, 40.0);
        assert_eq!((f.missed, t.timers[0].next_due), (0, 50.0));
    }

    #[test]
    fn earliest_ties_in_declaration_order_and_after_is_removed() {
        let mut t = Timers::default();
        t.add("b", Some(5.0), 0.0);
        t.add("a", Some(5.0), 0.0);
        t.add("c", None, 0.0);
        assert_eq!(t.earliest(), Some((0, 0.0)));
        t.fire(0, 0.0);
        assert_eq!(t.timers[t.earliest().unwrap().0].handler, "a");
        let i = t.timers.iter().position(|x| x.handler == "c").unwrap();
        t.fire(i, 1.0);
        assert!(t.timers.iter().all(|x| x.handler != "c"));
    }
}
