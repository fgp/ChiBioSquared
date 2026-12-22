//! The runtime's side of the data stream (docs/datasink.md 2, 4): every
//! script thread and the script monitor own keys and send them through
//! their own [`DataSink`], opened on their thread with the environment's
//! [`SinkOpener`].
//!
//! * [`LoopTimers`]: a thread's one-shot timers on its [`Clock`] (the
//!   sink's `schedule`), waited for in the thread's own clock wait
//!   (deterministic on the virtual clock).
//! * [`Outlet`]: a script thread's sink, timers and the bookkeeping of
//!   what it sends: the script's keys ([`script_entries`]) as one report
//!   per step, its events (from [`take_thread_events`]),
//!   `ownership_changed` of its variables (review G5), and `in_handler`
//!   for long runs (review G9).

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chibio_api::control::ScriptStatus;
use chibio_api::data::events;
use chibio_api::stream::{Entry, EventRecord, KeyKind, Meta, PlainValue, keys};
use chibio_api::vars::{META_RECORD, Owner, VarKind};
use chibio_clock::{Clock, MonoTime, Signal};
use chibio_cq::services::datalogger::{DataSink, Schedule, Waker};

use super::host::{Slot, lock};
use super::recorder::take_thread_events;
use super::Env;
use crate::store::{Store, VarState};

/// Opens a sink for the owner named by the first argument (the connection
/// `reactor-<device>/<owner>`), on the calling thread, with the owner's
/// wake (the process's reconnect counter calls it) and its timers.
pub type SinkOpener = Arc<dyn Fn(&str, Waker, Schedule) -> DataSink + Send + Sync>;

/// A run shows as `in_handler` once it took this long (review G9).
pub const IN_HANDLER_AFTER: Duration = Duration::from_millis(100);

/// A stamp (boot time in µs) of `clock`'s now (docs/datasink.md 5.5). At
/// least 1: 0 is "no stamp" (the datalogger's time of reading), which a
/// virtual clock right at its boot would give.
pub fn stamp_of(clock: &dyn Clock) -> u64 {
    ((clock.boot_ns().max(0) / 1000) as u64).max(1)
}

// ---------------------------------------------------------------------------
// Timers
// ---------------------------------------------------------------------------

type Timer = (MonoTime, Box<dyn FnOnce()>);

/// One thread's one-shot timers on its clock (docs/datasink.md 4,
/// "Scheduling"). Not `Send`: lives on its thread.
#[derive(Clone)]
pub struct LoopTimers {
    clock: Arc<dyn Clock>,
    list: Rc<RefCell<Vec<Timer>>>,
}

impl LoopTimers {
    /// No timers yet.
    pub fn new(clock: Arc<dyn Clock>) -> LoopTimers {
        LoopTimers { clock, list: Rc::default() }
    }

    /// The sink's `schedule`.
    pub fn schedule(&self) -> impl Fn(Duration, Box<dyn FnOnce()>) + 'static {
        let (clock, list) = (self.clock.clone(), self.list.clone());
        move |d: Duration, f: Box<dyn FnOnce()>| list.borrow_mut().push((clock.now() + d, f))
    }

    /// When the earliest timer is due.
    pub fn next_due(&self) -> Option<MonoTime> {
        self.list.borrow().iter().map(|(t, _)| *t).min()
    }

    /// Runs the timers that are due (one they register waits for the next
    /// call).
    pub fn run_due(&self) {
        let now = self.clock.now();
        let due: Vec<Timer> = {
            let mut l = self.list.borrow_mut();
            let (due, rest) = std::mem::take(&mut *l).into_iter().partition(|(t, _)| *t <= now);
            *l = rest;
            due
        };
        for (_, f) in due {
            f();
        }
    }

    /// The earlier of `at` and the next timer.
    pub fn until(&self, at: Option<MonoTime>) -> Option<MonoTime> {
        match (at, self.next_due()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// A sink of `env`'s opener for `owner`, woken through `wake`, with its
/// timers in `timers`; `None` without an opener (runtime tests).
pub(super) fn open_sink(env: &Env, owner: &str, wake: &Signal, timers: &LoopTimers) -> Option<DataSink> {
    let open = env.data.as_ref()?;
    let w = wake.clone();
    Some(open(owner, Arc::new(move || w.raise()), Box::new(timers.schedule())))
}

// ---------------------------------------------------------------------------
// A script's keys
// ---------------------------------------------------------------------------

/// The entries of a variable as its owner sends it: its key with the value
/// (null for a sensor never read or an output never written, review G10:
/// a declared default is not a measurement), its metadata (with the
/// `record` override), stamp and experiment (both of its last change);
/// and its `var/<v>/meta.record` key once it had an override.
pub fn var_entries(v: &VarState, out: &mut Vec<Entry>) {
    let key = keys::var(&v.meta.name);
    let unset = !v.written && matches!(v.meta.kind, VarKind::Sensor | VarKind::Output);
    let value = (!unset).then(|| PlainValue::from(v.value.clone()));
    if let Some(o) = v.record_override {
        let value = o.map(PlainValue::Bool);
        out.push(Entry { key: keys::meta(&key, META_RECORD), value, meta: None, stamp: v.stamp, experiment: v.experiment });
    }
    out.push(Entry { key, value, meta: Some(Meta::of_var(&v.meta)), stamp: v.stamp, experiment: v.experiment });
}

/// A script's status key's value: its [`ScriptStatus`] without the parts
/// that are `run/` keys (timers, last run).
pub(super) fn status_value(mut st: ScriptStatus) -> Option<PlainValue> {
    st.timers.clear();
    st.last_run = None;
    serde_json::to_value(&st).ok().as_ref().and_then(PlainValue::from_json)
}

/// Every key of script `slot` (docs/datasink.md 2): its variables, its
/// committed fields, `run/active`, its `every` timers (while active), its
/// handlers' last runs and its status. `stamp`: of the keys that are not
/// variables (the report's time; only changed keys go out); they are
/// tagged with the experiment the reactor runs now, the variables with
/// that of their last change (design.md 6.10).
pub(super) fn script_entries(env: &Env, slot: &Slot, stamp: u64) -> Vec<Entry> {
    let name = &slot.info.name;
    let exp = env.store.experiment();
    let mut out = Vec::new();
    for v in env.store.vars_of(name) {
        var_entries(&v, &mut out);
    }
    let run = |key: String, v: PlainValue| {
        Entry { key, value: Some(v), meta: Some(Meta::new(KeyKind::Run)), stamp, experiment: exp }
    };
    // Fields, timers and last runs in one critical section with a commit.
    let (fields, timers, last_runs, active) = {
        let t = lock(&slot.timers);
        let st = lock(&slot.ctx.state);
        let fields: Vec<(String, serde_json::Value, bool)> = st
            .committed_json()
            .into_iter()
            .map(|(k, v)| {
                let persist = st.kind_of(&k) == Some(chibio_script::state::Kind::Persist);
                (k, v, persist)
            })
            .collect();
        let active = slot.is_on();
        let timers = if active { t.persist().into_iter().filter(|x| x.period_s.is_some() && x.event.is_none()).collect() } else { Vec::new() };
        (fields, timers, t.last_run.clone(), active)
    };
    for (f, v, persist) in fields {
        let kind = if persist { KeyKind::Persist } else { KeyKind::State };
        let value = PlainValue::from_json(&v);
        out.push(Entry { key: keys::script(name, &f), value, meta: Some(Meta::new(kind)), stamp, experiment: exp });
    }
    out.push(run(keys::run_active(name), PlainValue::Bool(active)));
    for t in timers {
        let mut m = BTreeMap::new();
        m.insert("next_due_exp_s".to_string(), PlainValue::Float(t.next_due_exp_s));
        if let Some(p) = t.period_s {
            m.insert("period_s".to_string(), PlainValue::Float(p));
        }
        if let Some(l) = t.last_run_exp_s {
            m.insert("last_run_exp_s".to_string(), PlainValue::Float(l));
        }
        out.push(run(keys::run_timer(name, &t.handler), PlainValue::Map(m)));
    }
    for (h, t) in last_runs {
        out.push(run(keys::run_last_run(name, &h), PlainValue::Float(t)));
    }
    out.push(status_entry(env, slot, stamp));
    out
}

/// The script's `status/script/<s>` key.
pub(super) fn status_entry(env: &Env, slot: &Slot, stamp: u64) -> Entry {
    let value = status_value(slot.status());
    let key = keys::status(&format!("script/{}", slot.info.name));
    Entry { key, value, meta: Some(Meta::new(KeyKind::Status)), stamp, experiment: env.store.experiment() }
}

/// Who controls each variable of script `name` (review G5).
fn controllers(store: &Store, name: &str) -> BTreeMap<String, Option<String>> {
    store.vars_of(name).into_iter().map(|v| (v.meta.name.to_string(), v.meta.controlled_by)).collect()
}

// ---------------------------------------------------------------------------
// A script thread's outlet
// ---------------------------------------------------------------------------

/// What a script thread sends, and how (see the module docs). Lives on the
/// script's thread.
pub(super) struct Outlet {
    pub timers: LoopTimers,
    sink: Option<DataSink>,
    /// Who controlled each of the script's variables when last sent.
    controllers: RefCell<BTreeMap<String, Option<String>>>,
    /// The keys of the last report: one that is no longer there (the
    /// timer of a script switched off) goes out as null.
    keys: RefCell<std::collections::BTreeSet<String>>,
    /// The current run's start (real time) and whether its `in_handler`
    /// went out.
    run_start: Cell<Option<Instant>>,
    in_handler_sent: Cell<bool>,
}

impl Outlet {
    /// The outlet of `slot`'s thread.
    pub fn open(env: &Env, slot: &Slot) -> Rc<Outlet> {
        let timers = LoopTimers::new(env.clock.clone());
        let sink = open_sink(env, &format!("script:{}", slot.info.name), &slot.ctx.wake, &timers);
        Rc::new(Outlet {
            timers,
            sink,
            controllers: RefCell::new(controllers(&env.store, &slot.info.name)),
            keys: RefCell::default(),
            run_start: Cell::new(None),
            in_handler_sent: Cell::new(false),
        })
    }

    /// The script's whole key set, the thread's events, the
    /// `ownership_changed` of its variables, and a checkpoint stamped
    /// `stamp` (`None`: now), in one report (docs/datasink.md 4: one
    /// report per step). Keys the datalogger has are skipped; without any
    /// change no checkpoint goes out.
    pub fn report(&self, env: &Env, slot: &Slot, stamp: Option<u64>) {
        let stamp = stamp.unwrap_or_else(|| stamp_of(&*env.clock));
        let exp = env.store.experiment();
        let mut evs: Vec<EventRecord> = Vec::new();
        // (Taken before the keys: an ownership change made after this is
        // in the next report.)
        let now = controllers(&env.store, &slot.info.name);
        {
            let mut before = self.controllers.borrow_mut();
            for (var, to) in &now {
                let from = before.get(var).cloned().flatten();
                if &from != to {
                    let who = |o: &Option<String>| o.clone().map_or(Owner::None, Owner::Script).to_string();
                    let data = serde_json::json!({"resource": var, "from": who(&from), "to": who(to)});
                    evs.push(EventRecord::immediate("runtime", events::OWNERSHIP_CHANGED, data).stamped(stamp).in_experiment(exp));
                }
            }
            *before = now;
        }
        evs.extend(take_thread_events());
        let mut entries = script_entries(env, slot, stamp);
        {
            let now: std::collections::BTreeSet<String> = entries.iter().map(|e| e.key.clone()).collect();
            let mut before = self.keys.borrow_mut();
            for k in before.difference(&now) {
                entries.push(Entry { key: k.clone(), value: None, meta: None, stamp, experiment: exp });
            }
            *before = now;
        }
        if let Some(s) = &self.sink {
            s.report_changes(entries, evs, stamp);
        }
    }

    /// A run starts (for `in_handler`, review G9).
    pub fn begin_run(&self) {
        self.run_start.set(Some(Instant::now()));
        self.in_handler_sent.set(false);
    }

    /// The run ended.
    pub fn end_run(&self) {
        self.run_start.set(None);
    }

    /// Inside a run, where the thread gets control (the engine's progress
    /// callback, a host call that waits): once the run took
    /// [`IN_HANDLER_AFTER`], its `status/script/<s>` (`in_handler`) goes
    /// out, once per run.
    pub fn progress(&self, env: &Env, slot: &Slot) {
        if self.in_handler_sent.get() || self.run_start.get().is_none_or(|t| t.elapsed() < IN_HANDLER_AFTER) {
            return;
        }
        self.in_handler_sent.set(true);
        if let Some(s) = &self.sink {
            let stamp = stamp_of(&*env.clock);
            s.report(vec![status_entry(env, slot, stamp)], Vec::new(), Some(stamp));
        }
    }

    /// The last try to send (the thread ends).
    pub fn close(&self, env: &Env, slot: &Slot) {
        self.report(env, slot, None);
        if let Some(s) = &self.sink {
            s.close();
        }
    }
}
