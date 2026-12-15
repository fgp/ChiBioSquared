//! Records, history and the live stream (docs/proposal-rpc-redesign.md,
//! 7.3): the experiment database, read-only, plus the datalogger's
//! subscription. Nothing here asks a reactor.
//!
//! * The database holds what is committed; the datalogger holds the rest
//!   (and a window of committed records). For the current experiment a
//!   one-off `listen` reads what the datalogger holds above the database's
//!   highest `seq`, *before* the database is read: a commit in between then
//!   neither loses nor doubles a record (the split is by `seq`, as in
//!   `chibio_store_read::history_with`).
//! * `watch` prints the subscription itself.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chibio_api::control::{
    ControlError, ControlService, HistoryQuery, HistoryRange, RecordFilter, VariableUpdate, VariableUpdates,
};
use chibio_api::data::{Record, RecordBody, RecordsLost};
use chibio_api::ids::DeviceId;
use chibio_cq::services::datalogger::DataloggerListen;
use chibio_store_read::{DbReader, DeviceStart, ListenRequest, StreamItem};

use crate::Ctx;

/// A one-off read gives up after this long.
const ONE_OFF_TIMEOUT: Duration = Duration::from_secs(10);
/// `watch` and `--follow` listen again after this long when the datalogger
/// closed the subscription.
const BACKOFF: Duration = Duration::from_secs(1);

/// The experiment a data command reads.
#[derive(Debug)]
pub struct Exp {
    pub folder: String,
    pub db: PathBuf,
    /// The current experiment: the datalogger holds its newest records.
    pub current: bool,
}

/// Finds the experiment: with `--data-dir` in that data root (no supervisor
/// needed), else through the supervisor (falling back to the default data
/// root when it is down). `experiment`: a folder; default the current one.
pub fn locate(ctx: &Ctx, experiment: Option<String>, data_dir: Option<PathBuf>) -> Result<Exp> {
    if data_dir.is_none() {
        let sup = ctx.sup();
        let found = match &experiment {
            None => sup.current_experiment().map(|e| e.ok_or_else(|| anyhow!("no current experiment (use --experiment FOLDER)"))),
            Some(f) => sup
                .list_experiments()
                .map(|v| v.into_iter().find(|e| &e.file.folder == f).ok_or_else(|| anyhow!("no experiment {f:?}"))),
        };
        match found {
            Ok(e) => {
                let e = e?;
                return Ok(Exp { folder: e.file.folder, db: PathBuf::from(e.db_path), current: e.current });
            }
            Err(ControlError::Unavailable { .. }) => {
                eprintln!("note: the supervisor is not reachable; reading the default data root");
            }
            Err(e) => return Err(e.into()),
        }
    }
    let root = data_dir
        .or_else(|| std::env::var_os("CHIBIO_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(chibio_control::storage::DEFAULT_DATA_DIR));
    let store = chibio_control::storage::ExperimentStore::new(
        chibio_control::storage::Layout::new(&root),
        chibio_control::storage::Io::new(),
        chibio_clock::SystemClock::shared(),
    );
    let current = store.peek_current_experiment().ok().flatten().map(|c| c.folder);
    let folder = match experiment.or_else(|| current.clone()) {
        Some(f) => f,
        None => bail!("no current experiment under {} (use --experiment FOLDER)", root.display()),
    };
    let db = store.checked_db_path(&folder)?;
    Ok(Exp { current: current.as_deref() == Some(folder.as_str()), folder, db })
}

/// Per device, the `seq` the backlog must reach, for the devices that have
/// records above `after` (`DataloggerListen` has no end-of-backlog marker).
fn targets(devices: &[DeviceStart], after: &BTreeMap<DeviceId, u64>) -> BTreeMap<DeviceId, u64> {
    devices
        .iter()
        .filter(|d| (after.get(&d.device).copied().unwrap_or(0) + 1).max(d.first_seq_held) <= d.last_seq)
        .map(|d| (d.device.clone(), d.last_seq))
        .collect()
}

/// Reads the opening of `l` (Start, the state if asked for, then the
/// backlog; state items come first) and passes each item to `f`; returns
/// when every device's records reached the `last_seq` of its Start.
fn read_opening(l: &mut DataloggerListen, after: &BTreeMap<DeviceId, u64>, mut f: impl FnMut(StreamItem)) -> Result<(), ControlError> {
    let deadline = Instant::now() + ONE_OFF_TIMEOUT;
    let mut pending: Option<BTreeMap<DeviceId, u64>> = None;
    while pending.as_ref().is_none_or(|p| !p.is_empty()) {
        let item = l
            .next(deadline.saturating_duration_since(Instant::now()))?
            .ok_or_else(|| ControlError::Timeout { message: "reading the datalogger's backlog".into() })?;
        match &item {
            StreamItem::Start { devices, .. } => pending = Some(targets(devices, after)),
            StreamItem::Records { device, records } => {
                if let (Some(p), Some(last)) = (&mut pending, records.last()) {
                    if p.get(device).is_some_and(|t| RecordsLost::covered_by(last) >= *t) {
                        p.remove(device);
                    }
                }
            }
            _ => {}
        }
        f(item);
    }
    Ok(())
}

/// The records the datalogger holds for `device` above `after`, in `seq`
/// order. A subscription the datalogger drops during its backlog (too slow)
/// is opened again after what arrived.
pub fn held(socket: &Path, device: &DeviceId, after: u64) -> Result<Vec<Record>, ControlError> {
    let mut out: Vec<Record> = Vec::new();
    loop {
        let had = out.len();
        let from = out.last().map_or(after, RecordsLost::covered_by);
        let after_map = BTreeMap::from([(device.clone(), from)]);
        let req = ListenRequest { devices: Some(vec![device.clone()]), after: after_map.clone(), state: false };
        let mut l = DataloggerListen::connect(socket, "chibioctl", req)?;
        let r = read_opening(&mut l, &after_map, |item| {
            if let StreamItem::Records { records, .. } = item {
                out.extend(records);
            }
        });
        match r {
            Ok(()) => return Ok(out),
            Err(ControlError::Unavailable { .. }) if out.len() > had => continue,
            Err(e) => return Err(e),
        }
    }
}

/// A device's records of one experiment: the database plus, for the current
/// experiment, what the datalogger holds above it.
pub struct Records {
    db: DbReader,
    device: DeviceId,
    /// The database's highest `seq` when it was opened; records above it
    /// come from `recent` only (it may commit more meanwhile).
    db_last: u64,
    recent: Vec<Record>,
}

impl Records {
    pub fn open(ctx: &Ctx, exp: &Exp, device: &DeviceId) -> Result<Records> {
        let read_db = || DbReader::open(&exp.db).with_context(|| format!("experiment {}", exp.folder));
        // The datalogger first (see the module docs), from just below what the
        // database has: a short read.
        let recent = if exp.current {
            let before = read_db()?.last_seq(device)?;
            match held(&ctx.datalogger_socket(), device, before) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("note: the datalogger is not reachable ({e}); records not committed yet are missing");
                    Vec::new()
                }
            }
        } else {
            Vec::new()
        };
        let db = read_db()?;
        let db_last = db.last_seq(device)?;
        let recent = recent.into_iter().filter(|r| r.seq > db_last).collect();
        Ok(Records { db, device: device.clone(), db_last, recent })
    }

    /// The highest `seq` accounted for.
    pub fn last_seq(&self) -> u64 {
        self.recent.last().map_or(self.db_last, RecordsLost::covered_by)
    }

    /// Records with `seq > after` that pass `filter`, oldest first, at most
    /// `limit`.
    pub fn after(&self, after: u64, limit: usize, filter: &RecordFilter) -> Result<Vec<Record>> {
        let mut out: Vec<Record> = Vec::new();
        if after < self.db_last {
            out = self.db.query_records(&self.device, after, None, filter, limit)?;
            out.retain(|r| r.seq <= self.db_last);
        }
        let rest = limit - out.len();
        out.extend(self.recent.iter().filter(|r| r.seq > after && filter.matches(r)).take(rest).cloned());
        Ok(out)
    }

    /// Records with `seq < before` (0: all) that pass `filter`, newest first,
    /// at most `limit`.
    pub fn before(&self, before: u64, limit: usize, filter: &RecordFilter) -> Result<Vec<Record>> {
        let before = if before == 0 { u64::MAX } else { before };
        let mut out: Vec<Record> =
            self.recent.iter().rev().filter(|r| r.seq < before && filter.matches(r)).take(limit).cloned().collect();
        if out.len() < limit {
            let bound = before.min(self.db_last + 1);
            out.extend(self.db.query_records(&self.device, 0, Some(bound), filter, limit - out.len())?);
        }
        Ok(out)
    }

    /// The variable history (`history_with` over the same split).
    pub fn history(&self, query: &HistoryQuery) -> Result<HistoryRange> {
        Ok(chibio_store_read::history_with(self.db.path(), &self.device, query, &self.recent)?)
    }

    /// The sampled values of the records after `after` (at most `limit`
    /// records), as the reactor's `variable_updates` gave them.
    pub fn updates(&self, after: u64, names: &[String], limit: usize) -> Result<VariableUpdates> {
        let recs = self.after(after, limit, &RecordFilter::default())?;
        let mut updates = Vec::new();
        for r in &recs {
            let RecordBody::Sample { values } = &r.body else { continue };
            for (name, v) in values {
                if names.is_empty() || names.contains(name) {
                    updates.push(VariableUpdate { seq: r.seq, t_exp: r.t_exp, t_tentative: r.t_tentative, name: name.clone(), value: v.clone() });
                }
            }
        }
        let last_seq = recs.last().map_or(self.last_seq().max(after), |r| r.seq);
        // Nothing is ever cut off: the database has what left the datalogger.
        Ok(VariableUpdates { updates, last_seq, truncated: false })
    }
}

/// Prints the subscription to the datalogger until interrupted (or, with
/// `once`, until the end of its backlog), starting above `after` per device.
/// When the datalogger closes it (too slow, restarted), listens again after
/// the last record printed.
pub fn watch(
    socket: &Path,
    devices: Option<Vec<DeviceId>>,
    state: bool,
    once: bool,
    mut after: BTreeMap<DeviceId, u64>,
    mut print: impl FnMut(&StreamItem) -> Result<()>,
) -> Result<()> {
    let mut incarnation = None;
    loop {
        let req = ListenRequest { devices: devices.clone(), after: after.clone(), state };
        let mut l = match DataloggerListen::connect(socket, "chibioctl-watch", req) {
            Ok(l) => l,
            Err(e) if once => return Err(e.into()),
            Err(e) => {
                eprintln!("note: {e}; listening again");
                std::thread::sleep(BACKOFF);
                continue;
            }
        };
        if once {
            let asked = after.clone();
            let mut res = Ok(());
            read_opening(&mut l, &asked, |item| {
                if res.is_ok() {
                    res = print(&item);
                }
            })?;
            return res;
        }
        let again = loop {
            let item = match l.next(Duration::from_secs(1)) {
                Ok(None) => continue,
                Ok(Some(item)) => item,
                Err(e) => {
                    eprintln!("note: the subscription ended ({e}); listening again");
                    break false;
                }
            };
            match &item {
                StreamItem::Start { incarnation: i, devices } => {
                    if incarnation.is_some_and(|old| old != *i) {
                        eprintln!("note: the datalogger restarted (incarnation {i}); uncommitted records may be lost");
                    }
                    incarnation = Some(*i);
                    let restarted: Vec<&DeviceId> =
                        devices.iter().filter(|d| after.get(&d.device).is_some_and(|a| *a > d.last_seq)).map(|d| &d.device).collect();
                    if !restarted.is_empty() {
                        // Their records start again (a new experiment): the
                        // backlog was cut at the old `after`; ask again.
                        for d in restarted {
                            eprintln!("note: {d}: the records start again");
                            after.remove(d);
                        }
                        break true;
                    }
                }
                StreamItem::Records { device, records } => {
                    if let Some(last) = records.last() {
                        after.insert(device.clone(), RecordsLost::covered_by(last));
                    }
                }
                _ => {}
            }
            print(&item)?;
        };
        if !again {
            std::thread::sleep(BACKOFF);
        }
    }
}
