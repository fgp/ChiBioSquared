//! The data side of a reactor run: experiment time, segments, the record
//! stream (seq, timestamps, slot), and the send queue to the datalogger
//! (docs/proposal-rpc-redesign.md, section 6; proposal-data-collector 3.2,
//! 3.3).
//!
//! Records get their `seq` when they are produced (`fast.next_seq`, which
//! continues the datalogger's sequence for the device) and go into the send
//! queue. One long-lived thread, `ds-send`, drains it: records (and the
//! newest periodic checkpoint) go to the datalogger as one-way `append`
//! batches, without acknowledgement. The thread keeps one
//! [`DataloggerLink`] for its whole life: its connection is the reactor's
//! link, and the datalogger marks the device's state stale when it drops.
//!
//! * **Busy**: the datalogger is slow (the connection's send buffer is full)
//!   or unreachable. The batch is kept and retried for [`BUSY_RETRY`], then
//!   dropped; the datalogger marks the gap (`records_lost`) when the next
//!   records arrive. The reactor never waits for the datalogger here.
//! * **Forced points** (the join with its run configuration, the `open` of
//!   a resume, the leave and the clean shutdown) run on the same thread,
//!   after the queue is drained: on one connection the datalogger takes the
//!   messages in order, so a forced `commit` can never overtake an earlier
//!   `append`.
//! * **The join is atomic**: until the join's commit succeeded, the records
//!   of a new run are held back and go inline with the commit, so a failed
//!   join leaves nothing behind (the datalogger's `commit` guarantees that
//!   for a commit with a run configuration).
//!
//! [`DataSink`] has one lock, `fast`, for the time context and the queue;
//! held only for in-memory work, so script threads (through the
//! [`Recorder`](crate::runtime::Recorder)), store hooks and API threads
//! never wait for the datalogger.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chibio_api::control::{CheckpointInfo, ControlError, ControlResult, HandlerRun};
use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::TimeSource;
use chibio_api::vars::Value;
use chibio_clock::{Clock, EpochMs, MonoTime};
use chibio_cq::services::datalogger::SendFailure;
use chibio_store_read::{AppendBatch, CommitReport, ForcedCommit, Loaded};

use super::datalink::DataloggerLink;
use crate::runtime::Recorder;
use crate::storage::db::{CheckpointData, RunConfig as DbRunConfig};
use crate::store::Store;

/// Alerts kept for the UI banner.
pub const MAX_ALERTS: usize = 20;
/// Records per `append` (halved while the datalogger refuses a batch as too
/// large): small enough that a batch of samples stays far below the
/// command queue's largest message.
pub const BATCH_RECORDS: usize = 64;
/// How long a batch the datalogger cannot take (busy, unreachable) is kept
/// and retried before it is dropped.
pub const BUSY_RETRY: Duration = Duration::from_secs(5);
/// Pause between retries of a kept batch.
const RETRY_TICK: Duration = Duration::from_millis(50);
/// How long a forced point waits for the `ds-send` thread: the queue's
/// drain (at most [`BUSY_RETRY`]) plus the datalogger call's deadline (the
/// reactor sets 15 s for `open` and `commit`). Below the reactor's
/// shutdown bound (25 s).
pub const FORCED_WAIT: Duration = Duration::from_secs(22);
/// The alert raised while records are not delivered; it goes with the next
/// delivery.
const UNDELIVERED_ALERT: &str = "data not delivered to the datalogger";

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
    /// The experiment the records go to (`None`: not attached, records are
    /// dropped).
    folder: Option<String>,
    /// A new run's records wait for the join's commit (see the module docs).
    hold: bool,
    /// Samples are recorded only while the run is active.
    samples: bool,
    slot: Option<Slot>,
    next_seq: u64,
    /// Not handed to the datalogger yet, oldest first.
    pending: VecDeque<Record>,
    /// The newest periodic checkpoint, sent with the batch that holds its
    /// `last_flushed_seq`.
    checkpoint: Option<CheckpointData>,
}

/// A forced point for the `ds-send` thread.
enum Op {
    Open(String),
    Commit(Box<CommitOp>),
    Drain { barrier: bool },
}

struct CommitOp {
    run_config: Option<DbRunConfig>,
    checkpoint: Option<CheckpointData>,
    /// The last record produced before the checkpoint.
    upto: u64,
}

enum Done {
    Loaded(Box<Loaded>),
    Committed(CommitReport),
    Drained,
}

enum Cmd {
    Wake,
    Forced(Op, mpsc::Sender<ControlResult<Done>>),
    Stop,
}

/// The `ds-send` thread's own state: the batch it is retrying.
struct Outbox {
    kept: Option<(AppendBatch, Option<Instant>)>,
    limit: usize,
    /// The checkpoint was too large to go with records: send it alone.
    checkpoint_alone: bool,
}

/// See the module docs.
pub struct DataSink {
    device: DeviceId,
    clock: Arc<dyn Clock>,
    store: Arc<Store>,
    link: Arc<dyn DataloggerLink>,
    fast: Mutex<Fast>,
    tx: Mutex<Option<mpsc::Sender<Cmd>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// A `Wake` is queued (one is enough).
    woken: AtomicBool,
    /// Highest `seq` handed to the datalogger.
    sent: AtomicU64,
    last_checkpoint: Mutex<Option<CheckpointInfo>>,
    dirty: AtomicBool,
    alerts: Mutex<VecDeque<String>>,
    last_ckpt: Mutex<MonoTime>,
    checkpoint_interval: Duration,
}

impl DataSink {
    /// The sink and its `ds-send` thread (stopped by [`stop`](Self::stop)).
    /// `checkpoint_interval`: the pacing of periodic checkpoints.
    pub fn new(
        device: DeviceId,
        clock: Arc<dyn Clock>,
        store: Arc<Store>,
        link: Arc<dyn DataloggerLink>,
        checkpoint_interval: Duration,
    ) -> ControlResult<Arc<DataSink>> {
        let (tx, rx) = mpsc::channel();
        let sink = Arc::new(DataSink {
            device,
            last_ckpt: Mutex::new(clock.now()),
            checkpoint_interval,
            clock,
            store,
            link,
            fast: Mutex::new(Fast::default()),
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(None),
            woken: AtomicBool::new(false),
            sent: AtomicU64::new(0),
            last_checkpoint: Mutex::new(None),
            dirty: AtomicBool::new(false),
            alerts: Mutex::new(VecDeque::new()),
        });
        let s = sink.clone();
        let h = std::thread::Builder::new()
            .name("ds-send".into())
            .spawn(move || s.run(rx))
            .map_err(|e| ControlError::Internal { message: format!("spawning the ds-send thread: {e}") })?;
        *lock(&sink.thread) = Some(h);
        Ok(sink)
    }

    /// Stops the `ds-send` thread without draining the queue (the clean
    /// shutdown drains it with its forced commit first; a crash loses what
    /// was not sent yet). Idempotent.
    pub fn stop(&self) {
        if let Some(tx) = lock(&self.tx).take() {
            let _ = tx.send(Cmd::Stop);
        }
        let h = lock(&self.thread).take();
        if let Some(h) = h
            && h.thread().id() != std::thread::current().id()
        {
            let _ = h.join();
        }
    }

    // ---- attach / detach -------------------------------------------------------

    /// Attaches the run of `folder`: records continue after `last_seq` (the
    /// datalogger's `open`). `hold`: a new run, whose records wait for the
    /// join's commit.
    pub fn attach(&self, folder: &str, last_seq: u64, hold: bool) {
        let mut f = lock(&self.fast);
        let slot = f.slot;
        *f = Fast { folder: Some(folder.to_string()), hold, next_seq: last_seq + 1, slot, ..Fast::default() };
        self.sent.store(last_seq, Ordering::SeqCst);
        *lock(&self.last_checkpoint) = None;
    }

    /// Detaches (after the final forced commit); records not sent are
    /// dropped.
    pub fn detach(&self) {
        let mut f = lock(&self.fast);
        let slot = f.slot;
        *f = Fast { slot, ..Fast::default() };
        self.dirty.store(false, Ordering::SeqCst);
        self.sent.store(0, Ordering::SeqCst);
        *lock(&self.last_checkpoint) = None;
    }

    /// Discards the records not sent yet and the live stream (a failed
    /// first start: its records were held back, nothing was sent).
    pub fn discard_pending(&self) {
        let mut f = lock(&self.fast);
        if let Some(s) = f.pending.front().map(|r| r.seq) {
            f.next_seq = s;
        }
        f.pending.clear();
        f.checkpoint = None;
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

    fn push_locked(&self, f: &mut Fast, body: RecordBody, source: &str, segment_override: Option<u32>) -> Option<u64> {
        f.folder.as_ref()?;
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
        let seq = rec.seq;
        f.pending.push_back(rec);
        Some(seq)
    }

    /// An event record (dropped while no stream is live).
    pub fn event(&self, source: &str, event: &str, data: serde_json::Value) -> Option<u64> {
        let seq = {
            let mut f = lock(&self.fast);
            self.push_locked(&mut f, RecordBody::Event { event: event.to_string(), data }, source, None)
        };
        self.wake();
        seq
    }

    /// A sample record; non-finite floats are dropped. Only while samples are
    /// on (the run is active).
    pub fn sample(&self, source: &str, mut values: BTreeMap<String, Value>) -> Option<u64> {
        values.retain(|_, v| !matches!(v, Value::Float(f) if !f.is_finite()));
        if values.is_empty() {
            return None;
        }
        let seq = {
            let mut f = lock(&self.fast);
            if !f.samples {
                return None;
            }
            self.push_locked(&mut f, RecordBody::Sample { values }, source, None)
        };
        self.wake();
        seq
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
        let seq = {
            let mut f = lock(&self.fast);
            self.push_locked(&mut f, RecordBody::ClockUnresolved {}, "runtime", Some(segment))
        };
        self.wake();
        seq
    }

    /// The clock became trusted: shifts experiment time by the gap, writes one
    /// `clock_confirmed` per tentative segment. The
    /// caller shifts the script runtime by the same gap.
    pub fn confirm(&self, source: TimeSource) -> Option<Confirmation> {
        let c = {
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
                    RecordBody::ClockConfirmed { gap_s, true_resume_wall },
                    source.as_str(),
                    Some(*seg),
                );
            }
            Confirmation { gap_s, segments: a.segments, true_resume_wall }
        };
        self.wake();
        Some(c)
    }

    /// Test hook: appends a hand-made record that the datalogger will
    /// refuse (a non-finite `t_exp`), with the next `seq`.
    #[cfg(test)]
    pub(crate) fn push_unwritable(&self) {
        {
            let mut f = lock(&self.fast);
            let rec = Record {
                seq: f.next_seq,
                body: RecordBody::Event { event: "unwritable".into(), data: serde_json::json!({}) },
                source: "test".into(),
                slot: f.slot,
                t_wall: self.clock.wall(),
                t_exp: f64::NAN,
                t_tentative: false,
                segment: 0,
            };
            f.next_seq += 1;
            f.pending.push_back(rec);
        }
        self.wake();
    }

    pub fn last_flushed_seq(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    /// Highest `seq` that exists (sent or not).
    pub fn last_seq(&self) -> u64 {
        lock(&self.fast).next_seq.saturating_sub(1)
    }

    /// The last checkpoint handed to the datalogger (`seq`: its
    /// `last_flushed_seq`).
    pub fn last_checkpoint(&self) -> Option<CheckpointInfo> {
        lock(&self.last_checkpoint).clone()
    }

    // ---- checkpoints and forced points -------------------------------------------

    /// Queues a periodic checkpoint: it goes with the batch that holds the
    /// last record produced before it (its `last_flushed_seq`). A newer one
    /// replaces one not sent yet.
    pub fn queue_checkpoint(&self, mut cp: CheckpointData) {
        {
            let mut f = lock(&self.fast);
            if f.folder.is_none() {
                return;
            }
            cp.run.last_flushed_seq = f.next_seq.saturating_sub(1);
            f.checkpoint = Some(cp);
        }
        *lock(&self.last_ckpt) = self.clock.now();
        self.wake();
    }

    /// When the next periodic checkpoint is due (`checkpoint_interval` after
    /// the last one).
    pub fn checkpoint_due_at(&self) -> MonoTime {
        lock(&self.last_ckpt).saturating_add(self.checkpoint_interval)
    }

    /// `open` at a join or resume, after everything queued was sent.
    pub fn open(&self, folder: &str) -> ControlResult<Loaded> {
        match self.request(Op::Open(folder.to_string()))? {
            Done::Loaded(l) => Ok(*l),
            _ => unreachable!("open answers Loaded"),
        }
    }

    /// A forced commit (join, resume, leave, shutdown): the queue is sent
    /// first, then the commit; answered once it is in the database. The
    /// checkpoint's `last_flushed_seq` is the last record produced before
    /// this call. Without an attached run: nothing to commit.
    pub fn forced_commit(
        &self,
        run_config: Option<DbRunConfig>,
        checkpoint: Option<CheckpointData>,
    ) -> ControlResult<CommitReport> {
        let upto = self.last_seq();
        let has_checkpoint = checkpoint.is_some();
        let r = match self.request(Op::Commit(Box::new(CommitOp { run_config, checkpoint, upto })))? {
            Done::Committed(r) => r,
            _ => unreachable!("commit answers Committed"),
        };
        if has_checkpoint {
            *lock(&self.last_ckpt) = self.clock.now();
        }
        Ok(r)
    }

    /// Sends everything queued (bounded by [`BUSY_RETRY`]).
    pub fn drain(&self) -> ControlResult<()> {
        self.request(Op::Drain { barrier: false }).map(|_| ())
    }

    /// [`drain`](Self::drain), then a call on the same connection: once it
    /// returns, the datalogger has taken in everything sent before (tests).
    pub fn sync(&self) -> ControlResult<()> {
        self.request(Op::Drain { barrier: true }).map(|_| ())
    }

    fn request(&self, op: Op) -> ControlResult<Done> {
        let stopped = || ControlError::Unavailable { message: "the data sender has stopped".into() };
        let tx = lock(&self.tx).clone().ok_or_else(stopped)?;
        let (rtx, rrx) = mpsc::channel();
        tx.send(Cmd::Forced(op, rtx)).map_err(|_| stopped())?;
        match rrx.recv_timeout(FORCED_WAIT) {
            Ok(r) => r,
            Err(RecvTimeoutError::Timeout) => Err(ControlError::Timeout {
                message: format!("the datalogger did not answer within {FORCED_WAIT:?}"),
            }),
            Err(RecvTimeoutError::Disconnected) => Err(stopped()),
        }
    }

    fn wake(&self) {
        if !self.woken.swap(true, Ordering::SeqCst)
            && let Some(tx) = lock(&self.tx).as_ref()
        {
            let _ = tx.send(Cmd::Wake);
        }
    }

    // ---- the ds-send thread ------------------------------------------------------

    fn run(&self, rx: mpsc::Receiver<Cmd>) {
        let mut out = Outbox { kept: None, limit: BATCH_RECORDS, checkpoint_alone: false };
        loop {
            let wait = if out.kept.is_some() { RETRY_TICK } else { Duration::from_secs(3600) };
            match rx.recv_timeout(wait) {
                Ok(Cmd::Wake) | Err(RecvTimeoutError::Timeout) => {
                    self.woken.store(false, Ordering::SeqCst);
                    self.pump(&mut out, false);
                }
                Ok(Cmd::Forced(op, reply)) => {
                    self.woken.store(false, Ordering::SeqCst);
                    let r = self.forced(&mut out, op);
                    let _ = reply.send(r);
                    // Records held for the join may go now.
                    self.pump(&mut out, false);
                }
                Ok(Cmd::Stop) | Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// The next batch: up to `limit` records, and the queued checkpoint if
    /// every record up to its `last_flushed_seq` goes with this batch or
    /// went before.
    fn next_batch(&self, out: &Outbox) -> Option<AppendBatch> {
        let mut f = lock(&self.fast);
        if f.hold {
            return None;
        }
        let folder = f.folder.clone()?;
        let due = |f: &Fast, after: usize| {
            f.checkpoint
                .as_ref()
                .is_some_and(|c| f.pending.get(after).is_none_or(|r| r.seq > c.run.last_flushed_seq))
        };
        let (records, checkpoint) = if out.checkpoint_alone && due(&f, 0) {
            (Vec::new(), f.checkpoint.take())
        } else {
            let n = f.pending.len().min(out.limit);
            let with = !out.checkpoint_alone && due(&f, n);
            let records: Vec<Record> = f.pending.drain(..n).collect();
            (records, if with { f.checkpoint.take() } else { None })
        };
        if records.is_empty() && checkpoint.is_none() {
            return None;
        }
        Some(AppendBatch { device: self.device.clone(), folder, records, checkpoint })
    }

    /// Puts a batch back in front of the queue (older than anything newer).
    fn requeue(&self, b: AppendBatch) {
        let mut f = lock(&self.fast);
        if f.folder.as_deref() != Some(b.folder.as_str()) {
            return;
        }
        for r in b.records.into_iter().rev() {
            f.pending.push_front(r);
        }
        if f.checkpoint.is_none() {
            f.checkpoint = b.checkpoint;
        }
    }

    /// Sends what is queued. `block`: wait for a kept batch (at most
    /// [`BUSY_RETRY`]) instead of coming back on the next tick.
    fn pump(&self, out: &mut Outbox, block: bool) {
        loop {
            if out.kept.is_none() {
                match self.next_batch(out) {
                    Some(b) => out.kept = Some((b, None)),
                    None => return,
                }
            }
            let (batch, since) = out.kept.as_mut().expect("set above");
            match self.link.append(batch) {
                Ok(()) => {
                    let (b, _) = out.kept.take().expect("set above");
                    self.delivered(&b);
                    out.limit = BATCH_RECORDS;
                    if b.checkpoint.is_some() {
                        out.checkpoint_alone = false;
                    }
                }
                Err(SendFailure::TooLarge) => {
                    let (b, _) = out.kept.take().expect("set above");
                    if b.records.len() > 1 {
                        out.limit = (b.records.len() / 2).max(1);
                        self.requeue(b);
                    } else if b.checkpoint.is_some() && !b.records.is_empty() {
                        out.checkpoint_alone = true;
                        self.requeue(b);
                    } else {
                        let what = if b.records.is_empty() { "a checkpoint" } else { "a record" };
                        tracing::error!("{what} is larger than the largest message to the datalogger: dropped");
                        self.alert(format!("{UNDELIVERED_ALERT}: {what} too large"));
                        out.checkpoint_alone = false;
                    }
                }
                Err(e) => {
                    let first = *since.get_or_insert_with(Instant::now);
                    if first.elapsed() >= BUSY_RETRY {
                        let (b, _) = out.kept.take().expect("set above");
                        self.give_up(b, &e);
                    } else if block {
                        std::thread::sleep(RETRY_TICK);
                    } else {
                        return;
                    }
                }
            }
        }
    }

    fn delivered(&self, b: &AppendBatch) {
        if let Some(r) = b.records.last() {
            self.sent.fetch_max(r.seq, Ordering::SeqCst);
        }
        if let Some(c) = &b.checkpoint {
            *lock(&self.last_checkpoint) = Some(CheckpointInfo { seq: c.run.last_flushed_seq, at: self.clock.wall() });
        }
        self.clear_alerts(UNDELIVERED_ALERT);
    }

    /// Drops a batch the datalogger could not take in time. The datalogger
    /// marks the gap when the next records arrive; a dropped checkpoint is
    /// replaced by the next one.
    fn give_up(&self, b: AppendBatch, e: &SendFailure) {
        let range = match (b.records.first(), b.records.last()) {
            (Some(a), Some(z)) => format!("records {}..={}", a.seq, z.seq),
            _ => "no records".into(),
        };
        tracing::warn!("datalogger: {e}; dropping {range} after {BUSY_RETRY:?}");
        // One alert while the datalogger stays unreachable, not one per batch.
        self.clear_alerts(UNDELIVERED_ALERT);
        self.alert(format!("{UNDELIVERED_ALERT}: {e}"));
        if b.checkpoint.is_some() {
            self.mark_dirty();
        }
    }

    fn forced(&self, out: &mut Outbox, op: Op) -> ControlResult<Done> {
        self.pump(out, true);
        match op {
            Op::Open(folder) => self.link.open(&self.device, &folder).map(|l| Done::Loaded(Box::new(l))),
            Op::Drain { barrier } => {
                if barrier {
                    self.link.barrier()?;
                }
                Ok(Done::Drained)
            }
            Op::Commit(op) => {
                let CommitOp { run_config, checkpoint, upto } = *op;
                let (folder, records, held) = {
                    let mut f = lock(&self.fast);
                    let Some(folder) = f.folder.clone() else {
                        return Ok(Done::Committed(CommitReport { last_seq: 0, checkpoint_seq: None }));
                    };
                    let held = f.hold;
                    let records: Vec<Record> = if held { f.pending.drain(..).collect() } else { Vec::new() };
                    if checkpoint.is_some() {
                        // Superseded by the forced one.
                        f.checkpoint = None;
                    }
                    (folder, records, held)
                };
                let checkpoint = checkpoint.map(|mut c| {
                    c.run.last_flushed_seq = upto;
                    c
                });
                let joins = run_config.is_some();
                let fc = ForcedCommit {
                    device: self.device.clone(),
                    folder: folder.clone(),
                    records: records.clone(),
                    checkpoint,
                    run_config,
                    now: self.clock.wall(),
                };
                match self.link.commit(fc) {
                    Ok(rep) => {
                        self.sent.fetch_max(rep.last_seq, Ordering::SeqCst);
                        if let Some(seq) = rep.checkpoint_seq {
                            *lock(&self.last_checkpoint) = Some(CheckpointInfo { seq, at: self.clock.wall() });
                        }
                        if held && joins {
                            lock(&self.fast).hold = false;
                        }
                        Ok(Done::Committed(rep))
                    }
                    Err(e) => {
                        if held {
                            self.requeue(AppendBatch { device: self.device.clone(), folder, records, checkpoint: None });
                        }
                        Err(e)
                    }
                }
            }
        }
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
            let script = data.get("script").and_then(|v| v.as_str()).unwrap_or(source);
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
