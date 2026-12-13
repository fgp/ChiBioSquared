//! The data side of a reactor run: experiment time, segments, the record
//! stream (seq, timestamps, slot), and the recent-record tail.
//!
//! [`DataSink`] has two locks:
//! * `fast` — the time context, the not-yet-written records and the
//!   tail. Held only for in-memory work, so script threads (through the
//!   [`Recorder`](crate::runtime::Recorder)), store hooks and API threads
//!   never wait for disk I/O.
//! * `writer` — the [`ReactorDb`]; held while records are committed (disk
//!   I/O). Only the coordinator (lifecycle calls and the maintenance thread)
//!   takes it.
//!
//! Records get their `seq` when they are produced (`fast.next_seq`, which
//! continues the database's sequence); [`DataSink::commit`] writes them in
//! order, together with a checkpoint if one is given, in one transaction.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chibio_api::control::{HandlerRun, RecordFilter};
use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::Slot;
use chibio_api::time::TimeSource;
use chibio_api::vars::Value;
use chibio_clock::{Clock, EpochMs, MonoTime};

use crate::runtime::Recorder;
use crate::storage::ClockCorrections;
use crate::storage::db::{CheckpointData, Commit, CommitReport, DbError, ReactorDb, RunConfig as DbRunConfig, TickReport};
use crate::store::Store;

/// Records kept in memory for `records()` (beyond those, the database is
/// read).
pub const TAIL_LEN: usize = 1000;
/// Alerts kept for the UI banner.
pub const MAX_ALERTS: usize = 20;

/// The alert of an episode of failing commits (records and checkpoints).
pub const WRITE_FAILED_ALERT: &str = "writing data failed";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A resume made with an unconfirmed clock (docs/design.md, "Clock trust"): the zero-gap assumption
/// starts here.
#[derive(Clone, Debug, PartialEq)]
pub struct Anchor {
    /// Monotonic time of the resume.
    pub mono: MonoTime,
    /// `last_commit_wall` of the checkpoint resumed from: the tentative wall
    /// time at the resume.
    pub wall_before: EpochMs,
    /// Segments opened since (all tentative, all corrected by the same gap,
    /// since monotonic time is continuous within the process).
    pub segments: Vec<u32>,
}

/// The time context of a live run (docs/design.md, "Experiment time and segments").
#[derive(Clone, Debug, PartialEq)]
pub struct Stream {
    /// `t_exp = base_exp + (now − mono_base)`.
    pub mono_base: MonoTime,
    pub base_exp: f64,
    pub segment: u32,
    /// `Some` while the current segment is tentative.
    pub anchor: Option<Anchor>,
}

impl Stream {
    pub fn tentative(&self) -> bool {
        self.anchor.is_some()
    }
}

/// What a clock confirmation did.
#[derive(Clone, Debug, PartialEq)]
pub struct Confirmation {
    pub gap_s: f64,
    pub segments: Vec<u32>,
    pub true_resume_wall: EpochMs,
}

#[derive(Default)]
struct Fast {
    stream: Option<Stream>,
    /// Whether a writer is attached (records are kept only then).
    attached: bool,
    /// Samples are recorded only while the run is active.
    samples: bool,
    slot: Option<Slot>,
    next_seq: u64,
    pending: Vec<Record>,
    tail: VecDeque<Record>,
    corrections: ClockCorrections,
}

/// See the module docs.
pub struct DataSink {
    clock: Arc<dyn Clock>,
    store: Arc<Store>,
    fast: Mutex<Fast>,
    writer: Mutex<Option<ReactorDb>>,
    dirty: AtomicBool,
    flushed: AtomicU64,
    alerts: Mutex<VecDeque<String>>,
    /// When the last commit was tried (successful or not): the next periodic
    /// one is due `flush_interval` later, so a commit that keeps failing is
    /// retried at that pace, not at once (docs/design.md 7.3).
    last_flush: Mutex<MonoTime>,
    flush_interval: Duration,
    /// Commits fail: an episode that started with the alert and ends with
    /// the next successful commit.
    failing: AtomicBool,
    /// Commits tried (tests).
    #[cfg(test)]
    pub(crate) commits_tried: AtomicU64,
}

impl DataSink {
    pub fn new(
        clock: Arc<dyn Clock>,
        store: Arc<Store>,
        flush_interval: Duration,
    ) -> Arc<DataSink> {
        Arc::new(DataSink {
            last_flush: Mutex::new(clock.now()),
            flush_interval,
            clock,
            store,
            fast: Mutex::new(Fast::default()),
            writer: Mutex::new(None),
            dirty: AtomicBool::new(false),
            flushed: AtomicU64::new(0),
            alerts: Mutex::new(VecDeque::new()),
            failing: AtomicBool::new(false),
            #[cfg(test)]
            commits_tried: AtomicU64::new(0),
        })
    }

    // ---- attach / detach -------------------------------------------------------

    /// Attaches the database writer of a run, with the tail and corrections
    /// recovered from it.
    pub fn attach(&self, writer: ReactorDb, tail: Vec<Record>, corrections: ClockCorrections) {
        let mut w = lock(&self.writer);
        let mut f = lock(&self.fast);
        f.next_seq = writer.next_seq();
        f.attached = true;
        f.pending.clear();
        f.tail = tail.into_iter().rev().take(TAIL_LEN).rev().collect();
        f.corrections = corrections;
        f.stream = None;
        f.samples = false;
        self.flushed.store(writer.last_seq(), Ordering::SeqCst);
        *w = Some(writer);
    }

    /// Detaches the writer (after the final flush); unwritten records are
    /// dropped.
    pub fn detach(&self) -> Option<ReactorDb> {
        let mut w = lock(&self.writer);
        let mut f = lock(&self.fast);
        let slot = f.slot;
        *f = Fast {
            slot,
            ..Fast::default()
        };
        self.dirty.store(false, Ordering::SeqCst);
        self.flushed.store(0, Ordering::SeqCst);
        w.take()
    }

    /// Discards everything produced since the last flush and the live
    /// stream (a failed first start: nothing was committed). The tail loses
    /// the discarded records too.
    pub fn discard_pending(&self) {
        let mut f = lock(&self.fast);
        let first_dropped = f.pending.first().map(|r| r.seq);
        if let Some(s) = first_dropped {
            f.tail.retain(|r| r.seq < s);
            f.next_seq = s;
        }
        f.pending.clear();
        f.stream = None;
        f.samples = false;
    }

    // ---- time --------------------------------------------------------------

    pub fn stream(&self) -> Option<Stream> {
        lock(&self.fast).stream.clone()
    }

    pub fn set_stream(&self, s: Option<Stream>) {
        lock(&self.fast).stream = s;
    }

    /// Changes the live stream in place (`None` if there is none).
    pub fn with_stream<R>(&self, f: impl FnOnce(&mut Stream) -> R) -> Option<R> {
        lock(&self.fast).stream.as_mut().map(f)
    }

    pub fn set_samples(&self, on: bool) {
        lock(&self.fast).samples = on;
    }

    pub fn set_slot(&self, slot: Option<Slot>) {
        lock(&self.fast).slot = slot;
    }

    pub fn slot(&self) -> Option<Slot> {
        lock(&self.fast).slot
    }

    fn times(&self, s: &Stream) -> (EpochMs, f64) {
        let now = self.clock.now();
        let t_exp = s.base_exp + now.saturating_duration_since(s.mono_base).as_secs_f64();
        let t_wall = match &s.anchor {
            Some(a) => a.wall_before.plus(now.saturating_duration_since(a.mono)),
            None => self.clock.wall(),
        };
        (t_wall, t_exp)
    }

    /// `(t_wall, t_exp, tentative, segment)` now, if a stream is live.
    pub fn now(&self) -> Option<(EpochMs, f64, bool, u32)> {
        let f = lock(&self.fast);
        f.stream.as_ref().map(|s| {
            let (w, e) = self.times(s);
            (w, e, s.tentative(), s.segment)
        })
    }

    /// Experiment time now.
    pub fn t_exp(&self) -> Option<f64> {
        self.now().map(|(_, e, _, _)| e)
    }

    // ---- records -----------------------------------------------------------

    fn push_locked(
        &self,
        f: &mut Fast,
        body: RecordBody,
        source: &str,
        segment_override: Option<u32>,
    ) -> Option<u64> {
        if !f.attached {
            return None;
        }
        let s = f.stream.as_ref()?;
        let (t_wall, t_exp) = self.times(s);
        let rec = Record {
            seq: f.next_seq,
            body,
            source: source.to_string(),
            slot: f.slot,
            t_wall,
            t_exp,
            t_tentative: s.tentative(),
            segment: segment_override.unwrap_or(s.segment),
        };
        if !rec.t_exp.is_finite() {
            return None;
        }
        f.next_seq += 1;
        f.corrections.add(&rec);
        f.tail.push_back(rec.clone());
        while f.tail.len() > TAIL_LEN {
            f.tail.pop_front();
        }
        let seq = rec.seq;
        f.pending.push(rec);
        Some(seq)
    }

    /// An event record (dropped while no stream is live).
    pub fn event(&self, source: &str, event: &str, data: serde_json::Value) -> Option<u64> {
        let mut f = lock(&self.fast);
        self.push_locked(
            &mut f,
            RecordBody::Event {
                event: event.to_string(),
                data,
            },
            source,
            None,
        )
    }

    /// A sample record; non-finite floats are dropped. Only while samples are
    /// on (the run is active).
    pub fn sample(&self, source: &str, mut values: BTreeMap<String, Value>) -> Option<u64> {
        values.retain(|_, v| !matches!(v, Value::Float(f) if !f.is_finite()));
        if values.is_empty() {
            return None;
        }
        let mut f = lock(&self.fast);
        if !f.samples {
            return None;
        }
        self.push_locked(&mut f, RecordBody::Sample { values }, source, None)
    }

    /// A sample of every `record`-flagged variable (docs/design.md, "Records").
    pub fn sample_recorded_vars(&self, source: &str) -> Option<u64> {
        let snap = self.store.snapshot();
        let values: BTreeMap<String, Value> = snap
            .vars
            .into_iter()
            .filter(|e| e.meta.record)
            .map(|e| (e.meta.name.as_str().to_string(), e.value))
            .collect();
        self.sample(source, values)
    }

    /// `clock_unresolved` for an earlier tentative segment.
    pub fn unresolved(&self, segment: u32) -> Option<u64> {
        let mut f = lock(&self.fast);
        self.push_locked(
            &mut f,
            RecordBody::ClockUnresolved {},
            "runtime",
            Some(segment),
        )
    }

    /// The clock became trusted: shifts experiment time by the gap, writes one
    /// `clock_confirmed` per tentative segment. The
    /// caller shifts the script runtime by the same gap.
    pub fn confirm(&self, source: TimeSource) -> Option<Confirmation> {
        let mut f = lock(&self.fast);
        let s = f.stream.as_mut()?;
        let a = s.anchor.take()?;
        let now = self.clock.now();
        let wall = self.clock.wall();
        let since = now.saturating_duration_since(a.mono);
        let true_resume_wall = EpochMs(wall.0 - since.as_millis() as i64);
        let gap_s = true_resume_wall.seconds_since(a.wall_before);
        s.base_exp += gap_s;
        for seg in &a.segments {
            self.push_locked(
                &mut f,
                RecordBody::ClockConfirmed {
                    gap_s,
                    true_resume_wall,
                },
                source.as_str(),
                Some(*seg),
            );
        }
        Some(Confirmation {
            gap_s,
            segments: a.segments,
            true_resume_wall,
        })
    }

    /// Commits the pending records; returns the last committed `seq` (0
    /// without a writer). See [`commit`](Self::commit).
    pub fn flush(&self) -> Result<u64, DbError> {
        self.commit(None, None).map(|r| r.last_seq)
    }

    /// Commits the pending records, and the run configuration and checkpoint
    /// if given, in one transaction. The checkpoint's `last_flushed_seq` is
    /// set to the last record of this commit.
    ///
    /// A record the database refuses (it can never be written, e.g. a
    /// non-finite `t_exp`) is replaced by a `record_dropped` event with the
    /// same `seq`, so the stream stays contiguous. On any error nothing is
    /// written and the batch goes back in front of `pending` for the next
    /// commit: nothing is lost.
    pub fn commit(
        &self,
        run_config: Option<&DbRunConfig>,
        checkpoint: Option<CheckpointData>,
    ) -> Result<CommitReport, DbError> {
        let mut w = lock(&self.writer);
        let Some(db) = w.as_mut() else {
            return Ok(CommitReport { last_seq: 0, checkpoint_seq: None });
        };
        let mut batch = std::mem::take(&mut lock(&self.fast).pending);
        for r in batch.iter_mut() {
            if let Err(e) = crate::storage::db::validate_record(r) {
                tracing::error!(seq = r.seq, "dropping a record the database refuses: {e}");
                *r = Record {
                    seq: r.seq,
                    body: RecordBody::Event {
                        event: "record_dropped".into(),
                        data: serde_json::json!({"error": e.to_string()}),
                    },
                    source: "runtime".into(),
                    slot: r.slot,
                    t_wall: r.t_wall,
                    t_exp: if r.t_exp.is_finite() { r.t_exp } else { 0.0 },
                    t_tentative: r.t_tentative,
                    segment: r.segment,
                };
            }
        }
        let last = batch.last().map(|r| r.seq).unwrap_or(db.last_seq());
        let checkpoint = checkpoint.map(|mut c| {
            c.run.last_flushed_seq = last;
            c
        });
        let res = db.commit(&Commit {
            now: self.clock.wall(),
            run_config,
            records: &batch,
            checkpoint: checkpoint.as_ref(),
        });
        *lock(&self.last_flush) = self.clock.now();
        #[cfg(test)]
        self.commits_tried.fetch_add(1, Ordering::SeqCst);
        match res {
            Ok(rep) => {
                self.flushed.store(rep.last_seq, Ordering::SeqCst);
                if self.failing.swap(false, Ordering::SeqCst) {
                    tracing::info!("writing data works again");
                }
                Ok(rep)
            }
            Err(e) => {
                self.requeue(batch.into_iter());
                if !self.failing.swap(true, Ordering::SeqCst) {
                    // Once per episode: every retry logs its own error line.
                    self.alert(format!("{WRITE_FAILED_ALERT}: {e}"));
                }
                Err(e)
            }
        }
    }

    /// Makes the commits durable without the supervisor's tick
    /// (`wal_checkpoint(PASSIVE)`; `None` without a writer).
    pub fn checkpoint_wal(&self) -> Option<Result<TickReport, DbError>> {
        lock(&self.writer).as_ref().map(|d| d.checkpoint_wal())
    }

    /// Test hook: appends a hand-made record (not in the tail) that
    /// the writer will refuse, with the next `seq`.
    #[cfg(test)]
    pub(crate) fn push_unwritable(&self) {
        let mut f = lock(&self.fast);
        let rec = Record {
            seq: f.next_seq,
            body: RecordBody::Event {
                event: "unwritable".into(),
                data: serde_json::json!({}),
            },
            source: "test".into(),
            slot: f.slot,
            t_wall: self.clock.wall(),
            t_exp: f64::NAN,
            t_tentative: false,
            segment: 0,
        };
        f.next_seq += 1;
        f.pending.push(rec);
    }

    /// Puts records back at the front of `pending` (they are older than
    /// anything produced meanwhile).
    fn requeue(&self, records: impl Iterator<Item = Record>) {
        let mut f = lock(&self.fast);
        let newer = std::mem::take(&mut f.pending);
        f.pending = records.chain(newer).collect();
    }

    /// Flushes if records have waited for the flush interval since the last
    /// flush.
    pub fn flush_if_due(&self) -> Result<(), DbError> {
        let due = {
            let f = lock(&self.fast);
            !f.pending.is_empty()
                && self
                    .clock
                    .now()
                    .saturating_duration_since(*lock(&self.last_flush))
                    >= self.flush_interval
        };
        if due {
            self.flush().map(|_| ())
        } else {
            Ok(())
        }
    }

    /// Whether the last commit failed (retries wait for the flush interval).
    pub fn failing(&self) -> bool {
        self.failing.load(Ordering::SeqCst)
    }

    /// When the next periodic commit is due (`flush_interval` after the last
    /// commit or attempt), whether or not records are waiting.
    pub fn flush_due_at(&self) -> MonoTime {
        lock(&self.last_flush).saturating_add(self.flush_interval)
    }

    /// When the next periodic flush is due (`None`: nothing waiting).
    pub fn next_flush(&self) -> Option<MonoTime> {
        let f = lock(&self.fast);
        (!f.pending.is_empty()).then(|| lock(&self.last_flush).saturating_add(self.flush_interval))
    }

    pub fn last_flushed_seq(&self) -> u64 {
        self.flushed.load(Ordering::SeqCst)
    }

    /// Highest `seq` that exists (flushed or not).
    pub fn last_seq(&self) -> u64 {
        lock(&self.fast).next_seq.saturating_sub(1)
    }

    /// Records with `seq > after` that pass `filter` from the in-memory tail,
    /// if the tail covers that range (`None`: read the database).
    pub fn tail_after(&self, after: u64, limit: usize, filter: &RecordFilter) -> Option<Vec<Record>> {
        let f = lock(&self.fast);
        let covered = match f.tail.front() {
            Some(first) => first.seq <= after + 1,
            None => true,
        };
        covered.then(|| {
            f.tail
                .iter()
                .filter(|r| r.seq > after && filter.matches(r))
                .take(limit)
                .cloned()
                .collect()
        })
    }

    /// All records in the tail newer than `after` (to merge with database reads).
    pub fn tail_newer(&self, after: u64) -> Vec<Record> {
        lock(&self.fast)
            .tail
            .iter()
            .filter(|r| r.seq > after)
            .cloned()
            .collect()
    }

    /// The newest records with `seq < before` that pass `filter` from the
    /// tail, newest first, at most `limit`; with the first `seq` the tail
    /// holds (everything from there on is in memory; `None` for an empty
    /// tail).
    pub fn tail_before(&self, before: u64, limit: usize, filter: &RecordFilter) -> (Vec<Record>, Option<u64>) {
        let f = lock(&self.fast);
        let records = f
            .tail
            .iter()
            .rev()
            .filter(|r| r.seq < before && filter.matches(r))
            .take(limit)
            .cloned()
            .collect();
        (records, f.tail.front().map(|r| r.seq))
    }

    // ---- dirty flag and alerts ---------------------------------------------------

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::SeqCst);
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::SeqCst)
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::SeqCst)
    }

    pub fn alert(&self, msg: impl Into<String>) {
        let mut a = lock(&self.alerts);
        a.push_back(msg.into());
        while a.len() > MAX_ALERTS {
            a.pop_front();
        }
    }

    /// Drops the alerts that start with `prefix`: their cause is gone.
    pub fn clear_alerts(&self, prefix: &str) {
        lock(&self.alerts).retain(|a| !a.starts_with(prefix));
    }

    pub fn alerts(&self) -> Vec<String> {
        lock(&self.alerts).iter().cloned().collect()
    }
}

/// The runtime's [`Recorder`] for a reactor run: scripts' records and events
/// go into the [`DataSink`]; every successfully completed handler run marks
/// the checkpoint dirty and writes a sample of the `record`-flagged
/// variables (docs/design.md, "Records").
pub struct RunRecorder {
    pub sink: Arc<DataSink>,
}

impl Recorder for RunRecorder {
    fn sample(&self, source: &str, values: BTreeMap<String, Value>) {
        self.sink.sample(source, values);
    }

    fn event(&self, source: &str, event: &str, data: serde_json::Value) {
        use chibio_api::data::events;
        if event == events::SCRIPT_ERROR {
            let script = data
                .get("script")
                .and_then(|v| v.as_str())
                .unwrap_or(source);
            let err = data.get("error").and_then(|v| v.as_str()).unwrap_or("");
            self.sink.alert(format!("script {script} error: {err}"));
        }
        self.sink.event(source, event, data);
        self.sink.mark_dirty();
    }

    fn run_finished(&self, script: &str, run: &HandlerRun) {
        if run.ok {
            self.sink.sample_recorded_vars(script);
        }
        self.sink.mark_dirty();
    }
}
