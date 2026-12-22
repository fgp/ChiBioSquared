//! `/api/v2`: the JSON interface of the web service (docs/design.md,
//! "`chibio-web`"), a thin layer over the manager's services
//! (`control.json.sock`: the supervisor's calls and the manager's own;
//! `reactors.json.sock`: the reactor processes, by device).
//!
//! | Method and path | Calls |
//! |---|---|
//! | `POST /rescan` | supervisor `rescan` |
//! | `GET  /stream` | live stream, SSE ([`crate::stream`]) |
//! | `GET  /state` | the whole live state at once (the stream's first items) |
//! | `PUT  /reactors/{id}/variables/{name}` `{"value": v}` | `set_value` of `var/<name>` |
//! | `PUT  /reactors/{id}/manual/{name}` `{"session", "value"}` | `manual_set` (raw variables; the session of an open stream connection) |
//! | `POST /reactors/{id}/release/{resource}` `{"session"}` | `release_manual` |
//! | `GET  /reactors/{id}/library` | manager `scripts` (the script library with declarations; the same for every reactor, [`crate::library`]) |
//! | `POST /reactors/{id}/validate` (`RunConfig`; empty body: the standard set) | manager `validate_config`: against the current experiment's copy, else the library |
//! | `POST /reactors/{id}/join` (`RunConfig`; empty body: the standard set) | manager `add_device`: add the reactor to the current experiment, all scripts inactive |
//! | `POST /reactors/{id}/scripts` (`ScriptSpec`: name, path in the experiment's copy) | manager `add_script`: add a script to the running reactor, switched off |
//! | `POST /reactors/{id}/scripts/{name}/activate`, `/deactivate` | `activate_script`, `deactivate_script` |
//! | `POST /reactors/{id}/all_off` | `deactivate_all` (urgent lane) |
//! | `PUT  /reactors/{id}/name` `{"name": s or null}` | manager `set_name` |
//! | `POST /reactors/{id}/measure` (`MeasureRequest`) | `measure` |
//! | `POST /reactors/{id}/restart`, `/reset_fault`, `/reset_heater_lock` | supervisor |
//! | `GET  /time`, `POST /time/confirm` `{"now": epoch_ms}` | `time_status`, `confirm_time` |
//! | `GET  /experiments`, `GET /experiments/current` | manager `experiments` (each with its `condition`), `current_experiment` |
//! | `POST /experiments` (`CreateExperiment`) | `create_experiment` |
//! | `POST /experiments/current/end` | `end_experiment` |
//! | `DELETE /experiments/{folder}` | `delete_experiment` (past experiments only) |
//! | `PUT  /experiments/{folder}/notes` `{"notes": s}` | manager `set_notes` (also after the end; ≤ 64 KiB) |
//! | `GET  /experiments/{folder}/history?device=&names=a,b&from=&to=&points=` | manager `history`, every page ([`history_range`]); everything up to now, committed or not; `last_seq` joins the stream's `history` items |
//! | `GET  /experiments/{folder}/state` | `experiment_state` (`current` or a folder) |
//! | `GET  /experiments/{folder}/data.zip` | `export_page` (every page of every reactor), `experiment_state` and `experiment_scripts` (with the sources), streamed as one archive |
//! | `GET  /experiments/{folder}/scripts` | the experiment's copy of the library (`experiment_scripts`, without the text), as `/reactors/{id}/library` lists the library: what `POST /reactors/{id}/scripts` can add |
//! | `GET  /experiments/{folder}/scripts/{path}` | one script of the experiment's copy of the library (`experiment_scripts`), as text (a warning line on top if it differs from the recorded hash) |
//! | `GET  /defaults` | the settings of the library's scripts with their system defaults ([`crate::library::defaults`]: manager `scripts`, `get_default`) |
//! | `PUT  /defaults/{name}` `{"value": v or null}` | manager `set_default` (`null` removes it) |
//! | `PUT  /variables/{name}/meta/{field}` `{"value": v}` | manager `set_variable_meta`; answers with the reactors it was applied on (7.14) |
//! | `GET  /logs?scope=&process=&device=&script=&max_priority=&text=&cursor=&since_us=&direction=&limit=&wait_ms=` | manager `logs` (a `LogQuery`; `wait_ms` its `max_wait`, then on a connection of its own) |
//!
//! `{folder}` may be `current`. Errors: see [`crate::error`].

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use axum::routing::{delete, get, post, put};
use chibio_api::EpochMs;
use chibio_api::control::*;
use chibio_api::ids::{DeviceId, ManualSession};
use chibio_api::time::TimeStatus;
use chibio_api::vars::{VarName, Value};
use serde::Deserialize;
use serde_json::{Value as Json_, json};

use crate::AppState;
use crate::error::{ApiError, ApiResult};

type S = State<Arc<AppState>>;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/stream", get(crate::stream::get_stream))
        .route("/state", get(crate::stream::get_state))
        .route("/rescan", post(rescan))
        .route("/reactors/{id}/variables/{name}", put(set_variable))
        .route("/reactors/{id}/manual/{name}", put(manual_set))
        .route("/reactors/{id}/release/{resource}", post(release_manual))
        .route("/reactors/{id}/library", get(library))
        .route("/reactors/{id}/validate", post(validate))
        .route("/reactors/{id}/join", post(join))
        .route("/reactors/{id}/scripts", post(add_script))
        .route("/reactors/{id}/scripts/{name}/activate", post(activate))
        .route("/reactors/{id}/scripts/{name}/deactivate", post(deactivate))
        .route("/reactors/{id}/all_off", post(all_off))
        .route("/reactors/{id}/name", put(set_name))
        .route("/reactors/{id}/measure", post(measure))
        .route("/reactors/{id}/restart", post(restart))
        .route("/reactors/{id}/reset_fault", post(reset_fault))
        .route("/reactors/{id}/reset_heater_lock", post(reset_heater_lock))
        .route("/variables/{name}/meta/{field}", put(set_variable_meta))
        .route("/defaults", get(list_defaults))
        .route("/defaults/{name}", put(set_default))
        .route("/logs", get(logs))
        .route("/time", get(time_status))
        .route("/time/confirm", post(confirm_time))
        .route("/experiments", get(list_experiments).post(create_experiment))
        .route("/experiments/current", get(current_experiment))
        .route("/experiments/current/end", post(end_experiment))
        .route("/experiments/{folder}", delete(delete_experiment))
        .route("/experiments/{folder}/notes", put(set_notes))
        .route("/experiments/{folder}/history", get(history_range))
        .route("/experiments/{folder}/state", get(experiment_state))
        .route("/experiments/{folder}/data.zip", get(data_zip))
        .route("/experiments/{folder}/scripts", get(experiment_script_list))
        .route("/experiments/{folder}/scripts/{*path}", get(experiment_script))
        .fallback(|| async { ApiError::not_found("no such endpoint") })
}

/// Parses a device ID path segment.
pub fn device_id(s: &str) -> ApiResult<DeviceId> {
    DeviceId::new(s).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn ok() -> Json<Json_> {
    Json(json!({"ok": true}))
}

// --- logs -----------------------------------------------------------------

/// `GET /logs`: a `LogQuery` as query parameters, and `wait_ms`.
#[derive(Deserialize)]
struct LogParams {
    #[serde(default)]
    scope: chibio_api::logs::LogScope,
    process: Option<String>,
    device: Option<String>,
    script: Option<String>,
    max_priority: Option<u8>,
    text: Option<String>,
    cursor: Option<String>,
    since_us: Option<i64>,
    #[serde(default)]
    direction: chibio_api::logs::LogDirection,
    limit: Option<u32>,
    /// The long poll's `max_wait` (going newer), milliseconds.
    #[serde(default)]
    wait_ms: u64,
}

async fn logs(State(s): S, Query(p): Query<LogParams>) -> ApiResult<Json<chibio_api::logs::LogPage>> {
    let q = chibio_api::logs::LogQuery {
        scope: p.scope,
        device: p.device,
        script: p.script,
        process: p.process,
        max_priority: p.max_priority,
        text: p.text,
        cursor: p.cursor,
        since_us: p.since_us,
        direction: p.direction,
        limit: p.limit,
    };
    let wait = std::time::Duration::from_millis(p.wait_ms).min(chibio_api::logs::MAX_LOG_WAIT);
    if wait.is_zero() {
        return Ok(Json(s.backend.sup().await?.logs(q, wait).await?));
    }
    // A long poll holds its connection's slot for the wait: a connection
    // of its own, as the live stream's (crate::live).
    let c = chibio_manager::api::AsyncControlClient::new(&s.control_socket);
    Ok(Json(c.logs(q, wait).await?))
}

// --- supervisor -----------------------------------------------------------

async fn rescan(State(s): S) -> ApiResult<Json<Vec<chibio_api::hal::DeviceSummary>>> {
    Ok(Json(s.backend.sup().await?.rescan().await?))
}

async fn time_status(State(s): S) -> ApiResult<Json<TimeStatus>> {
    Ok(Json(s.backend.sup().await?.time_status().await?))
}

#[derive(Deserialize)]
struct ConfirmTime {
    /// The user-confirmed time, epoch milliseconds (browser `Date.now()`).
    now: EpochMs,
}

async fn confirm_time(State(s): S, Json(b): Json<ConfirmTime>) -> ApiResult<Json<TimeStatus>> {
    Ok(Json(s.backend.sup().await?.confirm_time(b.now).await?))
}

/// Every experiment (its `ExperimentInfo`) with its `condition`.
async fn list_experiments(State(s): S) -> ApiResult<Json<Vec<Json_>>> {
    let all = s.backend.sup().await?.experiments().await?;
    Ok(Json(
        all.into_iter()
            .map(|e| {
                let mut j = json!(e.info);
                j["condition"] = json!(e.condition);
                j
            })
            .collect(),
    ))
}

async fn current_experiment(State(s): S) -> ApiResult<Json<Option<ExperimentInfo>>> {
    Ok(Json(s.backend.sup().await?.current_experiment().await?))
}

async fn create_experiment(State(s): S, Json(b): Json<CreateExperiment>) -> ApiResult<(StatusCode, Json<ExperimentInfo>)> {
    let e = s.backend.sup().await?.create_experiment(b).await?;
    Ok((StatusCode::CREATED, Json(e)))
}

async fn end_experiment(State(s): S) -> ApiResult<Json<ExperimentInfo>> {
    Ok(Json(s.backend.sup().await?.end_experiment().await?))
}

async fn delete_experiment(State(s): S, Path(folder): Path<String>) -> ApiResult<Json<Json_>> {
    s.backend.sup().await?.delete_experiment(folder).await?;
    Ok(ok())
}

/// The folder of `{folder}` (`current` = the current experiment).
async fn experiment_info(s: &AppState, folder: &str) -> ApiResult<ExperimentInfo> {
    let sup = s.backend.sup().await?;
    if folder == "current" {
        return sup.current_experiment().await?.ok_or(ControlError::NoExperiment.into());
    }
    Ok(sup.experiment(folder.to_string()).await?)
}

/// All data of an experiment as a zip archive: the CSV file of every reactor,
/// the experiment's state (`settings.json`) and its scripts (`scripts/`, the
/// experiment's copy of the library, paths kept). The CSV files are streamed
/// page by page from the manager's `export_page` (a guard per page), so the
/// download starts at once and nothing is written to the flash. An error
/// after the start aborts the download.
async fn data_zip(State(s): S, Path(folder): Path<String>) -> ApiResult<Response> {
    use crate::archive::Part;

    let info = experiment_info(&s, &folder).await?;
    let folder = info.file.folder.clone();
    let state = s.backend.sup().await?.experiment_state(Some(folder.clone())).await?;
    let settings = serde_json::to_vec_pretty(&state)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    let mut extra = vec![("settings.json".to_string(), settings)];
    extra.extend(experiment_scripts(&s, &folder).await?.into_iter().map(|(p, t)| (format!("scripts/{p}"), t.into_bytes())));
    let (parts, body) = crate::archive::stream(&folder);
    let devices = info.file.devices.clone();
    let exp = folder.clone();
    tokio::spawn(async move {
        let send = async |p: std::io::Result<Part>| parts.send(p).await.map_err(|_| "the client has gone".to_string());
        let run = async {
            for (name, content) in extra {
                send(Ok(Part::File(name))).await?;
                send(Ok(Part::Data(content))).await?;
            }
            for device in devices {
                let mut cursor = None;
                let mut first = true;
                loop {
                    let sup = s.backend.sup().await.map_err(|e| e.to_string())?;
                    let page = sup.export_page(exp.clone(), device.clone(), cursor).await.map_err(|e| e.to_string())?;
                    drop(sup);
                    if first {
                        send(Ok(Part::File(page.file))).await?;
                        first = false;
                    }
                    send(Ok(Part::Data(page.csv.into_bytes()))).await?;
                    match page.next {
                        Some(c) => cursor = Some(c),
                        None => break,
                    }
                }
            }
            Ok::<(), String>(())
        };
        if let Err(e) = run.await {
            tracing::warn!("exporting {exp}: {e}");
            let _ = send(Err(std::io::Error::other(e))).await;
        }
    });
    let mut resp = Response::new(body);
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{folder}.zip\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

/// The scripts of an experiment's copy of the library with their text
/// (the manager's `experiment_scripts`, which words the warnings): a file
/// that differs from its recorded hash comes with a warning line on top.
async fn experiment_scripts(s: &AppState, folder: &str) -> ApiResult<Vec<(String, String)>> {
    let files = s.backend.sup().await?.experiment_scripts(Some(folder.to_string()), true).await?;
    Ok(files.into_iter().map(|f| (f.path, f.source.unwrap_or_default())).collect())
}

async fn experiment_script_list(State(s): S, Path(folder): Path<String>) -> ApiResult<Json<Vec<crate::library::LibraryScript>>> {
    let info = experiment_info(&s, &folder).await?;
    Ok(Json(crate::library::experiment_listing(&s.backend, &info.file.folder).await?))
}

/// One script of an experiment as text (`path` under its `scripts/`), as
/// the export has it (see [`experiment_scripts`]).
async fn experiment_script(State(s): S, Path((folder, path)): Path<(String, String)>) -> ApiResult<Response> {
    let info = experiment_info(&s, &folder).await?;
    let (_, text) = experiment_scripts(&s, &info.file.folder)
        .await?
        .into_iter()
        .find(|(p, _)| *p == path)
        .ok_or_else(|| ApiError::not_found(format!("script {path}")))?;
    let mut resp = Response::new(Body::from(text));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    Ok(resp)
}

#[derive(Deserialize)]
struct SetNotes {
    notes: String,
}

async fn set_notes(State(s): S, Path(folder): Path<String>, Json(b): Json<SetNotes>) -> ApiResult<Json<ExperimentInfo>> {
    let which = (folder != "current").then_some(folder);
    Ok(Json(s.backend.sup().await?.set_notes(which, b.notes).await?))
}

#[derive(Deserialize)]
struct RangeParams {
    device: String,
    /// Comma-separated variable names (≤ 64).
    names: String,
    /// Experiment time range, seconds; defaults: 0 and now.
    from: Option<f64>,
    to: Option<f64>,
    /// Points per series (1–10000), default 500.
    points: Option<u32>,
}

/// The reactors of an experiment, with their scripts and all variables.
async fn experiment_state(State(s): S, Path(folder): Path<String>) -> ApiResult<Json<ExperimentState>> {
    let experiment = (folder != "current").then_some(folder);
    Ok(Json(s.backend.sup().await?.experiment_state(experiment).await?))
}

/// History of a reactor's variables in an experiment: everything up to now,
/// committed or not (the manager's `history`, every page merged into one
/// range). `last_seq` is where the stream's `history` items continue.
async fn history_range(
    State(s): S,
    Path(folder): Path<String>,
    Query(q): Query<RangeParams>,
) -> ApiResult<Json<HistoryRange>> {
    let device = device_id(&q.device)?;
    let names = list(&Some(q.names));
    if names.is_empty() {
        return Err(ApiError::bad_request("names: at least one variable"));
    }
    if folder.is_empty() || folder.contains(['/', '\\']) || folder.starts_with('.') {
        return Err(ApiError::bad_request("experiment: a folder name"));
    }
    let max_points = q.points.unwrap_or(500);
    if !(1..=chibio_api::control::HISTORY_MAX_POINTS).contains(&max_points) {
        return Err(ApiError::bad_request(format!(
            "points: 1 to {} per series",
            chibio_api::control::HISTORY_MAX_POINTS
        )));
    }
    let query = HistoryQuery { names, from_t_exp: q.from, to_t_exp: q.to, max_points };
    let which = (folder != "current").then_some(folder);
    let sup = s.backend.sup().await?;
    let mut page = sup.history(device.clone(), which.clone(), query.clone(), None).await?;
    let mut range = page.range;
    while let Some(next) = page.next {
        page = sup.history(device.clone(), which.clone(), query.clone(), Some(next)).await?;
        for (all, part) in range.series.iter_mut().zip(page.range.series) {
            all.points.extend(part.points);
        }
    }
    Ok(Json(range))
}

// --- reactors -------------------------------------------------------------

#[derive(Deserialize)]
struct SetValue {
    value: Value,
}

async fn set_variable(
    State(s): S,
    Path((id, name)): Path<(String, String)>,
    Json(b): Json<SetValue>,
) -> ApiResult<Json<Json_>> {
    let name = VarName::new(name).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    let key = chibio_api::stream::keys::var(&name);
    let stored = r.set_value(device, key, chibio_api::stream::PlainValue::from(b.value)).await?;
    Ok(Json(json!({"name": name, "value": stored})))
}

#[derive(Deserialize)]
struct ManualSet {
    session: String,
    value: Value,
}

#[derive(Deserialize)]
struct SessionBody {
    session: String,
}

fn session(s: &str) -> ApiResult<ManualSession> {
    ManualSession::new(s).map_err(|e| ApiError::bad_request(format!("session: {e}")))
}

/// Manual control needs the session of an open stream connection: it is what
/// keeps the session alive, and what releases it when the page goes away.
async fn manual_set(
    State(s): S,
    Path((id, name)): Path<(String, String)>,
    Json(b): Json<ManualSet>,
) -> ApiResult<Json<Json_>> {
    let name = VarName::new(name).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let device = device_id(&id)?;
    let session = session(&b.session)?;
    if !s.sessions.use_on(&session, &device) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "no_session",
            "manual control needs an open live connection: reload the page",
        ));
    }
    let r = s.backend.reactor(&device).await?;
    let stored = r.manual_set(device, session, name.clone(), b.value).await?;
    Ok(Json(json!({"name": name, "value": stored})))
}

async fn release_manual(
    State(s): S,
    Path((id, resource)): Path<(String, String)>,
    Json(b): Json<SessionBody>,
) -> ApiResult<Json<Json_>> {
    let session = session(&b.session)?;
    let device = device_id(&id)?;
    let r = s.backend.reactor_urgent(&device).await?;
    r.release_manual(device, session, resource).await?;
    Ok(ok())
}

/// Overrides one metadata field of a variable of the current experiment
/// (design.md 7.14). Answers with the reactors it was applied on: a reactor
/// that refuses is not an error, and an empty list means every one of them
/// did. The Variables page shows the result from the live view, not from
/// this answer.
async fn set_variable_meta(
    State(s): S,
    Path((name, field)): Path<(String, String)>,
    Json(b): Json<SetDefault>,
) -> ApiResult<Json<Vec<chibio_api::ids::DeviceId>>> {
    let name = VarName::new(&name).map_err(|e| ApiError::bad_request(e.to_string()))?;
    let value = b.value.ok_or_else(|| ApiError::bad_request("a value is expected".to_string()))?;
    Ok(Json(s.backend.sup().await?.set_variable_meta(name, field, value).await?))
}

/// The library is the same for every reactor; the device only has to be a
/// valid ID (the route stays as the set-up page knows it).
async fn list_defaults(State(s): S) -> ApiResult<Json<Vec<crate::library::DefaultRow>>> {
    Ok(Json(crate::library::defaults(&s.backend).await?))
}

#[derive(Deserialize)]
struct SetDefault {
    value: Option<Value>,
}

async fn set_default(State(s): S, Path(name): Path<String>, Json(b): Json<SetDefault>) -> ApiResult<Json<Json_>> {
    let name = VarName::new(&name).map_err(|e| ApiError::bad_request(e.to_string()))?;
    s.backend.sup().await?.set_default(name, b.value).await?;
    Ok(ok())
}

async fn library(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Vec<crate::library::LibraryScript>>> {
    device_id(&id)?;
    Ok(Json(crate::library::listing(&s.backend).await?))
}

/// For a reactor joining the current experiment: against its copy of the
/// library; before an experiment exists, against the library.
async fn validate(State(s): S, Path(id): Path<String>, body: axum::body::Bytes) -> ApiResult<Json<ConfigCheck>> {
    let config = run_config(&body)?;
    device_id(&id)?;
    let sup = s.backend.sup().await?;
    let current = sup.current_experiment().await?.map(|e| e.file.folder);
    Ok(Json(sup.validate_config(current, config).await?))
}

/// A run configuration from a request body; empty: the standard set.
fn run_config(body: &[u8]) -> ApiResult<RunConfig> {
    if body.iter().all(u8::is_ascii_whitespace) {
        Ok(RunConfig::standard())
    } else {
        serde_json::from_slice::<RunConfig>(body).map_err(|e| ApiError::bad_request(format!("run configuration: {e}")))
    }
}

async fn join(State(s): S, Path(id): Path<String>, body: axum::body::Bytes) -> ApiResult<Json<Json_>> {
    let config = run_config(&body)?;
    let device = device_id(&id)?;
    let member = MemberSpec { device, scripts: config.scripts, activate: Vec::new() };
    s.backend.sup().await?.add_device(member).await?;
    Ok(ok())
}

async fn add_script(State(s): S, Path(id): Path<String>, Json(script): Json<ScriptSpec>) -> ApiResult<Json<Json_>> {
    let device = device_id(&id)?;
    s.backend.sup().await?.add_script(device, script).await?;
    Ok(ok())
}

async fn activate(State(s): S, Path((id, name)): Path<(String, String)>) -> ApiResult<Json<Json_>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    r.activate_script(device, name).await?;
    Ok(ok())
}

async fn deactivate(State(s): S, Path((id, name)): Path<(String, String)>) -> ApiResult<Json<Json_>> {
    // Switching off is a safety action: the urgent lane.
    let device = device_id(&id)?;
    let r = s.backend.reactor_urgent(&device).await?;
    r.deactivate_script(device, name).await?;
    Ok(ok())
}

async fn all_off(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Json_>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor_urgent(&device).await?;
    r.deactivate_all(device).await?;
    Ok(ok())
}

#[derive(Deserialize)]
struct SetName {
    name: Option<String>,
}

async fn set_name(State(s): S, Path(id): Path<String>, Json(b): Json<SetName>) -> ApiResult<Json<Json_>> {
    s.backend.sup().await?.set_name(device_id(&id)?, b.name).await?;
    Ok(ok())
}

fn list(s: &Option<String>) -> Vec<String> {
    s.as_deref().unwrap_or("").split(',').map(str::trim).filter(|x| !x.is_empty()).map(str::to_string).collect()
}

async fn measure(State(s): S, Path(id): Path<String>, Json(m): Json<MeasureRequest>) -> ApiResult<Json<MeasureResult>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    Ok(Json(r.measure(device, m).await?))
}

async fn restart(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Json_>> {
    s.backend.sup().await?.restart_reactor(device_id(&id)?).await?;
    Ok(ok())
}

async fn reset_fault(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Json_>> {
    s.backend.sup().await?.reset_fault(device_id(&id)?).await?;
    Ok(ok())
}

async fn reset_heater_lock(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Json_>> {
    s.backend.sup().await?.reset_heater_lock(device_id(&id)?).await?;
    Ok(ok())
}
