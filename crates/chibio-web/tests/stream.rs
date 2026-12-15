//! `/api/v2/stream`, `/api/v2/state` and the reactor aggregate against a real
//! datalogger (fed as the reactors and the supervisor feed it) and fake
//! supervisor and reactor processes.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use chibio_api::vars::Value;
use common::*;
use serde_json::json;

const WAIT: Duration = Duration::from_secs(5);

/// Waits for `cond` without blocking the runtime's workers for long.
async fn eventually(what: &str, mut cond: impl FnMut() -> bool) {
    let t = tokio::time::Instant::now();
    while !cond() {
        assert!(t.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn seqs(u: &serde_json::Value) -> Vec<u64> {
    u["updates"].as_array().unwrap().iter().map(|r| r["seq"].as_u64().unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_then_deltas() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    let (ev, snap) = c.next(WAIT).await;
    assert_eq!(ev, "snapshot");
    assert_eq!(snap["health"]["time"]["trust"], "synced");
    assert!(snap["health_error"].is_null());
    let r = &snap["reactors"][A];
    assert_eq!(r["entry"]["slot"], "M0");
    assert_eq!(r["status"]["device_id"], A);
    assert!(r["status_error"].is_null());
    assert!(r["vars"]["vars"].as_array().unwrap().len() > 10);
    assert_eq!(r["updates"].as_array().unwrap().len(), 5);
    assert_eq!(r["updates"][0], json!({"seq": 1, "t_exp": 1.0, "t_tentative": false, "name": "od.value", "value": 0.1}));
    assert_eq!(r["last_seq"], 5);
    assert!(snap["reactors"][B].is_object());
    let t0 = snap["tick"].as_u64().unwrap();

    // A changed value arrives as a `values` delta with only that variable.
    s.a.set_value("hw.temp.ir", Value::Float(37.5), 1_796_743_900_000);
    s.publish(s.a.vars_publish(&["hw.temp.ir"]));
    let d = c.next_named("values", WAIT).await;
    assert_eq!(d["device"], A);
    assert!(d["tick"].as_u64().unwrap() > t0);
    let vals = d["values"].as_object().unwrap();
    assert_eq!(vals.len(), 1, "{vals:?}");
    assert_eq!(vals["hw.temp.ir"], json!({"value": 37.5, "updated": 1_796_743_900_000i64}));

    // New values arrive once, in order, as variable updates.
    s.append(A, 6..=8);
    let d = c.next_named("updates", WAIT).await;
    assert_eq!(d["device"], A);
    assert_eq!(d["last_seq"], 8);
    assert_eq!(d["reset"], false);
    assert_eq!(d["updates"][0]["name"], "od.value");
    assert_eq!(seqs(&d), vec![6, 7, 8]);

    // A status brings a `reactor` event (when it changed) and the clock.
    s.a.st.lock().unwrap().alerts.push("hot".into());
    s.publish(s.a.status_publish());
    let d = c.next_named("reactor", WAIT).await;
    assert_eq!(d["status"]["alerts"], json!(["hot"]));
    let d = c.next_named("clock", WAIT).await;
    assert!(d["now"].is_number());

    // Nothing polls the reactors.
    let st = s.a.st.lock().unwrap();
    assert_eq!((st.status_calls, st.variables_calls), (0, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn unchanged_state_sends_only_clock() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    assert_eq!(c.next(WAIT).await.0, "snapshot");
    // The same health and the same states again: nothing but the clock.
    s.publish_system();
    s.publish(s.a.state_publish());
    s.publish(s.b.state_publish());
    s.publish_system();
    for _ in 0..2 {
        let (ev, d) = c.next(WAIT).await;
        assert_eq!(ev, "clock", "{d}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn updates_reset_at_new_experiment() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    // A new experiment: `seq` starts again.
    let (st, _) = s.post("/api/v2/experiments", Some(json!({"name": "next"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    s.append(A, 1..=2);
    let d = c.next_named("updates", WAIT).await;
    assert_eq!((d["device"].as_str(), d["reset"].as_bool()), (Some(A), Some(true)));
    let d = c.next_named("updates", WAIT).await;
    assert_eq!((d["reset"].as_bool(), seqs(&d)), (Some(false), vec![1, 2]));
}

#[tokio::test(flavor = "multi_thread")]
async fn one_subscription_however_many_clients() {
    let s = Stack::new();
    let mut clients = vec![];
    for _ in 0..5 {
        clients.push(Sse::open(&s, "/api/v2/stream").await);
    }
    for c in &mut clients {
        c.next_named("snapshot", WAIT).await;
    }
    assert_eq!(s.datalogger().health().subscribers, 1);
    s.append(A, 6..=6);
    for c in &mut clients {
        assert_eq!(seqs(&c.next_named("updates", WAIT).await), vec![6]);
    }
    assert_eq!(s.state.live.connects(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn live_thread_lingers_then_stops_and_restarts() {
    let s = Stack::new();
    assert!(!s.state.live.running());
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    assert!(s.state.live.running());
    drop(c);
    // A reload within the linger time keeps the thread and its subscription.
    tokio::time::sleep(LINGER / 3).await;
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    assert_eq!(s.state.live.connects(), 1);
    drop(c);
    eventually("the live thread to stop", || !s.state.live.running()).await;
    eventually("the subscription to end", || s.datalogger().health().subscribers == 0).await;

    // A new client gets fresh state.
    s.a.set_value("hw.temp.ir", Value::Float(33.0), 1_796_743_900_000);
    s.publish(s.a.vars_publish(&["hw.temp.ir"]));
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    let snap = c.next_named("snapshot", WAIT).await;
    let ir = snap["reactors"][A]["vars"]["vars"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["meta"]["name"] == "hw.temp.ir")
        .unwrap()["value"]
        .clone();
    assert_eq!(ir, 33.0);
    assert!(s.state.live.running());
}

#[tokio::test(flavor = "multi_thread")]
async fn reactor_link_down_is_reported_and_gone_reactors_announced() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    // B's reactor process lost its link to the datalogger: its state is stale.
    s.datalogger().set_connected(&dev(B), false);
    let d = loop {
        let d = c.next_named("reactor", WAIT).await;
        if d["device"] == B {
            break d;
        }
    };
    assert!(d["status"].is_null());
    assert_eq!(d["status_error"]["kind"], "unavailable");
    // The other reactor keeps working.
    s.a.set_value("hw.temp.ir", Value::Float(31.0), 1_796_743_900_000);
    s.publish(s.a.vars_publish(&["hw.temp.ir"]));
    assert_eq!(c.next_named("values", WAIT).await["device"], A);
    // Back: its next publish (a whole state, as after a reconnect).
    s.publish(s.b.state_publish());
    let d = loop {
        let d = c.next_named("reactor", WAIT).await;
        if d["device"] == B {
            break d;
        }
    };
    assert_eq!(d["status"]["device_id"], B);

    s.sup.st.lock().unwrap().entries.remove(1);
    s.publish_system();
    let d = c.next_named("gone", WAIT).await;
    assert_eq!(d["device"], B);
}

#[tokio::test(flavor = "multi_thread")]
async fn state_without_stream() {
    let s = Stack::new();
    let (st, snap) = s.get("/api/v2/state").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(snap["reactors"][B]["entry"]["slot"], "M2");
    assert_eq!(snap["reactors"][A]["last_seq"], 5);
    assert_eq!(snap["reactors"][A]["status"]["device_id"], A);
    assert!(snap["reactors"][A]["vars"]["vars"].as_array().unwrap().len() > 10);
    assert!(!s.state.live.running(), "a one-off state does not start the live thread");
    eventually("the one-off subscription to end", || s.datalogger().health().subscribers == 0).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn datalogger_unreachable_is_shown_then_recovered() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    s.stop_datalogger();
    // While it is down the page is told.
    let d = c.next_named("system", WAIT).await;
    assert_eq!(d["error"]["kind"], "unavailable", "{d}");
    assert!(s.state.live.running());
    s.start_datalogger();
    // Back: the error goes (the supervisor's health is there again).
    let d = c.next_named("system", WAIT).await;
    assert!(d["error"].is_null(), "{d}");
    assert_eq!(d["health"]["time"]["trust"], "synced");
}

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_after_the_datalogger_restarts() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    s.commit();
    s.append(A, 6..=8);
    assert_eq!(seqs(&c.next_named("updates", WAIT).await), vec![6, 7, 8]);
    // 6..=8 were not committed: lost with the restart (a marked gap).
    s.restart_datalogger();
    // Every device starts again.
    let mut reset = std::collections::BTreeSet::new();
    while reset.len() < 2 {
        let d = c.next_named("updates", WAIT).await;
        assert_eq!(d["reset"], true, "{d}");
        reset.insert(d["device"].as_str().unwrap().to_string());
    }
    // The reactor goes on; its records arrive again.
    s.append(A, 9..=10);
    let d = c.next_named("updates", WAIT).await;
    assert_eq!((d["reset"].as_bool(), seqs(&d)), (Some(false), vec![9, 10]));
    assert!(s.state.live.connects() >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_live_thread_is_dropped_and_catches_up() {
    const N: u64 = 5000;
    // Room for the opening (two reactors' whole state), not for the flood.
    let s = Stack::with_stream_buffer(64 * 1024);
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    // The live thread stops reading; the datalogger drops it.
    s.state.live.pause(true);
    s.append(A, 6..=N);
    eventually("the slow subscriber dropped", || s.datalogger().health().subscribers == 0).await;
    s.state.live.pause(false);
    // It reads what it had, listens again after its last record, and the
    // page gets every record once, in order, without a reset.
    let mut got: Vec<u64> = vec![];
    while got.last() != Some(&N) {
        let d = c.next_named("updates", WAIT).await;
        assert_eq!(d["reset"], false, "{d}");
        got.extend(seqs(&d));
    }
    assert_eq!(got, (6..=N).collect::<Vec<_>>());
    assert!(s.state.live.connects() >= 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn reactor_aggregate() {
    let s = Stack::new();
    let (st, r) = s.get(&format!("/api/v2/reactors/{A}")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["device_id"], A);
    assert_eq!(r["status"]["device_id"], A);
    assert!(r["variables"]["vars"].as_array().unwrap().len() > 10);

    s.stop_reactor(B);
    tokio::time::sleep(Duration::from_millis(1100)).await; // entry cache TTL
    let (st, r) = s.get(&format!("/api/v2/reactors/{B}")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["status_error"]["kind"], "unavailable");
    assert!(r["variables"].is_null());
}

/// Manual control: the stream's session writes raw variables, is renewed
/// while the connection is open (with `manual` events telling what it holds)
/// and no longer once it is closed.
#[tokio::test(flavor = "multi_thread")]
async fn manual_session_per_connection() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    assert!(c.session.starts_with("web-"), "{}", c.session);
    let url = |n: &str| format!("/api/v2/reactors/{A}/manual/{n}");

    // A free raw resource; Int coerces to Float; the session owns it.
    let (st, r) = s.put(&url("hw.led_a.level"), serde_json::json!({"session": c.session, "value": 1})).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r, serde_json::json!({"name": "hw.led_a.level", "value": 1.0}));
    assert_eq!(s.a.owner("hw.led_a.level").to_string(), format!("manual:{}", c.session));

    // A script's resource: "controlled by script:chemostat"; a non-raw variable: invalid.
    let (st, e) = s.put(&url("hw.stir.level"), serde_json::json!({"session": c.session, "value": 0.5})).await;
    assert_eq!((st, e["error"]["owner"].as_str().unwrap()), (StatusCode::CONFLICT, "script:chemostat"));
    let (st, _) = s.put(&url("thermostat.target"), serde_json::json!({"session": c.session, "value": 30})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Another connection's session cannot take it.
    let other = Sse::open(&s, "/api/v2/stream").await;
    assert_ne!(other.session, c.session);
    let (st, e) = s.put(&url("hw.led_a.level"), serde_json::json!({"session": other.session, "value": 0.5})).await;
    assert_eq!(st, StatusCode::CONFLICT, "{e}");
    drop(other);

    // Renewed while open; the page is told what the session holds.
    // (A renewal may run between registering the session and the write
    // landing: wait for one that reports the output.)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let m = c.next_named("manual", deadline.saturating_duration_since(tokio::time::Instant::now())).await;
        assert_eq!(m["device"], A);
        if m["held"] == serde_json::json!(["led_a"]) {
            break;
        }
    }
    let ka = format!("keepalive {}", c.session);
    assert!(s.a.log().contains(&ka));

    // Release (with the session).
    let (st, _) = s.post(&format!("/api/v2/reactors/{A}/release/led_a"), Some(serde_json::json!({"session": c.session}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s.a.owner("hw.led_a.level").to_string(), "none");

    // Closed: no more renewals, and the session can no longer write.
    let session = c.session.clone();
    drop(c);
    tokio::time::sleep(Duration::from_millis(3500)).await;
    let n = s.a.log().iter().filter(|l| **l == ka).count();
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(s.a.log().iter().filter(|l| **l == ka).count(), n, "renewed after the connection closed");
    let (st, _) = s.put(&url("hw.led_a.level"), serde_json::json!({"session": session, "value": 1})).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(s.state.sessions.len(), 0);
}

/// The manager killed while the web streams: the stream goes on (it reads
/// the datalogger), commands fail with `unavailable` until a new manager
/// runs, then work again.
#[tokio::test(flavor = "multi_thread")]
async fn the_manager_killed_while_streaming() {
    let s = Stack::new();
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", WAIT).await;
    let uri = format!("/api/v2/reactors/{A}/variables");
    assert_eq!(s.get(&uri).await.0, StatusCode::OK);

    s.stop_manager();
    s.a.set_value("hw.temp.ir", Value::Float(36.0), 1_796_743_900_000);
    s.publish(s.a.vars_publish(&["hw.temp.ir"]));
    assert_eq!(c.next_named("values", WAIT).await["device"], A);
    s.append(A, 6..=7);
    assert_eq!(seqs(&c.next_named("updates", WAIT).await), vec![6, 7]);
    let (st, e) = s.get(&uri).await;
    assert_eq!((st, e["error"]["kind"].as_str()), (StatusCode::SERVICE_UNAVAILABLE, Some("unavailable")), "{e}");

    s.start_manager();
    let (st, v) = s.get(&uri).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    s.append(A, 8..=8);
    assert_eq!(seqs(&c.next_named("updates", WAIT).await), vec![8]);
}
