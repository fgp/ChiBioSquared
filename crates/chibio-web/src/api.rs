//! `/api/v2`: the JSON interface of the web service (docs/design.md,
//! "`chibio-web`"), a thin layer over the manager's services
//! (`control.json.sock`: the supervisor's calls and the manager's own;
//! `reactors.json.sock`: the reactor processes, by device).
//!
//! | Method and path | Calls |
//! |---|---|
//! | `GET  /health` | manager `health` (interim) |
//! | `POST /rescan` | supervisor `rescan` |
//! | `GET  /reactors` | manager `reactors` (interim) + every reactor's `status` |
//! | `GET  /stream` | live stream, SSE ([`crate::stream`]) |
//! | `GET  /state` | the stream's snapshot without streaming |
//! | `GET  /reactors/{id}` | aggregate: entry, `status`, `variables` (one request for a reactor page) |
//! | `GET  /reactors/{id}/variables` | `variables` (metadata, owners, values) |
//! | `PUT  /reactors/{id}/variables/{name}` `{"value": v}` | `set_variable` |
//! | `PUT  /reactors/{id}/manual/{name}` `{"session", "value"}` | `manual_set` (raw variables; the session of an open stream connection) |
//! | `POST /reactors/{id}/release/{resource}` `{"session"}` | `release_manual` |
//! | `GET  /reactors/{id}/library` | manager `scripts` (the script library with declarations; the same for every reactor, [`crate::library`]) |
//! | `POST /reactors/{id}/validate` (`RunConfig`; empty body: the standard set) | manager `validate_config`: against the current experiment's copy, else the library |
//! | `GET  /reactors/{id}/scripts` | `status().scripts` |
//! | `GET  /reactors/{id}/scripts/{name}/state` | `script_state` |
//! | `POST /reactors/{id}/join` (`RunConfig`; empty body: the standard set) | `join`: add the reactor to the current experiment, all scripts inactive |
//! | `POST /reactors/{id}/scripts/{name}/activate`, `/deactivate` | `activate_script`, `deactivate_script` |
//! | `POST /reactors/{id}/all_off` | `deactivate_all` (urgent lane) |
//! | `PUT  /reactors/{id}/name` `{"name": s or null}` | supervisor `set_reactor_name` |
//! | `POST /reactors/{id}/measure` (`MeasureRequest`) | `measure` |
//! | `POST /reactors/{id}/restart`, `/reset_fault`, `/reset_heater_lock` | supervisor |
//! | `GET  /time`, `POST /time/confirm` `{"now": epoch_ms}` | `time_status`, `confirm_time` |
//! | `GET  /experiments`, `GET /experiments/current` | `list_experiments`, `current_experiment` |
//! | `POST /experiments` (`CreateExperiment`) | `create_experiment` |
//! | `POST /experiments/current/end` | `end_experiment` |
//! | `POST /experiments/export` (`ExportRequest`) | `export_csv` |
//! | `DELETE /experiments/{folder}` | `delete_experiment` (past experiments only) |
//! | `PUT  /experiments/{folder}/notes` `{"notes": s}` | `set_experiment_notes` (also after the end; ≤ 64 KiB) |
//! | `GET  /experiments/{folder}/history?device=&names=a,b&from=&to=&points=` | the experiment database (read-only), and for the current experiment the records the datalogger holds ([`history_range`]); everything up to now, committed or not; `last_seq` joins the stream's `updates` |
//! | `GET  /experiments/{folder}/state` | `experiment_state` (`current` or a folder) |
//! | `GET  /experiments/{folder}/data.zip` | `export_csv`, `experiment_state` and the experiment's scripts (its folder and database, read-only), as one archive |
//! | `GET  /experiments/{folder}/scripts/{path}` | one script of the experiment's copy of the library, as text (a warning line on top if it differs from the recorded hash) |
//! | `GET  /experiments/{folder}/export.csv?device=` | `export_csv`, then streams the file |
//! | `GET  /experiments/{folder}/export/{file}` | `export_csv`, then streams that file (only paths the supervisor names) |
//!
//! `{folder}` may be `current`. Errors: see [`crate::error`].

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use chibio_api::EpochMs;
use chibio_api::control::*;
use chibio_api::ids::{DeviceId, ManualSession};
use chibio_api::time::TimeStatus;
use chibio_api::vars::{VarName, VarSnapshot, Value};
use futures::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json_, json};
use tower::ServiceExt;

use crate::AppState;
use crate::error::{ApiError, ApiResult};

type S = State<Arc<AppState>>;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/stream", get(crate::stream::get_stream))
        .route("/state", get(crate::stream::get_state))
        .route("/health", get(health))
        .route("/rescan", post(rescan))
        .route("/reactors", get(list_reactors))
        .route("/reactors/{id}", get(get_reactor))
        .route("/reactors/{id}/variables", get(variables))
        .route("/reactors/{id}/variables/{name}", put(set_variable))
        .route("/reactors/{id}/manual/{name}", put(manual_set))
        .route("/reactors/{id}/release/{resource}", post(release_manual))
        .route("/reactors/{id}/library", get(library))
        .route("/reactors/{id}/validate", post(validate))
        .route("/reactors/{id}/scripts", get(scripts))
        .route("/reactors/{id}/scripts/{name}/state", get(script_state))
        .route("/reactors/{id}/join", post(join))
        .route("/reactors/{id}/scripts/{name}/activate", post(activate))
        .route("/reactors/{id}/scripts/{name}/deactivate", post(deactivate))
        .route("/reactors/{id}/all_off", post(all_off))
        .route("/reactors/{id}/name", put(set_name))
        .route("/reactors/{id}/measure", post(measure))
        .route("/reactors/{id}/restart", post(restart))
        .route("/reactors/{id}/reset_fault", post(reset_fault))
        .route("/reactors/{id}/reset_heater_lock", post(reset_heater_lock))
        .route("/time", get(time_status))
        .route("/time/confirm", post(confirm_time))
        .route("/experiments", get(list_experiments).post(create_experiment))
        .route("/experiments/current", get(current_experiment))
        .route("/experiments/current/end", post(end_experiment))
        .route("/experiments/export", post(export))
        .route("/experiments/{folder}", delete(delete_experiment))
        .route("/experiments/{folder}/notes", put(set_notes))
        .route("/experiments/{folder}/history", get(history_range))
        .route("/experiments/{folder}/state", get(experiment_state))
        .route("/experiments/{folder}/data.zip", get(data_zip))
        .route("/experiments/{folder}/scripts/{*path}", get(experiment_script))
        .route("/experiments/{folder}/export.csv", get(export_csv_download))
        .route("/experiments/{folder}/export/{file}", get(export_file))
        .fallback(|| async { ApiError::not_found("no such endpoint") })
}

/// Parses a device ID path segment.
pub fn device_id(s: &str) -> ApiResult<DeviceId> {
    DeviceId::new(s).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn ok() -> Json<Json_> {
    Json(json!({"ok": true}))
}

// --- supervisor -----------------------------------------------------------

async fn health(State(s): S) -> ApiResult<Json<SystemHealth>> {
    let h = s.backend.sup().await?.health().await?;
    s.backend.remember_entries(&h.reactors);
    Ok(Json(h))
}

async fn rescan(State(s): S) -> ApiResult<Json<Vec<chibio_api::hal::DeviceSummary>>> {
    let r = s.backend.sup().await?.rescan().await?;
    s.backend.forget_entries();
    Ok(Json(r))
}

#[derive(Serialize)]
struct ReactorView {
    #[serde(flatten)]
    entry: ReactorEntry,
    status: Option<ReactorStatus>,
    status_error: Option<ControlError>,
}

async fn view(s: &AppState, entry: ReactorEntry) -> ReactorView {
    let res = match s.backend.reactor_conn(&entry.device_id, crate::backend::Lane::Normal).await {
        Ok(r) => r.status(entry.device_id.clone()).await,
        Err(e) => Err(e),
    };
    let (status, status_error) = match res {
        Ok(st) => (Some(st), None),
        Err(e) => (None, Some(e)),
    };
    ReactorView { entry, status, status_error }
}

async fn list_reactors(State(s): S) -> ApiResult<Json<Vec<ReactorView>>> {
    let entries = s.backend.sup().await?.reactors().await?;
    s.backend.remember_entries(&entries);
    // One call per reactor, each on its own connection.
    let views = join_all(entries.into_iter().map(|e| view(&s, e))).await;
    Ok(Json(views))
}

/// A reactor page in one request. Parts that fail are `null` (with
/// `status_error` saying why); the entry is always there.
#[derive(Serialize)]
struct ReactorAggregate {
    #[serde(flatten)]
    view: ReactorView,
    variables: Option<VarSnapshot>,
}

async fn get_reactor(State(s): S, Path(id): Path<String>) -> ApiResult<Json<ReactorAggregate>> {
    let device = device_id(&id)?;
    let entry = s.backend.entry(&device).await?;
    let view = view(&s, entry).await;
    if view.status.is_none() {
        return Ok(Json(ReactorAggregate { view, variables: None }));
    }
    let r = s.backend.reactor_conn(&device, crate::backend::Lane::Normal).await?;
    Ok(Json(ReactorAggregate { view, variables: r.variables(device).await.ok() }))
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

async fn list_experiments(State(s): S) -> ApiResult<Json<Vec<ExperimentInfo>>> {
    Ok(Json(s.backend.sup().await?.list_experiments().await?))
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

async fn export(State(s): S, Json(b): Json<ExportRequest>) -> ApiResult<Json<ExportResult>> {
    Ok(Json(s.backend.sup().await?.export_csv(b).await?))
}

#[derive(Deserialize)]
struct ExportQuery {
    device: Option<String>,
}

/// The folder of `{folder}` (`current` = the current experiment).
async fn experiment_info(s: &AppState, folder: &str) -> ApiResult<ExperimentInfo> {
    let sup = s.backend.sup().await?;
    if folder == "current" {
        return sup.current_experiment().await?.ok_or(ControlError::NoExperiment.into());
    }
    sup.list_experiments()
        .await?
        .into_iter()
        .find(|e| e.file.folder == folder)
        .ok_or_else(|| ApiError::not_found(format!("experiment {folder}")))
}

/// Streams `path` as a download.
async fn send_file(path: &std::path::Path) -> ApiResult<Response> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "export.csv".into());
    let req = Request::builder().body(Body::empty()).expect("valid request");
    let resp = match tower_http::services::ServeFile::new(path).oneshot(req).await {
        Ok(r) => r,
        Err(e) => match e {},
    };
    if resp.status() == StatusCode::NOT_FOUND {
        return Err(ApiError::not_found(format!("file {name}")));
    }
    let mut resp = resp.into_response();
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/csv; charset=utf-8"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{}\"", name.replace('"', ""))) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

async fn export_csv_download(
    State(s): S,
    Path(folder): Path<String>,
    Query(q): Query<ExportQuery>,
) -> ApiResult<Response> {
    let info = experiment_info(&s, &folder).await?;
    let devices = match &q.device {
        Some(d) => Some(vec![device_id(d)?]),
        None => None,
    };
    let req = ExportRequest { experiment: Some(info.file.folder.clone()), devices };
    let res = s.backend.sup().await?.export_csv(req).await?;
    match res.files.as_slice() {
        [one] => send_file(std::path::Path::new(one)).await,
        [] => Err(ApiError::not_found("the export produced no files")),
        many => Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "invalid_argument",
            format!("{} files were exported; select one with ?device=<id> or fetch them from export/<file>", many.len()),
        )),
    }
}

/// All data of an experiment as a zip archive: the CSV file of every reactor,
/// the experiment's state (`settings.json`) and its scripts (`scripts/`, the
/// experiment's copy of the library, paths kept).
async fn data_zip(State(s): S, Path(folder): Path<String>) -> ApiResult<Response> {
    let info = experiment_info(&s, &folder).await?;
    let folder = info.file.folder.clone();
    let sup = s.backend.sup().await?;
    let state = sup.experiment_state(Some(folder.clone())).await?;
    let settings = serde_json::to_vec_pretty(&state)
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", e.to_string()))?;
    let csv = sup.export_csv(ExportRequest { experiment: Some(folder.clone()), devices: None }).await?;
    let files = csv.files.into_iter().map(std::path::PathBuf::from).collect();
    let mut extra = vec![("settings.json".to_string(), settings)];
    extra.extend(experiment_scripts(info).await?.into_iter().map(|t| (format!("scripts/{}", t.path), t.text.into_bytes())));
    let mut resp = Response::new(crate::archive::stream(&folder, files, extra));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/zip"));
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{folder}.zip\"")) {
        resp.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(resp)
}

/// The scripts of an experiment's copy of the library, read from its folder
/// and checked against the hashes in its database (read-only,
/// `chibio-store-read`, which also words the warnings): a file that
/// differs comes with a warning line on top, a missing one as a
/// placeholder. Never an error because of a file: only a join refuses one.
async fn experiment_scripts(info: ExperimentInfo) -> ApiResult<Vec<chibio_store_read::ScriptText>> {
    let texts = tokio::task::spawn_blocking(move || -> ControlResult<Vec<chibio_store_read::ScriptText>> {
        let r = chibio_store_read::DbReader::open(std::path::Path::new(&info.db_path)).map_err(db_error)?;
        chibio_store_read::experiment_script_texts(std::path::Path::new(&info.path), r.connection()).map_err(db_error)
    })
    .await
    .map_err(|e| ControlError::Internal { message: format!("scripts: {e}") })??;
    for t in &texts {
        if let Some(p) = &t.problem {
            tracing::warn!(script = %t.path, "experiment script: {p}");
        }
    }
    Ok(texts)
}

/// One script of an experiment as text (`path` under its `scripts/`), as
/// the export has it (see [`experiment_scripts`]).
async fn experiment_script(State(s): S, Path((folder, path)): Path<(String, String)>) -> ApiResult<Response> {
    let info = experiment_info(&s, &folder).await?;
    let t = experiment_scripts(info)
        .await?
        .into_iter()
        .find(|t| t.path == path)
        .ok_or_else(|| ApiError::not_found(format!("script {path}")))?;
    let mut resp = Response::new(Body::from(t.text));
    resp.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/plain; charset=utf-8"));
    Ok(resp)
}

/// Serves one file of an export. The file is (re)exported by the supervisor
/// and only a path it names is served: the web service never builds export
/// paths or reads the experiment folders itself.
async fn export_file(
    State(s): S,
    Path((folder, file)): Path<(String, String)>,
) -> ApiResult<Response> {
    // Only plain file names.
    if file.is_empty() || file.contains(['/', '\\']) || file.starts_with('.') || !file.ends_with(".csv") {
        return Err(ApiError::bad_request("bad file name"));
    }
    let info = experiment_info(&s, &folder).await?;
    let req = ExportRequest { experiment: Some(info.file.folder.clone()), devices: None };
    let res = s.backend.sup().await?.export_csv(req).await?;
    let path = res
        .files
        .iter()
        .find(|f| std::path::Path::new(f.as_str()).file_name().is_some_and(|n| n.to_string_lossy() == file))
        .ok_or_else(|| ApiError::not_found(format!("export file {file}")))?;
    send_file(std::path::Path::new(path)).await
}

#[derive(Deserialize)]
struct SetNotes {
    notes: String,
}

async fn set_notes(State(s): S, Path(folder): Path<String>, Json(b): Json<SetNotes>) -> ApiResult<Json<ExperimentInfo>> {
    let which = (folder != "current").then_some(folder);
    Ok(Json(s.backend.sup().await?.set_experiment_notes(which, b.notes).await?))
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
/// committed or not. `last_seq` is where the stream's `updates` continue.
///
/// The committed samples come from the experiment database (read-only,
/// `chibio-store-read`, its reader rules); for the current experiment the
/// records the datalogger holds above the database's highest `seq` are merged
/// into the same buckets (`history_with`, a library function: the web adds
/// no data logic of its own). They are read with a short `listen` *before*
/// the database (see `history_with`): a commit in between neither loses nor
/// doubles a value.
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
    let query = HistoryQuery { names, from_t_exp: q.from, to_t_exp: q.to, max_points: q.points.unwrap_or(500) };
    let info = experiment_info(&s, &folder).await?;
    let socket = s.live.socket().to_path_buf();
    let r = tokio::task::spawn_blocking(move || -> ControlResult<HistoryRange> {
        let db = std::path::PathBuf::from(&info.db_path);
        let recent = if info.current { recent_records(&socket, &db, &device) } else { Vec::new() };
        chibio_store_read::history_with(&db, &device, &query, &recent).map_err(db_error)
    })
    .await
    .map_err(|e| ControlError::Internal { message: format!("history: {e}") })?;
    Ok(Json(r?))
}

/// The records of the current experiment that the datalogger holds above
/// what the database had a moment ago. Asking above that, not from 0, keeps
/// the read short; records committed in between are in both and split by
/// `seq` (`history_with`). Without the datalogger, the database alone (its
/// newest records are then missing until it is back; the live updates of an
/// open page have them).
fn recent_records(socket: &std::path::Path, db: &std::path::Path, device: &DeviceId) -> Vec<chibio_api::data::Record> {
    let after = chibio_store_read::DbReader::open(db).and_then(|r| r.last_seq(device)).unwrap_or(0);
    match crate::datalogger::held_records(socket, device, after) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("history of {device}: the datalogger's records are missing: {e}");
            Vec::new()
        }
    }
}

/// The HTTP meaning of a database error.
fn db_error(e: chibio_store_read::DbError) -> ControlError {
    use chibio_store_read::DbError;
    match e {
        DbError::Invalid(message) => ControlError::InvalidArgument { message },
        DbError::NotFound(p) => ControlError::NotFound { what: p.display().to_string() },
        DbError::Timeout(d) => ControlError::Timeout { message: format!("history query timed out after {d:?}") },
        e => ControlError::Io { message: e.to_string() },
    }
}

// --- reactors -------------------------------------------------------------

async fn variables(State(s): S, Path(id): Path<String>) -> ApiResult<Json<VarSnapshot>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    Ok(Json(r.variables(device).await?))
}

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
    let stored = r.set_variable(device, name.clone(), b.value).await?;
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

/// The library is the same for every reactor; the device only has to be a
/// valid ID (the route stays as the set-up page knows it).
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

async fn scripts(State(s): S, Path(id): Path<String>) -> ApiResult<Json<Vec<ScriptStatus>>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    Ok(Json(r.status(device).await?.scripts))
}

async fn script_state(
    State(s): S,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Json<serde_json::Map<String, Json_>>> {
    let device = device_id(&id)?;
    let r = s.backend.reactor(&device).await?;
    Ok(Json(r.script_state(device, name).await?))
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
    let r = s.backend.reactor(&device).await?;
    r.join(device, config).await?;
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
    s.backend.sup().await?.set_reactor_name(device_id(&id)?, b.name).await?;
    s.backend.forget_entries();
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
    s.backend.forget_entries();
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
