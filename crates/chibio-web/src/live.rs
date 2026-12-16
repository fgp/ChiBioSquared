//! The live data of one browser (docs/proposal-rpc-redesign.md 6.6, 9.1):
//! a `watch_next` loop over the manager, on a connection of its own (a
//! long poll holds its connection's slot up to 10 s, so it never shares the
//! request connections' guards, [`crate::backend`]).
//!
//! Nothing is kept here: the manager holds the live state and the window;
//! the stream relays its items. A `Reload` (a new epoch: the manager or the
//! datalogger restarted, or the browser fell behind the window) starts a
//! fresh cursor: the page drops what it has and reloads its histories.

use std::path::PathBuf;
use std::time::Duration;

use chibio_api::EpochMs;
use chibio_api::control::ControlError;
use chibio_api::watch::{MAX_WATCH_WAIT, WatchCursor, WatchFilter, WatchItem, WatchReply};
use chibio_manager::api::AsyncControlClient;
use serde::Serialize;

/// Wait before asking again after the manager failed.
pub const RETRY: Duration = Duration::from_secs(1);

/// One message of the stream.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Live {
    /// Start again: drop everything (the items that follow begin with the
    /// whole state).
    Reset,
    /// Items, in order, and the web's clock (the device's).
    Items { now: EpochMs, items: Vec<WatchItem> },
    /// The manager can't be reached.
    Down { now: EpochMs, error: ControlError },
}

fn now() -> EpochMs {
    EpochMs::from_system_time(std::time::SystemTime::now())
}

/// A browser's `watch_next` loop: yields the next message.
pub struct Watch {
    client: AsyncControlClient,
    cursor: WatchCursor,
    filter: Vec<WatchFilter>,
    failed: bool,
}

impl Watch {
    /// A loop on its own connection to `control_socket`, starting fresh.
    pub fn new(control_socket: impl Into<PathBuf>) -> Watch {
        Watch { client: AsyncControlClient::new(control_socket), cursor: WatchCursor::default(), filter: Vec::new(), failed: false }
    }

    /// The next message: waits up to [`MAX_WATCH_WAIT`] for items (an
    /// empty `Items` then), [`RETRY`] after a failure.
    pub async fn next(&mut self) -> Live {
        if self.failed {
            tokio::time::sleep(RETRY).await;
        }
        let fresh = self.cursor.is_fresh();
        match self.client.watch_next(self.cursor.clone(), self.filter.clone(), MAX_WATCH_WAIT).await {
            Ok(WatchReply::Items { items, cursor }) => {
                self.failed = false;
                self.cursor = cursor;
                Live::Items { now: now(), items }
            }
            Ok(WatchReply::Reload { .. }) => {
                self.failed = false;
                self.cursor = WatchCursor::default();
                Live::Reset
            }
            Err(error) => {
                self.failed = true;
                if !fresh {
                    // (It may come back with a new epoch: the reload says so.)
                    tracing::debug!("watch_next: {error}");
                }
                Live::Down { now: now(), error }
            }
        }
    }
}

/// The whole state at once (`GET /api/v2/state`): a fresh cursor's first
/// answer.
pub async fn snapshot(control_socket: impl Into<PathBuf>) -> Result<Vec<WatchItem>, ControlError> {
    let c = AsyncControlClient::new(control_socket);
    match c.watch_next(WatchCursor::default(), Vec::new(), Duration::ZERO).await? {
        WatchReply::Items { items, .. } => Ok(items),
        WatchReply::Reload { .. } => Ok(Vec::new()),
    }
}
