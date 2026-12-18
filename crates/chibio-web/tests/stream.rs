//! The live stream: the manager's `watch_next` items as SSE.

mod common;

use std::time::Duration;

use common::*;

const WAIT: Duration = Duration::from_secs(15);

/// The next `items` event with an item that passes `f`.
async fn item(sse: &mut Sse, f: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let d = sse.next_named("items", left).await;
        assert!(d["now"].is_i64(), "{d}");
        if let Some(i) = d["items"].as_array().unwrap().iter().find(|i| f(i)) {
            return i.clone();
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_state_then_changes() {
    let s = Stack::new();
    let a = s.stream(A);
    send_state(&a, &[("var/x", 1.0.into())], 1);
    s.flush();
    // Until the manager has it (its datalogger subscription lags the
    // flush): a stream opened before gets A's state later, as a change.
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        let (_, d) = s.get("/api/v2/state").await;
        if d["items"].as_array().is_some_and(|v| v.iter().any(|i| i["kind"] == "state" && i["device"] == A)) {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "the manager never got A's state: {d}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut sse = Sse::open(&s, "/api/v2/stream").await;
    assert!(!sse.session.is_empty());
    let st = item(&mut sse, |i| i["kind"] == "state" && i["device"] == A).await;
    assert_eq!(st["full"], true);
    assert_eq!(st["entries"][0]["key"], "var/x");
    // A change: one state item with it.
    send_state(&a, &[("var/x", 2.0.into())], 10);
    s.flush();
    let st = item(&mut sse, |i| i["kind"] == "state" && i["device"] == A).await;
    assert_eq!((st["full"].as_bool(), st["entries"][0]["value"].as_f64()), (Some(false), Some(2.0)));
    // The system state.
    let sys = s.system_stream();
    let v = chibio_api::stream::PlainValue::Map([("trusted".to_string(), true.into())].into());
    sys.send("time", chibio_cq::services::datalogger::Batch::default(), &mut || {
        vec![chibio_api::stream::Entry::set("system/time", v.clone()).at(1)]
    });
    s.flush();
    item(&mut sse, |i| i["kind"] == "system" && i["entries"].as_array().unwrap().iter().any(|e| e["key"] == "system/time")).await;

    // The whole state at once.
    let (st, d) = s.get("/api/v2/state").await;
    assert_eq!(st, axum::http::StatusCode::OK);
    assert!(d["items"].as_array().unwrap().iter().any(|i| i["kind"] == "state" && i["device"] == A), "{d}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_manager_down_then_back() {
    let s = Stack::new();
    let mut sse = Sse::open(&s, "/api/v2/stream").await;
    // Until the manager's datalogger subscription is up: before, the
    // manager's next epoch (when it comes up) would send a `reset` of its
    // own, which `next_named("down")` below would skip.
    item(&mut sse, |i| i["kind"] == "datalogger" && i["up"] == true).await;
    s.stop_manager();
    let d = sse.next_named("down", WAIT).await;
    assert!(d["error"]["kind"].is_string(), "{d}");
    s.start_manager();
    // A new epoch: start again.
    sse.next_named("reset", WAIT).await;
    let d = sse.next_named("items", WAIT).await;
    assert!(d["items"].as_array().unwrap().iter().any(|i| i["kind"] == "datalogger"), "{d}");
}

#[tokio::test(flavor = "multi_thread")]
async fn many_streams() {
    let s = Stack::new();
    let mut all = Vec::new();
    for _ in 0..40 {
        all.push(Sse::open(&s, "/api/v2/stream").await);
    }
    for sse in &mut all {
        sse.next_named("items", WAIT).await;
    }
    let a = s.stream(A);
    send_state(&a, &[("var/y", 3.0.into())], 1);
    s.flush();
    for sse in &mut all {
        item(sse, |i| i["kind"] == "state" && i["device"] == A).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_control_needs_the_session() {
    let s = Stack::new();
    let (st, e) = s.put(&format!("/api/v2/reactors/{A}/manual/hw.heater.duty"), serde_json::json!({"session": "nope", "value": 0.1})).await;
    assert_eq!(st, axum::http::StatusCode::CONFLICT, "{e}");
    let mut sse = Sse::open(&s, "/api/v2/stream").await;
    let session = sse.session.clone();
    let (st, v) = s.put(&format!("/api/v2/reactors/{A}/manual/hw.heater.duty"), serde_json::json!({"session": session, "value": 0.1})).await;
    assert_eq!(st, axum::http::StatusCode::OK, "{v}");
    // The keep-alive tells the page what it holds.
    let d = sse.next_named("manual", WAIT).await;
    assert_eq!(d["held"][0], "hw.heater");
}
