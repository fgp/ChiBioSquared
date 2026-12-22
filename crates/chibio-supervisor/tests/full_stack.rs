//! Full-stack tests (docs/design.md, "Testing"): the real binaries
//! (`chibio-supervisor`, `chibio-hal --backend sim`, `chibio-reactor`,
//! `chibio-datalogger`, `chibio-manager`) as
//! separate processes in a temporary socket and data directory, driven over
//! RPC like the web service or `chibioctl` would.
//!
//! The experiment calls go to the manager (design.md 7.12), as from the web.
//!
//! * `kill_tests`: an experiment with M0, M2 added later (a stub thermostat at
//!   30 °C + the std chemostat and od + a 1 s probe script); kill -9 of a
//!   reactor (others unaffected, respawned, resumes), of the HAL (reactors
//!   keep their processes and state, HAL respawned, outputs re-applied), of
//!   the supervisor (every child exits through the parent pipe, the HAL
//!   switching off first; a new supervisor starts the stack afresh and the
//!   runs resume), a clean supervisor restart (runs resume), then the end
//!   of the experiment with the documented folder tree and a CSV export of
//!   both devices.
//! * `the_manager_learns_the_reactors_and_is_restarted`: the real manager
//!   learns the reactors from the presence notices, again after it was
//!   killed (`presence_ping` at its start) and after a reactor restart; a
//!   hung manager (`SIGSTOP`) is found by its `ping` and replaced.
//! * `a_restart_leaves_no_unmarked_gap_in_the_records`: after kill -9 of
//!   the supervisor and after a clean restart, the stored records have no
//!   gap in `seq` (invariant V9; lost items are marked by `records_lost`
//!   events, which have a `seq` of their own).
//! * `a_reactor_killed_after_a_checkpoint_resumes_its_state`: with the
//!   periodic commit long ago, a reactor killed right after a checkpoint
//!   with a change resumes the changed state (soak finding, WP13b3).
//! * `clock_trust_and_a_lost_pointer`: `Unconfirmed` without NTP,
//!   `create_experiment` refused without / accepted with a confirmation, the
//!   confirmation survives a supervisor restart, NTP takes over; a deleted
//!   `current_experiment.json` leaves the experiment half-created, which
//!   the user deletes.
//!
//! The binaries of other packages are built on demand (`cargo build`).
//! Records are read from the experiment database, as the web does; the
//! datalogger commits every second here (`CHIBIO_COMMIT_INTERVAL`, inherited
//! from the supervisor).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Once;
use std::time::{Duration, Instant};

use chibio_api::control::{
    ControlError, ControlService, CreateExperiment, ExperimentCondition, LifecyclePhase,
    MemberSpec, ReactorControl, RunConfig, ScriptSpec,
};
use chibio_api::stream::PlainValue;
use chibio_api::hal::Controller;
use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::DeviceId;
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::{Clock, SystemClock};
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};
use chibio_cq::services::supervisor::{self as supervisor_wire, SupervisorClient};

#[path = "full_stack/stress.rs"]
mod stress;

const PROBE: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe.n = state.n; }
"#;

/// Stands in for the std thermostat: this test is about kill / restart, not
/// regulation. Always "at target", so that the OD calibration starts at once;
/// it owns the heater (like the real one) but never heats.
const THERMOSTAT_STUB: &str = r#"
describe(#{ title: "Stub thermostat" });
own(["heater"]);
declare_variable("target", #{ defaultvalue: 30.0, min: 0.0, max: 50.0, direction: "bidirectional", record: true,
                    role: "temperature_setpoint" });
declare_variable("thermalized", #{ defaultvalue: true, persist: false });
"#;

/// Spins in its handler while `spin.running` is set (not persisted: a resumed
/// run doesn't spin again).
const SPIN: &str = r#"
declare_variable("running", #{ direction: "input", defaultvalue: false, persist: false });
on(every(1.0), "run");
fn run(info) { while spin.running { } }
"#;

/// Owns the heater and the stirrer and switches both on (the simulator's
/// heater: no hardware here).
const HEATSTIR: &str = r#"
own(["heater", "stir"]);
on(every(1.0), "on_");
fn on_(info) { hw.heater.duty = 0.4; hw.stir.level = 0.5; }
"#;

/// On the device (no cargo, no build tree) `CHIBIO_BIN_DIR` (as in the testkit) names the
/// directory of the deployed binaries and `CHIBIO_SCRIPT_DIR` the
/// repository's `scripts`; nothing is built then.
const ENV_BIN_DIR: &str = "CHIBIO_BIN_DIR";
const ENV_SCRIPT_DIR: &str = "CHIBIO_SCRIPT_DIR";
/// `real`: the stack runs on `--backend real` (on the device, with its
/// reactors; only the stress test is meant for that), else on the simulator.
const ENV_BACKEND: &str = "CHIBIO_STACK_BACKEND";
/// The number of reactors the stack has (default 2, the simulator's).
const ENV_REACTORS: &str = "CHIBIO_STACK_REACTORS";
/// Set: the temporary directory (data, logs) is kept, for the analysis of a
/// failed run.
const ENV_KEEP: &str = "CHIBIO_STACK_KEEP";

/// The stack runs on the real hardware.
fn real_backend() -> bool {
    std::env::var(ENV_BACKEND).is_ok_and(|b| b == "real")
}

fn reactor_count() -> usize {
    std::env::var(ENV_REACTORS).ok().and_then(|n| n.parse().ok()).unwrap_or(2)
}

fn bin_dir() -> PathBuf {
    if let Some(d) = std::env::var_os(ENV_BIN_DIR) {
        return PathBuf::from(d);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_chibio-supervisor"))
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Builds `chibio-hal`, `chibio-reactor` and `chibio-datalogger` next to the
/// supervisor binary.
fn build_children() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        if std::env::var_os(ENV_BIN_DIR).is_some() {
            return;
        }
        let release = bin_dir().ends_with("release");
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args([
            "build",
            "-q",
            "-p",
            "chibio-hal",
            "-p",
            "chibio-control",
            "-p",
            "chibio-datalogger",
            "-p",
            "chibio-manager",
            "--bins",
        ]);
        if release {
            cmd.arg("--release");
        }
        let st = cmd.status().expect("running cargo build");
        assert!(st.success(), "building the child binaries failed");
    });
}

fn repo_scripts() -> PathBuf {
    if let Some(d) = std::env::var_os(ENV_SCRIPT_DIR) {
        return PathBuf::from(d);
    }
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts")
}

/// The test's script library at `dir`: the repository's scripts and the
/// test's own (`test/thermostat.rhai`, `test/probe.rhai`). The supervisor
/// copies it into the experiment, where the reactors read it.
fn make_library(dir: &Path) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                copy(&e.path(), &to.join(e.file_name()));
            } else {
                std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
            }
        }
    }
    copy(&repo_scripts(), dir);
    std::fs::create_dir_all(dir.join("test")).unwrap();
    std::fs::write(dir.join("test/thermostat.rhai"), THERMOSTAT_STUB).unwrap();
    std::fs::write(dir.join("test/probe.rhai"), PROBE).unwrap();
    std::fs::write(dir.join("test/spin.rhai"), SPIN).unwrap();
    std::fs::write(dir.join("test/heatstir.rhai"), HEATSTIR).unwrap();
}

fn wait_for<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            t0.elapsed() < timeout,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn sigterm(pid: u32) {
    // SAFETY: kill(2) on a pid of a process this test started.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
}

fn sigkill(pid: u32) {
    // SAFETY: as above.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
}

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, r)| !r.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

struct Stack {
    _tmp: tempfile::TempDir,
    sock: tempfile::TempDir,
    data: PathBuf,
    library: PathBuf,
    ntp_flag: PathBuf,
    log_dir: PathBuf,
    sup: Option<Child>,
    starts: u32,
    /// Further supervisor arguments.
    extra: Vec<String>,
    /// The datalogger's commit interval (s).
    commit_interval: u32,
    /// Further environment of the supervisor (inherited by its children).
    env: Vec<(String, String)>,
}

impl Stack {
    fn new() -> Stack {
        build_children();
        let tmp = tempfile::Builder::new().prefix("cbstack").disable_cleanup(std::env::var_os(ENV_KEEP).is_some()).tempdir().unwrap();
        if std::env::var_os(ENV_KEEP).is_some() {
            eprintln!("[stack] data and logs in {}", tmp.path().display());
        }
        // Unix socket paths are short: use /tmp directly.
        let sock = tempfile::Builder::new()
            .prefix("cbfs")
            .tempdir_in("/tmp")
            .unwrap();
        let data = tmp.path().join("data");
        let log_dir = tmp.path().join("logs");
        std::fs::create_dir_all(&log_dir).unwrap();
        let library = tmp.path().join("library");
        make_library(&library);
        Stack {
            library,
            ntp_flag: tmp.path().join("ntp-synchronized"),
            _tmp: tmp,
            sock,
            data,
            log_dir,
            sup: None,
            starts: 0,
            extra: Vec::new(),
            commit_interval: 1,
            env: Vec::new(),
        }
    }

    fn set_ntp(&self, synced: bool) {
        if synced {
            std::fs::write(&self.ntp_flag, b"").unwrap();
        } else {
            let _ = std::fs::remove_file(&self.ntp_flag);
        }
    }

    fn start(&mut self) {
        self.starts += 1;
        let log =
            std::fs::File::create(self.log_dir.join(format!("supervisor-{}.log", self.starts)))
                .unwrap();
        let backend: &[&str] = if real_backend() {
            &["--backend", "real"]
        } else {
            &["--backend", "sim", "--sim-reactors", "M0,M2", "--sim-seed", "5"]
        };
        let child = Command::new(bin_dir().join("chibio-supervisor"))
            .args(backend)
            .arg("--socket-dir")
            .arg(self.sock.path())
            .arg("--data-dir")
            .arg(&self.data)
            .arg("--script-dir")
            .arg(&self.library)
            .arg("--ntp-flag")
            .arg(&self.ntp_flag)
            .args([
                "--no-timedatectl",
                "--no-set-system-clock",
                "--ping-interval",
                "1",
                "--rescan-interval",
                "5",
                "--max-backoff",
                "2",
                "--max-poll-failures",
                "5",
            ])
            .args(&self.extra)
            .env("RUST_LOG", "info")
            .env("CHIBIO_COMMIT_INTERVAL", self.commit_interval.to_string())
            .envs(self.env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("spawning chibio-supervisor");
        self.sup = Some(child);
        wait_for("the control socket", Duration::from_secs(20), || {
            self.client().time_status().ok()
        });
        wait_for("the manager", Duration::from_secs(30), || self.control().current_experiment().ok());
    }

    fn client(&self) -> SupervisorClient {
        SupervisorClient::new(supervisor_wire::ext_socket_path(self.sock.path()), "full-stack")
    }

    fn reactor(&self, d: &DeviceId) -> Rx {
        Rx {
            client: ReactorClient::new(reactor_wire::ext_socket_path(self.sock.path(), d), "full-stack"),
            sock: self.sock.path().to_path_buf(),
            device: d.clone(),
        }
    }

    fn sup_pid(&self) -> u32 {
        self.sup.as_ref().unwrap().id()
    }

    /// SIGTERM and wait for a clean exit.
    fn stop(&mut self) {
        let mut c = self.sup.take().unwrap();
        sigterm(c.id());
        let t0 = Instant::now();
        loop {
            if let Some(st) = c.try_wait().unwrap() {
                assert!(st.success(), "supervisor exit status {st}");
                return;
            }
            assert!(
                t0.elapsed() < Duration::from_secs(90),
                "the supervisor did not stop"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn kill9(&mut self) {
        let mut c = self.sup.take().unwrap();
        c.kill().unwrap();
        c.wait().unwrap();
    }

    /// The HAL's pid (the peer of its socket), if it serves.
    fn hal_pid(&self) -> Option<u32> {
        use std::os::fd::AsFd;
        let path = chibio_cq::services::hal::socket_path(self.sock.path());
        let fd = chibio_cq::sock::connect(&path, Duration::from_millis(200), 4096).ok()?;
        chibio_cq::sock::peer_pid(fd.as_fd()).filter(|&p| p > 0)
    }

    fn hal(&self) -> chibio_cq::services::hal::HalClient {
        chibio_cq::services::hal::HalClient::new(chibio_cq::services::hal::ext_socket_path(self.sock.path()), "test")
    }

    fn datalogger_pid(&self) -> Option<u32> {
        chibio_cq::pidlock::holder(&self.sock.path().join("datalogger.lock"))
    }

    fn manager_pid(&self) -> Option<u32> {
        chibio_cq::pidlock::holder(&chibio_manager::lock_path(self.sock.path()))
    }

    /// The manager's control service.
    fn control(&self) -> chibio_manager::api::ControlClient {
        chibio_manager::api::ControlClient::new(chibio_manager::control_socket(self.sock.path()))
            .with_deadline(Duration::from_secs(5))
    }

    /// The manager's control service with a deadline for the long calls
    /// (create, end: the stops, the flush, the datalogger's close).
    fn control_long(&self) -> chibio_manager::api::ControlClient {
        self.control().with_deadline(Duration::from_secs(120))
    }

    /// Every reactor (2, or `CHIBIO_STACK_REACTORS`) with a running process
    /// that answers; returns them by slot. (The supervisor has no
    /// `list_reactors` any more: the HAL's devices, the reactors' lock files
    /// and their `status`.)
    fn reactors_up(&self) -> Vec<Up> {
        let n = reactor_count();
        wait_for(&format!("{n} running reactor processes"), Duration::from_secs(120), || {
            let mut d = self.hal().devices().ok()?;
            d.sort_by_key(|d| d.slot);
            let l: Vec<Up> = d
                .iter()
                .filter_map(|d| {
                    let pid = chibio_cq::pidlock::holder(&reactor_wire::lock_path(self.sock.path(), &d.device_id))?;
                    self.reactor(&d.device_id).ping().ok()?;
                    Some(Up { device_id: d.device_id.clone(), pid })
                })
                .collect();
            (l.len() == n).then_some(l)
        })
    }

    /// Every pid of the stack's children now.
    fn child_pids(&self) -> Vec<u32> {
        let mut v: Vec<u32> = std::fs::read_dir(self.sock.path())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.starts_with("reactor-") && n.ends_with(".lock")
            })
            .filter_map(|e| chibio_cq::pidlock::holder(&e.path()))
            .collect();
        v.extend(self.hal_pid());
        v.extend(self.datalogger_pid());
        v.extend(self.manager_pid());
        v
    }

    fn log(&self, n: u32) -> String {
        std::fs::read_to_string(self.log_dir.join(format!("supervisor-{n}.log"))).unwrap_or_default()
    }

    fn print_logs(&self) {
        for e in std::fs::read_dir(&self.log_dir).unwrap().flatten() {
            let s = std::fs::read_to_string(e.path()).unwrap_or_default();
            let tail: Vec<&str> = s.lines().rev().take(80).collect();
            eprintln!("==== {} (tail) ====", e.path().display());
            for l in tail.iter().rev() {
                eprintln!("{l}");
            }
        }
    }
}

impl Drop for Stack {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.print_logs();
        }
        // Leave nothing running: children are in their own process groups.
        let pids = self.child_pids();
        if let Some(mut c) = self.sup.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        for p in pids {
            sigkill(p);
        }
    }
}

/// A running reactor process.
struct Up {
    device_id: DeviceId,
    pid: u32,
}

fn pid_of(e: &Up) -> u32 {
    e.pid
}

fn run_config() -> RunConfig {
    let spec = |n: &str, path: &str| ScriptSpec { name: n.into(), path: path.into() };
    RunConfig {
        scripts: vec![
            spec("thermostat", "test/thermostat.rhai"),
            spec("chemostat", "std/chemostat.rhai"),
            spec("od", "std/od.rhai"),
            spec("probe", "test/probe.rhai"),
        ],
    }
}

/// A reactor's client, and where its live values are: the datalogger's
/// stream.
struct Rx {
    client: ReactorClient,
    sock: PathBuf,
    device: DeviceId,
}

impl std::ops::Deref for Rx {
    type Target = ReactorClient;
    fn deref(&self) -> &ReactorClient {
        &self.client
    }
}

/// The reactor's live keys from the datalogger's stream: the snapshot of
/// a new subscription (read until 300 ms pass without an item).
fn live(r: &Rx) -> Option<std::collections::BTreeMap<String, PlainValue>> {
    use chibio_api::stream::{ListenRequest, StreamItem};
    use chibio_cq::services::datalogger as dl;
    let req = ListenRequest { devices: Some(vec![r.device.clone()]), ..ListenRequest::default() };
    let mut l = dl::DataloggerListen::connect(dl::ext_socket_path(&r.sock), "full-stack", req).ok()?;
    let mut m = std::collections::BTreeMap::new();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        match l.next(Duration::from_millis(300)).ok()? {
            Some(StreamItem::Values { device: Some(d), entries }) if d == r.device => {
                for e in entries {
                    match e.value {
                        Some(v) => m.insert(e.key, v),
                        None => m.remove(&e.key),
                    };
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    Some(m)
}

fn var(r: &Rx, name: &str) -> Option<PlainValue> {
    live(r)?.remove(&format!("var/{name}"))
}

fn set(r: &Rx, name: &str, v: Value) {
    r.set_value(&format!("var/{name}"), PlainValue::from(v)).unwrap();
}

/// Activates the chemostat and `od`, which calibrates first: fast, 3 readings a minute apart
/// (the stub thermostat is always thermalized).
fn calibrate(r: &Rx) {
    set(r, "od.window", Value::Int(3));
    set(r, "od.max_error", Value::Float(0.2));
    set(r, "od.max_drift", Value::Float(0.1));
    r.activate_script("chemostat").unwrap();
    r.activate_script("od").unwrap();
    set(r, "od.calibrate", Value::Bool(true));
    wait_calibrated(r);
}

fn wait_calibrated(r: &Rx) {
    wait_for("the OD calibration settled", Duration::from_secs(300), || {
        (var(r, "od.calibrated") == Some(PlainValue::Bool(true))).then_some(())
    });
}

/// The test's member: its scripts at the first start, nothing active.
fn member(d: &DeviceId) -> MemberSpec {
    MemberSpec { device: d.clone(), scripts: run_config().scripts }
}

/// Sets the options of the test's scripts (the manager joined the reactor
/// with them) while they are inactive, and switches them on.
fn join_and_activate(r: &Rx) {
    wait_for("the reactor runs", Duration::from_secs(20), || running(r).then_some(()));
    set(r, "thermostat.target", Value::Float(30.0));
    for n in ["thermostat", "probe"] {
        r.activate_script(n).unwrap();
    }
    calibrate(r);
}

/// The committed records of `device` in the current experiment (at most a
/// commit interval, 1 s, behind).
fn all_records(st: &Stack, device: &DeviceId) -> Vec<Record> {
    let db = st.control().current_experiment().unwrap().expect("a current experiment").db_path;
    chibio_store_read::DbReader::open(Path::new(&db)).unwrap().records(device, 0, None).unwrap()
}

fn events(recs: &[Record], name: &str) -> usize {
    recs.iter()
        .filter(|r| matches!(&r.body, RecordBody::Event { event, .. } if event == name))
        .count()
}

fn probe_n(r: &Rx) -> i64 {
    match var(r, "probe.n") {
        Some(PlainValue::Int(i)) => i,
        _ => -1,
    }
}

fn running(r: &Rx) -> bool {
    r.lifecycle_state().is_ok_and(|s| s.phase == LifecyclePhase::Running)
}

/// A script's `status/script/<name>` key from the reactor's live keys.
fn script_status(r: &Rx, name: &str) -> Option<chibio_api::control::ScriptStatus> {
    script_status_in(&live(r)?, name)
}

/// A script's `status/script/<name>` key from live keys read before.
fn script_status_in(live: &std::collections::BTreeMap<String, PlainValue>, name: &str) -> Option<chibio_api::control::ScriptStatus> {
    let mut j = live.get(&format!("status/script/{name}"))?.to_json();
    let m = j.as_object_mut()?;
    m.entry("timers").or_insert(serde_json::Value::Array(Vec::new()));
    m.entry("last_run").or_insert(serde_json::Value::Null);
    serde_json::from_value(j).ok()
}

/// Waits until the probe of `r` has advanced by `by` from now.
fn probe_advances(r: &Rx, by: i64, what: &str) {
    let n0 = probe_n(r);
    wait_for(what, Duration::from_secs(30), || {
        (probe_n(r) >= n0 + by && n0 >= 0).then_some(())
    });
}

#[test]
fn kill_tests() {
    let mut st = Stack::new();
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let (m0, m2) = (l[0].device_id.clone(), l[1].device_id.clone());
    let (r0, r2) = (st.reactor(&m0), st.reactor(&m2));

    // An experiment: M0 a member from the start, M2 added later.
    let exp = st
        .control_long()
        .create_experiment(CreateExperiment {
            name: "full stack".into(),
            confirm_time: None,
            default_config: Some(run_config()),
            members: vec![member(&m0)],
        })
        .unwrap();
    assert!(exp.current);
    assert_eq!(exp.file.devices, vec![m0.clone()]);
    join_and_activate(&r0);
    probe_advances(&r0, 3, "M0's probe");
    assert_eq!(r2.lifecycle_state().unwrap().phase, LifecyclePhase::Idle, "M2 is no member yet");
    // A member can't be added again; M2 joins as a first start.
    assert!(matches!(
        st.control().add_device(member(&m0)),
        Err(ControlError::InvalidState { .. })
    ));
    st.control().add_device(member(&m2)).unwrap();
    join_and_activate(&r2);
    probe_advances(&r2, 3, "M2's probe");
    st.control().set_name(m0.clone(), Some("R-zero".into())).unwrap();

    // --- kill -9 a reactor process ---
    let l = st.reactors_up();
    let (p0, p2) = (pid_of(&l[0]), pid_of(&l[1]));
    sigkill(p0);
    // M2 is unaffected meanwhile.
    probe_advances(&r2, 3, "M2's probe while M0 is down");
    let l = wait_for("M0 respawned", Duration::from_secs(30), || {
        let l = st.reactors_up();
        (pid_of(&l[0]) != p0).then_some(l)
    });
    assert_eq!(pid_of(&l[1]), p2, "M2's process must not change");
    assert!(st.log(1).contains("killed by signal 9; may be the real-time limit"), "the exit logged with its likely cause");
    wait_for("M0 resumed", Duration::from_secs(30), || {
        running(&r0).then_some(())
    });
    // The active set and the calibration go into the checkpoint with the
    // periodic 60 s commit (none at an activation), so
    // depending on the timing the respawned process resumes with them or
    // knows none: what is not active (or not calibrated) is brought back by
    // the user, as here.
    let inactive = |n: &str| {
        script_status(&r0, n).is_some_and(|x| matches!(x.state, chibio_api::control::ScriptState::Inactive))
    };
    for n in ["thermostat", "probe", "chemostat", "od"] {
        if inactive(n) {
            r0.activate_script(n).unwrap();
        }
    }
    wait_calibrated(&r0);
    probe_advances(&r0, 3, "M0's probe after the respawn");
    assert!(
        events(&all_records(&st, &m0), "resume") >= 1,
        "a resume event after the respawn"
    );

    // --- kill -9 the HAL ---
    let hal_pid = st.hal_pid().expect("the HAL serves");
    let reapplied_before = events(&all_records(&st, &m0), "outputs_reapplied");
    sigkill(hal_pid);
    let new_hal = wait_for("the HAL respawned", Duration::from_secs(60), || {
        let pid = st.hal_pid().filter(|&p| p != hal_pid)?;
        st.hal().hal_info().ok().map(|_| pid)
    });
    assert_ne!(new_hal, hal_pid);
    wait_for("both runs running again", Duration::from_secs(60), || {
        (running(&r0) && running(&r2)).then_some(())
    });
    probe_advances(&r0, 2, "M0's probe after the HAL restart");
    probe_advances(&r2, 2, "M2's probe after the HAL restart");
    wait_for("outputs re-applied", Duration::from_secs(30), || {
        (events(&all_records(&st, &m0), "outputs_reapplied") > reapplied_before).then_some(())
    });
    let hal = chibio_cq::services::hal::HalClient::new(chibio_cq::services::hal::ext_socket_path(st.sock.path()), "test");
    wait_for("outputs on in the new HAL", Duration::from_secs(30), || {
        use chibio_api::hal::{Controller, Reactor};
        let d = hal.devices().ok()?;
        d.iter()
            .map(|d| hal.device(&d.device_id).info().ok())
            .all(|i| i.is_some_and(|i| !i.outputs.is_empty() && !i.leases.is_empty()))
            .then_some(())
    });
    let l = st.reactors_up();
    assert_eq!(pid_of(&l[1]), p2, "reactor processes survive a HAL restart");

    // --- kill -9 the supervisor: every child exits through the pipe ---
    let before = st.child_pids();
    assert_eq!(before.len(), 5, "two reactors, the HAL, the datalogger and the manager: {before:?}");
    let log_n = st.starts;
    st.kill9();
    wait_for("every child exited", Duration::from_secs(60), || {
        before.iter().all(|p| !alive(*p)).then_some(())
    });
    let log = st.log(log_n);
    let gone = log.matches("the supervisor is gone (end of file on the parent pipe)").count();
    assert_eq!(gone, 5, "each child saw the pipe's end:\n{log}");
    // The HAL shut down as on SIGTERM: all-off first, then the watchdog.
    let hal_down = log.find("HAL core shutting down").expect("the HAL's shutdown");
    assert!(log[hal_down..].contains("chibio-hal stopped"), "a clean HAL shutdown");
    assert!(!log.contains("all-off on shutdown incomplete"));
    // The reactors shut down cleanly (their owners sent their last values).
    assert!(log.matches("shut down; exiting").count() == 2, "{log}");
    // --- the stack comes back: every process afresh, the runs resume ---
    st.start();
    let l = st.reactors_up();
    let pids: Vec<u32> = l.iter().map(pid_of).collect();
    assert!(pids.iter().all(|p| !before.contains(p)), "new reactor processes");
    let new_hal = st.hal_pid().expect("a new HAL");
    assert!(!before.contains(&new_hal));
    wait_for("both runs running again after the supervisor's death", Duration::from_secs(60), || {
        (running(&r0) && running(&r2)).then_some(())
    });
    probe_advances(&r2, 2, "M2's probe after the stack came back");

    // --- clean supervisor restart: everything stops and resumes ---
    let n_before = probe_n(&r0);
    st.stop();
    assert!(
        !alive(new_hal) && pids.iter().all(|p| !alive(*p)),
        "children stopped with the supervisor"
    );
    st.start();
    st.reactors_up();
    wait_for(
        "runs resumed after the restart",
        Duration::from_secs(60),
        || (running(&r0) && running(&r2)).then_some(()),
    );
    let recs = all_records(&st, &m0);
    assert!(
        events(&recs, "resume") >= 2,
        "resume events"
    );
    probe_advances(&r0, 2, "M0's probe after the clean restart");
    assert!(n_before > 0);

    // --- history: read from the database, as the web does ---
    let hq = chibio_api::control::HistoryQuery { names: vec!["probe.n".into()], max_points: 50, ..Default::default() };
    let ctl = st.control();
    let db = PathBuf::from(ctl.current_experiment().unwrap().unwrap().db_path);
    let live = chibio_store_read::history_with(&db, &m0, &hq).unwrap();
    let live_n: u32 = live.series[0].points.iter().map(|p| p.n).sum();
    assert!(live_n > 0, "{live:?}");

    // The running experiment cannot be deleted.
    let running_folder = ctl.current_experiment().unwrap().unwrap().file.folder;
    assert!(matches!(
        ctl.delete_experiment(running_folder),
        Err(chibio_api::control::ControlError::InvalidState { .. })
    ));

    // --- end the experiment ---
    let ended = st.control_long().end_experiment().unwrap();
    // The end committed everything the reactors sent.
    let hist = chibio_store_read::history_with(Path::new(&ended.db_path), &m0, &hq).unwrap();
    let hist_n: u32 = hist.series[0].points.iter().map(|p| p.n).sum();
    assert!(hist_n >= live_n, "{hist_n} < {live_n}");
    assert!(hist.last_seq >= live.last_seq);
    let state = ctl.experiment_state(Some(ended.file.folder.clone())).unwrap();
    assert_eq!(state.experiment.file.folder, ended.file.folder);
    let mut devices = state.reactors.iter().map(|r| r.device.clone()).collect::<Vec<_>>();
    devices.sort();
    let mut want = [m0.clone(), m2.clone()];
    want.sort();
    assert_eq!(devices, want);
    let r = state.reactors.iter().find(|r| r.device == m0).expect("M0");
    let th = r.scripts.iter().find(|s| s.name == "thermostat").expect("thermostat");
    // Named by its file in the experiment's copy, which holds the source.
    assert_eq!(th.path, "test/thermostat.rhai");
    assert!(th.file.starts_with(&ended.path) && th.title == "Stub thermostat", "{} {}", th.file, th.title);
    let source = std::fs::read_to_string(&th.file).unwrap();
    assert!(source.contains("thermalized"));
    assert_eq!(th.sha256, chibio_store_read::sha256_hex(source.as_bytes()));
    assert!(!th.runs.is_empty() && th.runs.iter().all(|x| x.off.is_some()), "{:?}", th.runs);
    assert_eq!(th.runs.last().unwrap().off_by.as_deref(), Some("experiment_end"));
    assert!(th.variables.iter().any(|v| v.name.as_str() == "thermostat.target" && v.meta.is_some()));
    assert!(th.variables.iter().any(|v| v.meta.as_ref().is_some_and(|m| !m.persist)), "{:?}", th.variables);
    assert!(r.variables.keys().all(|n| n.namespace() == "hw") && !r.variables.is_empty());
    assert!(matches!(
        ctl.experiment_state(Some("no-such-experiment".into())),
        Err(chibio_api::control::ControlError::NotFound { .. })
    ));
    assert!(ended.file.ended.is_some());
    let mut devices = ended.file.devices.clone();
    devices.sort();
    assert_eq!(devices, want);
    assert_eq!(
        ended.file.reactor_names.get(&m0).map(String::as_str),
        Some("R-zero")
    );
    assert!(ctl.current_experiment().unwrap().is_none());
    for r in [&r0, &r2] {
        assert_eq!(r.lifecycle_state().unwrap().phase, LifecyclePhase::Idle);
    }
    assert!(!st.data.join("state/current_experiment.json").exists());
    let dir = PathBuf::from(&ended.path);
    // Everything is in the experiment database; the WAL was truncated at the end.
    let db = dir.join("experiment.sqlite");
    assert!(db.is_file());
    assert_eq!(
        std::fs::metadata(dir.join("experiment.sqlite-wal")).map(|m| m.len()).unwrap_or(0),
        0,
        "WAL truncated"
    );
    let r = chibio_store_read::DbReader::open(&db).unwrap();
    let members = r.members().unwrap();
    for d in [&m0, &m2] {
        // The manager's record of the member: its scripts and its join.
        let m = members.iter().find(|m| &m.device == d).expect("a member");
        assert!(m.joined_at.is_some(), "the join recorded");
        let mut names: Vec<&str> = m.scripts.iter().map(|s| s.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["chemostat", "od", "probe", "thermostat"]);
        assert!(r.state_commit(d).unwrap().is_some(), "a committed state per device");
        assert!(r.last_seq(d).unwrap() >= 1);
    }
    drop(r);
    // The CSV files as a download streams them.
    let mut ctl_long = st.control_long();
    let folder = ended.file.folder.clone();
    let mut csv_of = |d: &DeviceId| {
        let mut out = Vec::new();
        let w = chibio_manager::download::csv(&mut ctl_long, &folder, d, &mut out).unwrap();
        (w, String::from_utf8(out).unwrap())
    };
    let (w0, csv) = csv_of(&m0);
    let (w2, _) = csv_of(&m2);
    assert_eq!((w0.file.as_str(), w2.file), ("R-zero.csv", format!("{m2}.csv")));
    assert!(w0.rows + w2.rows > 20);
    assert!(csv.starts_with("reactor,device_id,seq,"));
    assert!(csv.contains("probe.n") && csv.contains("thermostat.target"));

    // --- delete it ---
    ctl.delete_experiment(ended.file.folder.clone()).unwrap();
    assert!(!dir.exists());
    assert!(ctl.experiments().unwrap().iter().all(|e| e.info.file.folder != ended.file.folder));

    // --- clean stop leaves nothing running ---
    let l = st.reactors_up();
    let pids: Vec<u32> = l.iter().map(pid_of).collect();
    st.stop();
    assert!(pids.iter().all(|p| !alive(*p)));
    assert!(!supervisor_wire::socket_path(st.sock.path()).exists());
    assert!(!supervisor_wire::ext_socket_path(st.sock.path()).exists());
}

/// Device finding (h0-kill-supervisor, invariant V9): after a restart of
/// the stack, a device's stored records have no gap in `seq` (the
/// datalogger numbers them). Checked after kill -9 of the supervisor (the
/// children stop through the parent pipe) and after a clean restart.
#[test]
fn a_restart_leaves_no_unmarked_gap_in_the_records() {
    let mut st = Stack::new();
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let m0 = l[0].device_id.clone();
    let r0 = st.reactor(&m0);
    st.control_long()
        .create_experiment(CreateExperiment {
            name: "restart gaps".into(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec {
                device: m0.clone(),
                scripts: vec![
                    ScriptSpec { name: "thermostat".into(), path: "test/thermostat.rhai".into() },
                    ScriptSpec { name: "probe".into(), path: "test/probe.rhai".into() },
                ],
            }],
        })
        .unwrap();
    wait_for("M0 runs", Duration::from_secs(30), || running(&r0).then_some(()));
    // (The join switches nothing on, docs/datasink.md 5.3.)
    r0.activate_script("thermostat").unwrap();
    r0.activate_script("probe").unwrap();
    probe_advances(&r0, 3, "M0's probe");

    // Every record follows the one before it.
    let check = |st: &Stack, what: &str, resumes: usize| {
        let recs = wait_for("the resume committed", Duration::from_secs(10), || {
            let r = all_records(st, &m0);
            (events(&r, "resume") >= resumes).then_some(r)
        });
        let mut prev: Option<u64> = None;
        for r in &recs {
            if let Some(p) = prev {
                let listing: Vec<String> = recs.iter().map(|r| format!("{} {:?}", r.seq, r.body)).collect();
                assert!(
                    r.seq == p + 1,
                    "{what}: record seq {} follows {p}:\n{}",
                    r.seq,
                    listing.join("\n")
                );
            }
            prev = Some(r.seq);
        }
    };

    // --- kill -9 the supervisor: every child stops through the parent pipe ---
    let before = st.child_pids();
    st.kill9();
    wait_for("every child exited", Duration::from_secs(60), || before.iter().all(|p| !alive(*p)).then_some(()));
    st.start();
    st.reactors_up();
    wait_for("M0 runs again", Duration::from_secs(60), || running(&r0).then_some(()));
    probe_advances(&r0, 2, "M0's probe after the stack came back");
    check(&st, "after kill -9 of the supervisor", 1);

    // --- clean restart ---
    st.stop();
    st.start();
    st.reactors_up();
    wait_for("M0 runs after the clean restart", Duration::from_secs(60), || running(&r0).then_some(()));
    probe_advances(&r0, 2, "M0's probe after the clean restart");
    check(&st, "after a clean restart", 2);
    st.stop();
}

/// The end with a slow HAL (50 ms per operation): the outputs the stop
/// released reach the datalogger after the stop returned, and the end
/// waits for them (the stop report), so the ended experiment stores them
/// as 0; nothing arrives for the closed experiment (no foreign-id
/// warning) and the end did not time out waiting.
#[test]
fn the_end_stores_the_outputs_released_with_a_slow_hal() {
    let mut st = Stack::new();
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let m0 = l[0].device_id.clone();
    let r0 = st.reactor(&m0);
    st.control_long()
        .create_experiment(CreateExperiment {
            name: "slow end".into(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec {
                device: m0.clone(),
                scripts: vec![ScriptSpec { name: "heatstir".into(), path: "test/heatstir.rhai".into() }],
            }],
        })
        .unwrap();
    wait_for("M0 runs", Duration::from_secs(30), || running(&r0).then_some(()));
    r0.activate_script("heatstir").unwrap();
    wait_for("the outputs on", Duration::from_secs(20), || {
        (var(&r0, "hw.heater.duty") == Some(PlainValue::Float(0.4))).then_some(())
    });
    std::thread::sleep(Duration::from_secs(2));
    use chibio_api::fault::{FaultKind, FaultSpec, FaultTarget};
    use chibio_api::hal::HalAdmin;
    let slow = FaultKind::Slow { delay: Duration::from_millis(50) };
    st.hal().fault_inject(FaultSpec::new(FaultTarget::Device { device: m0.clone() }, slow)).unwrap();
    let ended = st.control_long().end_experiment().unwrap();
    let state = chibio_store_read::DbReader::open(Path::new(&ended.db_path)).unwrap().state(&m0).unwrap();
    let stored = |k: &str| state.iter().find(|e| e.key == k).and_then(|e| e.value.clone());
    assert_eq!(stored("var/hw.heater.duty"), Some(PlainValue::Float(0.0)));
    assert_eq!(stored("var/hw.stir.level"), Some(PlainValue::Float(0.0)));
    std::thread::sleep(Duration::from_secs(2));
    let logs: String = std::fs::read_dir(&st.log_dir)
        .unwrap()
        .flatten()
        .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default())
        .collect();
    assert!(!logs.contains("relayed, not stored"), "a foreign-id warning");
    assert!(!logs.contains("they may not be stored"), "the end's wait timed out");
    st.stop();
}

/// Soak finding (WP13b3): the periodic commit long ago (10 min here), a
/// reactor killed right after a checkpoint with a change: the end of its
/// connection commits that state at once, and the manager's resume (after
/// its `flush`) brings it back.
#[test]
fn a_reactor_killed_after_a_checkpoint_resumes_its_state() {
    let mut st = Stack::new();
    st.commit_interval = 600;
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let m0 = l[0].device_id.clone();
    let r0 = st.reactor(&m0);
    st.control_long()
        .create_experiment(CreateExperiment {
            name: "checkpoint".into(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec {
                device: m0.clone(),
                scripts: vec![ScriptSpec { name: "thermostat".into(), path: "test/thermostat.rhai".into() }],
            }],
        })
        .unwrap();
    wait_for("M0 runs", Duration::from_secs(30), || running(&r0).then_some(()));
    set(&r0, "thermostat.target", Value::Float(31.5));
    // The change's checkpoint (at most CHECKPOINT_DELAY, 1 s, later).
    std::thread::sleep(Duration::from_secs(3));
    let p0 = l[0].pid;
    sigkill(p0);
    let l = wait_for("M0 respawned", Duration::from_secs(30), || {
        let l = st.reactors_up();
        (l[0].pid != p0).then_some(l)
    });
    assert_ne!(l[0].pid, p0);
    wait_for("M0 resumed", Duration::from_secs(30), || running(&r0).then_some(()));
    assert_eq!(var(&r0, "thermostat.target"), Some(PlainValue::Float(31.5)), "the state after the checkpoint");
    st.stop();
}

#[test]
fn clock_trust_and_a_lost_pointer() {
    let mut st = Stack::new();
    st.set_ntp(false);
    st.start();
    let sup = st.client();
    let ctl = st.control();
    assert_eq!(sup.time_status().unwrap().trust, ClockTrust::Unconfirmed);
    assert!(sup.time_status().unwrap().unconfirmed_since.is_some());
    let create = |name: &str, confirm_time| CreateExperiment {
        name: name.into(),
        confirm_time,
        default_config: Some(chibio_api::control::RunConfig::standard()),
        members: vec![],
    };
    assert_eq!(ctl.create_experiment(create("x", None)).unwrap_err(), ControlError::ClockUnconfirmed);
    assert!(matches!(
        sup.confirm_time(chibio_clock::EpochMs(1000)).unwrap_err(),
        ControlError::InvalidArgument { .. }
    ));
    let now = SystemClock.wall();
    let e = ctl.create_experiment(create("clock test", Some(now))).unwrap();
    assert_eq!(e.file.default_config, Some(chibio_api::control::RunConfig::standard()));
    assert_eq!(e.file.created_clock, ClockTrust::UserConfirmed);
    // The database path for readers (chibio-web's history).
    assert_eq!(e.db_path, format!("{}/experiment.sqlite", e.path));
    assert!(std::path::Path::new(&e.db_path).is_file());
    let list = ctl.experiments().unwrap();
    assert_eq!(list[0].info.db_path, e.db_path);
    assert_eq!(list[0].condition, ExperimentCondition::Current);
    let t = sup.time_status().unwrap();
    assert_eq!(t.trust, ClockTrust::UserConfirmed);
    assert_eq!(t.last_confirmation.map(|c| c.0), Some(now));
    assert!(matches!(
        ctl.create_experiment(create("y", None)).unwrap_err(),
        ControlError::ExperimentActive { .. }
    ));

    // Notes of the current experiment; they survive the restart below.
    let n = ctl.set_notes(None, "first notes".into()).unwrap();
    assert!(n.current);
    assert_eq!(n.file.notes, "first notes");
    assert_eq!(ctl.current_experiment().unwrap().unwrap().file.notes, "first notes");
    assert!(matches!(
        ctl.set_notes(Some("no-such-folder".into()), "x".into()).unwrap_err(),
        ControlError::NotFound { .. }
    ));

    // The confirmation survives a supervisor restart (same boot). A deleted
    // pointer isn't repaired: the experiment is half-created; delete covers
    // it.
    st.stop();
    std::fs::remove_file(st.data.join("state/current_experiment.json")).unwrap();
    st.start();
    let sup = st.client();
    let ctl = st.control();
    assert_eq!(sup.time_status().unwrap().trust, ClockTrust::UserConfirmed);
    let ctl = wait_for("the manager", Duration::from_secs(20), || ctl.experiments().ok().map(|_| ctl.clone()));
    assert!(ctl.current_experiment().unwrap().is_none());
    assert_eq!(ctl.experiments().unwrap()[0].condition, ExperimentCondition::HalfCreated);
    assert_eq!(ctl.experiments().unwrap()[0].info.file.notes, "first notes");
    ctl.delete_experiment(e.file.folder.clone()).unwrap();
    assert!(ctl.experiments().unwrap().is_empty());
    let cur = st.control_long().create_experiment(create("clock test 2", None)).unwrap();
    assert!(cur.current);
    assert!(st.data.join("state/current_experiment.json").is_file());

    // NTP takes over.
    st.set_ntp(true);
    wait_for("Synced", Duration::from_secs(10), || {
        (sup.time_status().ok()?.trust == ClockTrust::Synced).then_some(())
    });
    let ended = st.control_long().end_experiment().unwrap();
    // Notes stay editable after the end.
    let n = ctl.set_notes(Some(ended.file.folder.clone()), "after the end".into()).unwrap();
    assert!(!n.current);
    assert_eq!(n.file.notes, "after the end");
    let list = ctl.experiments().unwrap();
    assert_eq!(list[0].info.file.notes, "after the end");
    assert_eq!(list[0].condition, ExperimentCondition::Complete);
    assert_eq!(ctl.set_notes(None, "x".into()).unwrap_err(), ControlError::NoExperiment);
    assert_eq!(st.control_long().end_experiment().unwrap_err(), ControlError::NoExperiment);
    let sup_pid = st.sup_pid();
    st.stop();
    assert!(!alive(sup_pid));
}

/// The reactors' processes as the manager sees them: device → pid of a
/// running process.
fn manager_view(st: &Stack) -> Option<std::collections::BTreeMap<DeviceId, u32>> {
    let sys = st.control().state(None, "system/reactor/".into()).ok()?;
    Some(
        sys.into_iter()
            .filter_map(|e| {
                let d = DeviceId::new(e.key.strip_prefix("system/reactor/")?).ok()?;
                let p = e.value?.to_json().get("process")?.clone();
                match serde_json::from_value(p).ok()? {
                    chibio_api::control::ProcessState::Running { pid } => Some((d, pid)),
                    _ => None,
                }
            })
            .collect(),
    )
}

/// The real manager: it learns the reactors from the presence notices,
/// again after it was killed (it asks with `presence_ping` at its start)
/// and after a reactor restart. A hung manager (`SIGSTOP`) stops answering
/// its `ping`: the supervisor ends it and starts a new one.
#[test]
fn the_manager_learns_the_reactors_and_is_restarted() {
    let mut st = Stack::new();
    st.extra = vec!["--nonrt-liveness-timeout".into(), "3".into()];
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let both = |st: &Stack, pids: &[u32]| {
        manager_view(st).filter(|v| v.len() == 2 && pids.iter().all(|p| v.values().any(|x| x == p)))
    };
    let pids: Vec<u32> = l.iter().map(|u| u.pid).collect();
    wait_for("the manager sees both reactors", Duration::from_secs(30), || both(&st, &pids));

    // Killed: a new manager, which asks for the presence again.
    let m1 = wait_for("the manager", Duration::from_secs(10), || st.manager_pid());
    sigkill(m1);
    wait_for("a new manager sees both reactors", Duration::from_secs(30), || {
        st.manager_pid().filter(|&p| p != m1)?;
        both(&st, &pids)
    });

    // A reactor restarts: the manager sees the new process.
    sigkill(l[0].pid);
    let new = wait_for("M0 restarted", Duration::from_secs(60), || {
        let p = chibio_cq::pidlock::holder(&reactor_wire::lock_path(st.sock.path(), &l[0].device_id))?;
        (p != l[0].pid).then_some(p)
    });
    wait_for("the manager sees M0's new process", Duration::from_secs(30), || both(&st, &[new, l[1].pid]));

    // Hung: found by its ping (no answer for 3 s here; a ping waits up to
    // LIVENESS, 10 s), ended (SIGTERM stays pending in a stopped process:
    // SIGKILL after the 30 s grace), replaced.
    let m2 = wait_for("the manager", Duration::from_secs(10), || st.manager_pid());
    // SAFETY: a signal to a process of this test's stack.
    unsafe { libc::kill(m2 as i32, libc::SIGSTOP) };
    let t0 = Instant::now();
    let m3 = wait_for("a new manager after the hung one", Duration::from_secs(90), || {
        st.manager_pid().filter(|&p| p != m2)
    });
    assert!(t0.elapsed() >= Duration::from_secs(3), "replaced after {:?}", t0.elapsed());
    assert!(!alive(m2), "the hung manager was ended");
    wait_for("the new manager answers", Duration::from_secs(30), || both(&st, &[new, l[1].pid]));
    assert!(alive(m3));
    st.stop();
    assert!(!alive(m3), "the manager stops with the supervisor");
}

/// The thread of process `pid` named `name` (`/proc/<pid>/task/*/comm`).
fn thread_of(pid: u32, name: &str) -> Option<i32> {
    std::fs::read_dir(format!("/proc/{pid}/task")).ok()?.flatten().find_map(|e| {
        let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
        (comm.trim_end() == name).then(|| e.file_name().to_string_lossy().parse().ok())?
    })
}

fn spin_status(r: &Rx) -> Option<chibio_api::control::ScriptStatus> {
    script_status(r, "spin")
}

/// An experiment with the spinning script on M0, switched on, not spinning.
fn spin_experiment(st: &Stack) -> (Up, Rx) {
    let l = st.reactors_up();
    let up = Up { device_id: l[0].device_id.clone(), pid: l[0].pid };
    let r0 = st.reactor(&up.device_id);
    st.control_long()
        .create_experiment(CreateExperiment {
            name: "rt".into(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec {
                device: up.device_id.clone(),
                scripts: vec![ScriptSpec { name: "spin".into(), path: "test/spin.rhai".into() }],
            }],
        })
        .unwrap();
    wait_for("M0 runs", Duration::from_secs(30), || running(&r0).then_some(()));
    r0.activate_script("spin").unwrap();
    (up, r0)
}

/// The soft limit in the real reactor process (design.md 11.6): the reactor
/// installs the throttle; a `SIGXCPU` on a spinning script thread (what
/// the kernel sends at the soft limit; the host runs unprivileged, without
/// real time) pauses it for a second at its next operation, the script's
/// status counts it and the log shows it. The kernel's
/// part runs on the device (`chibio-control`'s
/// `kernel_throttles_a_script_spinning_at_real_time_priority`).
#[test]
fn a_script_thread_at_its_soft_limit_is_throttled_and_shows_it() {
    let mut st = Stack::new();
    st.set_ntp(true);
    st.start();
    let (up, r0) = spin_experiment(&st);
    let tid = wait_for("the script thread", Duration::from_secs(10), || thread_of(up.pid, "script:spin"));
    assert_eq!(spin_status(&r0).map(|s| s.rt_throttles), Some(0));
    set(&r0, "spin.running", Value::Bool(true));
    std::thread::sleep(Duration::from_millis(300));
    // SAFETY: tgkill to a thread of a child of this test.
    assert_eq!(unsafe { libc::syscall(libc::SYS_tgkill, up.pid as i32, tid, libc::SIGXCPU) }, 0);
    wait_for("the pause in the status", Duration::from_secs(10), || {
        spin_status(&r0).filter(|s| s.rt_throttles == 1).map(|_| ())
    });
    assert!(alive(up.pid), "the reactor survives its soft limit");
    wait_for("the pause logged", Duration::from_secs(10), || st.log(1).contains("paused for 1s").then_some(()));
    set(&r0, "spin.running", Value::Bool(false));
    st.stop();
}
