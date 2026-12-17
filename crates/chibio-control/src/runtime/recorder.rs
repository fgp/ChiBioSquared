//! Where the runtime sends data: the [`Recorder`] trait. The coordinator's
//! data sink implements it; [`MemoryRecorder`] is a test implementation.

use std::sync::Mutex;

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
    /// An alert for the user (a script's failed run): no record, the
    /// coordinator's alert list (`status().alerts`).
    fn alert(&self, _msg: String) {}
    /// A handler run finished (ok or not). The coordinator sends the
    /// script's changed keys and a checkpoint.
    fn run_finished(&self, _script: &str, _run: &HandlerRun) {}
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
    /// run's checkpoint, which the run's end ([`Recorder::run_finished`])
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
    Alert(String),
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

    /// The alerts raised so far.
    pub fn alerts(&self) -> Vec<String> {
        self.entries()
            .into_iter()
            .filter_map(|r| match r {
                Recorded::Alert(a) => Some(a),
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
    fn alert(&self, msg: String) {
        self.push(Recorded::Alert(msg));
    }
    fn run_finished(&self, script: &str, run: &HandlerRun) {
        self.push(Recorded::RunFinished {
            script: script.into(),
            run: run.clone(),
        });
    }
}
