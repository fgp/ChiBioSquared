//! CSV export (docs/design.md, "CSV export"; `ControlService::export_csv`).
//!
//! One file per device, `<experiment>/export/<label>.csv`, written atomically;
//! rows are the `sample` records (history rows), filled forward up to a
//! variable's removal (a NULL history value). `epoch` is 0
//! for rows whose time is known; the rows of each segment whose times are
//! provisional are an epoch of their own. The exporter
//! only reads (a read-only connection to the experiment database, one short
//! read per device, safe while the reactors write), so the supervisor can
//! run it.
//!
//! `export/notes.txt` holds the experiment's notes (docs/design.md, "CSV export").
//!
//! Decisions: if two devices end up with the same file label (equal readable
//! names), the later ones get `-<device id>` appended; a device without any
//! data produces a header-only file; requesting a device that is not part of
//! the experiment is an error.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use chibio_api::control::{ExportRequest, ExportResult};
use chibio_api::data::{RecordBody, sanitise_experiment_name};
use chibio_api::ids::DeviceId;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;

use super::db::DbReader;
use super::{ExperimentStore, Result, StorageError};

/// The experiment's notes, written next to the CSV files on every export.
pub const NOTES_FILE: &str = "notes.txt";

/// The fixed leading columns.
pub const FIXED_COLUMNS: [&str; 10] = [
    "reactor", "device_id", "seq", "time_utc", "t_wall_ms", "t_exp_s", "t_exp_h", "epoch", "slot", "source",
];

/// Exports the experiment named by `request` (`None` = current). Returns the
/// absolute paths of the written files and the total number of rows.
pub fn export_csv(store: &ExperimentStore, request: &ExportRequest) -> Result<ExportResult> {
    let layout = store.layout();
    let folder = match &request.experiment {
        Some(f) => f.clone(),
        None => store
            .current_experiment()?
            .ok_or_else(|| StorageError::Invalid("no current experiment".into()))?
            .folder,
    };
    let exp = store.read_experiment(&folder)?;
    let devices: Vec<DeviceId> = match &request.devices {
        None => exp.devices.clone(),
        Some(ds) => {
            for d in ds {
                if !exp.devices.contains(d) {
                    return Err(StorageError::Invalid(format!("device {} is not part of {folder}", d.as_str())));
                }
            }
            ds.clone()
        }
    };
    let export_dir = layout.export_dir(&folder);
    store.io().create_dir_all(&export_dir)?;
    let mut files = Vec::new();
    let mut total_rows = 0u64;
    let mut used_labels = BTreeSet::new();
    let reader = DbReader::open(&store.db_path(&folder))?;
    for device in devices {
        let reactor_label = exp.reactor_names.get(&device).map(String::as_str).unwrap_or(device.as_str());
        let mut label = match exp.reactor_names.get(&device) {
            Some(n) => sanitise_experiment_name(n),
            None => device.as_str().to_string(),
        };
        if !used_labels.insert(label.clone()) {
            label = format!("{label}-{}", device.as_str());
            used_labels.insert(label.clone());
        }
        let records = reader.records(&device, 0, None)?;
        let removed = reader.removed_values(&device)?;
        let (csv, rows) = render(reactor_label, &device, &records, &removed);
        let path = export_dir.join(format!("{label}.csv"));
        store.io().write_atomic(&path, csv.as_bytes())?;
        total_rows += rows;
        files.push(absolute(path).to_string_lossy().into_owned());
    }
    // The notes travel with the data (empty file if there are none).
    store.io().write_atomic(&export_dir.join(NOTES_FILE), exp.notes.as_bytes())?;
    Ok(ExportResult { files, rows: total_rows })
}

fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// Renders the CSV text of one device and returns it with the row count.
/// `removed`: the variables each row (by `seq`) removed.
pub fn render(
    reactor: &str,
    device: &DeviceId,
    records: &[chibio_api::data::Record],
    removed: &BTreeMap<u64, Vec<String>>,
) -> (String, u64) {
    // The segments whose times are provisional, in order: epochs 1, 2, ...
    let floating: Vec<u32> = records
        .iter()
        .filter(|r| r.t_tentative)
        .map(|r| r.segment)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut rows = Vec::new();
    let mut keys = BTreeSet::new();
    for r in records {
        let RecordBody::Sample { values } = &r.body else { continue };
        keys.extend(values.keys().cloned());
        rows.push((r, values));
    }
    let keys: Vec<String> = keys.into_iter().collect();
    let mut out = String::new();
    let header: Vec<&str> = FIXED_COLUMNS.iter().copied().chain(keys.iter().map(String::as_str)).collect();
    push_row(&mut out, header.into_iter().map(str::to_string));
    // History rows hold only the variables that changed at their
    // checkpoint: the others are filled forward, until a row removes them.
    let mut last: BTreeMap<&String, &Value> = BTreeMap::new();
    for (r, values) in &rows {
        for name in removed.get(&r.seq).into_iter().flatten() {
            last.remove(name);
        }
        last.extend(values.iter());
        let mut cells: Vec<String> = vec![
            reactor.to_string(),
            device.as_str().to_string(),
            r.seq.to_string(),
            iso_utc(r.t_wall),
            r.t_wall.0.to_string(),
            r.t_exp.to_string(),
            (r.t_exp / 3600.0).to_string(),
            if r.t_tentative {
                floating.iter().position(|s| *s == r.segment).map_or(0, |i| i + 1)
            } else {
                0
            }
            .to_string(),
            r.slot.map(|s| s.to_string()).unwrap_or_default(),
            r.source.clone(),
        ];
        for k in &keys {
            cells.push(match last.get(k).copied() {
                None => String::new(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Int(i)) => i.to_string(),
                Some(Value::Float(f)) => f.to_string(),
                Some(Value::String(s)) => s.clone(),
            });
        }
        push_row(&mut out, cells.into_iter());
    }
    let n = rows.len() as u64;
    (out, n)
}

fn push_row(out: &mut String, cells: impl Iterator<Item = String>) {
    for (i, c) in cells.enumerate() {
        if i > 0 {
            out.push(',');
        }
        if c.contains([',', '"', '\n', '\r']) {
            out.push('"');
            out.push_str(&c.replace('"', "\"\""));
            out.push('"');
        } else {
            out.push_str(&c);
        }
    }
    out.push('\n');
}

/// `2026-12-08T15:30:00.123Z`.
pub fn iso_utc(t: EpochMs) -> String {
    let ms = t.0.rem_euclid(1000);
    let secs = t.0.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    // Days since 1970-01-01 to civil date (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let mut s = String::new();
    let _ = write!(s, "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{ms:03}Z", sod / 3600, (sod % 3600) / 60, sod % 60);
    s
}
