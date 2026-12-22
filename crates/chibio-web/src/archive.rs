//! Downloads built while they are sent (`chibio_manager::download`): the
//! size of the data does not matter for the memory, and nothing is written
//! to the flash.

use std::io::{self, Write};
use std::sync::Arc;

use axum::body::{Body, Bytes};
use chibio_api::control::{ControlResult, ExperimentScriptFile, ExperimentState, ExportCursor, ExportPage};
use chibio_api::ids::DeviceId;
use chibio_manager::download::Source;
use futures::stream;
use tokio::runtime::Handle;
use tokio::sync::mpsc;

use crate::AppState;

type Chunk = io::Result<Bytes>;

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

/// The response body that `write` produces on a blocking thread. An error
/// aborts the download (`what` names it in the log).
pub fn stream(what: String, write: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static) -> Body {
    let (tx, rx) = mpsc::channel::<Chunk>(8);
    tokio::task::spawn_blocking(move || {
        let mut out = io::BufWriter::with_capacity(64 << 10, Sender { tx: tx.clone() });
        if let Err(e) = write(&mut out).and_then(|()| out.flush()) {
            tracing::warn!("sending {what}: {e}");
            let _ = tx.blocking_send(Err(e));
        }
    });
    Body::from_stream(stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|c| (c, rx)) }))
}

/// The manager's calls of a download, from a blocking thread: each call
/// takes a guard of its own (none is held for the whole download).
pub struct Manager {
    pub state: Arc<AppState>,
    pub rt: Handle,
}

impl Source for Manager {
    fn experiment_state(&mut self, folder: &str) -> ControlResult<ExperimentState> {
        self.rt.block_on(async { self.state.backend.sup().await?.experiment_state(Some(folder.to_string())).await })
    }
    fn experiment_scripts(&mut self, folder: &str) -> ControlResult<Vec<ExperimentScriptFile>> {
        self.rt.block_on(async { self.state.backend.sup().await?.experiment_scripts(Some(folder.to_string()), true).await })
    }
    fn export_page(&mut self, folder: &str, device: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
        self.rt.block_on(async { self.state.backend.sup().await?.export_page(folder.to_string(), device.clone(), page).await })
    }
}
