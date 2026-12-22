//! CSV export (docs/design.md, "CSV export"; `ControlService::export_csv`).
//!
//! One file per device, `<experiment>/export/<label>.csv`, written atomically;
//! rows are the `sample` records (history rows), filled forward up to a
//! variable's removal (a NULL history value). Each row carries both
//! times: experiment time (`t_exp_s`, `t_exp_h`) and real time (`time_utc`,
//! `t_real_ms`), translated from the experiment's time base (empty where
//! it can't be). The exporter
//! only reads (a read-only connection to the experiment database, one short
//! read per device, safe while the datalogger writes); the manager runs it.
//!
//! `export/notes.txt` holds the experiment's notes (docs/design.md, "CSV export").
//!
//! Decisions: if two devices end up with the same file label (equal readable
//! names), the later ones (in the experiment's order) get `-<device id>`
//! appended; a device without any data produces a header-only file;
//! requesting a device that is not part of the experiment is an error.
//!
//! **Pages.** [`export_page`] renders a device's file in pages of a bounded
//! number of rows (the reader rules, design.md 7.11), so that the web
//! service can stream the file into its `data.zip` without the manager
//! holding the whole file in memory or writing it to the flash. The first
//! page fixes the last row (the newest committed one) and the columns; the
//! cursor carries the values filled forward. [`export_csv`] writes the
//! concatenated pages.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use chibio_api::control::{ExportCursor, ExportPage, ExportRequest, ExportResult};
use chibio_api::data::{ExperimentFile, RecordBody, sanitise_experiment_name};
use chibio_api::ids::DeviceId;
use chibio_api::vars::Value;
use chibio_clock::EpochMs;

use super::db::DbReader;
use super::{ExperimentStore, Result, StorageError};

/// The experiment's notes, written next to the CSV files on every export.
pub const NOTES_FILE: &str = "notes.txt";

/// The fixed leading columns.
pub const FIXED_COLUMNS: [&str; 9] =
    ["reactor", "device_id", "seq", "time_utc", "t_real_ms", "t_exp_s", "t_exp_h", "slot", "source"];

/// Rows per page of [`export_page`]: some 700 KB of CSV for a reactor with
/// 30 variables, one bounded read.
pub const PAGE_ROWS: usize = 2000;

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
    let reader = DbReader::open(&store.db_path(&folder))?;
    for device in devices {
        let mut csv = String::new();
        let mut cursor = None;
        let file = loop {
            let page = render_page(&reader, &exp, &device, cursor.as_ref(), PAGE_ROWS)?;
            csv.push_str(&page.csv);
            total_rows += page.rows;
            match page.next {
                Some(c) => cursor = Some(c),
                None => break page.file,
            }
        };
        let path = export_dir.join(file);
        store.io().write_atomic(&path, csv.as_bytes())?;
        files.push(absolute(path).to_string_lossy().into_owned());
    }
    // The notes travel with the data (empty file if there are none).
    store.io().write_atomic(&export_dir.join(NOTES_FILE), exp.notes.as_bytes())?;
    Ok(ExportResult { files, rows: total_rows })
}

/// One page of `device`'s CSV file in the experiment `folder`: the header
/// and the first rows (`page` `None`), else the rows after the cursor; at
/// most `max_rows` rows. Writes nothing.
pub fn export_page(
    store: &ExperimentStore,
    folder: &str,
    device: &DeviceId,
    page: Option<&ExportCursor>,
    max_rows: usize,
) -> Result<ExportPage> {
    let exp = store.read_experiment(folder)?;
    if !exp.devices.contains(device) {
        return Err(StorageError::Invalid(format!("device {} is not part of {folder}", device.as_str())));
    }
    let reader = DbReader::open(&store.db_path(folder))?;
    render_page(&reader, &exp, device, page, max_rows)
}

fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// The file label of each device of the experiment, in its order: the
/// sanitised readable name or the device ID, `-<device id>` appended on a
/// collision.
fn labels(exp: &ExperimentFile) -> Vec<(&DeviceId, String)> {
    let mut used = BTreeSet::new();
    exp.devices
        .iter()
        .map(|device| {
            let mut label = match exp.reactor_names.get(device) {
                Some(n) => sanitise_experiment_name(n),
                None => device.as_str().to_string(),
            };
            if !used.insert(label.clone()) {
                label = format!("{label}-{}", device.as_str());
                used.insert(label.clone());
            }
            (device, label)
        })
        .collect()
}

fn render_page(
    reader: &DbReader,
    exp: &ExperimentFile,
    device: &DeviceId,
    page: Option<&ExportCursor>,
    max_rows: usize,
) -> Result<ExportPage> {
    let label = labels(exp).into_iter().find(|(d, _)| *d == device).map(|(_, l)| l).unwrap_or_else(|| device.as_str().to_string());
    let reactor = exp.reactor_names.get(device).map(String::as_str).unwrap_or(device.as_str());
    let mut out = String::new();
    let mut cursor = match page {
        Some(c) => c.clone(),
        None => {
            let last_seq = reader.last_seq(device)?;
            let columns = reader.sample_names(device, last_seq)?;
            push_row(&mut out, FIXED_COLUMNS.iter().map(|c| c.to_string()).chain(columns.iter().cloned()));
            ExportCursor { last_seq, after: 0, columns, last: BTreeMap::new() }
        }
    };
    let max_rows = max_rows.max(1);
    let records = if cursor.after < cursor.last_seq { reader.records(device, cursor.after, Some(max_rows))? } else { Vec::new() };
    let upto = records.last().map_or(cursor.after, |r| r.seq.min(cursor.last_seq));
    let removed = reader.removed_values_between(device, cursor.after, upto)?;
    let mut rows = 0u64;
    for r in records.iter().take_while(|r| r.seq <= cursor.last_seq) {
        cursor.after = r.seq;
        // History rows hold only the variables that changed at their
        // checkpoint: the others are filled forward, until a row removes them.
        let RecordBody::Sample { values } = &r.body else { continue };
        for name in removed.get(&r.seq).into_iter().flatten() {
            cursor.last.remove(name);
        }
        cursor.last.extend(values.iter().map(|(k, v)| (k.clone(), cell(v))));
        let fixed = [
            reactor.to_string(),
            device.as_str().to_string(),
            r.seq.to_string(),
            r.t_real.map(iso_utc).unwrap_or_default(),
            r.t_real.map(|t| t.0.to_string()).unwrap_or_default(),
            r.t_exp.to_string(),
            (r.t_exp / 3600.0).to_string(),
            r.slot.map(|s| s.to_string()).unwrap_or_default(),
            r.source.clone(),
        ];
        let vars = cursor.columns.iter().map(|k| cursor.last.get(k).cloned().unwrap_or_default());
        push_row(&mut out, fixed.into_iter().chain(vars));
        rows += 1;
    }
    let done = records.len() < max_rows || cursor.after >= cursor.last_seq;
    Ok(ExportPage { file: format!("{label}.csv"), csv: out, rows, next: (!done).then_some(cursor) })
}

/// The CSV cell of a value.
fn cell(v: &Value) -> String {
    match v {
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::String(s) => s.clone(),
    }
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
