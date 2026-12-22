//! Where the runtime sends its events: the [`Recorder`] trait.
//! [`ThreadRecorder`] (the reactor's) keeps each event on the thread that
//! made it, for that thread's owner to send with its next report
//! (docs/datasink.md 2, review G5); [`MemoryRecorder`] is a test
//! implementation.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};

use chibio_api::ids::ExperimentId;
use chibio_api::stream::EventRecord;

use chibio_api::control::HandlerRun;

/// Receives what scripts and the runtime produce (docs/design.md, "Records").
///
/// Called from script threads (and the runtime's monitor thread). Must be
/// quick and must not block on a script (it may buffer).
pub trait Recorder: Send + Sync {
    /// An event record (`chibio_api::data::events`), e.g.
    /// `script_deactivated` (source: the script). The caller says which
    /// [`EventKind`] it is.
    fn event(&self, kind: EventKind, source: &str, event: &str, data: serde_json::Value);
    /// A handler run finished (ok or not), on the script's thread, before
    /// the thread reports it (tests watch runs with it).
    fn run_finished(&self, _script: &str, _run: &HandlerRun) {}
}

thread_local! {
    static PENDING: RefCell<Vec<EventRecord>> = const { RefCell::new(Vec::new()) };
}

/// The reactor's recorder: an event waits on the thread that made it until
/// that thread's owner sends it with its next report
/// ([`take_thread_events`]): a script thread after its run, a lane at the
/// end of its call, the adapters thread at the end of its step. Stamped
/// and tagged with the experiment when made (boot time in µs, from
/// `stamp`; the experiment the reactor runs, from `experiment`; design.md
/// 6.10).
pub struct ThreadRecorder {
    stamp: Arc<dyn Fn() -> u64 + Send + Sync>,
    experiment: Arc<dyn Fn() -> Option<ExperimentId> + Send + Sync>,
}

impl ThreadRecorder {
    /// A recorder stamping with `stamp`, tagging with `experiment`.
    pub fn new(
        stamp: Arc<dyn Fn() -> u64 + Send + Sync>,
        experiment: Arc<dyn Fn() -> Option<ExperimentId> + Send + Sync>,
    ) -> ThreadRecorder {
        ThreadRecorder { stamp, experiment }
    }
}

impl Recorder for ThreadRecorder {
    fn event(&self, kind: EventKind, source: &str, event: &str, data: serde_json::Value) {
        let r = match kind {
            EventKind::Immediate => EventRecord::immediate(source, event, data),
            EventKind::Transactional => EventRecord::transactional(source, event, data),
        };
        let r = r.stamped((self.stamp)()).in_experiment((self.experiment)());
        let _ = PENDING.try_with(|p| p.borrow_mut().push(r));
    }
}

/// The events made on this thread since the last call ([`ThreadRecorder`]).
pub fn take_thread_events() -> Vec<EventRecord> {
    PENDING.try_with(|p| std::mem::take(&mut *p.borrow_mut())).unwrap_or_default()
}

/// How the datalogger takes an event (`EventRecord::transactional`,
/// design.md 7.6). Always stated by the caller, never inferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventKind {
    /// Recorded when it arrives: every event except the one below
    /// (lifecycle, runtime monitor, manual).
    Immediate,
    /// Part of a successful handler run's state change (today only a
    /// script switching itself off with `deactivate()`): recorded with the
    /// run's checkpoint, which the script thread's report after the run
    /// makes.
    Transactional,
}

/// A recorder that drops everything.
#[derive(Debug, Default)]
pub struct NullRecorder;

impl Recorder for NullRecorder {
    fn event(&self, _kind: EventKind, _source: &str, _event: &str, _data: serde_json::Value) {}
}

/// One entry of a [`MemoryRecorder`].
#[derive(Clone, Debug, PartialEq)]
pub enum Recorded {
    Event {
        source: String,
        event: String,
        data: serde_json::Value,
    },
    RunFinished {
        script: String,
        run: HandlerRun,
    },
}

/// A recorder keeping everything in memory (tests, `chibioctl script test`).
#[derive(Debug, Default)]
pub struct MemoryRecorder {
    entries: Mutex<Vec<Recorded>>,
}

impl MemoryRecorder {
    pub fn new() -> std::sync::Arc<MemoryRecorder> {
        std::sync::Arc::new(MemoryRecorder::default())
    }

    /// Everything recorded so far.
    pub fn entries(&self) -> Vec<Recorded> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Events named `event`: `(source, data)`.
    pub fn events(&self, event: &str) -> Vec<(String, serde_json::Value)> {
        self.entries()
            .into_iter()
            .filter_map(|r| match r {
                Recorded::Event {
                    source,
                    event: e,
                    data,
                } if e == event => Some((source, data)),
                _ => None,
            })
            .collect()
    }

    /// Finished runs of `script`.
    pub fn runs(&self, script: &str) -> Vec<HandlerRun> {
        self.entries()
            .into_iter()
            .filter_map(|r| match r {
                Recorded::RunFinished { script: s, run } if s == script => Some(run),
                _ => None,
            })
            .collect()
    }

    fn push(&self, r: Recorded) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(r);
    }
}

impl Recorder for MemoryRecorder {
    fn event(&self, _kind: EventKind, source: &str, event: &str, data: serde_json::Value) {
        self.push(Recorded::Event {
            source: source.into(),
            event: event.into(),
            data,
        });
    }
    fn run_finished(&self, script: &str, run: &HandlerRun) {
        self.push(Recorded::RunFinished {
            script: script.into(),
            run: run.clone(),
        });
    }
}
