//! `/api/v2` against the real manager and datalogger, fake reactor
//! processes and a fake supervisor.

mod common;

use std::time::Duration;

use axum::http::StatusCode;
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn errors() {
    let s = Stack::new();
    let (st, e) = s.get("/api/v2/nope").await;
    assert_eq!((st, e["error"]["kind"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
    let (st, e) = s.put("/api/v2/reactors/bad%20id/variables/thermostat.target", json!({"value": 30.0})).await;
    assert_eq!((st, e["error"]["kind"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_argument")));
}

#[tokio::test(flavor = "multi_thread")]
async fn set_variable_and_error_mapping() {
    let s = Stack::new();
    let (st, v) = s.put(&format!("/api/v2/reactors/{A}/variables/thermostat.target"), json!({"value": 30.0})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v, json!({"name": "thermostat.target", "value": 30.0}));
    assert_eq!(s.reactor(A).log(), ["set_value var/thermostat.target Float(30.0)"]);

    *s.reactor(A).refuse.lock().unwrap() =
        Some(chibio_api::control::ControlError::OutOfRange { name: "thermostat.target".into(), value: 99.0, min: Some(0.0), max: Some(50.0), unit: None });
    let (st, e) = s.put(&format!("/api/v2/reactors/{A}/variables/thermostat.target"), json!({"value": 99.0})).await;
    assert!(st.is_client_error(), "{st} {e}");
    assert_eq!(e["error"]["kind"], "out_of_range");
    let (st, _) = s.put(&format!("/api/v2/reactors/{A}/variables/bad%20name"), json!({"value": 1})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn scripts_and_supervisor_actions() {
    let s = Stack::new();
    for (path, call) in [("scripts/od/activate", "activate_script od"), ("scripts/od/deactivate", "deactivate_script od"), ("all_off", "deactivate_all")] {
        let (st, v) = s.post(&format!("/api/v2/reactors/{A}/{path}"), None).await;
        assert_eq!(st, StatusCode::OK, "{path}: {v}");
        assert_eq!(s.reactor(A).log().last().unwrap(), call);
    }
    for (path, call) in [("restart", "restart_reactor"), ("reset_fault", "reset_fault"), ("reset_heater_lock", "reset_heater_lock")] {
        let (st, _) = s.post(&format!("/api/v2/reactors/{B}/{path}"), None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(s.sup.log().last().unwrap(), &format!("{call} {B}"));
    }
    let (st, _) = s.post("/api/v2/rescan", None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, t) = s.get("/api/v2/time").await;
    assert_eq!((st, t["trust"].as_str()), (StatusCode::OK, Some("synced")));
    let (st, t) = s.post("/api/v2/time/confirm", Some(json!({"now": 1_800_000_000_000i64}))).await;
    assert_eq!((st, t["trust"].as_str()), (StatusCode::OK, Some("user_confirmed")));
    let (st, lib) = s.get(&format!("/api/v2/reactors/{A}/library")).await;
    assert_eq!(st, StatusCode::OK);
    assert!(lib.as_array().unwrap().iter().any(|l| l["name"] == "thermostat"), "{lib}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_experiment_flow() {
    let s = Stack::new();
    let (st, e) = s.post(&format!("/api/v2/reactors/{A}/join"), None).await;
    assert_eq!(e["error"]["kind"], "no_experiment", "{st} {e}");

    let (st, e) = s.post("/api/v2/experiments", Some(json!({"name": "web test", "confirm_time": null, "default_config": null}))).await;
    assert_eq!(st, StatusCode::CREATED, "{e}");
    let folder = e["folder"].as_str().unwrap().to_string();
    let (_, list) = s.get("/api/v2/experiments").await;
    assert_eq!(list[0]["folder"], folder.as_str());
    assert_eq!(list[0]["condition"], "current");
    let (_, cur) = s.get("/api/v2/experiments/current").await;
    assert_eq!(cur["folder"], folder.as_str());
    // A device joins in the background (the fake refuses: the manager
    // retries; the call itself is accepted).
    let (st, v) = s.post(&format!("/api/v2/reactors/{A}/join"), None).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    // The experiment's copy of the library, and adding one of its scripts
    // (refused: the fake reactor has not joined).
    let (st, scripts) = s.get("/api/v2/experiments/current/scripts").await;
    assert_eq!(st, StatusCode::OK, "{scripts}");
    let zz = scripts.as_array().unwrap().iter().find(|l| l["name"] == "zigzag").unwrap_or_else(|| panic!("{scripts}"));
    assert_eq!(zz["path"], "std/zigzag.rhai");
    let (st, e) = s.post(&format!("/api/v2/reactors/{A}/scripts"), Some(json!({"name": "zigzag", "path": "std/zigzag.rhai"}))).await;
    assert_eq!((st.is_client_error(), e["error"]["kind"].as_str()), (true, Some("invalid_state")), "{st} {e}");
    let (st, _) = s.put(&format!("/api/v2/reactors/{A}/name"), json!({"name": "left"})).await;
    assert_eq!(st, StatusCode::OK);
    let (st, n) = s.put("/api/v2/experiments/current/notes", json!({"notes": "hello"})).await;
    assert_eq!((st, n["notes"].as_str()), (StatusCode::OK, Some("hello")));
    let (st, st_) = s.get("/api/v2/experiments/current/state").await;
    assert_eq!(st, StatusCode::OK, "{st_}");
    // History: one empty series per name (nothing recorded).
    let (st, h) = s.get(&format!("/api/v2/experiments/current/history?device={A}&names=a,b&from=0&to=100")).await;
    assert_eq!(st, StatusCode::OK, "{h}");
    assert_eq!(h["series"].as_array().unwrap().len(), 2);
    let (st, e) = s.get(&format!("/api/v2/experiments/current/history?device={A}&names=")).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{e}");
    for points in [0, 10_001, u32::MAX] {
        let (st, e) = s.get(&format!("/api/v2/experiments/current/history?device={A}&names=a&points={points}")).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{e}");
    }
    // The archive.
    let (st, zip) = s.raw("GET", &format!("/api/v2/experiments/{folder}/data.zip"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(&zip[..2], b"PK");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(zip.to_vec())).unwrap();
    let mut csv = String::new();
    std::io::Read::read_to_string(&mut archive.by_name(&format!("{folder}/left.csv")).unwrap(), &mut csv).unwrap();
    assert!(csv.starts_with("reactor,device_id,seq,"), "{csv}");
    assert!(archive.by_name(&format!("{folder}/settings.json")).is_ok());
    // Only past experiments are deleted.
    let (st, _) = s.call("DELETE", &format!("/api/v2/experiments/{folder}"), None).await;
    assert!(st.is_client_error());
    let (st, e) = s.post("/api/v2/experiments/current/end", None).await;
    assert_eq!(st, StatusCode::OK, "{e}");
    let (st, _) = s.get("/api/v2/experiments/current").await;
    assert_eq!(st, StatusCode::OK);
    let (st, e) = s.call("DELETE", &format!("/api/v2/experiments/{folder}"), None).await;
    assert_eq!(st, StatusCode::OK, "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn many_concurrent_requests_stay_under_the_rpc_limit() {
    let s = std::sync::Arc::new(Stack::new());
    *s.reactor(A).delay.lock().unwrap() = Duration::from_millis(50);
    let calls: Vec<_> = (0..60)
        .map(|i| {
            let s = s.clone();
            tokio::spawn(async move {
                s.post(&format!("/api/v2/reactors/{A}/scripts/s{i}/activate"), None).await
            })
        })
        .collect();
    for c in calls {
        let (st, v) = c.await.unwrap();
        assert!(st == StatusCode::OK || v["error"]["kind"] == "unavailable", "{st} {v}");
    }
    // The urgent lane does not wait behind them.
    let t = std::time::Instant::now();
    let (st, _) = s.post(&format!("/api/v2/reactors/{A}/all_off"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
}

#[tokio::test(flavor = "multi_thread")]
async fn logs_pages_and_follows() {
    let s = Stack::new();
    for i in 0..5 {
        let prio = if i == 3 { "3" } else { "6" };
        s.journal.push(1000 + i, &[
            ("_SYSTEMD_UNIT", "chibiosq.service"),
            ("SYSLOG_IDENTIFIER", "chibio-reactor"),
            ("DEVICE", A),
            ("SCRIPT", "thermostat"),
            ("PRIORITY", prio),
            ("MESSAGE", &format!("m{i}")),
        ]);
    }
    s.journal.push(2000, &[("_SYSTEMD_UNIT", "ssh.service"), ("SYSLOG_IDENTIFIER", "sshd"), ("MESSAGE", "login")]);
    let (st, p) = s.get("/api/v2/logs?limit=2").await;
    assert_eq!(st, StatusCode::OK, "{p}");
    let msgs = |p: &serde_json::Value| p["entries"].as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert_eq!(msgs(&p), ["m3", "m4"]);
    assert_eq!(p["entries"][1]["device"], A);
    assert_eq!(p["entries"][1]["process"], "chibio-reactor");
    let older = p["older"].as_str().unwrap().to_string();
    let (_, p2) = s.get(&format!("/api/v2/logs?limit=10&cursor={older}")).await;
    assert_eq!(msgs(&p2), ["m0", "m1", "m2"]);
    assert!(p2["older"].is_null());
    let (_, p) = s.get("/api/v2/logs?max_priority=4&script=thermostat").await;
    assert_eq!(msgs(&p), ["m3"]);
    let (_, p) = s.get("/api/v2/logs?scope=all&process=sshd").await;
    assert_eq!(msgs(&p), ["login"]);
    let (st, _) = s.get("/api/v2/logs?scope=nope").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // Follow: a long poll that an entry ends.
    let (_, first) = s.get("/api/v2/logs?limit=1").await;
    let newer = first["newer"].as_str().unwrap().to_string();
    let j = s.journal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        j.push(3000, &[("_SYSTEMD_UNIT", "chibiosq-web.service"), ("SYSLOG_IDENTIFIER", "chibio-web"), ("MESSAGE", "new")]);
    });
    let (st, p) = s.get(&format!("/api/v2/logs?direction=newer&cursor={newer}&wait_ms=5000")).await;
    assert_eq!(st, StatusCode::OK, "{p}");
    assert_eq!(msgs(&p), ["new"]);
}

/// System → Default Settings: `GET /defaults` lists the settings of the
/// library's scripts (inputs and bidirectional variables only) with their
/// system defaults; `PUT /defaults/{name}` sets one (`null` removes it)
/// through the manager, which refuses what is not a setting.
#[tokio::test(flavor = "multi_thread")]
async fn default_settings() {
    let s = Stack::new();
    let row = |rows: &serde_json::Value, name: &str| rows.as_array().unwrap().iter().find(|r| r["meta"]["name"] == name).cloned();
    let (st, rows) = s.get("/api/v2/defaults").await;
    assert_eq!(st, StatusCode::OK, "{rows}");
    let flow = row(&rows, "chemostat.flow").expect("chemostat.flow is a setting");
    assert_eq!(flow["script"], "chemostat");
    assert_eq!(flow["meta"]["label"], "Flow rate when pumping");
    assert_eq!(flow["meta"]["default"], 4.0);
    assert!(flow["value"].is_null());
    assert!(row(&rows, "od.value").is_none(), "an output is no setting");
    assert!(row(&rows, "od.calibrate").is_none(), "an event is no setting");

    let (st, v) = s.put("/api/v2/defaults/chemostat.flow", json!({"value": 3.5})).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    let (_, rows) = s.get("/api/v2/defaults").await;
    assert_eq!(row(&rows, "chemostat.flow").unwrap()["value"], 3.5);

    let (st, e) = s.put("/api/v2/defaults/chemostat.flow", json!({"value": 99.0})).await;
    assert_eq!((st, e["error"]["kind"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_argument")), "{e}");
    let (st, _) = s.put("/api/v2/defaults/od.value", json!({"value": 1.0})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = s.put("/api/v2/defaults/bad%20name", json!({"value": 1.0})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = s.put("/api/v2/defaults/chemostat.flow", json!({"value": null})).await;
    assert_eq!(st, StatusCode::OK);
    let (_, rows) = s.get("/api/v2/defaults").await;
    assert!(row(&rows, "chemostat.flow").unwrap()["value"].is_null());
}
