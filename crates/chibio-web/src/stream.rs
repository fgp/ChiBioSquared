//! The live stream (`GET /api/v2/stream`, docs/design.md, "`chibio-web`") and the
//! state snapshot it starts from (`GET /api/v2/state`).
//!
//! **One subscription for all browsers.** The first client starts the live
//! thread ([`crate::live`]); it subscribes to the datalogger, keeps the
//! current state, and broadcasts what changed. However many browsers are
//! connected, the datalogger sees one subscriber, and nothing polls the
//! reactors or the supervisor.
//!
//! **Protocol** (Server-Sent Events; every `data` is JSON with a `tick`):
//!
//! | `event` | `data` |
//! |---|---|
//! | `snapshot` | the whole state ([`Snapshot`]): first message, and again after a resync |
//! | `system` | `{tick, health, error}` — supervisor health (from the datalogger), when it changed; `error`: the datalogger can't be reached |
//! | `reactor` | `{tick, device, entry, status, status_error}` — when it changed; `status` is `null` while the reactor's link to the datalogger is down |
//! | `vars` | `{tick, device, vars}` — full variable snapshot (the set or metadata changed) |
//! | `values` | `{tick, device, version, values: {name: {value, updated}}}` — changed values only |
//! | `updates` | `{tick, device, updates: [{seq, t_exp, t_tentative, name, value}], last_seq, reset}` — new recorded values in `seq` order; they continue a history whose `last_seq` is below theirs; `reset`: start again (new experiment, the datalogger restarted, or the live thread fell behind its window): drop the old ones and reload the history |
//! | `gone` | `{tick, device}` — the reactor left the supervisor's list |
//! | `clock` | `{tick, now, t_exp: {device: s}}` — the fast-moving numbers, when the supervisor's health or a reactor's status arrives |
//! | `session`, `manual` | this connection's manual-control session ([`crate::manual`]) |
//!
//! `system` and `reactor` are compared without their counters and clocks
//! (uptimes, `time.now`, `t_exp`, watchdog kicks, …) and are sent at least
//! every [`crate::live::REFRESH`] anyway (when anything arrives).
//!
//! A client that falls behind (the broadcast buffer overflowed) gets a new
//! `snapshot`; messages with a `tick` up to the snapshot's are then skipped,
//! so nothing is applied twice.

use std::convert::Infallible;
use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::response::sse::{Event, KeepAlive, Sse};
use futures::Stream;
use serde_json::json;
use tokio::sync::{broadcast, mpsc};

use crate::AppState;
use crate::error::ApiResult;
pub use crate::live::{ReactorSnap, Snapshot};

/// The current state without streaming: the live thread's if it runs, else
/// a one-off read from the datalogger.
pub async fn current(state: &AppState) -> Snapshot {
    if let Some(s) = state.live.snapshot() {
        return s;
    }
    let socket = state.live.socket().to_path_buf();
    tokio::task::spawn_blocking(move || crate::live::one_off(&socket)).await.unwrap_or_default()
}

// --- the endpoints ---------------------------------------------------------

/// `GET /api/v2/state`.
pub async fn get_state(State(s): State<Arc<AppState>>) -> ApiResult<Json<Snapshot>> {
    Ok(Json(current(&s).await))
}

/// `GET /api/v2/stream`.
pub async fn get_stream(State(s): State<Arc<AppState>>) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let (tx, rx) = mpsc::channel::<Event>(64);
    let (client, mut sub, snap) = s.live.subscribe();
    // This connection's manual-control session: told to the page first,
    // renewed while the connection is open.
    let session = s.sessions.open();
    let _ = tx.try_send(Event::default().event("session").data(json!({"session": session}).to_string()));
    tokio::spawn(keep_session_alive(s.clone(), session, tx.clone()));
    let state = s.clone();
    tokio::spawn(async move {
        // Counts as a client of the live thread while this task runs.
        let _client = client;
        let mut seen = 0u64;
        if let Some(snap) = snap {
            seen = snap.tick;
            if tx.send(Event::default().event("snapshot").data(json!(snap).to_string())).await.is_err() {
                return;
            }
        }
        loop {
            // A quiet stream must still notice a closed connection, or the
            // live thread would never see its last client leave.
            let m = tokio::select! {
                _ = tx.closed() => return,
                m = sub.recv() => m,
            };
            match m {
                Ok(m) => {
                    // Before the first snapshot only a snapshot is useful.
                    if (seen == 0 && m.event != "snapshot") || (m.tick <= seen && m.event != "snapshot") {
                        continue;
                    }
                    if m.event == "snapshot" {
                        if seen != 0 && m.tick <= seen {
                            continue;
                        }
                        seen = m.tick.max(1);
                    }
                    if tx.send(Event::default().event(m.event).data(m.data.as_str())).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    if let Some(snap) = state.live.snapshot() {
                        seen = snap.tick.max(1);
                        if tx.send(Event::default().event("snapshot").data(json!(snap).to_string())).await.is_err() {
                            return;
                        }
                    }
                }
                Err(broadcast::error::RecvError::Closed) => return,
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
