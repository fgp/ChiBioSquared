//! The live stream (`GET /api/v2/stream`, Server-Sent Events) and the state
//! at once (`GET /api/v2/state`), docs/proposal-rpc-redesign.md 9.1.
//!
//! Every stream connection runs its own `watch_next` loop over the manager
//! ([`crate::live`]); the web keeps no state. Events (`data` is JSON):
//!
//! | `event` | `data` |
//! |---|---|
//! | `items` | `{now, items: [WatchItem]}`: the manager's items in order (the first ones: the whole state); `now` is the device's clock (ms) |
//! | `reset` | `{}`: start again (the items that follow begin with the whole state): drop the state and reload the histories |
//! | `down` | `{now, error}`: the manager can't be reached (the loop retries every second) |
//! | `session`, `manual` | this connection's manual-control session ([`crate::manual`]) |
//!
//! An empty `items` comes at least every 10 s (the long poll's end): the
//! page's clock and a sign of life.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use serde_json::json;
use tokio::sync::mpsc;

use crate::AppState;
use crate::error::ApiResult;
use crate::live::{Live, Watch};

/// `GET /api/v2/state`: `{now, items}`, the whole state as a fresh stream
/// starts with it.
pub async fn get_state(State(s): State<Arc<AppState>>) -> ApiResult<Json<serde_json::Value>> {
    let items = crate::live::snapshot(&s.control_socket).await?;
    let now = chibio_api::EpochMs::from_system_time(std::time::SystemTime::now());
    Ok(Json(json!({"now": now, "items": items})))
}

fn event(m: &Live) -> Event {
    let (name, data) = match m {
        Live::Reset => ("reset", json!({})),
        Live::Items { now, items } => ("items", json!({"now": now, "items": items})),
        Live::Down { now, error } => ("down", json!({"now": now, "error": error})),
    };
    Event::default().event(name).data(data.to_string())
}

/// `GET /api/v2/stream`.
pub async fn get_stream(State(s): State<Arc<AppState>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = mpsc::channel::<Event>(16);
    // This connection's manual-control session: told to the page first,
    // renewed while the connection is open.
    let session = s.sessions.open();
    let _ = tx.try_send(Event::default().event("session").data(json!({"session": session}).to_string()));
    tokio::spawn(keep_session_alive(s.clone(), session, tx.clone()));
    let mut watch = Watch::new(&s.control_socket);
    tokio::spawn(async move {
        loop {
            // A quiet stream must still notice a closed connection.
            let m = tokio::select! {
                _ = tx.closed() => return,
                m = watch.next() => m,
            };
            if tx.send(event(&m)).await.is_err() {
                return;
            }
        }
    });
    let stream = futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|e| (Ok(e), rx)) });
    Sse::new(stream).keep_alive(KeepAlive::default())
}

/// Renews `session` on every reactor it was used on, every
/// [`crate::manual::KEEPALIVE_INTERVAL`], and tells the page what it holds
/// (`manual` events: `{"device", "held": [namespace]}` or `{"device", "error"}`).
/// Stops when the connection is gone; the reactors then release the
/// session's outputs after their TTL.
async fn keep_session_alive(s: Arc<AppState>, session: chibio_api::ids::ManualSession, tx: mpsc::Sender<Event>) {
    let mut tick = tokio::time::interval(crate::manual::KEEPALIVE_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if tx.is_closed() {
            break;
        }
        let Some(devices) = s.sessions.devices(&session) else { break };
        for d in devices {
            let held = match s.backend.reactor_urgent(&d).await {
                Ok(r) => r.manual_keepalive(d.clone(), session.clone()).await,
                Err(e) => Err(e),
            };
            let data = match held {
                Ok(held) => json!({"device": d, "held": held}),
                Err(e) => json!({"device": d, "error": e.to_string()}),
            };
            if tx.send(Event::default().event("manual").data(data.to_string())).await.is_err() {
                break;
            }
        }
    }
    s.sessions.close(&session);
}
