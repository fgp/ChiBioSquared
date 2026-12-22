//! An experiment's data as a download (docs/design.md 7.9): one reactor's
//! CSV file, or the zip of all of them with `settings.json` and the
//! experiment's `scripts/`. Both are written while the data comes in,
//! page by page from the manager's `export_page`: memory stays flat whatever
//! the size, and nothing is written to the device's flash. The web
//! service's `data.zip` and `chibioctl export` use this code, so they give
//! the same files.
//!
//! The data comes from a [`Source`]: the manager's blocking client
//! ([`crate::api::ControlClient`]), or what the caller provides (the web
//! service's async client, `chibioctl --offline`).

use std::io::{self, Write};

use chibio_api::control::{ControlResult, ExperimentScriptFile, ExperimentState, ExportCursor, ExportPage};
use chibio_api::ids::DeviceId;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

/// The manager's calls a download needs, for the experiment `folder`.
pub trait Source {
    fn experiment_state(&mut self, folder: &str) -> ControlResult<ExperimentState>;
    /// With their sources.
    fn experiment_scripts(&mut self, folder: &str) -> ControlResult<Vec<ExperimentScriptFile>>;
    fn export_page(&mut self, folder: &str, device: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage>;
}

impl<S: Source + ?Sized> Source for Box<S> {
    fn experiment_state(&mut self, folder: &str) -> ControlResult<ExperimentState> {
        (**self).experiment_state(folder)
    }
    fn experiment_scripts(&mut self, folder: &str) -> ControlResult<Vec<ExperimentScriptFile>> {
        (**self).experiment_scripts(folder)
    }
    fn export_page(&mut self, folder: &str, device: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
        (**self).export_page(folder, device, page)
    }
}

impl Source for crate::api::ControlClient {
    fn experiment_state(&mut self, folder: &str) -> ControlResult<ExperimentState> {
        crate::api::ControlClient::experiment_state(self, Some(folder.to_string()))
    }
    fn experiment_scripts(&mut self, folder: &str) -> ControlResult<Vec<ExperimentScriptFile>> {
        crate::api::ControlClient::experiment_scripts(self, Some(folder.to_string()), true)
    }
    fn export_page(&mut self, folder: &str, device: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
        crate::api::ControlClient::export_page(self, folder.to_string(), device.clone(), page)
    }
}

/// What was written: the CSV file's name (`<label>.csv`, as the zip names
/// it) and its rows; for a zip, the rows of all files.
#[derive(Clone, Debug, PartialEq)]
pub struct Written {
    pub file: String,
    pub rows: u64,
}

fn failed(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(e.to_string())
}

/// Writes `device`'s CSV file of the experiment `folder` to `out`, page by
/// page; `start` is called with the file name before the first byte.
fn pages<W: Write>(
    src: &mut impl Source,
    folder: &str,
    device: &DeviceId,
    out: &mut W,
    mut start: impl FnMut(&mut W, &str) -> io::Result<()>,
) -> io::Result<Written> {
    let mut cursor = None;
    let mut written: Option<Written> = None;
    loop {
        let page = src.export_page(folder, device, cursor).map_err(failed)?;
        let w = match &mut written {
            Some(w) => w,
            None => {
                start(out, &page.file)?;
                written.insert(Written { file: page.file.clone(), rows: 0 })
            }
        };
        out.write_all(page.csv.as_bytes())?;
        w.rows += page.rows;
        match page.next {
            Some(c) => cursor = Some(c),
            None => return Ok(written.expect("set by the first page")),
        }
    }
}

/// One reactor's CSV file of the experiment `folder`.
pub fn csv(src: &mut impl Source, folder: &str, device: &DeviceId, mut out: impl Write) -> io::Result<Written> {
    let w = pages(src, folder, device, &mut out, |_, _| Ok(()))?;
    out.flush()?;
    Ok(w)
}

/// The zip of the experiment `folder`: everything under one folder named
/// like the experiment, `settings.json` (its `experiment_state`), its
/// `scripts/` (a file that differs from its recorded hash with the warning
/// on top, as `experiment_scripts` hands it out) and the CSV file of every
/// reactor that joined. `out` gets the archive as it is made (a streamed
/// zip: sizes after the data). Returns the name of the zip's folder and the
/// rows of all CSV files.
pub fn zip(src: &mut impl Source, folder: &str, out: impl Write) -> io::Result<Written> {
    let state = src.experiment_state(folder).map_err(failed)?;
    let settings = serde_json::to_vec_pretty(&state).map_err(failed)?;
    let scripts = src.experiment_scripts(folder).map_err(failed)?;
    let mut zip = ZipWriter::new_stream(out);
    let name = |n: &str| format!("{folder}/{n}");
    zip.start_file(name("settings.json"), SimpleFileOptions::default())?;
    zip.write_all(&settings)?;
    for f in scripts {
        zip.start_file(name(&format!("scripts/{}", f.path)), SimpleFileOptions::default())?;
        zip.write_all(f.source.unwrap_or_default().as_bytes())?;
    }
    let mut rows = 0;
    for device in &state.experiment.file.devices {
        let w = pages(src, folder, device, &mut zip, |z, file| Ok(z.start_file(name(file), SimpleFileOptions::default())?))?;
        rows += w.rows;
    }
    zip.finish()?.flush()?;
    Ok(Written { file: folder.to_string(), rows })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chibio_api::control::ControlError;

    use super::*;

    /// Hands out `pages` of CSV text, then fails if `fail`.
    struct Pages {
        pages: Vec<&'static str>,
        fail: bool,
    }

    impl Source for Pages {
        fn experiment_state(&mut self, _: &str) -> ControlResult<ExperimentState> {
            unreachable!()
        }
        fn experiment_scripts(&mut self, _: &str) -> ControlResult<Vec<ExperimentScriptFile>> {
            unreachable!()
        }
        fn export_page(&mut self, _: &str, _: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
            let i = page.map_or(0, |c| c.after as usize);
            let Some(csv) = self.pages.get(i) else {
                return Err(ControlError::Internal { message: "gone".into() });
            };
            let last = i + 1 == self.pages.len() && !self.fail;
            let next = (!last).then(|| ExportCursor { last_seq: 99, after: i as u64 + 1, columns: vec![], last: BTreeMap::new() });
            Ok(ExportPage { file: "R1.csv".into(), csv: csv.to_string(), rows: csv.lines().count() as u64, next })
        }
    }

    #[test]
    fn a_csv_file_is_its_pages_in_order() {
        let mut src = Pages { pages: vec!["h\n", "1\n2\n", "3\n"], fail: false };
        let mut out = Vec::new();
        let w = csv(&mut src, "exp", &DeviceId::new("D1").unwrap(), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "h\n1\n2\n3\n");
        assert_eq!(w, Written { file: "R1.csv".into(), rows: 4 });
    }

    #[test]
    fn a_failed_page_is_an_error() {
        let mut src = Pages { pages: vec!["h\n", "1\n"], fail: true };
        let e = csv(&mut src, "exp", &DeviceId::new("D1").unwrap(), Vec::new()).unwrap_err();
        assert!(e.to_string().contains("gone"), "{e}");
    }
}
