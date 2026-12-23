//! The datalogger (docs/design.md 7.7, docs/datasink.md 5), without its
//! transport.
//!
//! The senders (each key owner of a reactor, the supervisor's publisher)
//! send `value`, `event`, `clear` and `checkpoint` one way, each owner on
//! its own connection. The datalogger keeps per device a state (per key the
//! last value received, applied at its connection's checkpoint) and per
//! connection the updates since its checkpoint, numbers what it reads,
//! derives a history row at each checkpoint, and commits what is tagged
//! with the open experiment's id (keys, events, history rows; every value
//! and event carries the experiment its writer tagged it with) (the
//! **committer**): at the interval, at the end of a connection and at
//! `flush` (with `sync` forced to flash). A failed commit is never tried again: its events
//! and history rows are dropped and reported by a `records_lost` event, the
//! keys go with the next commit. The datalogger never stops reading its
//! senders: beyond a byte bound it drops events and history rows and
//! counts them (the [`board`](Board)). Everything is relayed to the **subscribers**
//! ([`Datalogger::listen`]). The memory is the [`board`](Board).
//!
//! # Time
//! Everything is stamped with experiment time only: the senders' source
//! stamps (boot time, `CLOCK_BOOTTIME`, docs/datasink.md 5.5) plus the
//! offset of the open experiment's row of this boot in its `time_base`
//! table. The datalogger is the table's only writer: when it opens the
//! experiment (at its own start, or `open_experiment`) in a boot without a
//! row, it writes one first (the first row, at the creation's real time,
//! when the table is empty). It *anchors* that row: while the clock is trusted (`system/time`) it sets
//! the row's real time, back-projected to the row's instant, when the clock
//! turns trusted and whenever the real-time clock is set
//! ([`clockwatch`], [`Datalogger::clock_was_set`]); the last anchor wins.
//! Rows of earlier boots are never touched.
//!
//! | Module | Content |
//! |---|---|
//! | [`db`] | the write side of the experiment database: [`db::ExperimentDb`], [`db::ManagerDb`], the schema |
//! | [`items`] | stream items as subscribers get them: [`Item`], [`Subscriber`] |
//! | [`serve`] | the datalogger on the command queue: [`serve::DataloggerService`], start-up helpers |
//!
//! # Locks
//! Two mutexes, always taken in this order: `writer` (the open
//! [`db::ExperimentDb`]; held for a whole commit, by the committer and the
//! `store` lane) and `board`. The board's lock is held only for memory
//! work: the committer copies what it commits out of the board, writes
//! without it, and takes it again to record the result. So the senders'
//! input and the subscriptions never wait for the flash.

mod board;
pub mod clockwatch;
pub mod db;
pub mod items;
pub mod serve;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use chibio_api::stream::{
    CheckpointArgs, ClearPattern, DataloggerLiveness, EventBatch, ListenRequest, OpenedExperiment, RecordsLostData, StreamItem,
    ValueBatch,
};
use chibio_clock::{Clock, Signal};

pub use board::{Board, BootRow, ConnId, DevKey, Input, Stamp, system_device};
use db::{DbError, ExperimentDb, TickReport};
pub use items::{Delivery, Item, Subscriber};

/// Default data root (also taken from `CHIBIO_DATA_DIR`), the same as the
/// supervisor's and the manager's. The supervisor always passes its own
/// with `--data-root`.
pub const DEFAULT_DATA_ROOT: &str = "/var/lib/chibiosq";

/// Default commit interval (design.md 7.3).
pub const DEFAULT_COMMIT_INTERVAL: Duration = Duration::from_secs(60);
/// How long the datalogger waits at its stop for every reactor's
/// connection to end (design.md 7.7).
pub const STOP_WAIT: Duration = Duration::from_secs(30);
/// The shutdown writer's interval.
pub const SHUTDOWN_WRITE_INTERVAL: Duration = Duration::from_millis(50);
/// Interval of the `PASSIVE` WAL checkpoint after a periodic commit.
pub const DEFAULT_WAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How often the datalogger tries again to open the current experiment
/// (the supervisor's pointer names it) while it cannot
/// ([`Datalogger::open_current`]).
pub const OPEN_RETRY: Duration = Duration::from_secs(5);
/// The longest a subscription's start may take (it runs on the
/// datalogger's `cq-dispatch-ext`); a subscriber that takes longer is
/// dropped and listens again.
pub const START_LIMIT: Duration = Duration::from_secs(10);
/// The name of the event the datalogger writes per device after an
/// unclean stop, after a failed commit and when it dropped records beyond
/// its byte bound.
pub const RECORDS_LOST: &str = "records_lost";

/// Settings of a datalogger.
#[derive(Clone, Debug)]
pub struct DataloggerConfig {
    /// The data root: experiment databases are
    /// `<data_root>/experiments/<folder>/experiment.sqlite`.
    pub data_root: PathBuf,
    /// One commit of all devices per interval.
    pub commit_interval: Duration,
    /// `wal_checkpoint(PASSIVE)` after the first periodic commit past each
    /// interval.
    pub wal_checkpoint_interval: Duration,
    /// The boot whose `time_base` row the datalogger uses (`None`: the
    /// clock's, [`Clock::boot_id`]; tests set their own).
    pub boot_id: Option<String>,
}

impl DataloggerConfig {
    /// The defaults for `data_root`.
    pub fn new(data_root: impl Into<PathBuf>) -> DataloggerConfig {
        DataloggerConfig {
            data_root: data_root.into(),
            commit_interval: DEFAULT_COMMIT_INTERVAL,
            wal_checkpoint_interval: DEFAULT_WAL_CHECKPOINT_INTERVAL,
            boot_id: None,
        }
    }

    /// How long committed rows stay on the board: two commit intervals.
    pub fn window(&self) -> Duration {
        2 * self.commit_interval
    }

    /// The database of `folder`.
    pub fn db_path(&self, folder: &str) -> PathBuf {
        db::db_path(&self.data_root.join("experiments").join(folder))
    }
}

/// Errors of the datalogger's requests.
#[derive(Debug, thiserror::Error)]
pub enum DataloggerError {
    /// Another experiment is open.
    #[error("experiment {open:?} is open; close it first")]
    OtherOpen { open: String },
    /// The experiment has its end: it is never opened again.
    #[error("experiment {0:?} has ended")]
    Ended(String),
    #[error("{0:?} is not an experiment folder name")]
    BadFolder(String),
    /// A commit failed (`flush`).
    #[error("commit failed: {0}")]
    Commit(String),
    #[error("{0}")]
    Db(#[from] DbError),
}

pub type Result<T> = std::result::Result<T, DataloggerError>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The open experiment's writer.
struct Writer {
    folder: String,
    db: ExperimentDb,
}

/// See the module docs.
pub struct Datalogger {
    clock: Arc<dyn Clock>,
    config: DataloggerConfig,
    incarnation: u64,
    writer: Mutex<Option<Writer>>,
    board: Mutex<Board>,
    /// Raised when a commit is wanted (and at the stop).
    wake: Signal,
    stopping: AtomicBool,
    /// The byte bound is reached (for the log).
    full: AtomicBool,
    committer: Mutex<Option<JoinHandle<()>>>,
}

impl Datalogger {
    /// A datalogger with no experiment open and a new random incarnation.
    pub fn new(clock: Arc<dyn Clock>, config: DataloggerConfig) -> Arc<Datalogger> {
        let incarnation = chibio_cq::process_instance() ^ random_u64();
        Arc::new(Datalogger {
            board: Mutex::new(Board::new(incarnation, config.window())),
            clock,
            config,
            incarnation,
            writer: Mutex::new(None),
            wake: Signal::new(),
            stopping: AtomicBool::new(false),
            full: AtomicBool::new(false),
            committer: Mutex::new(None),
        })
    }

    /// Random per process start: a subscriber that sees another one reloads.
    pub fn incarnation(&self) -> u64 {
        self.incarnation
    }

    pub fn config(&self) -> &DataloggerConfig {
        &self.config
    }

    /// When an item is read: now.
    pub fn stamp(&self) -> Stamp {
        Stamp { boot_ns: self.clock.boot_ns(), wall: self.clock.wall() }
    }

    /// The boot whose `time_base` row is used.
    fn boot_id(&self) -> String {
        self.config.boot_id.clone().unwrap_or_else(|| self.clock.boot_id())
    }

    /// The real-time clock was set (from [`clockwatch`], or a test): while
    /// it is trusted, the current boot's row is anchored again.
    pub fn clock_was_set(&self) {
        let s = self.stamp();
        self.with_board(|b| {
            b.clock_was_set();
            b.anchor_now(s);
        });
    }

    /// Starts the thread that notices settings of the real-time clock
    /// ([`clockwatch::ClockSetWatch`]); production only (a virtual clock's
    /// tests call [`clock_was_set`](Self::clock_was_set)).
    pub fn spawn_clock_watch(self: &Arc<Self>) -> std::io::Result<()> {
        let w = clockwatch::ClockSetWatch::new()?;
        let me = Arc::downgrade(self);
        std::thread::Builder::new().name("ds-clock-watch".into()).spawn(move || {
            loop {
                if let Err(e) = w.wait() {
                    tracing::error!("watching the real-time clock: {e}; clock settings are no longer noticed");
                    return;
                }
                let Some(me) = me.upgrade() else { return };
                tracing::info!(wall = %me.clock.wall(), "the real-time clock was set");
                me.clock_was_set();
            }
        })?;
        Ok(())
    }

    /// Runs `f` on the board, then logs a change of the byte bound and wakes
    /// the committer if a commit is wanted.
    fn with_board<T>(&self, f: impl FnOnce(&mut Board) -> T) -> T {
        let mut b = lock(&self.board);
        let r = f(&mut b);
        self.after(&mut b);
        r
    }

    fn after(&self, b: &mut Board) {
        let f = b.full();
        if self.full.swap(f, Ordering::Relaxed) != f {
            if f {
                tracing::warn!(bytes = b.bytes(), queue = %b.queue_summary(), "the queue is full: new events and history rows are dropped (and counted) until a commit makes room");
            } else {
                tracing::info!("the queue has room again");
            }
            b.publish_own();
        }
        if b.commit_wanted() {
            self.wake.raise();
        }
    }

    // ---- the senders -------------------------------------------------------------

    /// A connection's hello: the old connections of the same name, to read
    /// to their end and close first (design.md 7.7).
    pub fn hello(&self, conn: ConnId, client: &str) -> Vec<ConnId> {
        self.with_board(|b| {
            let r = b.hello(conn, client);
            b.publish_own();
            r
        })
    }

    /// `value`.
    pub fn value(&self, conn: ConnId, batch: ValueBatch) {
        let s = self.stamp();
        self.with_board(|b| {
            b.input(conn, Input::Values(batch.entries), s);
            b.anchor_now(s);
        });
    }

    /// `event`.
    pub fn event(&self, conn: ConnId, batch: EventBatch) {
        let s = self.stamp();
        self.with_board(|b| b.input(conn, Input::Events(batch.records), s));
    }

    /// `checkpoint`.
    pub fn checkpoint(&self, conn: ConnId, args: CheckpointArgs) {
        let s = self.stamp();
        self.with_board(|b| {
            b.input(conn, Input::Checkpoint(args), s);
            if args.dropped > 0 {
                b.publish_own();
            }
        });
    }

    /// `clear`.
    pub fn clear(&self, conn: ConnId, pattern: ClearPattern, stamp: u64) {
        let s = self.stamp();
        self.with_board(|b| b.input(conn, Input::Clear(pattern, stamp), s));
    }

    /// A connection ended (a sender's: what it checkpointed is committed
    /// soon).
    pub fn closed(&self, conn: ConnId) {
        let s = self.stamp();
        self.with_board(|b| {
            b.input(conn, Input::End, s);
            b.publish_own();
        });
    }

    /// Whether `conn` is a sender's connection.
    pub fn is_sender(&self, conn: ConnId) -> bool {
        lock(&self.board).is_sender(conn)
    }

    /// Every sender's connection (for `flush`'s reads).
    pub fn sender_conns(&self) -> Vec<ConnId> {
        lock(&self.board).sender_conns()
    }

    /// The byte bound is reached: new events and history rows are dropped.
    pub fn full(&self) -> bool {
        self.full.load(Ordering::Relaxed)
    }

    /// `health`.
    pub fn health(&self) -> DataloggerLiveness {
        let b = lock(&self.board);
        DataloggerLiveness { incarnation: self.incarnation, healthy: b.commit_error.is_none() && !b.full() }
    }

    /// `flush`, once every connection was read to its current end: `done`
    /// is called when everything read before is committed (with `sync`
    /// forced to flash).
    pub fn flush(&self, sync: bool, done: Box<dyn FnOnce(Result<()>) + Send>) {
        self.with_board(|b| b.flush(sync, Box::new(move |r| done(r.map_err(DataloggerError::Commit)))));
    }

    // ---- subscriptions -------------------------------------------------------------

    /// `listen`: sends the start of the stream (`Reset`, `Start`, the
    /// `DeviceStart`s, the state snapshot, the backlog) to `sink` with its
    /// retries, outside the board's lock, then attaches it for the live
    /// items (those that came meanwhile first). `None` if the start failed
    /// or took longer than [`START_LIMIT`] (the subscriber is dropped).
    pub fn listen(&self, req: &ListenRequest, mut sink: Box<dyn Subscriber>) -> Option<u64> {
        let (id, items) = lock(&self.board).listen(req);
        let deadline = std::time::Instant::now() + START_LIMIT;
        for it in items {
            if sink.deliver_start(&Item::new(it), deadline) != Delivery::Sent {
                tracing::warn!("a subscriber's start failed or took longer than {START_LIMIT:?}: dropped");
                lock(&self.board).unlisten(id);
                return None;
            }
        }
        lock(&self.board).attach(id, sink);
        Some(id)
    }

    /// The start of a stream without subscribing (one-off reads).
    pub fn snapshot(&self, req: &ListenRequest) -> Vec<StreamItem> {
        lock(&self.board).opening(req)
    }

    /// Ends a subscription.
    pub fn unlisten(&self, id: u64) {
        lock(&self.board).unlisten(id);
    }

    /// Runs `f` on the board (tests, diagnostics).
    pub fn inspect<T>(&self, f: impl FnOnce(&Board) -> T) -> T {
        f(&lock(&self.board))
    }

    // ---- the `store` lane ---------------------------------------------------------

    /// This boot's row of the open experiment's `time_base`, written first
    /// if there is none (design.md 8.1), goes onto the board; with the
    /// experiment's id, the answer of `open_experiment`.
    fn load_time_base(&self, db: &ExperimentDb, folder: &str) -> Result<OpenedExperiment> {
        let boot_id = self.boot_id();
        let s = self.stamp();
        let (r, new) = db.boot_row(&boot_id, s.boot_ns as f64 / 1e9, s.wall)?;
        if new {
            tracing::info!(folder, segment = r.segment, exp = r.exp, "a new boot of the experiment: its time base row written");
        } else {
            tracing::info!(folder, segment = r.segment, offset = r.offset(), "experiment time of this boot");
        }
        let row = BootRow { segment: r.segment, offset: r.offset(), boot: r.boot, anchored: r.real.is_some() };
        self.with_board(|b| {
            b.set_time_base(Some(row));
            b.anchor_now(s);
        });
        Ok(OpenedExperiment { id: db.experiment_id()?, segment: r.segment, time_offset_s: r.offset() })
    }

    /// `open_experiment`: starts writing `folder` (idempotent; a repeated
    /// one reads the experiment's time base again). This boot's row of the
    /// time base is written first if there is none, before anything is
    /// stored. The counters continue above the database's highest `seq`;
    /// without a clean-stop mark each device with rows gets a
    /// `records_lost` event from its last commit on. Answers the
    /// experiment's id and this boot's row.
    pub fn open_experiment(&self, folder: &str) -> Result<OpenedExperiment> {
        check_folder(folder)?;
        let mut w = lock(&self.writer);
        match &*w {
            Some(open) if open.folder == folder => {
                return self.load_time_base(&open.db, folder);
            }
            Some(open) => return Err(DataloggerError::OtherOpen { open: open.folder.clone() }),
            None => {}
        }
        let db = ExperimentDb::open(&self.config.db_path(folder))?;
        if db.ended()?.is_some() {
            return Err(DataloggerError::Ended(folder.into()));
        }
        let id = db.experiment_id()?;
        let last = db.last_seqs()?;
        let exp_times = db.last_exp_times()?;
        // The time base first: nothing is stored without this boot's row.
        let opened = self.load_time_base(&db, folder)?;
        // The clean-stop mark only once the row is written: an open that
        // fails before (and is tried again) leaves it (review 3, B2).
        let clean = db.take_clean_stop()?;
        self.with_board(|b| {
            b.open_experiment(folder, id, &last.iter().map(|(d, (s, _))| (d.clone(), *s)).collect());
            match clean {
                Some(at) => tracing::info!("{folder}: the last stop was clean ({at:?}): nothing was lost"),
                None if !last.is_empty() => {
                    tracing::warn!("{folder}: no clean-stop mark: what the last run didn't commit is lost");
                    let sys = system_device();
                    for (device, (_, at)) in &last {
                        let key = if *device == sys { None } else { Some(device.clone()) };
                        let data = RecordsLostData { count: None, from: *at, to: None, ..Default::default() };
                        b.own_event(&key, RECORDS_LOST, serde_json::to_value(data).unwrap_or_default(), exp_times.get(device).copied());
                    }
                }
                None => {}
            }
            b.publish_own();
        });
        tracing::info!(experiment = %id, "experiment {folder} open");
        *w = Some(Writer { folder: folder.to_string(), db });
        Ok(opened)
    }

    /// `close_experiment`: commits, runs a `TRUNCATE` WAL checkpoint and
    /// closes. A failing commit leaves it open (retry). Closing an
    /// experiment that is not open does nothing.
    pub fn close_experiment(&self, folder: &str) -> Result<()> {
        let mut wg = lock(&self.writer);
        if !wg.as_ref().is_some_and(|w| w.folder == folder) {
            return Ok(());
        }
        lock(&self.board).request_commit();
        self.round(&mut wg)?;
        if let Some(w) = wg.as_ref() {
            if let Err(e) = w.db.truncate_wal() {
                tracing::warn!("{folder}: WAL checkpoint at close: {e}");
            }
        }
        self.with_board(|b| {
            b.close_experiment();
            b.publish_own();
        });
        *wg = None;
        tracing::info!("experiment {folder} closed");
        Ok(())
    }

    /// Opens the experiment the supervisor's current-experiment pointer
    /// names, if it hasn't ended (writing this boot's time base row first
    /// if there is none): at the start, before the reactors reconnect, so
    /// what they send tagged with its id is stored without the manager
    /// (docs/design.md 7.3); then by the committer every [`OPEN_RETRY`]
    /// while nothing is open. While the pointer names an experiment that
    /// cannot be opened, `datalogger/alert/open` says why, and the events
    /// and history rows that would have been stored are counted: the open
    /// reports them as lost (`records_lost`). An experiment the pointer no
    /// longer names once it is open (a create that failed meanwhile) is
    /// closed again. Returns the folder opened.
    pub fn open_current(&self) -> Option<String> {
        let why = match serve::current_experiment(self) {
            serve::Current::None => None,
            serve::Current::Unreadable { folder, error } => Some(format!("experiment {folder} not open: {error}")),
            serve::Current::Folder(folder) => match self.open_experiment(&folder) {
                // (The open cleared the alert.) The pointer is read again:
                // a create whose own open failed meanwhile has cleared it
                // (and then closes the experiment, which this open may
                // have come after): the experiment is closed again, else
                // nothing would close it, and every later create would
                // find it open (review 3, B1).
                Ok(_) => {
                    let still = match serve::current_experiment(self) {
                        serve::Current::Folder(f) | serve::Current::Unreadable { folder: f, .. } => f == folder,
                        serve::Current::None => false,
                    };
                    if still {
                        return Some(folder);
                    }
                    tracing::warn!("{folder}: no longer the current experiment after its open: closed again");
                    if let Err(e) = self.close_experiment(&folder) {
                        tracing::error!("{folder}: closing it again: {e}");
                    }
                    return None;
                }
                // Opened meanwhile by the manager's call: not ours to judge.
                Err(DataloggerError::OtherOpen { .. }) => return None,
                Err(e) => Some(format!("experiment {folder} not open: {e}")),
            },
        };
        self.with_board(|b| {
            let before = b.set_not_open(why.clone());
            if before != why {
                match &why {
                    Some(w) => tracing::error!("{w}; again in {OPEN_RETRY:?}"),
                    None => tracing::info!("no current experiment to open any more"),
                }
            }
            b.publish_own();
        });
        None
    }

    // ---- the committer ------------------------------------------------------------

    /// One commit of everything (as the committer does).
    pub fn commit_now(&self) -> Result<()> {
        let mut wg = lock(&self.writer);
        lock(&self.board).request_commit();
        self.round(&mut wg)
    }

    /// One round: copies the plan out of the board (with a `records_lost`
    /// event for what was lost since the last one), writes it without the
    /// board's lock, records the result. A failed round is not tried again
    /// ([`Board::commit_failed`]).
    fn round(&self, wg: &mut Option<Writer>) -> Result<()> {
        let now = self.stamp();
        let plan = {
            let mut b = lock(&self.board);
            b.report_lost(now);
            b.plan()
        };
        let r = match wg.as_mut() {
            None => Ok(()),
            Some(w) => {
                let mut r = Ok(());
                if let Some((segment, real)) = plan.anchor {
                    r = w.db.anchor(segment, real).map(|()| {
                        tracing::info!(segment, real = %real, "the time base of this boot is anchored in real time");
                    });
                }
                r.and_then(|()| w.db.commit(&plan.writes, now.wall, plan.sync))
            }
        };
        let mut b = lock(&self.board);
        let r = match r {
            Ok(()) => {
                b.committed(&plan, now);
                b.publish_own();
                Ok(())
            }
            Err(e) => {
                tracing::error!("commit failed: {e}; its events and history rows are lost (a records_lost event marks them), the state goes with the next commit");
                b.commit_failed(&plan, e.to_string());
                b.publish_own();
                Err(e.into())
            }
        };
        self.after(&mut b);
        r
    }

    /// `wal_checkpoint(PASSIVE)` of the open experiment (`None`: none open).
    pub fn checkpoint_wal(&self) -> Result<Option<TickReport>> {
        let wg = lock(&self.writer);
        Ok(match wg.as_ref() {
            Some(w) => Some(w.db.checkpoint_wal()?),
            None => None,
        })
    }

    /// Starts the committer thread: a commit every `commit_interval` and
    /// whenever one is wanted (a failed one is not tried again); a
    /// `PASSIVE` WAL checkpoint after a periodic commit every
    /// `wal_checkpoint_interval`; while no experiment is open, every
    /// [`OPEN_RETRY`] the open of the current one
    /// ([`open_current`](Self::open_current)). Registers as a participant
    /// of a virtual clock.
    pub fn spawn_committer(self: &Arc<Self>) -> std::io::Result<()> {
        let me = Arc::clone(self);
        let h = std::thread::Builder::new().name("ds-committer".into()).spawn(move || me.committer_loop())?;
        *lock(&self.committer) = Some(h);
        Ok(())
    }

    fn committer_loop(&self) {
        let _p = self.clock.participant("ds-committer");
        let interval = self.config.commit_interval;
        let mut next = self.clock.now() + interval;
        let mut next_wal = self.clock.now() + self.config.wal_checkpoint_interval;
        let mut next_open = self.clock.now() + OPEN_RETRY;
        // The WAL alert is up (it is logged once, and again after a
        // recovery).
        let mut wal_over = false;
        loop {
            if !self.wake.is_raised() {
                self.clock.wait_until(Some(next.min(next_open)), Some(&self.wake));
            }
            self.wake.take();
            if self.stopping.load(Ordering::Acquire) {
                return;
            }
            let now = self.clock.now();
            if now >= next_open {
                next_open = now + OPEN_RETRY;
                let idle = lock(&self.writer).is_none();
                if idle {
                    self.open_current();
                }
            }
            let mut periodic = false;
            if now >= next {
                lock(&self.board).request_commit();
                next = now + interval;
                periodic = true;
            }
            if !lock(&self.board).commit_wanted() {
                continue;
            }
            let mut wg = lock(&self.writer);
            // A failed round is not tried again: the next trigger makes the
            // next commit.
            let committed = self.round(&mut wg).is_ok();
            if committed && periodic && now >= next_wal {
                if let Some(w) = wg.as_ref() {
                    match w.db.checkpoint_wal() {
                        Err(e) => tracing::warn!("WAL checkpoint: {e}"),
                        Ok(r) if r.busy => {}
                        Ok(r) => {
                            let live = r.wal_live_bytes();
                            if !wal_over && live > db::WAL_ALERT_BYTES {
                                tracing::error!(
                                    "the WAL is {} MB (limit {} MB) after the checkpoint: a reader holds it up \
                                     (a hung query or an external tool?)",
                                    live >> 20,
                                    db::WAL_ALERT_BYTES >> 20
                                );
                            } else if wal_over && live <= db::WAL_ALERT_BYTES {
                                tracing::info!("the WAL is back to normal");
                            }
                            wal_over = live > db::WAL_ALERT_BYTES;
                        }
                    }
                }
                next_wal = now + self.config.wal_checkpoint_interval;
            }
        }
    }

    /// Stops the committer thread without committing (tests: a crash).
    pub fn shutdown_committer(&self) {
        self.stop_committer();
    }

    fn stop_committer(&self) {
        self.stopping.store(true, Ordering::Release);
        self.wake.raise();
        if let Some(h) = lock(&self.committer).take() {
            let _ = h.join();
        }
    }

    // ---- the stop sequence (design.md 7.7) -------------------------------------------

    /// Step 1: stops the committer and commits everything held.
    pub fn begin_stop(&self) {
        self.stop_committer();
        if let Err(e) = self.commit_now() {
            tracing::error!("stop: the commit of everything held failed: {e}");
        }
    }

    /// Step 2: the shutdown writer. Until `done` is raised it writes what
    /// still arrives, each round in a transaction of its own, every
    /// [`SHUTDOWN_WRITE_INTERVAL`]; then once more.
    pub fn spawn_shutdown_writer(self: &Arc<Self>, done: Arc<Signal>) -> std::io::Result<JoinHandle<()>> {
        let me = Arc::clone(self);
        std::thread::Builder::new().name("ds-shutdown-writer".into()).spawn(move || {
            // Warned once per run of failures, not every interval.
            let mut failing = false;
            loop {
                let stop = me.clock.wait_until(Some(me.clock.now() + SHUTDOWN_WRITE_INTERVAL), Some(&*done))
                    == chibio_clock::WaitOutcome::Signalled;
                match me.commit_now() {
                    Err(e) if !failing => {
                        failing = true;
                        tracing::warn!("stop: writing what arrived failed: {e}");
                    }
                    Err(_) => {}
                    Ok(_) if failing => {
                        failing = false;
                        tracing::info!("stop: writing works again");
                    }
                    Ok(_) => {}
                }
                if stop {
                    return;
                }
            }
        })
    }

    /// Whether a reactor's connection is still open.
    pub fn reactors_connected(&self) -> bool {
        lock(&self.board).reactors_connected()
    }

    /// Steps 3 and 4: with `clean` (every reactor's connection reached its
    /// end and everything was written) the clean-stop mark; then a
    /// `PASSIVE` WAL checkpoint.
    pub fn finish_stop(&self, clean: bool) -> Result<()> {
        let mut wg = lock(&self.writer);
        let written = {
            lock(&self.board).request_commit();
            self.round(&mut wg).is_ok()
        };
        let Some(w) = wg.as_ref() else { return Ok(()) };
        if clean && written {
            w.db.mark_clean_stop(self.clock.wall())?;
            tracing::info!("{}: clean-stop mark written", w.folder);
        } else {
            tracing::warn!(
                "{}: no clean-stop mark ({})",
                w.folder,
                if written { "a reactor's stream did not end in time" } else { "not everything was written" }
            );
        }
        w.db.checkpoint_wal()?;
        Ok(())
    }

    /// Clean shutdown without waiting for anybody: stops the committer,
    /// commits and checkpoints the WAL.
    pub fn shutdown(&self) -> Result<()> {
        self.stop_committer();
        self.commit_now()?;
        self.checkpoint_wal()?;
        Ok(())
    }
}

/// An experiment folder is one plain path component.
fn check_folder(folder: &str) -> Result<()> {
    let p = Path::new(folder);
    let plain = !folder.is_empty()
        && p.components().count() == 1
        && matches!(p.components().next(), Some(std::path::Component::Normal(_)));
    if plain { Ok(()) } else { Err(DataloggerError::BadFolder(folder.into())) }
}

/// A random 64-bit id (from `/dev/urandom`; time if that fails).
fn random_u64() -> u64 {
    use std::io::Read;
    let mut b = [0u8; 8];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_ok() {
        return u64::from_le_bytes(b);
    }
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}
