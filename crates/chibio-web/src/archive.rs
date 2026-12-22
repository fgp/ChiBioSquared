//! Zip archives, built while they are sent: the size of the data does not
//! matter for the memory, and nothing is written to the flash. The content
//! comes in [`Part`]s from an async producer (the manager's export pages),
//! the zip is written on a blocking thread.

use std::io::{self, Write};

use axum::body::{Body, Bytes};
use futures::stream;
use tokio::sync::mpsc;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

type Chunk = io::Result<Bytes>;

/// What the producer sends: a new file of the archive (its name under the
/// archive's folder), then its content in any number of pieces. An error
/// aborts the download; closing the channel finishes the archive.
pub enum Part {
    File(String),
    Data(Vec<u8>),
}

/// The producer's end of an archive.
pub type Parts = mpsc::Sender<io::Result<Part>>;

/// Passes what is written on to the response.
struct Sender {
    tx: mpsc::Sender<Chunk>,
}

impl Write for Sender {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.tx
            .blocking_send(Ok(Bytes::copy_from_slice(buf)))
            .map_err(|_| io::Error::from(io::ErrorKind::BrokenPipe))?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// An archive with one folder `folder`, holding what is sent on the
/// returned [`Parts`]. A send fails once the client has gone.
pub fn stream(folder: &str) -> (Parts, Body) {
    let (tx, rx) = mpsc::channel::<Chunk>(8);
    let (parts_tx, parts) = mpsc::channel::<io::Result<Part>>(2);
    let folder = folder.to_string();
    tokio::task::spawn_blocking(move || {
        let out = io::BufWriter::with_capacity(64 << 10, Sender { tx: tx.clone() });
        if let Err(e) = write(out, &folder, parts) {
            tracing::warn!("sending the data of {folder}: {e}");
            let _ = tx.blocking_send(Err(e));
        }
    });
    let body = Body::from_stream(stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) }));
    (parts_tx, body)
}

fn write(out: impl Write, folder: &str, mut parts: mpsc::Receiver<io::Result<Part>>) -> io::Result<()> {
    let mut zip = ZipWriter::new_stream(out);
    let mut open = false;
    while let Some(part) = parts.blocking_recv() {
        match part? {
            Part::File(name) => {
                zip.start_file(format!("{folder}/{name}"), SimpleFileOptions::default())?;
                open = true;
            }
            Part::Data(_) if !open => return Err(io::Error::other("data before the first file")),
            Part::Data(d) => zip.write_all(&d)?,
        }
    }
    zip.finish()?.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    /// Runs `write` on `parts`, as the blocking thread does.
    fn archive(parts: Vec<io::Result<Part>>) -> io::Result<Vec<u8>> {
        let (tx, rx) = mpsc::channel(parts.len().max(1));
        for p in parts {
            tx.try_send(p).unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        write(&mut out, "exp", rx)?;
        Ok(out)
    }

    #[test]
    fn the_archive_holds_the_files() {
        let long = "0,0.5\n".repeat(100_000);
        let (a, b) = long.split_at(long.len() / 3);
        let out = archive(vec![
            Ok(Part::File("settings.json".into())),
            Ok(Part::Data(b"{}".to_vec())),
            Ok(Part::File("M0.csv".into())),
            Ok(Part::Data(a.as_bytes().to_vec())),
            Ok(Part::Data(b.as_bytes().to_vec())),
        ])
        .unwrap();
        assert!(out.len() < long.len() / 10, "compressed");
        let mut zip = zip::ZipArchive::new(io::Cursor::new(out)).unwrap();
        for (name, content) in [("exp/settings.json", "{}"), ("exp/M0.csv", long.as_str())] {
            let mut s = String::new();
            zip.by_name(name).unwrap().read_to_string(&mut s).unwrap();
            assert_eq!(s, content);
        }
        assert_eq!(zip.len(), 2);
    }

    #[test]
    fn an_error_aborts_the_archive() {
        assert!(archive(vec![Ok(Part::File("M0.csv".into())), Err(io::Error::other("gone"))]).is_err());
        assert!(archive(vec![Ok(Part::Data(b"x".to_vec()))]).is_err());
    }
}
