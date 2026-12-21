//! The web service in front of the real manager and datalogger (in this
//! process), with fake reactor processes and a fake supervisor served over
//! the command queue; reactors' state sent to the datalogger as data
//! streams.

#![allow(dead_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chibio_api::EpochMs;
use chibio_api::control::*;
use chibio_api::hal::DeviceSummary;
use chibio_api::ids::*;
use chibio_api::stream::{CheckpointArgs, Entry, PlainValue};
use chibio_api::time::{ClockTrust, TimeStatus};
use chibio_api::vars::*;
use chibio_clock::SystemClock;
use chibio_cq::services::datalogger::{self as dl_wire, Batch, DataStream, DataStreamOptions, DataloggerClient};
use chibio_cq::services::{reactor as reactor_wire, supervisor as supervisor_wire};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_manager::local::LocalConfig;
use chibio_manager::server::{Manager, ManagerConfig};
use serde_json::Value as Json;
use tower::ServiceExt;

pub const A: &str = "M0-aaaa1111";
pub const B: &str = "M2-bbbb2222";

pub fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

// ---------------------------------------------------------------------------
// Fakes

/// A reactor process: answers every call, logs it.
#[derive(Default)]
pub struct FakeReactor {
    pub log: Mutex<Vec<String>>,
    /// `set_value` refuses with this error.
    pub refuse: Mutex<Option<ControlError>>,
    /// Calls take this long.
    pub delay: Mutex<Duration>,
}

impl FakeReactor {
    fn enter(&self, what: String) -> ControlResult<()> {
        let d = *self.delay.lock().unwrap();
        if !d.is_zero() {
            std::thread::sleep(d);
        }
        self.log.lock().unwrap().push(what);
        Ok(())
    }
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl ReactorControl for FakeReactor {
    fn ping(&self) -> ControlResult<PingInfo> {
        Ok(PingInfo { device_id: None, pid: 1, version: "test".into(), uptime_s: 1.0 })
    }
    fn set_value(&self, key: &str, value: PlainValue) -> ControlResult<PlainValue> {
        if let Some(e) = self.refuse.lock().unwrap().clone() {
            return Err(e);
        }
        self.enter(format!("set_value {key} {value:?}"))?;
        Ok(value)
    }
    fn manual_set(&self, session: &ManualSession, name: &VarName, value: Value) -> ControlResult<Value> {
        self.enter(format!("manual_set {session} {name} {value:?}"))?;
        Ok(value)
    }
    fn release_manual(&self, session: &ManualSession, resource: &str) -> ControlResult<()> {
        self.enter(format!("release_manual {session} {resource}"))
    }
    fn manual_keepalive(&self, session: &ManualSession) -> ControlResult<Vec<String>> {
        self.enter(format!("manual_keepalive {session}"))?;
        Ok(vec!["hw.heater".into()])
    }
    fn lifecycle_state(&self) -> ControlResult<LifecycleState> {
        Ok(LifecycleState { phase: LifecyclePhase::Idle, experiment: None, generation: None })
    }
    fn join(&self, _: JoinRequest) -> ControlResult<()> {
        Err(ControlError::InvalidState { message: "the fake does not join".into() })
    }
    fn resume(&self, _: ResumeChunk) -> ControlResult<()> {
        Err(ControlError::InvalidState { message: "not loaded".into() })
    }
    fn run(&self, _: RunRequest) -> ControlResult<()> {
        Err(ControlError::InvalidState { message: "not loaded".into() })
    }
    fn stop(&self, experiment: &str, generation: u64) -> ControlResult<()> {
        self.enter(format!("stop {experiment} {generation}"))
    }
    fn add_script(&self, experiment: &str, generation: u64, script: chibio_api::control::ScriptRow) -> ControlResult<()> {
        self.enter(format!("add_script {experiment} {generation} {}", script.name))
    }
    fn activate_script(&self, name: &str) -> ControlResult<()> {
        self.enter(format!("activate_script {name}"))
    }
    fn deactivate_script(&self, name: &str) -> ControlResult<()> {
        self.enter(format!("deactivate_script {name}"))
    }
    fn deactivate_all(&self) -> ControlResult<()> {
        self.enter("deactivate_all".into())
    }
    fn measure(&self, request: MeasureRequest) -> ControlResult<MeasureResult> {
        self.enter(format!("measure {request:?}"))?;
        Err(ControlError::Unavailable { message: "the fake measures nothing".into() })
    }
}

/// The supervisor: a synced clock (or the one set), logs the actions.
#[derive(Default)]
pub struct FakeSupervisor {
    pub log: Mutex<Vec<String>>,
    pub trust: Mutex<Option<ClockTrust>>,
}

impl FakeSupervisor {
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

pub fn time(trust: ClockTrust) -> TimeStatus {
    TimeStatus {
        trust,
        now: EpochMs::from_system_time(std::time::SystemTime::now()),
        unconfirmed_since: None,
        ntp_synchronized: trust == ClockTrust::Synced,
        last_confirmation: None,
    }
}

impl ControlService for FakeSupervisor {
    fn rescan(&self) -> ControlResult<Vec<DeviceSummary>> {
        self.log.lock().unwrap().push("rescan".into());
        Ok(Vec::new())
    }
    fn presence_ping(&self) -> ControlResult<()> {
        Ok(())
    }
    fn restart_reactor(&self, device: &DeviceId) -> ControlResult<()> {
        self.log.lock().unwrap().push(format!("restart_reactor {device}"));
        Ok(())
    }
    fn time_status(&self) -> ControlResult<TimeStatus> {
        Ok(time(self.trust.lock().unwrap().unwrap_or(ClockTrust::Synced)))
    }
    fn confirm_time(&self, now: EpochMs) -> ControlResult<TimeStatus> {
        self.log.lock().unwrap().push(format!("confirm_time {}", now.0));
        *self.trust.lock().unwrap() = Some(ClockTrust::UserConfirmed);
        Ok(time(ClockTrust::UserConfirmed))
    }
    fn reset_fault(&self, device: &DeviceId) -> ControlResult<()> {
        self.log.lock().unwrap().push(format!("reset_fault {device}"));
        Ok(())
    }
    fn reset_heater_lock(&self, device: &DeviceId) -> ControlResult<()> {
        self.log.lock().unwrap().push(format!("reset_heater_lock {device}"));
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The stack

pub struct Stack {
    pub sock: tempfile::TempDir,
    pub data: tempfile::TempDir,
    pub app: Router,
    pub sup: Arc<FakeSupervisor>,
    pub reactors: Vec<(DeviceId, Arc<FakeReactor>)>,
    servers: Mutex<Vec<chibio_cq::Server>>,
    dl: Mutex<Option<(Arc<Datalogger>, chibio_cq::Server)>>,
    manager: Mutex<Option<Manager>>,
    /// The journal the manager's `logs` reads.
    pub journal: Arc<chibio_manager::journal::FakeJournal>,
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

impl Stack {
    /// Reactors A and B, a synced clock, no experiment; the manager and the
    /// datalogger up.
    pub fn new() -> Stack {
        let sock = tempfile::Builder::new().prefix("cbweb").tempdir_in("/tmp").unwrap();
        let data = tempfile::tempdir().unwrap();
        let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std");
        copy_dir(&repo, &data.path().join("scripts/std"));
        let sup = Arc::new(FakeSupervisor::default());
        let b = supervisor_wire::server_builder().ext_listener(supervisor_wire::ext_socket_path(sock.path()));
        let mut servers =
            vec![supervisor_wire::serve(b, Arc::new(supervisor_wire::SyncSupervisor::new(sup.clone()))).unwrap()];
        let mut reactors = Vec::new();
        for d in [dev(A), dev(B)] {
            let r = Arc::new(FakeReactor::default());
            let b = reactor_wire::server_builder().ext_listener(reactor_wire::ext_socket_path(sock.path(), &d));
            servers.push(reactor_wire::serve(b, Arc::new(reactor_wire::SyncReactor::new(r.clone()))).unwrap());
            reactors.push((d, r));
        }
        let app = chibio_web::router(chibio_web::AppState::new(chibio_web::Config::in_dir(sock.path())));
        let s = Stack {
            sock,
            data,
            app,
            sup,
            reactors,
            servers: Mutex::new(servers),
            dl: Mutex::new(None),
            manager: Mutex::new(None),
            journal: Arc::default(),
        };
        s.start_datalogger();
        s.start_manager();
        s
    }

    pub fn reactor(&self, d: &str) -> &Arc<FakeReactor> {
        &self.reactors.iter().find(|(x, _)| x.as_str() == d).unwrap().1
    }

    pub fn start_datalogger(&self) {
        let ds = Datalogger::new(SystemClock::shared(), DataloggerConfig::new(self.data.path()));
        ds.spawn_committer().unwrap();
        let srv = chibio_datalogger::serve::serve(chibio_datalogger::serve::server_builder(self.sock.path()), ds.clone()).unwrap();
        *self.dl.lock().unwrap() = Some((ds, srv));
    }

    pub fn stop_datalogger(&self) {
        if let Some((ds, srv)) = self.dl.lock().unwrap().take() {
            srv.shutdown();
            ds.shutdown_committer();
        }
    }

    pub fn start_manager(&self) {
        let mut local = LocalConfig::new(self.data.path().to_path_buf(), self.data.path().join("scripts"), None);
        local.log_source = self.journal.clone();
        let cfg = ManagerConfig {
            socket_dir: self.sock.path().to_path_buf(),
            local,
            workers: 2,
        };
        *self.manager.lock().unwrap() = Some(Manager::start(cfg).unwrap());
    }

    pub fn stop_manager(&self) {
        let m = self.manager.lock().unwrap().take();
        drop(m);
    }

    /// A reactor's data stream to the datalogger.
    pub fn stream(&self, d: &str) -> DataStream {
        let mut o = DataStreamOptions::new(dl_wire::socket_path(self.sock.path()), format!("reactor-{d}"), true);
        o.connect_interval = Duration::ZERO;
        DataStream::new(o)
    }

    /// The supervisor's data stream (system state).
    pub fn system_stream(&self) -> DataStream {
        let mut o = DataStreamOptions::new(dl_wire::socket_path(self.sock.path()), "supervisor", false);
        o.connect_interval = Duration::ZERO;
        DataStream::new(o)
    }

    /// Waits until the datalogger has passed on what was sent.
    pub fn flush(&self) {
        DataloggerClient::new(dl_wire::ext_socket_path(self.sock.path()), "test").flush().unwrap();
    }
}

/// Sends `entries` (versions from `v0`) and a checkpoint on `s`.
pub fn send_state(s: &DataStream, entries: &[(&str, PlainValue)], v0: u64) {
    let es: Vec<Entry> = entries.iter().enumerate().map(|(i, (k, v))| Entry::set(*k, v.clone()).at(v0 + i as u64)).collect();
    let all = es.clone();
    let b = Batch { entries: es, checkpoint: Some(CheckpointArgs { commit: false, sync: false, ..Default::default() }), ..Batch::default() };
    s.send("coordinator", b, &mut || all.clone());
}

pub fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let t0 = std::time::Instant::now();
    while !f() {
        assert!(t0.elapsed() < Duration::from_secs(10), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

impl Stack {
    pub async fn call(&self, method: &str, uri: &str, body: Option<Json>) -> (StatusCode, Json) {
        let (s, bytes) = self.raw(method, uri, body).await;
        let v = if bytes.is_empty() { Json::Null } else { serde_json::from_slice(&bytes).unwrap_or(Json::Null) };
        (s, v)
    }

    pub async fn raw(&self, method: &str, uri: &str, body: Option<Json>) -> (StatusCode, Vec<u8>) {
        let (s, _, b) = self.raw_h(method, uri, body).await;
        (s, b)
    }

    pub async fn raw_h(
        &self,
        method: &str,
        uri: &str,
        body: Option<Json>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(serde_json::to_vec(&b).unwrap())
            }
            None => Body::empty(),
        };
        let resp = self.app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap().to_vec();
        (status, headers, bytes)
    }

    pub async fn get(&self, uri: &str) -> (StatusCode, Json) {
        self.call("GET", uri, None).await
    }
    pub async fn post(&self, uri: &str, body: Option<Json>) -> (StatusCode, Json) {
        self.call("POST", uri, body).await
    }
    pub async fn put(&self, uri: &str, body: Json) -> (StatusCode, Json) {
        self.call("PUT", uri, Some(body)).await
    }
}

// ---------------------------------------------------------------------------
// Server-Sent Events client
// ---------------------------------------------------------------------------

pub struct Sse {
    body: std::pin::Pin<Box<dyn futures::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Send>>,
    buf: String,
    /// This connection's manual-control session (its first event).
    pub session: String,
}

impl Sse {
    /// Opens `uri` as an event stream and reads its `session` event.
    pub async fn open(s: &Stack, uri: &str) -> Sse {
        let req = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let resp = s.app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/event-stream");
        let mut c = Sse { body: Box::pin(resp.into_body().into_data_stream()), buf: String::new(), session: String::new() };
        let (ev, d) = c.next(Duration::from_secs(3)).await;
        assert_eq!(ev, "session", "{d}");
        c.session = d["session"].as_str().unwrap().to_string();
        c
    }

    /// The next event (`event`, parsed `data`), skipping keep-alive comments;
    /// panics after `wait`.
    pub async fn next(&mut self, wait: Duration) -> (String, Json) {
        use futures::StreamExt;
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            if let Some(i) = self.buf.find("\n\n") {
                let block: String = self.buf.drain(..i + 2).collect();
                let (mut ev, mut data) = (String::from("message"), String::new());
                for line in block.lines() {
                    if let Some(v) = line.strip_prefix("event:") {
                        ev = v.trim().to_string();
                    } else if let Some(v) = line.strip_prefix("data:") {
                        data.push_str(v.strip_prefix(' ').unwrap_or(v));
                    }
                }
                if data.is_empty() {
                    continue; // comment / keep-alive
                }
                return (ev, serde_json::from_str(&data).unwrap());
            }
            let chunk = tokio::time::timeout_at(deadline, self.body.next())
                .await
                .expect("no event in time")
                .expect("stream ended")
                .unwrap();
            self.buf.push_str(std::str::from_utf8(&chunk).unwrap());
        }
    }

    /// The next event named `name` (others are skipped).
    pub async fn next_named(&mut self, name: &str, wait: Duration) -> Json {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let (ev, d) = self.next(left).await;
            if ev == name {
                return d;
            }
        }
    }
}
