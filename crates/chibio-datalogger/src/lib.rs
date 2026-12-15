//! The datalogger (docs/proposal-rpc-redesign.md, section 6;
//! docs/proposal-data-collector.md, section 3), without its transport.
//!
//! The reactors send their records ([`Datalogger::append`], one-way) and
//! their state ([`Datalogger::publish`], latest value wins); the supervisor
//! its health and reactor list ([`Datalogger::publish_system`]). The
//! datalogger keeps them on its **board** (memory), commits the records of
//! all devices of the open experiment in one transaction every
//! `commit_interval` (the **committer**), and hands out what the database
//! doesn't have yet to **subscribers** ([`Datalogger::listen`]). It runs no
//! queries.
//!
//! | Module | Content |
//! |---|---|
//! | [`db`] | the write side of the experiment database: [`db::ExperimentDb`], [`db::ReactorDb`], [`db::SupervisorDb`], the schema |
//! | [`items`] | stream items as subscribers get them: [`Item`], [`Subscriber`], the splitting below the message limit |
//! | [`serve`] | the datalogger on the command queue: [`serve::DataloggerService`], start-up helpers |
//!
//! # Locks
//! Two mutexes, always taken in this order: `writer` (the open
//! [`db::ExperimentDb`]; held for a whole commit, by the committer and the
//! `store` lane's `open`, `commit`, `open_experiment`, `close_experiment`)
//! and `board`. The board's lock is held only for memory work: the
//! committer copies what it commits out of the board, writes without it, and
//! takes it again to record the result. So `append`, `publish` and the
//! subscriptions (which take only the board) never wait for the flash.
//!
//! # `seq` and gaps
//! Per device the next expected `seq` is the highest received + 1 (after a
//! start of the datalogger: the database's highest + 1). A record above it
//! opens a gap, marked on receipt with a `records_lost` event (reason
//! `datalogger_restart` for a device's first gap in this process, else
//! `datalogger_unreachable`); a record at or below it is a duplicate and
//! dropped with a log line. A record the database cannot store becomes
//! `record_dropped` on receipt.

mod board;
pub mod db;
pub mod items;
pub mod serve;
#[cfg(test)]
mod tests;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use chibio_api::ids::DeviceId;
use chibio_clock::{Clock, EpochMs, Signal, WaitOutcome};
use chibio_store_read::{
    AppendBatch, CommitReport, DataloggerHealth, ForcedCommit, ListenRequest, Loaded, StatePublish, StreamItem,
    SystemPublish,
};

pub use board::SubscriberId;
use board::{Board, PlanItem};
use db::{Commit, DbError, ExperimentDb, TickReport};
pub use items::{Delivery, Item, MAX_ITEM_BYTES, MAX_MESSAGE, Subscriber};

/// Default data root: the supervisor's (`chibio_control::storage::
/// DEFAULT_DATA_DIR`, not linked here: the datalogger doesn't depend on the
/// control runtime). Both take `CHIBIO_DATA_DIR`.
pub const DEFAULT_DATA_ROOT: &str = "/root/chibio";

/// Default commit interval (proposal-data-collector 3.5: today's power-loss
/// behaviour).
pub const DEFAULT_COMMIT_INTERVAL: Duration = Duration::from_secs(60);
/// How long the datalogger waits at its stop for every reactor's
/// connection to end (proposal 5.3).
pub const STOP_WAIT: Duration = Duration::from_secs(30);
/// The shutdown writer's interval.
pub const SHUTDOWN_WRITE_INTERVAL: Duration = Duration::from_millis(50);
/// Interval of the WAL checkpoint (`PASSIVE`; docs/design.md, "Writes and
/// durability").
pub const DEFAULT_WAL_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Settings of a datalogger.
#[derive(Clone, Debug)]
pub struct DataloggerConfig {
    /// The data root: experiment databases are
    /// `<data_root>/experiments/<folder>/experiment.sqlite`.
    pub data_root: PathBuf,
    /// One commit of all devices per interval.
    pub commit_interval: Duration,
    /// `wal_checkpoint(PASSIVE)` after the first commit past each interval.
    pub wal_checkpoint_interval: Duration,
}

impl DataloggerConfig {
    /// The defaults for `data_root`.
    pub fn new(data_root: impl Into<PathBuf>) -> DataloggerConfig {
        DataloggerConfig {
            data_root: data_root.into(),
            commit_interval: DEFAULT_COMMIT_INTERVAL,
            wal_checkpoint_interval: DEFAULT_WAL_CHECKPOINT_INTERVAL,
        }
    }

    /// How long committed records stay on the board: two commit intervals,
    /// so that a client that read the database's highest `seq` just before a
    /// commit still finds everything above it (proposal-rpc-redesign 6.1).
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
    /// The request is for an experiment that is not open.
    #[error("experiment {asked:?} is not open (open: {open:?})")]
    NotOpen { asked: String, open: Option<String> },
    /// Another experiment is open.
    #[error("experiment {open:?} is open; close it first")]
    OtherOpen { open: String },
    #[error("{0:?} is not an experiment folder name")]
    BadFolder(String),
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
    stop: Signal,
    committer: Mutex<Option<JoinHandle<()>>>,
}

impl Datalogger {
    /// A datalogger with no experiment open and a new random incarnation.
    pub fn new(clock: Arc<dyn Clock>, config: DataloggerConfig) -> Arc<Datalogger> {
        let incarnation = random_incarnation();
        Arc::new(Datalogger {
            board: Mutex::new(Board::new(incarnation, config.window())),
            clock,
            config,
            incarnation,
            writer: Mutex::new(None),
            stop: Signal::new(),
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

    // ---- one-way input (never waits for the disk) --------------------------------

    /// `append`: records (and the newest checkpoint) of one device.
    pub fn append(&self, batch: AppendBatch) {
        lock(&self.board).append(&batch.device, &batch.folder, batch.records, batch.checkpoint);
    }

    /// `publish`: a reactor's state; latest value wins.
    pub fn publish(&self, state: StatePublish) {
        lock(&self.board).publish(state);
    }

    /// `publish_system`: the supervisor's health and reactor list.
    pub fn publish_system(&self, system: SystemPublish) {
        lock(&self.board).publish_system(system);
    }

    /// The transport saw a reactor's link drop (`false`: its state is
    /// stale) or come back.
    pub fn set_connected(&self, device: &DeviceId, connected: bool) {
        lock(&self.board).set_connected(device, connected);
    }

    /// `health`.
    pub fn health(&self) -> DataloggerHealth {
        lock(&self.board).health()
    }

    // ---- subscriptions ------------------------------------------------------------

    /// `listen`: delivers `Start`, the state snapshot (with `state`) and the
    /// backlog to `sink`, then registers it for the live items, all under the
    /// board's lock, so nothing comes between them and the live items start
    /// exactly after the backlog. `None` if the sink refused part of the
    /// opening: it is dropped (the client listens again from what it got).
    ///
    /// With `state`, the subscriber gets the `State` and `System` items, else
    /// only the records, commits and connection changes.
    pub fn listen(&self, req: &ListenRequest, sink: Box<dyn Subscriber>) -> Option<SubscriberId> {
        lock(&self.board).listen(req, sink)
    }

    /// The opening of a subscription without registering it: `Start`, then
    /// the state snapshot and the backlog. For one-off reads (the client
    /// reads up to the end of the backlog and closes).
    pub fn snapshot(&self, req: &ListenRequest) -> (StreamItem, Vec<StreamItem>) {
        let mut items = lock(&self.board).opening(req);
        let start = items.remove(0);
        (start, items)
    }

    /// Ends a subscription (the client closed it).
    pub fn unlisten(&self, id: SubscriberId) {
        lock(&self.board).unlisten(id);
    }

    // ---- the `store` lane ---------------------------------------------------------

    /// The open experiment's writer, if it is `folder`.
    fn writer_for<'w>(w: &'w mut Option<Writer>, folder: &str) -> Result<&'w mut Writer> {
        let open = w.as_ref().map(|w| w.folder.clone());
        match w {
            Some(w) if w.folder == folder => Ok(w),
            _ => Err(DataloggerError::NotOpen { asked: folder.into(), open }),
        }
    }

    /// `open_experiment`: starts taking records for `folder` (idempotent).
    /// The next expected `seq` of every device is the database's highest + 1.
    pub fn open_experiment(&self, folder: &str) -> Result<()> {
        check_folder(folder)?;
        let mut w = lock(&self.writer);
        match &*w {
            Some(open) if open.folder == folder => return Ok(()),
            Some(open) => return Err(DataloggerError::OtherOpen { open: open.folder.clone() }),
            None => {}
        }
        let db = ExperimentDb::open(&self.config.db_path(folder))?;
        let last = db.last_seqs()?;
        match db.take_clean_stop()? {
            Some(at) => tracing::info!("{folder}: the last stop was clean ({at:?}): nothing was lost"),
            None if !last.is_empty() => tracing::warn!(
                "{folder}: no clean-stop mark: records not committed by the last run are lost (a reactor's \
                 further records mark the gap)"
            ),
            None => {}
        }
        lock(&self.board).open_experiment(folder, &last);
        tracing::info!("experiment {folder} open");
        *w = Some(Writer { folder: folder.to_string(), db });
        Ok(())
    }

    /// `close_experiment`: commits what is held, checkpoints the WAL and
    /// stops taking records for `folder`. A failing commit leaves it open
    /// (retry). Closing an experiment that is not open does nothing.
    pub fn close_experiment(&self, folder: &str) -> Result<()> {
        let mut wg = lock(&self.writer);
        let Some(w) = wg.as_mut().filter(|w| w.folder == folder) else { return Ok(()) };
        self.round(w)?;
        if let Err(e) = w.db.checkpoint_wal() {
            tracing::warn!("{folder}: WAL checkpoint at close: {e}");
        }
        lock(&self.board).close_experiment();
        *wg = None;
        tracing::info!("experiment {folder} closed");
        Ok(())
    }

    /// `open`: at a join or resume. Commits what the datalogger holds, then
    /// loads the device from the database. `last_seq` is the highest the
    /// datalogger has seen, committed or not. A failing commit doesn't stop
    /// the load (the reactor resumes from what the database has).
    pub fn open(&self, device: &DeviceId, folder: &str) -> Result<Loaded> {
        let mut wg = lock(&self.writer);
        let w = Self::writer_for(&mut wg, folder)?;
        if let Err(e) = self.round(w) {
            tracing::warn!("{device}: open: the commit before loading failed: {e}");
        }
        let mut loaded = w.db.load(device)?;
        loaded.last_seq = loaded.last_seq.max(lock(&self.board).last_seq(device));
        Ok(loaded)
    }

    /// `commit`: a forced commit (join, resume, leave, clean shutdown). Its
    /// records, checkpoint and run configuration are committed with
    /// everything else held, at once, then the WAL is checkpointed; the
    /// answer comes after. If it fails, a join (with a run configuration)
    /// leaves nothing behind; otherwise its records and checkpoint stay for
    /// the next commit.
    pub fn commit(&self, fc: ForcedCommit) -> Result<CommitReport> {
        let mut wg = lock(&self.writer);
        let w = Self::writer_for(&mut wg, &fc.folder)?;
        let ForcedCommit { device, records, checkpoint, run_config, now, .. } = fc;
        let (plan, accepted, checkpoint) = {
            let mut b = lock(&self.board);
            let (accepted, generation) = b.plan_forced(&device, records);
            let checkpoint = checkpoint.map(|c| (generation, c));
            let mut plan = b.plan();
            let i = match plan.iter().position(|p| p.device == device) {
                Some(i) => i,
                None => {
                    plan.push(PlanItem { device: device.clone(), records: Vec::new(), checkpoint: None, run_config: None });
                    plan.len() - 1
                }
            };
            let p = &mut plan[i];
            p.records.extend(accepted.iter().cloned());
            if checkpoint.is_some() {
                p.checkpoint = checkpoint.clone();
            }
            p.run_config = run_config.clone();
            (plan, accepted, checkpoint)
        };
        let wall = self.clock.wall();
        match write(&mut w.db, &plan, |d| if *d == device { now } else { wall }) {
            Ok(reports) => {
                let rep = plan.iter().zip(&reports).find(|(p, _)| p.device == device).map(|(_, r)| *r);
                {
                    let mut b = lock(&self.board);
                    b.forced_done(&device, accepted, None);
                    b.committed(&plan, &reports, self.clock.now(), wall);
                }
                if let Err(e) = w.db.checkpoint_wal() {
                    tracing::warn!("WAL checkpoint after a forced commit: {e}");
                }
                Ok(rep.expect("the forced device is in the plan"))
            }
            Err(e) => {
                let mut b = lock(&self.board);
                b.commit_failed(e.to_string());
                if run_config.is_none() {
                    b.forced_done(&device, accepted, checkpoint);
                }
                Err(e.into())
            }
        }
    }

    // ---- the committer ------------------------------------------------------------

    /// One commit of everything held (what the committer does every
    /// interval). Nothing to do without an open experiment.
    pub fn commit_now(&self) -> Result<()> {
        let mut wg = lock(&self.writer);
        match wg.as_mut() {
            Some(w) => self.round(w).map_err(Into::into),
            None => Ok(()),
        }
    }

    /// `wal_checkpoint(PASSIVE)` of the open experiment (`None`: none open).
    pub fn checkpoint_wal(&self) -> Result<Option<TickReport>> {
        let wg = lock(&self.writer);
        Ok(match wg.as_ref() {
            Some(w) => Some(w.db.checkpoint_wal()?),
            None => None,
        })
    }

    /// Copies the plan out of the board, writes it without the board's lock,
    /// records the result. A failure keeps everything for the next round and
    /// raises the health alert. If the one transaction fails for another
    /// reason than a busy database, each device is retried on its own, so
    /// that one device's data cannot hold up the others.
    fn round(&self, w: &mut Writer) -> std::result::Result<(), DbError> {
        let plan = lock(&self.board).plan();
        if plan.is_empty() {
            return Ok(());
        }
        let wall = self.clock.wall();
        let e = match write(&mut w.db, &plan, |_| wall) {
            Ok(reports) => {
                lock(&self.board).committed(&plan, &reports, self.clock.now(), wall);
                return Ok(());
            }
            Err(e) => e,
        };
        tracing::error!("{}: commit failed: {e}", w.folder);
        if plan.len() == 1 || e.is_busy() {
            lock(&self.board).commit_failed(e.to_string());
            return Err(e);
        }
        let mut failed = None;
        for item in &plan {
            let one = std::slice::from_ref(item);
            match write(&mut w.db, one, |_| wall) {
                Ok(reports) => lock(&self.board).committed(one, &reports, self.clock.now(), wall),
                Err(e) => {
                    tracing::error!("{}: commit of {} failed: {e}", w.folder, item.device);
                    failed.get_or_insert((item.device.clone(), e));
                }
            }
        }
        match failed {
            Some((d, e)) => {
                lock(&self.board).commit_failed(format!("{d}: {e}"));
                Err(e)
            }
            None => Ok(()),
        }
    }

    /// Starts the committer thread: a commit every `commit_interval`, and
    /// the WAL checkpoint every `wal_checkpoint_interval`. Registers as a
    /// participant of a virtual clock.
    pub fn spawn_committer(self: &Arc<Self>) -> std::io::Result<()> {
        let me = Arc::clone(self);
        let h = std::thread::Builder::new().name("ds-committer".into()).spawn(move || me.committer_loop())?;
        *lock(&self.committer) = Some(h);
        Ok(())
    }

    fn committer_loop(&self) {
        let _p = self.clock.participant("ds-committer");
        let interval = self.config.commit_interval;
        let wal_interval = self.config.wal_checkpoint_interval;
        let mut next = self.clock.now() + interval;
        let mut next_wal = self.clock.now() + wal_interval;
        loop {
            if self.clock.wait_until(Some(next), Some(&self.stop)) == WaitOutcome::Signalled {
                return;
            }
            if let Err(e) = self.commit_now() {
                tracing::warn!("periodic commit: {e} (kept; retried in {interval:?})");
            }
            let now = self.clock.now();
            if now >= next_wal {
                if let Err(e) = self.checkpoint_wal() {
                    tracing::warn!("WAL checkpoint: {e}");
                }
                next_wal = now + wal_interval;
            }
            next = next + interval;
            if next <= now {
                next = now + interval;
            }
        }
    }

    // ---- the stop sequence (proposal 5.3) -------------------------------------------

    /// Step 1: stops the committer and commits everything held. A failed
    /// commit keeps it held for the shutdown writer.
    pub fn begin_stop(&self) {
        self.stop.raise();
        if let Some(h) = lock(&self.committer).take() {
            let _ = h.join();
        }
        if let Err(e) = self.commit_now() {
            tracing::error!("stop: the commit of everything held failed: {e} (retried)");
        }
    }

    /// Step 2: the shutdown writer. Until `done` is raised it writes what
    /// still arrives (the reactors' last records, their `commit`s are
    /// written by the `store` lane as they come), each round in a
    /// transaction of its own, every [`SHUTDOWN_WRITE_INTERVAL`]; then once
    /// more.
    pub fn spawn_shutdown_writer(self: &Arc<Self>, done: Arc<Signal>) -> std::io::Result<JoinHandle<()>> {
        let me = Arc::clone(self);
        std::thread::Builder::new().name("ds-shutdown-writer".into()).spawn(move || {
            loop {
                let stop = me.clock.wait_until(Some(me.clock.now() + SHUTDOWN_WRITE_INTERVAL), Some(&*done))
                    == WaitOutcome::Signalled;
                if let Err(e) = me.commit_now() {
                    tracing::warn!("stop: writing what arrived failed: {e}");
                }
                if stop {
                    return;
                }
            }
        })
    }

    /// Whether a reactor's connection is still open (some device's
    /// `append`/`publish` came on a connection that hasn't ended).
    pub fn reactors_connected(&self) -> bool {
        lock(&self.board).health().devices.iter().any(|d| d.connected)
    }

    /// Steps 3 and 4: with `clean` (every reactor's connection reached its
    /// end and everything was written) the clean-stop mark goes into the
    /// open experiment's database; then a `PASSIVE` WAL checkpoint.
    pub fn finish_stop(&self, clean: bool) -> Result<()> {
        let wg = lock(&self.writer);
        let Some(w) = wg.as_ref() else { return Ok(()) };
        let held = lock(&self.board).plan().iter().any(|p| !p.records.is_empty() || p.checkpoint.is_some());
        if clean && !held {
            w.db.mark_clean_stop(self.clock.wall())?;
            tracing::info!("{}: clean-stop mark written", w.folder);
        } else {
            tracing::warn!(
                "{}: no clean-stop mark ({})",
                w.folder,
                if held { "not everything was written" } else { "a reactor's stream did not end in time" }
            );
        }
        w.db.checkpoint_wal()?;
        Ok(())
    }

    /// Clean shutdown without waiting for anybody: stops the committer,
    /// commits what is held and checkpoints the WAL.
    pub fn shutdown(&self) -> Result<()> {
        self.stop.raise();
        if let Some(h) = lock(&self.committer).take() {
            let _ = h.join();
        }
        self.commit_now()?;
        self.checkpoint_wal()?;
        Ok(())
    }
}

/// Writes `plan` in one transaction (`now`: the commit time per device).
fn write(
    db: &mut ExperimentDb,
    plan: &[PlanItem],
    now: impl Fn(&DeviceId) -> EpochMs,
) -> std::result::Result<Vec<CommitReport>, DbError> {
    let commits: Vec<(&DeviceId, Commit<'_>)> = plan
        .iter()
        .map(|p| {
            (
                &p.device,
                Commit {
                    now: now(&p.device),
                    run_config: p.run_config.as_ref(),
                    records: &p.records,
                    checkpoint: p.checkpoint.as_ref().map(|(_, c)| c),
                },
            )
        })
        .collect();
    db.commit_all(&commits)
}

/// An experiment folder is one plain path component.
fn check_folder(folder: &str) -> Result<()> {
    let p = Path::new(folder);
    let plain = !folder.is_empty()
        && p.components().count() == 1
        && matches!(p.components().next(), Some(std::path::Component::Normal(_)));
    if plain { Ok(()) } else { Err(DataloggerError::BadFolder(folder.into())) }
}

/// A random 64-bit id (from `/dev/urandom`; time and pid if that fails).
fn random_incarnation() -> u64 {
    let mut b = [0u8; 8];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).is_ok() {
        return u64::from_le_bytes(b);
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
    t ^ (u64::from(std::process::id()) << 32)
}

/// For the tests: records the board holds per device.
#[cfg(test)]
impl Datalogger {
    fn held(&self, device: &DeviceId) -> (Vec<u64>, Vec<u64>) {
        lock(&self.board).held(device)
    }
}

