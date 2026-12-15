//! One-off reads from the datalogger (docs/proposal-rpc-redesign.md, 6.1,
//! "One-off reads use the same command"): connect, send `listen`, read the
//! opening (`Start`, the state snapshot if asked for, the backlog), close.
//!
//! `DataloggerListen` has no end-of-backlog marker. The opening is complete
//! when every device's records have reached the `last_seq` its `Start`
//! announced. State items precede the backlog, but a device without backlog
//! gives no such signal; for the state, [`read_opening`] therefore also waits
//! until nothing more arrives for a moment (`settle`). The datalogger writes
//! the whole opening to the socket before any live item, so a short pause
//! means it has all arrived.
//!
//! Blocking: call from a plain thread or `spawn_blocking`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use chibio_api::control::{ControlError, ControlResult};
use chibio_api::data::{Record, RecordsLost};
use chibio_api::ids::DeviceId;
use chibio_cq::services::datalogger::DataloggerListen;
use chibio_store_read::{DeviceStart, ListenRequest, StreamItem};

/// How long a one-off read may take before it gives up.
pub const ONE_OFF_TIMEOUT: Duration = Duration::from_secs(5);
/// With `settle`: the opening is over when nothing arrives for this long
/// after the backlog is complete.
pub const SETTLE: Duration = Duration::from_millis(20);

/// Per device, the `seq` its backlog must reach (from `Start`), for the
/// devices that have records above `after`.
pub fn backlog_targets(devices: &[DeviceStart], after: &BTreeMap<DeviceId, u64>) -> BTreeMap<DeviceId, u64> {
    devices
        .iter()
        .filter(|d| {
            let from = (after.get(&d.device).copied().unwrap_or(0) + 1).max(d.first_seq_held);
            from <= d.last_seq
        })
        .map(|d| (d.device.clone(), d.last_seq))
        .collect()
}

/// Removes `device` from `targets` once `records` reach its target. A
/// `records_lost` marker counts for the whole gap it covers.
pub fn note_records(targets: &mut BTreeMap<DeviceId, u64>, device: &DeviceId, records: &[Record]) {
    if let (Some(t), Some(last)) = (targets.get(device), records.last()) {
        if RecordsLost::covered_by(last) >= *t {
            targets.remove(device);
        }
    }
}

/// Reads the opening of the subscription `l` (opened with `request`) and
/// hands every item to `f`, `Start` first. Returns when the backlog is
/// complete (and, with `settle`, nothing more arrived for that long).
pub fn read_opening(
    l: &mut DataloggerListen,
    request: &ListenRequest,
    settle: Option<Duration>,
    timeout: Duration,
    mut f: impl FnMut(StreamItem),
) -> ControlResult<()> {
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut targets: Option<BTreeMap<DeviceId, u64>> = None;
    loop {
        let done = targets.as_ref().is_some_and(BTreeMap::is_empty);
        let wait = match (done, settle) {
            (true, None) => return Ok(()),
            (true, Some(s)) => s.min(left()),
            (false, _) => left(),
        };
        match l.next(wait)? {
            None if done => return Ok(()),
            None => {
                return Err(ControlError::Timeout { message: "reading the datalogger's backlog took too long".into() });
            }
            Some(item) => {
                match &item {
                    StreamItem::Start { devices, .. } => targets = Some(backlog_targets(devices, &request.after)),
                    StreamItem::Records { device, records } => {
                        if let Some(t) = &mut targets {
                            note_records(t, device, records);
                        }
                    }
                    _ => {}
                }
                f(item);
            }
        }
    }
}

/// The records the datalogger holds for `device` with `seq > after`
/// (uncommitted ones, and its window of committed ones), in `seq` order.
/// For a history or a record listing take them *before* reading the
/// database (see `chibio_store_read::history_with`).
pub fn held_records(socket: &Path, device: &DeviceId, after: u64) -> ControlResult<Vec<Record>> {
    let request = ListenRequest { devices: Some(vec![device.clone()]), after: BTreeMap::from([(device.clone(), after)]), state: false };
    let mut out: Vec<Record> = Vec::new();
    // The datalogger drops a listener whose buffer overflows; what arrived is
    // kept and the next attempt starts after it (proposal 6.1, "No livelock
    // at the start").
    for _ in 0..5 {
        let had = out.len();
        let mut req = request.clone();
        if let Some(last) = out.last() {
            req.after.insert(device.clone(), RecordsLost::covered_by(last));
        }
        let mut l = DataloggerListen::connect(socket, "chibio-web", req.clone())?;
        let r = read_opening(&mut l, &req, None, ONE_OFF_TIMEOUT, |item| {
            if let StreamItem::Records { device: d, records } = item {
                if &d == device {
                    out.extend(records);
                }
            }
        });
        match r {
            Ok(()) => return Ok(out),
            Err(ControlError::Unavailable { .. }) if out.len() > had => continue,
            Err(e) => return Err(e),
        }
    }
    Err(ControlError::Unavailable { message: "the datalogger keeps dropping the read of its backlog".into() })
}
