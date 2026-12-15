//! `/api/v2` against fake supervisor and reactor processes behind the real
//! manager.

mod common;

use axum::http::StatusCode;
use common::*;
use serde_json::json;

#[tokio::test(flavor = "multi_thread")]
async fn health_and_reactors() {
    let s = Stack::new();
    let (st, h) = s.get("/api/v2/health").await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h["time"]["trust"], "synced");
    assert_eq!(h["reactors"].as_array().unwrap().len(), 2);

    let (st, list) = s.get("/api/v2/reactors").await;
    assert_eq!(st, StatusCode::OK);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["device_id"], A);
    assert_eq!(list[0]["slot"], "M0");
    assert_eq!(list[0]["status"]["run_state"]["state"], "idle");
    assert_eq!(list[0]["status"]["scripts"][0]["name"], "thermostat");
    assert!(list[0]["status_error"].is_null());
    assert_eq!(list[1]["slot"], "M2");

    let (st, one) = s.get(&format!("/api/v2/reactors/{B}")).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(one["device_id"], B);
    assert_eq!(one["status"]["joined"], false);

    let (st, e) = s.get("/api/v2/reactors/9999").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(e["error"]["kind"], "not_found");
    let (st, e) = s.get("/api/v2/reactors/bad%20id").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(e["error"]["kind"], "invalid_argument");

    let (st, e) = s.get("/api/v2/nope").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(e["error"]["kind"], "not_found");
}

#[tokio::test(flavor = "multi_thread")]
async fn reactor_process_down_is_reported_not_fatal() {
    let s = Stack::new();
    // B's reactor process stops serving.
    s.stop_reactor(B);
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await; // entry cache TTL
    let (st, list) = s.get("/api/v2/reactors").await;
    assert_eq!(st, StatusCode::OK);
    assert!(list[0]["status"].is_object());
    assert!(list[1]["status"].is_null());
    assert_eq!(list[1]["status_error"]["kind"], "unavailable");
    let (st, e) = s.get(&format!("/api/v2/reactors/{B}/variables")).await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(e["error"]["kind"], "unavailable");
}

#[tokio::test(flavor = "multi_thread")]
async fn variables_with_metadata_and_owners() {
    let s = Stack::new();
    let (st, v) = s.get(&format!("/api/v2/reactors/{A}/variables")).await;
    assert_eq!(st, StatusCode::OK);
    let vars = v["vars"].as_array().unwrap();
    let find = |n: &str| vars.iter().find(|e| e["meta"]["name"] == n).unwrap().clone();
    let t = find("thermostat.target");
    assert_eq!(t["value"], 37.0);
    assert_eq!(t["meta"]["owner"], "script:thermostat");
    assert_eq!(t["meta"]["kind"], "bidirectional");
    assert_eq!(t["meta"]["type"], "float");
    assert_eq!(find("hw.led_a.level")["meta"]["owner"], "none");
    assert_eq!(find("hw.temp.ir")["meta"]["owner"], "runtime");
}

#[tokio::test(flavor = "multi_thread")]
async fn set_variable_and_error_mapping() {
    let s = Stack::new();
    let url = |n: &str| format!("/api/v2/reactors/{A}/variables/{n}");

    // Raw variables are written with manual_set only (tests/stream.rs).
    let (st, e) = s.put(&url("hw.led_a.level"), json!({"value": 1})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::FORBIDDEN, "read_only"));

    let (st, e) = s.put(&url("hw.temp.ir"), json!({"value": 20.0})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::FORBIDDEN, "read_only"));
    let (st, e) = s.put(&url("thermostat.target"), json!({"value": 75.0})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::BAD_REQUEST, "out_of_range"));
    let (st, e) = s.put(&url("thermostat.target"), json!({"value": "warm"})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::BAD_REQUEST, "type_mismatch"));
    let (st, e) = s.put(&url("nope.x"), json!({"value": 1})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::NOT_FOUND, "unknown_variable"));
    let (st, _) = s.put(&url("Bad%20Name"), json!({"value": 1})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = s.put(&url("hw.led_a.level"), json!({"valu": 1})).await;
    assert!(st.is_client_error());

    let (st, r) = s.put(&url("thermostat.target"), json!({"value": 34.5})).await;
    assert_eq!((st, &r["value"]), (StatusCode::OK, &json!(34.5)));
    assert_eq!(s.a.value("thermostat.target"), chibio_api::vars::Value::Float(34.5));
}

#[tokio::test(flavor = "multi_thread")]
async fn release_scripts_join_and_controllers() {
    let s = Stack::new();
    let r = |p: &str| format!("/api/v2/reactors/{A}/{p}");

    // Releasing is a safety action: any session may ask (it is a no-op for
    // what the session does not hold); a body without a session is refused.
    let (st, _) = s.post(&r("release/led_a"), Some(json!({"session": "s1"}))).await;
    assert_eq!(st, StatusCode::OK);
    assert!(s.a.log().contains(&"release s1 led_a".to_string()));
    let (st, _) = s.post(&r("release/led_a"), Some(json!({}))).await;
    assert!(st.is_client_error());

    let (st, sc) = s.get(&r("scripts")).await;
    assert_eq!((st, sc.as_array().unwrap().len()), (StatusCode::OK, 4));
    let (st, state) = s.get(&r("scripts/thermostat/state")).await;
    assert_eq!((st, &state["integral"]), (StatusCode::OK, &json!(0.5)));
    let (st, e) = s.get(&r("scripts/nope/state")).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::NOT_FOUND, "not_found"));

    // Joining needs an experiment.
    let (st, e) = s.post(&r("join"), None).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_experiment"));
    let (st, _) = s.post("/api/v2/experiments", Some(json!({"name": "e1"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    // od without chemostat is refused; a bad body too.
    let cfg = json!({"scripts": [{"name": "od", "path": "std/od.rhai"}]});
    let (st, e) = s.call("POST", &r("join"), Some(cfg)).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::BAD_REQUEST, "invalid_argument"));
    let (st, _) = s.call("POST", &r("join"), Some(json!({"scripts": 3}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    // Empty body: the standard set; everything inactive.
    let (st, _) = s.post(&r("join"), None).await;
    assert_eq!(st, StatusCode::OK);
    let cfg = s.a.configured().unwrap();
    assert_eq!(cfg.scripts.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), ["thermostat", "chemostat", "od", "turbidostat", "zigzag", "fluorescence"]);
    let (_, one) = s.get(&format!("/api/v2/reactors/{A}")).await;
    assert_eq!(one["status"]["run_state"]["state"], "joined");
    assert_eq!(one["status"]["joined"], true);
    assert!(one["status"]["scripts"].as_array().unwrap().iter().all(|x| x["state"]["state"] == "inactive"));
    let (st, e) = s.post(&r("join"), None).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "invalid_state"));

    // Controllers.
    let (st, _) = s.post(&r("scripts/thermostat/activate"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s.a.owner("hw.heater.duty").to_string(), "script:thermostat");
    let (st, _) = s.post(&r("scripts/nope/activate"), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s.post(&r("scripts/thermostat/deactivate"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(s.a.owner("hw.heater.duty").to_string(), "none");
    let (st, _) = s.post(&r("all_off"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(s.a.log().contains(&"all_off".to_string()));
}

#[tokio::test(flavor = "multi_thread")]
async fn names_history_records() {
    let s = Stack::new();
    // Naming needs an experiment.
    let (st, e) = s.put(&format!("/api/v2/reactors/{A}/name"), json!({"name": "R1"})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_experiment"));
    s.post("/api/v2/experiments", Some(json!({"name": "e"}))).await;
    let (st, _) = s.put(&format!("/api/v2/reactors/{A}/name"), json!({"name": "R1"})).await;
    assert_eq!(st, StatusCode::OK);
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let (_, one) = s.get(&format!("/api/v2/reactors/{A}")).await;
    assert_eq!(one["name"], "R1");
    let (st, _) = s.put(&format!("/api/v2/reactors/{A}/name"), json!({"name": null})).await;
    assert_eq!(st, StatusCode::OK);

    // The old per-reactor history and record routes are gone (the UI
    // reads no records).
    for p in ["history", "records"] {
        let (st, _) = s.get(&format!("/api/v2/reactors/{A}/{p}")).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{p}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn measurements() {
    let s = Stack::new();
    let m = format!("/api/v2/reactors/{A}/measure");
    let (st, r) = s.post(&m, Some(json!({"kind": "temperatures"}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["temperatures"]["ir"], 35.5);
    let (_, r) = s.post(&m, Some(json!({"kind": "od", "n": 4}))).await;
    assert_eq!(r["raw"], 30000.0);
    let (_, r) = s
        .post(&m, Some(json!({"kind": "spectrum", "request": {"bands": ["nm410", "CLEAR"], "gain": 10, "steps": 255}})))
        .await;
    assert_eq!(r["spectrum"]["readings"][1]["band"], "CLEAR");
    let (_, r) = s.post(&m, Some(json!({"kind": "fp", "led": "LEDD", "bands": ["CLEAR", "nm510"], "gain": 10}))).await;
    assert_eq!(r["counts"], json!([1000.0, 500.0]));
    let (st, _) = s.post(&m, Some(json!({"kind": "bogus"}))).await;
    assert!(st.is_client_error());

    // The one-shot calibration is gone.
    let (st, _) = s.post(&format!("/api/v2/reactors/{A}/calibrate_od"), Some(json!({"actual_od": 0.5}))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn supervisor_actions() {
    let s = Stack::new();
    let (st, _) = s.post("/api/v2/rescan", None).await;
    assert_eq!(st, StatusCode::OK);
    for what in ["restart", "reset_fault", "reset_heater_lock"] {
        let (st, _) = s.post(&format!("/api/v2/reactors/{A}/{what}"), None).await;
        assert_eq!(st, StatusCode::OK, "{what}");
    }
    let calls = s.sup.calls();
    for c in ["rescan".to_string(), format!("restart {A}"), format!("reset_fault {A}"), format!("reset_heater_lock {A}")] {
        assert!(calls.contains(&c), "{c} in {calls:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn time_confirmation_and_experiment_flow() {
    let s = Stack::with_time(unconfirmed());
    let (st, t) = s.get("/api/v2/time").await;
    assert_eq!((st, t["trust"].as_str().unwrap()), (StatusCode::OK, "unconfirmed"));
    assert!(t["unconfirmed_since"].is_i64());

    // The create dialog must confirm the time while the clock is unconfirmed.
    let (st, e) = s.post("/api/v2/experiments", Some(json!({"name": "growth 1"}))).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "clock_unconfirmed"));

    // Implausible time is rejected by the supervisor.
    let (st, _) = s.post("/api/v2/time/confirm", Some(json!({"now": 5}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, t) = s.post("/api/v2/time/confirm", Some(json!({"now": NOW}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(t["trust"], "user_confirmed");
    assert_eq!(t["last_confirmation"][1], "user");
    let (_, t) = s.get("/api/v2/time").await;
    assert_eq!(t["trust"], "user_confirmed");
    assert!(s.sup.calls().contains(&format!("confirm_time {NOW}")));

    // No current experiment yet.
    let (st, c) = s.get("/api/v2/experiments/current").await;
    assert_eq!((st, c), (StatusCode::OK, json!(null)));

    let (st, e) = s.post("/api/v2/experiments", Some(json!({"name": "growth 1"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(e["name"], "growth 1");
    assert_eq!(e["current"], true);
    assert_eq!(e["folder"], "2026-12-08T15-30-00_growth 1");
    let (_, c) = s.get("/api/v2/experiments/current").await;
    assert_eq!(c["name"], "growth 1");
    let (_, l) = s.get("/api/v2/experiments").await;
    assert_eq!(l.as_array().unwrap().len(), 1);

    // A second one is refused while one is current.
    let (st, e) = s.post("/api/v2/experiments", Some(json!({"name": "again"}))).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "experiment_active"));

    // A reactor joins; ending the experiment releases it.
    let (st, _) = s.post(&format!("/api/v2/reactors/{A}/join"), None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, e) = s.post("/api/v2/experiments/current/end", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(e["ended"].is_i64());
    let (_, one) = s.get(&format!("/api/v2/reactors/{A}")).await;
    assert_eq!(one["status"]["run_state"]["state"], "idle");
    let (st, e) = s.post("/api/v2/experiments/current/end", None).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_experiment"));
    let (_, l) = s.get("/api/v2/experiments").await;
    assert_eq!(l.as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn create_experiment_with_time_in_one_step() {
    let s = Stack::with_time(unconfirmed());
    let cfg = json!({"scripts": [{"name": "od", "path": "std/od.rhai"}]});
    let (st, e) = s.post("/api/v2/experiments", Some(json!({"name": "x", "confirm_time": NOW, "default_config": cfg}))).await;
    assert_eq!(st, StatusCode::CREATED, "{e}");
    assert_eq!(e["default_config"], cfg);
    let (_, t) = s.get("/api/v2/time").await;
    assert_eq!(t["trust"], "user_confirmed");
    let (st, e) = s.post("/api/v2/experiments", Some(json!({}))).await;
    assert!(st.is_client_error(), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn csv_export() {
    let s = Stack::new();
    let (st, _) = s.post("/api/v2/experiments/export", Some(json!({}))).await;
    assert_eq!(st, StatusCode::CONFLICT); // no experiment

    let (_, e) = s.post("/api/v2/experiments", Some(json!({"name": "csv"}))).await;
    let folder = e["folder"].as_str().unwrap().to_string();
    let exp_path = e["path"].as_str().unwrap().to_string();

    let (st, r) = s.post("/api/v2/experiments/export", Some(json!({"devices": [A]}))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(r["files"].as_array().unwrap().len(), 1);
    assert_eq!(r["rows"], 2);

    // Download one device's file, from "current" and by folder name.
    for f in ["current", folder.as_str()] {
        let uri = format!("/api/v2/experiments/{}/export.csv?device={A}", f.replace(' ', "%20"));
        let (st, h, body) = s.raw_h("GET", &uri, None).await;
        assert_eq!(st, StatusCode::OK, "{uri}");
        assert!(String::from_utf8(body).unwrap().starts_with("exp_time,od_measured"));
        assert!(h["content-type"].to_str().unwrap().starts_with("text/csv"));
        assert!(h["content-disposition"].to_str().unwrap().contains(&format!("{A}.csv")));
    }
    // Everything in one archive.
    let (st, h, body) = s.raw_h("GET", "/api/v2/experiments/current/data.zip", None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(h["content-type"], "application/zip");
    assert!(h["content-disposition"].to_str().unwrap().contains(&format!("{folder}.zip")));
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let mut names: Vec<String> = zip.file_names().map(String::from).collect();
    names.sort();
    let mut want = vec![format!("{folder}/{A}.csv"), format!("{folder}/{B}.csv"), format!("{folder}/settings.json")];
    want.extend(COPIED_SCRIPTS.iter().map(|(p, _)| format!("{folder}/scripts/{p}")));
    want.sort();
    assert_eq!(names, want);
    let settings: serde_json::Value =
        serde_json::from_reader(zip.by_name(&format!("{folder}/settings.json")).unwrap()).unwrap();
    assert_eq!(settings["experiment"]["name"], "csv");
    // The experiment's scripts, as copied.
    let entry = |zip: &mut zip::ZipArchive<std::io::Cursor<Vec<u8>>>, p: &str| {
        let mut s = String::new();
        std::io::Read::read_to_string(&mut zip.by_name(&format!("{folder}/scripts/{p}")).unwrap(), &mut s).unwrap();
        s
    };
    for (p, text) in COPIED_SCRIPTS {
        assert_eq!(entry(&mut zip, p), text);
    }

    // A copy that differs from its recorded hash is exported with a warning
    // line on top, a missing one as a placeholder: the export never fails
    // because of them.
    let copy = std::path::Path::new(&exp_path).join("scripts");
    let (mine, thermostat) = (COPIED_SCRIPTS[0], COPIED_SCRIPTS[1]);
    std::fs::write(copy.join(thermostat.0), "// altered\n").unwrap();
    std::fs::remove_file(copy.join(mine.0)).unwrap();
    let (st, _, body) = s.raw_h("GET", "/api/v2/experiments/current/data.zip", None).await;
    assert_eq!(st, StatusCode::OK);
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(body)).unwrap();
    let altered = entry(&mut zip, thermostat.0);
    let header = chibio_store_read::hash_mismatch_header(
        &chibio_store_read::sha256_hex(b"// altered\n"),
        &chibio_store_read::sha256_hex(thermostat.1.as_bytes()),
    );
    assert_eq!(altered, header + "// altered\n");
    let missing = entry(&mut zip, mine.0);
    assert!(missing.starts_with("// MISSING: lab/mine.rhai was copied") && missing.lines().count() == 1, "{missing}");
    // The same text for one script.
    let (st, h, body) = s.raw_h("GET", &format!("/api/v2/experiments/current/scripts/{}", thermostat.0), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(h["content-type"].to_str().unwrap().starts_with("text/plain"));
    assert_eq!(String::from_utf8(body).unwrap(), altered);
    let (st, _) = s.get("/api/v2/experiments/current/scripts/std/none.rhai").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s.get("/api/v2/experiments/nonexistent/data.zip").await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Without a device two files come out: the client must choose.
    let (st, e) = s.get("/api/v2/experiments/current/export.csv").await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::BAD_REQUEST, "invalid_argument"));

    // Previously written files by name; no traversal; other kinds refused.
    let (st, _, body) = s.raw_h("GET", &format!("/api/v2/experiments/current/export/{B}.csv"), None).await;
    assert_eq!(st, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (st, _) = s.get("/api/v2/experiments/current/export/..%2F..%2Fsecret.csv").await;
    assert!(st.is_client_error());
    let (st, _) = s.get("/api/v2/experiments/current/export/passwd").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = s.get("/api/v2/experiments/current/export/missing.csv").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    // Only files the supervisor names are served: a file that merely sits in the export folder is not.
    let planted = std::path::Path::new(&exp_path).join("export").join("planted.csv");
    std::fs::write(&planted, "x\n1\n").unwrap();
    let (st, _) = s.get("/api/v2/experiments/current/export/planted.csv").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s.get("/api/v2/experiments/nonexistent/export.csv?device=1").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// More HTTP requests than the 32-in-flight RPC limit must all succeed
/// (the web service throttles per connection instead of letting the server reject).
#[tokio::test(flavor = "multi_thread")]
async fn many_concurrent_requests_stay_under_the_rpc_limit() {
    let s = Stack::new();
    s.a.st.lock().unwrap().delay = std::time::Duration::from_millis(30);
    let uri = format!("/api/v2/reactors/{A}/variables");
    let futs = (0..80).map(|_| s.get(&uri));
    let results = futures::future::join_all(futs).await;
    for (st, body) in results {
        assert_eq!(st, StatusCode::OK, "{body}");
    }
}

/// Ten slow requests hold every ordinary guard of the reactor connection:
/// "all off" still goes through at once (urgent lane, in the web and in the
/// manager). The slow call is `status`, on a lane of the reactor: a slow
/// inline call (`variables`) would hold the reactor's dispatcher itself,
/// which no real handler does.
#[tokio::test(flavor = "multi_thread")]
async fn stop_does_not_queue_behind_slow_requests() {
    let s = Stack::new();
    s.a.st.lock().unwrap().status_delay = std::time::Duration::from_millis(1500);
    let uri = format!("/api/v2/reactors/{A}/scripts");
    let slow = futures::future::join_all((0..10).map(|_| s.get(&uri)));
    let stop = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let t0 = std::time::Instant::now();
        let r = s.post(&format!("/api/v2/reactors/{A}/all_off"), None).await;
        (r, t0.elapsed())
    };
    let (_, ((st, _), took)) = tokio::join!(slow, stop);
    assert_eq!(st, StatusCode::OK);
    assert!(took < std::time::Duration::from_millis(800), "stop took {took:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_past_experiments_are_deleted() {
    let s = Stack::new();
    let (_, e) = s.post("/api/v2/experiments", Some(json!({"name": "d"}))).await;
    let uri = format!("/api/v2/experiments/{}", urlencode(e["folder"].as_str().unwrap()));
    let (st, _) = s.call("DELETE", &uri, None).await;
    assert_eq!(st, StatusCode::CONFLICT);
    s.post("/api/v2/experiments/current/end", None).await;
    let (st, _) = s.call("DELETE", &uri, None).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = s.call("DELETE", &uri, None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test(flavor = "multi_thread")]
async fn experiment_notes() {
    let s = Stack::new();
    let (st, e) = s.put("/api/v2/experiments/current/notes", json!({"notes": "x"})).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(e["error"]["kind"], "no_experiment");
    let (st, _) = s.post("/api/v2/experiments", Some(json!({"name": "n1"}))).await;
    assert_eq!(st, StatusCode::CREATED);
    let (st, e) = s.put("/api/v2/experiments/current/notes", json!({"notes": "strain A, 37 °C"})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(e["notes"], "strain A, 37 °C");
    let (_, cur) = s.get("/api/v2/experiments/current").await;
    assert_eq!(cur["notes"], "strain A, 37 °C");
    // After the end, by folder.
    let folder = cur["folder"].as_str().unwrap().to_string();
    s.post("/api/v2/experiments/current/end", None).await;
    let (st, e) = s.put(&format!("/api/v2/experiments/{folder}/notes"), json!({"notes": "done"})).await;
    assert_eq!(st, StatusCode::OK, "{e}");
    assert_eq!(e["notes"], "done");
    let (st, _) = s.put("/api/v2/experiments/nope/notes", json!({"notes": ""})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s.put(&format!("/api/v2/experiments/{folder}/notes"), json!({"notes": "x".repeat(70_000)})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test(flavor = "multi_thread")]
async fn experiment_state_comes_from_the_supervisor() {
    let s = Stack::new();
    let (st, e) = s.get("/api/v2/experiments/current/state").await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_experiment"));
    s.post("/api/v2/experiments", Some(json!({"name": "h"}))).await;
    let (st, r) = s.get("/api/v2/experiments/current/state").await;
    assert_eq!((st, r["experiment"]["name"].as_str().unwrap()), (StatusCode::OK, "h"));
    let folder = r["experiment"]["folder"].as_str().unwrap().to_string();
    let (st, _) = s.get(&format!("/api/v2/experiments/{}/state", urlencode(&folder))).await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = s.get("/api/v2/experiments/nope/state").await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// The samples of a history: (number of samples, sum of their values).
fn counted(series: &serde_json::Value) -> (u64, f64) {
    series["points"].as_array().unwrap().iter().fold((0, 0.0), |(n, sum), p| {
        let k = p["n"].as_u64().unwrap();
        (n + k, sum + p["mean"].as_f64().unwrap() * k as f64)
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn experiment_history_from_the_database_and_the_datalogger() {
    let s = Stack::new();
    let h = |q: &str| format!("/api/v2/experiments/{q}");
    let (st, e) = s.get(&h(&format!("current/history?device={A}&names=od.value"))).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_experiment"));
    s.post("/api/v2/experiments", Some(json!({"name": "h"}))).await;
    let (st, _) = s.get(&h(&format!("current/history?device={A}&names="))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _) = s.get(&h(&format!("current/history?device={A}&names=od.value&from=10&to=0"))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // 1..=3 committed, 4..=5 only in the datalogger: all of them.
    s.append(A, 1..=3);
    s.commit();
    s.append(A, 4..=5);
    let (st, r) = s.get(&h(&format!("current/history?device={A}&names=od.value,hw.temp.ir&from=0&to=10&points=50"))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!(r["last_seq"], 5);
    assert_eq!(r["series"][0]["name"], "od.value");
    assert_eq!(r["series"][0]["points"].as_array().unwrap().len(), 5);
    assert_eq!(r["series"][1]["points"], json!([]));
    assert_eq!((r["from_t_exp"].as_f64(), r["to_t_exp"].as_f64()), (Some(0.0), Some(10.0)));

    // By folder; defaults for range and points; unknown folder.
    let folder = s.sup.st.lock().unwrap().experiment.as_ref().unwrap().file.folder.clone();
    let (st, r) = s.get(&h(&format!("{}/history?device={A}&names=od.value", urlencode(&folder)))).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(counted(&r["series"][0]).0, 5);
    assert_eq!(r["to_t_exp"], 5.0, "up to the newest sample, uncommitted included");
    let (st, _) = s.get(&h(&format!("nope/history?device={A}&names=od.value"))).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s.get(&h(&format!("..%2Fx/history?device={A}&names=od.value"))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Ended: the database alone (the end commits everything).
    s.post("/api/v2/experiments/current/end", None).await;
    let (st, r) = s.get(&h(&format!("{}/history?device={A}&names=od.value", urlencode(&folder)))).await;
    assert_eq!(st, StatusCode::OK, "{r}");
    assert_eq!((counted(&r["series"][0]).0, r["last_seq"].as_u64()), (5, Some(5)));
}

/// Across commits, a history and the stream's updates after its `last_seq`
/// hold every sample exactly once (how the dashboard joins them).
#[tokio::test(flavor = "multi_thread")]
async fn history_and_live_updates_join_without_duplicates_or_holes() {
    let s = Stack::new();
    s.post("/api/v2/experiments", Some(json!({"name": "j"}))).await;
    let mut c = Sse::open(&s, "/api/v2/stream").await;
    c.next_named("snapshot", std::time::Duration::from_secs(5)).await;
    let url = format!("/api/v2/experiments/current/history?device={A}&names=od.value&from=0&to=1000&points=1000");
    s.append(A, 1..=10);
    s.commit();
    s.append(A, 11..=20);
    let (_, h1) = s.get(&url).await;
    assert_eq!((counted(&h1["series"][0]).0, h1["last_seq"].as_u64()), (20, Some(20)));
    s.commit();
    let (_, h2) = s.get(&url).await;
    assert_eq!(h2["series"], h1["series"], "the same before and after the commit");
    s.append(A, 21..=25);
    s.commit();
    s.append(A, 26..=30);
    // The updates the page received, from the stream.
    let mut live = vec![];
    while live.last() != Some(&30) {
        let u = c.next_named("updates", std::time::Duration::from_secs(5)).await;
        assert_eq!(u["reset"], false);
        live.extend(u["updates"].as_array().unwrap().iter().map(|x| x["seq"].as_u64().unwrap()));
    }
    let last = h1["last_seq"].as_u64().unwrap();
    let joined: Vec<u64> = (1..=last).chain(live.into_iter().filter(|q| *q > last)).collect();
    assert_eq!(joined, (1..=30).collect::<Vec<_>>());
    // And the history now: everything, the sum tells each value once.
    let (_, h3) = s.get(&url).await;
    let (n, sum) = counted(&h3["series"][0]);
    assert_eq!(n, 30);
    assert!((sum - (1..=30).map(|q| q as f64 / 10.0).sum::<f64>()).abs() < 1e-9, "{sum}");
}

/// The order the web uses (the datalogger's records first, then the
/// database) neither loses nor doubles a record when a commit falls in
/// between.
#[test]
fn a_commit_between_the_datalogger_and_the_database_read() {
    let s = Stack::new();
    s.append(A, 6..=10);
    let db = s.ds_cfg.db_path(BOOT);
    let after = chibio_store_read::DbReader::open(&db).unwrap().last_seq(&dev(A)).unwrap();
    assert_eq!(after, 0);
    let recent = chibio_web::datalogger::held_records(s.state.live.socket(), &dev(A), after).unwrap();
    assert_eq!(recent.iter().map(|r| r.seq).collect::<Vec<_>>(), (1..=10).collect::<Vec<_>>());
    s.commit();
    let q = chibio_api::control::HistoryQuery { names: vec!["od.value".into()], from_t_exp: Some(0.0), to_t_exp: Some(100.0), max_points: 100 };
    let h = chibio_store_read::history_with(&db, &dev(A), &q, &recent).unwrap();
    assert_eq!(h.last_seq, 10);
    assert_eq!(h.series[0].points.iter().map(|p| p.n).sum::<u32>() as u64, 10);
}

fn urlencode(s: &str) -> String {
    s.replace(' ', "%20")
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_control_needs_a_live_connection() {
    let s = Stack::new();
    let (st, e) = s.put(&format!("/api/v2/reactors/{A}/manual/hw.led_a.level"), json!({"session": "nobody", "value": 1})).await;
    assert_eq!((st, e["error"]["kind"].as_str().unwrap()), (StatusCode::CONFLICT, "no_session"));
    let (st, _) = s.put(&format!("/api/v2/reactors/{A}/manual/hw.led_a.level"), json!({"session": "bad id!", "value": 1})).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(!s.a.log().iter().any(|l| l.starts_with("manual_set")));
}

#[tokio::test(flavor = "multi_thread")]
async fn library_and_validation() {
    let s = Stack::new();
    let (st, lib) = s.get(&format!("/api/v2/reactors/{A}/library")).await;
    assert_eq!(st, StatusCode::OK);
    let od = lib.as_array().unwrap().iter().find(|l| l["name"] == "od").unwrap();
    assert_eq!(od["path"], "std/od.rhai");
    assert_eq!(od["needs"], json!(["chemostat", "thermostat"]));
    let declared = |k: &str| od[k].as_array().unwrap().iter().map(|m| m["name"].as_str().unwrap().to_string()).collect::<Vec<_>>();
    assert!(declared("exports").contains(&"od.true_od".to_string()), "{:?}", declared("exports"));
    assert!(declared("exports").contains(&"od.value".to_string()), "{:?}", declared("exports"));

    let v = format!("/api/v2/reactors/{A}/validate");
    let (st, c) = s.post(&v, None).await;
    assert_eq!((st, c["errors"].as_array().unwrap().len()), (StatusCode::OK, 0), "{c}");
    let cfg = json!({"scripts": [{"name": "od", "path": "std/od.rhai"}]});
    let (st, c) = s.call("POST", &v, Some(cfg)).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(c["errors"][0]["script"], "od");
    let (st, _) = s.call("POST", &v, Some(json!({"scripts": 1}))).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
