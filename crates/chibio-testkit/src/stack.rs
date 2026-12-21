//! `StackRig` (tier T2): the real binaries on the simulator, in real time
//! (docs/FAULT-TEST-PLAN.md §1, §4.3, §6.1). With
//! [`StackOptions::real_backend`] the same rig runs the stack on the device's
//! hardware for the device campaign (T3, `crate::device_stack`); there is no
//! ground truth then.
//!
//! `chibio-supervisor` spawns `chibio-hal --backend sim` and one
//! `chibio-reactor` per simulated reactor, exactly as on the device, in a
//! private socket and data directory; optionally `chibio-web` runs beside
//! it. The rig implements [`Rig`], so every [`Scenario`] runs on it:
//!
//! * `Set`, `Activate`, ... go through `ReactorControl` (RPC);
//! * `Inject` / `Clear` map [`Fault`] to `HalAdmin::fault_inject` /
//!   `fault_clear`; `SimOd` to `sim_set_od`; `SimTemp` / `SimAmbient` have no
//!   RPC and are skipped (start the HAL with `initial_temp_c` instead);
//! * `Signal` is `kill(2)` on the process (SIGSTOP / SIGCONT / SIGKILL /
//!   SIGTERM); a killed supervisor or web service is restarted by the rig
//!   after `restart_after` (what systemd's `Restart=` does on the device);
//! * `observe` fills the [`Observation`] from `ReactorControl`, the HAL
//!   (`info`, `health`) and the simulator's ground truth (`sim_snapshot`),
//!   plus [`ProcessObs`] for V11 / V12.
//!
//! The HAL always runs with `--sim-watchdog-powers-reactors`: a stopped HAL
//! cuts the simulated power as the watchdog circuit does on the device.
//!
//! **A process the rig itself has stopped is not called** (a call would only
//! wait for its deadline and delay the `SIGCONT`); its data is the last
//! reading and, for the HAL, absent (`truth`/`hal` are `None`: the ground
//! truth lives in the HAL process and cannot be read while it is stopped).
//! What happened *during* a stop is therefore verified afterwards, from the
//! simulator's totals (pump on-time) and the HAL's counters; every
//! observation is kept in [`StackRig::trace`] for such post-hoc checks.
//!
//! Real time: scenarios take as long as they say. Not for `cargo test`'s
//! default run; the T2 tests are `#[ignore]`d.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use chibio_api::backend::PumpDrive;
use chibio_api::control::{
    ControlService, CreateExperiment, LifecyclePhase, ReactorControl, ReactorStatus, RunConfig, RunState,
};
use chibio_api::fault::{self, FaultId, FaultKind, FaultSpec, FaultTarget, Schedule};
use chibio_api::hal::{Controller, HalAdmin, HalHealth, Reactor, ReactorState};
use chibio_api::ids::{DeviceId, Output, PumpId};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{VarName, VarSnapshot};
use chibio_cq::services::hal::HalClient;
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};
use chibio_cq::services::supervisor::{self as supervisor_wire, SupervisorClient};

use crate::fault::Fault;
use crate::inproc::std_scripts;
use crate::observe::{ObsRecord, Observation, ProcessObs, ReactorObs, Truth, status_from_keys, vars_from_keys};
use crate::report::ScenarioResult;
use crate::rig::{Applied, Rig, RigError, Tier};
use crate::scenario::{Action, Process, Restart, Scenario, Scripts, Sig};
use crate::stack_invariants::process_name;

/// Everything that configures a stack.
#[derive(Clone, Debug)]
pub struct StackOptions {
    /// Simulated reactors M0, M2, M4 ... (first slots), 1..=8.
    pub reactors: usize,
    pub seed: u64,
    pub initial_temp_c: Option<f64>,
    pub initial_od: Option<f64>,
    /// Scripts every reactor joins its run with (`None`: no run is joined).
    pub scripts: Option<Vec<(String, String)>>,
    /// Also run `chibio-web` (on a free loopback port, see [`StackRig::web_port`]).
    pub web: bool,
    /// Supervisor timing. The defaults are the production values; the
    /// lock-up scenarios depend on them.
    pub ping_interval: f64,
    pub max_poll_failures: u32,
    pub rescan_interval: f64,
    pub max_backoff: f64,
    /// Sim operations take their real-hardware durations.
    pub nominal_latency: bool,
    /// The NTP flag file exists (clock `Synced`).
    pub ntp_synced: bool,
    /// Restart a killed supervisor / web service after this long (systemd's
    /// `Restart=`); `None`: leave them dead.
    pub restart_after: Option<Duration>,
    /// Deadline of the observation calls.
    pub rpc_deadline: Duration,
    /// Extra supervisor arguments.
    pub extra_args: Vec<String>,
    /// Run the HAL on the real hardware (`--backend real`, the device campaign
    /// T3) instead of the simulator. The `sim_*` options and `seed` /
    /// `initial_*` are then ignored; `reactors` is the number of reactors
    /// the HAL must find.
    pub real_backend: bool,
    /// Keep the data root (records, checkpoints): `shutdown` moves it into the
    /// directory it keeps the logs in, as `data/`.
    pub keep_data: bool,
    /// Keep only this many seconds of the trace and of the records
    /// (`trace()`, `records()`); `None` keeps everything. Long runs set it:
    /// a day of either does not fit the device's memory.
    pub history_s: Option<f64>,
}

impl Default for StackOptions {
    fn default() -> Self {
        StackOptions {
            reactors: 1,
            seed: 7,
            initial_temp_c: Some(30.0),
            initial_od: None,
            scripts: Some(std_scripts()),
            web: false,
            ping_interval: 5.0,
            max_poll_failures: 6,
            rescan_interval: 60.0,
            max_backoff: 5.0,
            nominal_latency: false,
            ntp_synced: true,
            restart_after: Some(Duration::from_secs(2)),
            rpc_deadline: Duration::from_secs(2),
            extra_args: Vec::new(),
            real_backend: false,
            keep_data: false,
            history_s: None,
        }
    }
}

impl StackOptions {
    /// The options a scenario implies (reactors, seed, scripts, initial temperature).
    pub fn for_scenario(sc: &Scenario) -> StackOptions {
        StackOptions {
            reactors: sc.reactors,
            seed: sc.seed,
            initial_temp_c: sc.initial_temp_c.or(Some(30.0)),
            scripts: match &sc.scripts {
                Scripts::Std => Some(std_scripts()),
                Scripts::Inline(v) => Some(v.clone()),
                Scripts::None => None,
            },
            ..StackOptions::default()
        }
    }
}

/// What the HAL's ground truth said about one reactor at one observation.
#[derive(Clone, Debug, Default)]
pub struct ReactorSample {
    /// The reactor process answered.
    pub reachable: bool,
    pub boot_epoch: Option<u64>,
    pub hal_state: Option<ReactorState>,
    pub leases: Option<usize>,
    pub run_state: Option<RunState>,
    pub powered: Option<bool>,
    pub temp_c: Option<f64>,
    pub heat: Option<f64>,
    pub stir: Option<f64>,
    pub pumps_on: Option<[bool; 4]>,
    /// Total time each pump has been driven (simulator clock, s).
    pub pump_on_total_s: Option<[f64; 4]>,
    pub consecutive_failures: Option<u32>,
}

/// One observation, kept for post-hoc checks ([`StackRig::trace`]).
#[derive(Clone, Debug, Default)]
pub struct Sample {
    /// Rig seconds.
    pub t: f64,
    pub hal_reachable: bool,
    pub kicks: Option<u64>,
    pub hal_healthy: Option<bool>,
    pub stopped_reason: Option<String>,
    pub pids: Vec<(String, u32)>,
    pub reactors: Vec<ReactorSample>,
}

type HookFn = Box<dyn FnOnce(&mut StackRig) + Send>;

/// Something the rig does by itself at a time relative to the activation of
/// a script (storage and clock faults, which no `Action` stands for).
struct Hook {
    script: String,
    delay: f64,
    due: Option<f64>,
    label: String,
    f: Option<HookFn>,
}

struct Cache {
    status: ReactorStatus,
    vars: VarSnapshot,
    last_seq: u64,
    pid: Option<u32>,
}

/// A unit the rig restarts by itself after a kill (supervisor, web).
struct Unit {
    child: Option<Child>,
    died_at: Option<Instant>,
}

pub struct StackRig {
    opts: StackOptions,
    /// Data root (`state/`, `experiments/`): on tmpfs if there is one.
    _tmp: tempfile::TempDir,
    sock: tempfile::TempDir,
    data: PathBuf,
    /// The script library the supervisor copies into the experiment: the
    /// repository's and the rig's scripts (`test/<name>.rhai`).
    library: PathBuf,
    /// The run configuration of the rig's scripts, if it has any.
    config: Option<RunConfig>,
    ntp_flag: PathBuf,
    log_dir: PathBuf,
    sup: Unit,
    web: Unit,
    web_port: u16,
    starts: u32,
    web_starts: u32,
    start: Instant,
    origin_wall: i64,
    devices: Vec<DeviceId>,
    safety: SafetyConfig,
    hal: HalClient,
    hal_ctl: HalClient,
    sup_ctl: SupervisorClient,
    /// The rig's experiment's database (created through the manager).
    db: Option<PathBuf>,
    /// The reactors' `lifecycle_state` (the run state's phase), short
    /// deadline.
    reactors_obs: Vec<ReactorClient>,
    reactors_ctl: Vec<ReactorClient>,
    /// The manager's `state` (status and variables; design.md 7.8), short
    /// deadline.
    manager_obs: chibio_manager::api::ControlClient,
    caches: Vec<Cache>,
    stopped: BTreeSet<String>,
    /// pid of every stopped process (a stopped process the supervisor has
    /// replaced is not stopped any more).
    stop_pid: BTreeMap<String, u32>,
    /// A stop/start of the HAL happened since the last observation.
    hal_gap: bool,
    pids: BTreeMap<String, u32>,
    fault_ids: Vec<(usize, String, FaultId)>,
    trace: Vec<Sample>,
    last_obs_t: f64,
    all_records: Vec<ObsRecord>,
    /// How far each supervisor log has been read (bytes, up to the last
    /// complete line).
    log_read: BTreeMap<PathBuf, u64>,
    actions: Vec<(f64, String)>,
    activated: BTreeMap<String, f64>,
    hooks: Vec<Hook>,
    /// The runner's calibration preamble: its activations do not count (`activated_at`, hooks).
    in_preamble: bool,
    _permit: Permit,
}

// ---------------------------------------------------------------------------
// Binaries
// ---------------------------------------------------------------------------

/// Builds the binaries (once per process) and returns their directory: the
/// directory of `chibio-supervisor`, where its siblings are too. The paths
/// come from cargo's own JSON messages (the target directory may be
/// configured anywhere). `CHIBIO_BIN_DIR` skips the build.
fn bin_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        if let Ok(d) = std::env::var("CHIBIO_BIN_DIR") {
            return PathBuf::from(d);
        }
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args(["build", "-q", "--message-format=json-render-diagnostics"]);
        cmd.args(["-p", "chibio-supervisor", "-p", "chibio-hal", "-p", "chibio-control", "-p", "chibio-datalogger", "-p", "chibio-manager", "-p", "chibio-web", "--bins"]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let out = cmd.stderr(Stdio::inherit()).output().expect("running cargo build");
        assert!(out.status.success(), "building the stack binaries failed");
        let mut dir = None;
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
            if v["reason"] == "compiler-artifact" && v["target"]["name"] == "chibio-supervisor" {
                if let Some(exe) = v["executable"].as_str() {
                    dir = Path::new(exe).parent().map(Path::to_path_buf);
                }
            }
        }
        dir.expect("cargo did not report the chibio-supervisor executable")
    })
    .clone()
}

fn build_binaries() {
    let _ = bin_dir();
}

/// Limits the number of stacks running at once in this process (timing
/// margins are the subject of these tests: a dozen stacks on a busy host
/// would test the host). `CHIBIO_T2_PARALLEL`, default 4.
struct Permit;

static RUNNING: (std::sync::Mutex<usize>, std::sync::Condvar) = (std::sync::Mutex::new(0), std::sync::Condvar::new());

fn acquire() -> Permit {
    let max: usize = std::env::var("CHIBIO_T2_PARALLEL").ok().and_then(|v| v.parse().ok()).unwrap_or(4).max(1);
    let mut n = RUNNING.0.lock().unwrap_or_else(|e| e.into_inner());
    while *n >= max {
        n = RUNNING.1.wait(n).unwrap_or_else(|e| e.into_inner());
    }
    *n += 1;
    Permit
}

impl Drop for Permit {
    fn drop(&mut self) {
        *RUNNING.0.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        RUNNING.1.notify_one();
    }
}

/// The data root of a stack: in `CHIBIO_STACK_TMP` if set (the device
/// campaign keeps to its allowed directories), else on `/dev/shm` if there
/// is one.
fn temp_dir() -> tempfile::TempDir {
    if let Some(d) = std::env::var_os("CHIBIO_STACK_TMP") {
        return tempfile::Builder::new().prefix("cbtk").tempdir_in(d).expect("temporary directory in CHIBIO_STACK_TMP");
    }
    let shm = Path::new("/dev/shm");
    if shm.is_dir() {
        if let Ok(d) = tempfile::Builder::new().prefix("cbtk").tempdir_in(shm) {
            return d;
        }
    }
    tempfile::tempdir().expect("temporary directory")
}

fn kill(pid: u32, sig: i32) {
    // SAFETY: kill(2) on a pid of a process of this stack.
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}

/// `true` unless the process is gone or a zombie.
pub fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').map(|(_, r)| !r.trim_start().starts_with('Z')))
        .unwrap_or(false)
}

fn rss_kb(pid: u32) -> Option<u64> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = s.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * 4)
}

fn err<E: std::fmt::Display>(what: &str, e: E) -> RigError {
    RigError::Failed(format!("{what}: {e}"))
}

fn sig_no(s: Sig) -> i32 {
    match s {
        Sig::Stop => libc::SIGSTOP,
        Sig::Cont => libc::SIGCONT,
        Sig::Kill => libc::SIGKILL,
        Sig::Term => libc::SIGTERM,
    }
}

pub fn wait_until<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Result<T, RigError> {
    let t0 = Instant::now();
    loop {
        if let Some(v) = f() {
            return Ok(v);
        }
        if t0.elapsed() > timeout {
            return Err(RigError::Failed(format!("timed out after {timeout:?} waiting for {what}")));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

// ---------------------------------------------------------------------------
// Construction
// ---------------------------------------------------------------------------

impl StackRig {
    /// Builds the rig a scenario describes and joins every reactor to a
    /// fresh experiment with the scenario's scripts (none active yet).
    /// Panics if the stack does not come up.
    pub fn for_scenario(sc: &Scenario) -> StackRig {
        StackRig::start(StackOptions::for_scenario(sc)).unwrap_or_else(|e| panic!("starting the stack: {e}"))
    }

    pub fn start(opts: StackOptions) -> Result<StackRig, RigError> {
        let permit = acquire();
        build_binaries();
        let tmp = temp_dir();
        // Unix socket paths are short: /tmp directly.
        let sock = tempfile::Builder::new().prefix("cbtk").tempdir_in("/tmp").map_err(|e| err("socket dir", e))?;
        let data = tmp.path().join("data");
        let library = tmp.path().join("library");
        let config = opts
            .scripts
            .as_ref()
            .map(|s| crate::inproc::write_library(&library, Some(&repo_scripts()), s));
        if config.is_none() {
            crate::inproc::write_library(&library, Some(&repo_scripts()), &[]);
        }
        let log_dir = tmp.path().join("logs");
        std::fs::create_dir_all(&log_dir).map_err(|e| err("log dir", e))?;
        let ntp_flag = tmp.path().join("ntp-synchronized");
        if opts.ntp_synced {
            std::fs::write(&ntp_flag, b"").map_err(|e| err("ntp flag", e))?;
        }
        let ctl = Duration::from_secs(20);
        let obs = opts.rpc_deadline;
        // The external socket, like `chibioctl hal`.
        let hal_path = chibio_cq::services::hal::ext_socket_path(sock.path());
        let sup_path = supervisor_wire::ext_socket_path(sock.path());
        let manager_obs =
            chibio_manager::api::ControlClient::new(chibio_manager::control_socket(sock.path())).with_deadline(obs);
        let mut rig = StackRig {
            sup_ctl: SupervisorClient::new(&sup_path, "stack-rig").with_deadline(ctl),
            db: None,
            hal: HalClient::new(&hal_path, "stack-rig/obs").with_deadline(obs),
            hal_ctl: HalClient::new(&hal_path, "stack-rig").with_deadline(ctl),
            opts,
            _tmp: tmp,
            sock,
            data,
            library,
            config,
            ntp_flag,
            log_dir,
            sup: Unit { child: None, died_at: None },
            web: Unit { child: None, died_at: None },
            web_port: 0,
            starts: 0,
            web_starts: 0,
            start: Instant::now(),
            origin_wall: 0,
            devices: Vec::new(),
            safety: SafetyConfig::default(),
            reactors_obs: Vec::new(),
            reactors_ctl: Vec::new(),
            manager_obs,
            caches: Vec::new(),
            stopped: BTreeSet::new(),
            stop_pid: BTreeMap::new(),
            hal_gap: false,
            pids: BTreeMap::new(),
            fault_ids: Vec::new(),
            trace: Vec::new(),
            last_obs_t: 0.0,
            all_records: Vec::new(),
            log_read: BTreeMap::new(),
            actions: Vec::new(),
            activated: BTreeMap::new(),
            hooks: Vec::new(),
            in_preamble: false,
            _permit: permit,
        };
        rig.spawn_supervisor()?;
        if rig.opts.web {
            rig.spawn_web()?;
        }
        wait_until("the control socket", Duration::from_secs(60), || rig.sup_ctl.time_status().ok())?;
        let n = rig.opts.reactors;
        // The supervisor has no `list_reactors` any more (WP13a): the HAL's
        // devices, each with a reactor process that answers `ping`.
        let list = wait_until(&format!("{n} running reactor processes"), Duration::from_secs(90), || {
            let mut l = rig.hal_ctl.devices().ok()?;
            l.sort_by_key(|d| d.slot);
            let up = l.iter().all(|d| {
                ReactorClient::new(reactor_wire::ext_socket_path(rig.sock.path(), &d.device_id), "stack-rig/obs")
                    .with_deadline(obs)
                    .ping()
                    .is_ok()
            });
            (l.len() == n && up).then_some(l)
        })?;
        rig.devices = list.iter().map(|d| d.device_id.clone()).collect();
        for d in &rig.devices {
            let p = reactor_wire::ext_socket_path(rig.sock.path(), d);
            rig.reactors_obs.push(ReactorClient::new(&p, "stack-rig/obs").with_deadline(obs));
            rig.reactors_ctl.push(ReactorClient::new(&p, "stack-rig").with_deadline(ctl));
        }
        rig.safety = rig.hal_ctl.hal_info().map_err(|e| err("hal_info", e))?.safety;
        // Every device a member with the rig's scripts (none without).
        let members: Vec<chibio_api::control::MemberSpec> = match &rig.config {
            Some(c) => rig
                .devices
                .iter()
                .map(|d| chibio_api::control::MemberSpec { device: d.clone(), scripts: c.scripts.clone(), activate: vec![] })
                .collect(),
            None => Vec::new(),
        };
        let manager = chibio_manager::api::ControlClient::new(chibio_manager::control_socket(rig.sock.path()))
            .with_deadline(Duration::from_secs(120));
        // As the web UI does: with the client's time, which the manager
        // sets the clock to if it isn't trusted (with NTP: unused).
        let create = CreateExperiment {
            name: "stack rig".into(),
            confirm_time: Some(chibio_clock::EpochMs::from_system_time(std::time::SystemTime::now())),
            default_config: rig.config.clone(),
            members: members.clone(),
        };
        // (The manager may still be starting.)
        let e = wait_until("create_experiment", Duration::from_secs(30), || match manager.create_experiment(create.clone()) {
            Ok(e) => Some(Ok(e)),
            Err(chibio_api::control::ControlError::Unavailable { .. }) => None,
            Err(e) => Some(Err(e)),
        })?
        .map_err(|e| err("create_experiment", e))?;
        rig.db = Some(PathBuf::from(e.db_path));
        for i in 0..n {
            let r = rig.reactors_ctl[i].clone();
            // (The manager joins the members and starts their runs.)
            if !members.is_empty() {
                wait_until("the reactor runs in the experiment", Duration::from_secs(30), || {
                    (r.lifecycle_state().ok()?.phase == chibio_api::control::LifecyclePhase::Running).then_some(())
                })?;
            }
            let phase = r.lifecycle_state().map_err(|e| err("lifecycle_state", e))?.phase;
            let dev = rig.devices[i].clone();
            // (The manager's live state may still be coming up.)
            let entries = wait_until("the manager's state", Duration::from_secs(30), || {
                rig.manager_obs.state(Some(dev.clone()), String::new()).ok().filter(|e| !e.is_empty())
            })?;
            let status = status_from_keys(&dev, &entries, Some(phase));
            let vars = vars_from_keys(&entries);
            let last_seq = rig.db_path().ok().and_then(|db| newest_committed_seq(&db, &rig.devices[i])).unwrap_or(0);
            rig.caches.push(Cache { status, vars, last_seq, pid: None });
        }
        rig.start = Instant::now();
        rig.origin_wall = wall_ms();
        rig.refresh_pids(true);
        Ok(rig)
    }

    fn supervisor_args(&self) -> Vec<String> {
        let o = &self.opts;
        let mut a: Vec<String> = Vec::new();
        if o.real_backend {
            a.extend(["--backend".into(), "real".into()]);
        } else {
            a.extend(["--backend".into(), "sim".into(), "--sim-seed".into(), o.seed.to_string()]);
            let slots: Vec<&str> = ["M0", "M1", "M2", "M3", "M4", "M5", "M6", "M7"].into_iter().take(o.reactors).collect();
            a.extend(["--sim-reactors".into(), slots.join(",")]);
            if let Some(t) = o.initial_temp_c {
                a.extend(["--sim-initial-temp".into(), t.to_string()]);
            }
            if let Some(od) = o.initial_od {
                a.extend(["--sim-initial-od".into(), od.to_string()]);
            }
            if o.nominal_latency {
                a.push("--sim-nominal-latency".into());
            }
            // Always: a stopped HAL cuts the simulated power as on the device.
            a.push("--sim-watchdog-powers-reactors".into());
        }
        a.extend(["--socket-dir".into(), self.sock.path().display().to_string()]);
        a.extend(["--data-dir".into(), self.data.display().to_string()]);
        a.extend(["--script-dir".into(), self.library.display().to_string()]);
        a.extend(["--ntp-flag".into(), self.ntp_flag.display().to_string()]);
        a.extend(["--no-timedatectl".into(), "--no-set-system-clock".into()]);
        a.extend(["--ping-interval".into(), o.ping_interval.to_string()]);
        a.extend(["--rescan-interval".into(), o.rescan_interval.to_string()]);
        a.extend(["--max-backoff".into(), o.max_backoff.to_string()]);
        a.extend(["--max-poll-failures".into(), o.max_poll_failures.to_string()]);
        a.extend(o.extra_args.iter().cloned());
        a
    }

    fn spawn_supervisor(&mut self) -> Result<(), RigError> {
        self.starts += 1;
        // Appending: the supervisor and its children write the same file;
        // each line goes on at the end.
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_dir.join(format!("supervisor-{}.log", self.starts)))
            .map_err(|e| err("log", e))?;
        let mut cmd = Command::new(bin_dir().join("chibio-supervisor"));
        cmd.args(self.supervisor_args())
            .env("RUST_LOG", "info")
            // Text lines into the log file, never the journal (the file is
            // not the journal's stream anyway).
            .env_remove("JOURNAL_STREAM")
            // The rig reads the records from the database: commit often
            // (inherited by the supervisor's datalogger child).
            .env("CHIBIO_COMMIT_INTERVAL", "1")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| err("log", e))?)
            .stderr(log);
        // SAFETY: only async-signal-safe calls (signal(2)) between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                // A file-size limit (storage faults) must fail the write, not kill the process.
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                Ok(())
            });
        }
        let child = cmd.spawn().map_err(|e| err("spawning chibio-supervisor", e))?;
        self.sup = Unit { child: Some(child), died_at: None };
        Ok(())
    }

    fn spawn_web(&mut self) -> Result<(), RigError> {
        if self.web_port == 0 {
            let l = std::net::TcpListener::bind("127.0.0.1:0").map_err(|e| err("port", e))?;
            self.web_port = l.local_addr().map_err(|e| err("port", e))?.port();
        }
        self.web_starts += 1;
        let log = std::fs::File::create(self.log_dir.join(format!("web-{}.log", self.web_starts))).map_err(|e| err("log", e))?;
        let child = Command::new(bin_dir().join("chibio-web"))
            .arg("--listen")
            .arg(format!("127.0.0.1:{}", self.web_port))
            .arg("--socket-dir")
            .arg(self.sock.path())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| err("log", e))?)
            .stderr(log)
            .spawn()
            .map_err(|e| err("spawning chibio-web", e))?;
        self.web = Unit { child: Some(child), died_at: None };
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Accessors for tests
    // -----------------------------------------------------------------------

    /// The manager's control service (the experiment calls).
    pub fn manager(&self) -> chibio_manager::api::ControlClient {
        chibio_manager::api::ControlClient::new(chibio_manager::control_socket(self.sock.path()))
            .with_deadline(Duration::from_secs(20))
    }

    pub fn opts(&self) -> &StackOptions {
        &self.opts
    }
    pub fn device(&self, i: usize) -> &DeviceId {
        &self.devices[i]
    }
    /// A HAL client with a long deadline (control calls).
    #[allow(clippy::misnamed_getters)]
    pub fn hal(&self) -> &HalClient {
        &self.hal_ctl
    }
    pub fn supervisor(&self) -> &SupervisorClient {
        &self.sup_ctl
    }
    pub fn reactor(&self, i: usize) -> &ReactorClient {
        &self.reactors_ctl[i]
    }
    pub fn data_dir(&self) -> &Path {
        &self.data
    }
    pub fn socket_dir(&self) -> &Path {
        self.sock.path()
    }
    pub fn web_port(&self) -> u16 {
        self.web_port
    }
    /// Every observation so far.
    pub fn trace(&self) -> &[Sample] {
        &self.trace
    }
    /// Rig time of the first observation at or after `rig_t` (seconds).
    pub fn sample_at(&self, rig_t: f64) -> Option<&Sample> {
        self.trace.iter().find(|s| s.t >= rig_t)
    }
    /// Every record seen so far (times in rig seconds), in observation order.
    pub fn records(&self) -> &[ObsRecord] {
        &self.all_records
    }
    /// Every action the rig applied: (rig seconds, `Debug` text). Signals
    /// are logged at the moment they were sent.
    pub fn action_log(&self) -> &[(f64, String)] {
        &self.actions
    }
    /// Rig time at which `script` was first activated after the calibration
    /// preamble (the scenario's t = 0 for scripts activated at the start of
    /// its timeline).
    pub fn activated_at(&self, script: &str) -> Option<f64> {
        self.activated.get(script).copied()
    }
    /// Times (rig seconds) of the records of reactor `r` that stand for the
    /// event `name` (system events and derived script events).
    pub fn event_times(&self, r: usize, name: &str) -> Vec<f64> {
        self.all_records
            .iter()
            .filter(|o| o.reactor == r && crate::observe::derived_events(&o.record).iter().any(|e| e == name))
            .map(|o| o.t)
            .collect()
    }

    /// The pid of a process as last seen.
    pub fn pid(&self, p: Process) -> Option<u32> {
        self.pids.get(&process_name(p)).copied()
    }

    pub fn is_stopped(&self, p: Process) -> bool {
        self.stopped.contains(&process_name(p))
    }

    /// A HAL client with the short observation deadline.
    pub fn hal_quick(&self) -> &HalClient {
        &self.hal
    }

    /// Stops the stack the way systemd does: SIGCONT to anything the rig
    /// stopped, SIGTERM to the supervisor (it stops the reactors, then the
    /// HAL: all-off, watchdog stop) and up to `grace` for it to exit; the
    /// rest is killed by `Drop`. The process logs are copied to `keep_logs`
    /// first if given. Returns problems (a supervisor that had to be killed,
    /// processes of the stack still alive afterwards).
    pub fn shutdown(mut self, grace: Duration, keep_logs: Option<&Path>) -> Vec<String> {
        let mut problems = Vec::new();
        for pid in self.stop_pid.values() {
            kill(*pid, libc::SIGCONT);
        }
        self.stopped.clear();
        self.stop_pid.clear();
        self.refresh_pids(false);
        let pids: Vec<(String, u32)> = self.pids.iter().map(|(k, v)| (k.clone(), *v)).collect();
        if let Some(c) = &mut self.sup.child {
            kill(c.id(), libc::SIGTERM);
            let t0 = Instant::now();
            loop {
                match c.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if t0.elapsed() > grace => {
                        problems.push(format!("the supervisor did not exit within {} s of SIGTERM: killed", grace.as_secs()));
                        let _ = c.kill();
                        let _ = c.wait();
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                    Err(_) => break,
                }
            }
            self.sup.child = None;
        }
        if let Some(c) = &mut self.web.child {
            kill(c.id(), libc::SIGTERM);
            std::thread::sleep(Duration::from_millis(500));
            let _ = c.kill();
            let _ = c.wait();
            self.web.child = None;
        }
        // The children exit after the supervisor; give them a moment.
        let t0 = Instant::now();
        while pids.iter().any(|(_, p)| alive(*p)) && t0.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(100));
        }
        for (n, p) in &pids {
            if alive(*p) {
                problems.push(format!("{n} (pid {p}) still alive after the supervisor exited: killed"));
                kill(*p, libc::SIGKILL);
            }
        }
        if let Some(dir) = keep_logs {
            let _ = std::fs::create_dir_all(dir);
            if let Ok(rd) = std::fs::read_dir(&self.log_dir) {
                for e in rd.flatten() {
                    let _ = std::fs::copy(e.path(), dir.join(e.file_name()));
                }
            }
            if self.opts.keep_data {
                let to = dir.join("data");
                if let Err(e) = std::fs::rename(&self.data, &to) {
                    problems.push(format!("could not keep the data in {}: {e}", to.display()));
                }
            }
        }
        self.pids.clear();
        problems
    }

    /// Toggles the NTP flag file (the supervisor re-reads it every few seconds).
    pub fn set_ntp(&self, synced: bool) {
        if synced {
            let _ = std::fs::write(&self.ntp_flag, b"");
        } else {
            let _ = std::fs::remove_file(&self.ntp_flag);
        }
    }

    /// Ground truth of reactor `i` (an RPC to the HAL).
    pub fn snapshot(&self, i: usize) -> Result<fault::SimSnapshot, RigError> {
        self.hal_ctl.sim_snapshot(&self.devices[i]).map_err(|e| err("sim_snapshot", e))
    }

    /// `GET path` on the web service (status code).
    pub fn web_get(&self, path: &str) -> Result<u16, String> {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], self.web_port));
        let mut s = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(3))).ok();
        s.set_write_timeout(Some(Duration::from_secs(3))).ok();
        write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").map_err(|e| e.to_string())?;
        let mut buf = [0u8; 64];
        let n = s.read(&mut buf).map_err(|e| e.to_string())?;
        let line = String::from_utf8_lossy(&buf[..n]).to_string();
        line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| format!("bad response {line:?}"))
    }

    /// `flush` on the datalogger: what was sent so far is committed.
    pub fn datalogger_flush(&self) -> Result<(), RigError> {
        use chibio_cq::services::datalogger::{DataloggerClient, socket_path};
        let opts = chibio_cq::service::CallOptions { deadline: Some(Duration::from_secs(30)), ..Default::default() };
        let ds = DataloggerClient::new(socket_path(self.sock.path()), "testkit").with_options(opts);
        ds.flush(false).map(drop).map_err(|e| err("datalogger flush", e))
    }

    /// The datalogger's liveness (not healthy: a commit that keeps failing).
    pub fn datalogger_health(&self) -> Result<chibio_api::stream::DataloggerLiveness, RigError> {
        use chibio_cq::services::datalogger::{DataloggerClient, socket_path};
        let opts = chibio_cq::service::CallOptions { deadline: Some(self.opts.rpc_deadline), ..Default::default() };
        let ds = DataloggerClient::new(socket_path(self.sock.path()), "testkit").with_options(opts);
        ds.health().map_err(|e| err("datalogger health", e))
    }

    /// Starts reading the web's live stream, as a browser would (needs
    /// [`StackOptions::web`]). Times are rig seconds.
    pub fn watch_web_stream(&self) -> WebStream {
        let events = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (e, s, port, start) = (events.clone(), stop.clone(), self.web_port, self.start);
        let thread = std::thread::Builder::new()
            .name("web-stream".into())
            .spawn(move || read_stream(port, start, &e, &s))
            .expect("spawning the web stream reader");
        WebStream { events, stop, thread: Some(thread) }
    }

    /// Sets the file-size limit of process `p` (`None`: unlimited). Writes
    /// beyond it fail with `EFBIG` (the stack runs with SIGXFSZ ignored):
    /// "data directory full" without root. The experiment databases are
    /// written by the datalogger ([`Process::Datalogger`]).
    #[cfg(target_os = "linux")]
    pub fn set_fsize_limit(&self, p: Process, bytes: Option<u64>) -> Result<(), RigError> {
        let pid = self.pid(p).ok_or_else(|| RigError::Failed(format!("no pid for {}", process_name(p))))?;
        let v = bytes.map(|b| b as libc::rlim_t).unwrap_or(libc::RLIM_INFINITY);
        let lim = libc::rlimit { rlim_cur: v, rlim_max: libc::RLIM_INFINITY };
        // SAFETY: prlimit(2) on a process of this stack; `lim` is a valid struct.
        let rc = unsafe { libc::prlimit(pid as libc::pid_t, libc::RLIMIT_FSIZE, &lim, std::ptr::null_mut()) };
        if rc != 0 {
            return Err(err("prlimit", std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Runs `f` (with the rig) `delay` after the first activation of
    /// `script` after the calibration preamble, from inside `advance`, so with a precision of about 50 ms.
    /// The call is logged as an action (`hook: label`). For faults no
    /// [`Action`] stands for: file-size limits, a reader holding the
    /// database, the NTP flag.
    pub fn at_activation(&mut self, script: &str, delay: Duration, label: &str, f: impl FnOnce(&mut StackRig) + Send + 'static) {
        self.hooks.push(Hook { script: script.to_string(), delay: delay.as_secs_f64(), due: None, label: label.to_string(), f: Some(Box::new(f)) });
    }

    fn run_hooks(&mut self) {
        let now = self.start.elapsed().as_secs_f64();
        let mut i = 0;
        while i < self.hooks.len() {
            if self.hooks[i].due.is_some_and(|d| d <= now) {
                let mut h = self.hooks.remove(i);
                self.actions.push((now, format!("hook: {}", h.label)));
                if let Some(f) = h.f.take() {
                    f(self);
                }
            } else {
                i += 1;
            }
        }
    }

    /// Path of the current experiment's database.
    pub fn db_path(&self) -> Result<PathBuf, RigError> {
        self.db.clone().ok_or_else(|| RigError::Failed("no current experiment".into()))
    }

    /// Both times where the manager hands them out: every timed record (the
    /// newest 1000 of each device), every point of the history of `var` and
    /// every row of the CSV export carries experiment time and real time,
    /// the real time as the experiment's time base gives it (within a boot
    /// real time minus experiment time is constant), and within the rig's
    /// run. Returns a summary.
    pub fn check_times(&self, var: &str) -> Result<String, String> {
        use chibio_api::control::{HistoryQuery, RecordQuery};
        let db = self.db_path().map_err(|e| e.to_string())?;
        let tb = chibio_manager::storage::db::DbReader::open(&db)
            .and_then(|r| r.time_base())
            .map_err(|e| format!("the time base: {e}"))?;
        let mut mgr = chibio_manager::api::ControlClient::new(chibio_manager::control_socket(self.sock.path()))
            .with_deadline(Duration::from_secs(120));
        // "Now" at each check: the stack keeps recording while the queries
        // and the export run, so their newest rows can be newer than the
        // start of this check.
        let now = || chibio_clock::EpochMs::from_system_time(std::time::SystemTime::now()).0;
        let mut bad = Vec::new();
        let mut check = |what: String, t_exp: f64, t_real: Option<chibio_clock::EpochMs>| match (t_real, tb.real_of(t_exp)) {
            (Some(r), Some(want)) if (r.0 - want.0).abs() <= 1 && r.0 >= self.origin_wall - 60_000 && r.0 <= now() + 5_000 => {}
            (got, want) => bad.push(format!("{what}: t_exp {t_exp:.3}, real {got:?}, from the time base {want:?}")),
        };
        let (mut n_rec, mut n_hist) = (0, 0);
        for d in &self.devices {
            let q = RecordQuery { limit: 1000, before_seq: Some(0), ..RecordQuery::default() };
            let page = mgr.records(d.clone(), None, q).map_err(|e| format!("records of {d}: {e}"))?;
            for r in page.records.iter().filter(|r| r.t_exp > 0.0) {
                check(format!("record {} of {d}", r.seq), r.t_exp, r.t_real);
                n_rec += 1;
            }
            let q = HistoryQuery { names: vec![var.to_string()], ..HistoryQuery::default() };
            let h = mgr.history(d.clone(), None, q, None).map_err(|e| format!("history of {d}: {e}"))?;
            for p in h.range.series.iter().flat_map(|s| &s.points) {
                check(format!("history point of {d}"), p.t_exp, p.t_real);
                n_hist += 1;
            }
        }
        let folder = mgr
            .current_experiment()
            .map_err(|e| format!("current_experiment: {e}"))?
            .ok_or("no current experiment")?
            .file
            .folder;
        let mut n_csv = 0;
        for d in &self.devices {
            let mut out = Vec::new();
            let f = chibio_manager::download::csv(&mut mgr, &folder, d, &mut out).map_err(|e| format!("the CSV of {d}: {e}"))?.file;
            let text = String::from_utf8(out).map_err(|e| format!("{f}: {e}"))?;
            let mut lines = text.lines();
            let header: Vec<&str> = lines.next().unwrap_or_default().split(',').collect();
            let col = |n: &str| header.iter().position(|h| *h == n).ok_or_else(|| format!("{f}: no column {n}"));
            let (real, exp, utc) = (col("t_real_ms")?, col("t_exp_s")?, col("time_utc")?);
            for (i, line) in lines.enumerate() {
                let cells = csv_cells(line);
                let cell = |c: usize| cells.get(c).map(String::as_str).unwrap_or_default();
                let t_exp: f64 = cell(exp).parse().map_err(|e| format!("{f}:{}: t_exp_s {:?}: {e}", i + 2, cell(exp)))?;
                let t_real = cell(real).parse().ok().map(chibio_clock::EpochMs);
                // (An empty time_utc: no real time, which the check reports.)
                check(format!("{f}:{}", i + 2), t_exp, t_real.filter(|_| !cell(utc).is_empty()));
                n_csv += 1;
            }
        }
        if !bad.is_empty() {
            let n = bad.len();
            bad.truncate(5);
            return Err(format!("{n} times wrong: {}", bad.join("; ")));
        }
        Ok(format!(
            "both times consistent with the time base ({} rows): {n_rec} records, {n_hist} history points, {n_csv} CSV rows",
            tb.rows.len()
        ))
    }

    // -----------------------------------------------------------------------
    // Processes
    // -----------------------------------------------------------------------

    /// Sends a signal. SIGSTOP / SIGCONT bookkeeping tells `observe` which
    /// process not to call.
    pub fn signal(&mut self, p: Process, sig: Sig) -> Result<(), RigError> {
        let name = process_name(p);
        let pid = match p {
            Process::Supervisor => self.sup.child.as_ref().map(|c| c.id()),
            Process::Web => self.web.child.as_ref().map(|c| c.id()),
            // The lock's holder right now (none between a death and the respawn).
            Process::Datalogger => chibio_cq::pidlock::holder(&self.sock.path().join("datalogger.lock")),
            Process::Manager => chibio_cq::pidlock::holder(&chibio_manager::lock_path(self.sock.path())),
            _ => {
                self.refresh_pids(false);
                self.pids.get(&name).copied()
            }
        }
        .ok_or_else(|| RigError::Failed(format!("no pid for {name}")))?;
        match sig {
            Sig::Stop => {
                self.stopped.insert(name.clone());
                self.stop_pid.insert(name, pid);
                if p == Process::Hal {
                    self.hal_gap = true;
                }
            }
            Sig::Cont | Sig::Kill => {
                if self.stopped.remove(&name) {
                    self.stop_pid.remove(&name);
                }
                if p == Process::Hal {
                    self.hal_gap = true;
                }
            }
            Sig::Term => {}
        }
        kill(pid, sig_no(sig));
        // A TERM to a stopped process stays pending until CONT; a KILL does not.
        Ok(())
    }

    /// A process stopped by the rig that has died (killed by the supervisor's
    /// escalation) is not stopped any more.
    fn reap_stopped(&mut self) {
        let gone: Vec<String> = self.stop_pid.iter().filter(|(_, pid)| !alive(**pid)).map(|(n, _)| n.clone()).collect();
        for n in gone {
            self.stop_pid.remove(&n);
            self.stopped.remove(&n);
            if n == "hal" {
                self.hal_gap = true;
            }
        }
    }

    /// Refreshes the pid table from the supervisor (not while it, or the HAL
    /// for the HAL's pid, is stopped).
    fn refresh_pids(&mut self, force: bool) {
        self.reap_stopped();
        if let Some(c) = &self.sup.child {
            self.pids.insert("supervisor".into(), c.id());
        }
        if let Some(c) = &self.web.child {
            self.pids.insert("web".into(), c.id());
        }
        // The datalogger holds its lock (with its pid) for its whole life;
        // the supervisor's health does not report it. Read without calling
        // anything, so also while the datalogger or the supervisor is stopped.
        // Between a death and the respawn the old pid stays (V11 sees the
        // change once the new one holds the lock).
        if let Some(pid) = chibio_cq::pidlock::holder(&self.sock.path().join("datalogger.lock")) {
            self.pids.insert("datalogger".into(), pid);
        }
        // The manager likewise.
        if let Some(pid) = chibio_cq::pidlock::holder(&chibio_manager::lock_path(self.sock.path())) {
            self.pids.insert("manager".into(), pid);
        }
        if self.stopped.contains("supervisor") || (self.sup.child.is_none() && !force) {
            return;
        }
        // The reactors hold their lock files, the HAL serves its socket
        // (the supervisor has no `health` and `list_reactors` any more).
        for (i, d) in self.devices.iter().enumerate() {
            if let Some(pid) = chibio_cq::pidlock::holder(&reactor_wire::lock_path(self.sock.path(), d)) {
                self.pids.insert(format!("reactor{i}"), pid);
            }
        }
        if !self.stopped.contains("hal") {
            use std::os::fd::AsFd;
            let path = chibio_cq::services::hal::socket_path(self.sock.path());
            if let Some(pid) = chibio_cq::sock::connect(&path, Duration::from_millis(200), 4096)
                .ok()
                .and_then(|fd| chibio_cq::sock::peer_pid(fd.as_fd()))
                .filter(|&p| p > 0)
            {
                self.pids.insert("hal".into(), pid);
            }
        }
    }

    /// Restarts a dead supervisor / web service after `restart_after`.
    fn maintain(&mut self) {
        let Some(delay) = self.opts.restart_after else { return };
        for which in [0, 1] {
            let unit = if which == 0 { &mut self.sup } else { &mut self.web };
            if let Some(c) = &mut unit.child {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    unit.child = None;
                    unit.died_at = Some(Instant::now());
                    self.pids.remove(if which == 0 { "supervisor" } else { "web" });
                }
            }
            let due = unit.child.is_none() && unit.died_at.is_some_and(|t| t.elapsed() >= delay);
            if due {
                let r = if which == 0 { self.spawn_supervisor() } else { self.spawn_web() };
                if let Err(e) = r {
                    eprintln!("StackRig: restart failed: {e}");
                }
            }
        }
    }

    /// Process logs (tail), for the report.
    fn logs(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&self.log_dir) {
            let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            files.sort();
            for p in files {
                let s = std::fs::read_to_string(&p).unwrap_or_default();
                let lines: Vec<&str> = s.lines().collect();
                let tail = lines[lines.len().saturating_sub(120)..].join("\n");
                out.push((p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), tail));
            }
        }
        out
    }

    /// The log lines the stack's processes wrote since the last call (the
    /// supervisor's log files, which its children share; INFO and more
    /// severe), stamped `t`.
    fn read_new_logs(&mut self, t: f64) -> Vec<crate::observe::ObsLog> {
        use std::io::{Read as _, Seek as _};
        let mut out = Vec::new();
        let Ok(rd) = std::fs::read_dir(&self.log_dir) else {
            return out;
        };
        let mut files: Vec<_> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("supervisor-")))
            .collect();
        files.sort();
        for p in files {
            let from = self.log_read.get(&p).copied().unwrap_or(0);
            let Ok(mut f) = std::fs::File::open(&p) else { continue };
            let mut buf = Vec::new();
            if f.seek(std::io::SeekFrom::Start(from)).is_err() || f.read_to_end(&mut buf).is_err() {
                continue;
            }
            // Complete lines only; a line being written is read next time.
            let Some(end) = buf.iter().rposition(|&b| b == b'\n') else { continue };
            self.log_read.insert(p, from + end as u64 + 1);
            for l in chibio_cq::logging::parse_text(&String::from_utf8_lossy(&buf[..end + 1])) {
                if l.level > tracing::Level::INFO {
                    continue;
                }
                let reactor = l.field("device").and_then(|d| self.devices.iter().position(|x| x.as_str() == d));
                out.push(crate::observe::ObsLog {
                    t,
                    reactor,
                    level: l.level,
                    target: l.target,
                    fields: l.fields,
                    message: l.message,
                });
            }
        }
        out
    }

    /// The whole text of all process logs (for assertions on log lines).
    pub fn log_text(&self) -> String {
        let mut s = String::new();
        if let Ok(rd) = std::fs::read_dir(&self.log_dir) {
            let mut files: Vec<_> = rd.flatten().map(|e| e.path()).collect();
            files.sort();
            for p in files {
                s.push_str(&std::fs::read_to_string(p).unwrap_or_default());
            }
        }
        s
    }

    // -----------------------------------------------------------------------
    // Faults
    // -----------------------------------------------------------------------

    fn inject_fault(&mut self, reactor: usize, fault: &Fault) -> Result<(), RigError> {
        let spec = to_spec(&self.devices[reactor], fault);
        let id = self.hal_ctl.fault_inject(spec).map_err(|e| err("fault_inject", e))?;
        self.fault_ids.push((reactor, fault.label(), id));
        Ok(())
    }

    fn clear_fault(&mut self, reactor: usize, fault: &Fault) -> Result<(), RigError> {
        let label = fault.label();
        if let Some(i) = self.fault_ids.iter().position(|(r, l, _)| *r == reactor && *l == label) {
            let (_, _, id) = self.fault_ids.remove(i);
            self.hal_ctl.fault_clear(Some(id)).map_err(|e| err("fault_clear", e))?;
        }
        Ok(())
    }
}

/// The script library: `CHIBIO_SCRIPT_DIR`, else the repository's `scripts/`
/// (the device has no source tree).
fn repo_scripts() -> PathBuf {
    match std::env::var_os("CHIBIO_SCRIPT_DIR") {
        Some(d) => PathBuf::from(d),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts"),
    }
}

fn wall_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// The testkit's [`Fault`] as the RPC's [`FaultSpec`] (default schedule: from
/// now until cleared; `FailNext` hits the next `count` operations).
pub fn to_spec(device: &DeviceId, f: &Fault) -> FaultSpec {
    use chibio_sim as s;
    let fk = |k: s::FailKind| match k {
        s::FailKind::Nack => fault::FailKind::Nack,
        s::FailKind::Bus => fault::FailKind::Bus,
        s::FailKind::Timeout => fault::FailKind::Timeout,
    };
    let ok = |o: s::OpKind| match o {
        s::OpKind::Probe => fault::OpKind::Probe,
        s::OpKind::ReadId => fault::OpKind::ReadId,
        s::OpKind::Init => fault::OpKind::Init,
        s::OpKind::PowerLost => fault::OpKind::PowerLost,
        s::OpKind::SetOutput => fault::OpKind::SetOutput,
        s::OpKind::SetPump => fault::OpKind::SetPump,
        s::OpKind::ReadTemperature => fault::OpKind::ReadTemperature,
        s::OpKind::ReadSpectrum => fault::OpKind::ReadSpectrum,
        s::OpKind::AllOff => fault::OpKind::AllOff,
        s::OpKind::EmergencyOff => fault::OpKind::EmergencyOff,
    };
    let dev = FaultTarget::Device { device: device.clone() };
    let (target, kind, schedule) = match f {
        Fault::FailAll { kind, only } => (dev, FaultKind::Fail { failure: fk(*kind), only: only.map(ok) }, Schedule::always()),
        Fault::FailNext { count, kind, only } => (dev, FaultKind::Fail { failure: fk(*kind), only: only.map(ok) }, Schedule::next(*count)),
        Fault::BusJam => (dev, FaultKind::Jam, Schedule::always()),
        Fault::Slow { delay } => (dev, FaultKind::Slow { delay: *delay }, Schedule::always()),
        Fault::Hang { timeout } => (dev, FaultKind::Hang { timeout: *timeout }, Schedule::always()),
        Fault::BusUnusable => (FaultTarget::Bus, FaultKind::BusUnusable, Schedule::always()),
        Fault::PowerCycle => (dev, FaultKind::PowerCycle, Schedule::always()),
        Fault::Unpowered => (dev, FaultKind::Unpowered, Schedule::always()),
        Fault::Sensor { sensor, fault } => {
            let sf = match fault {
                s::SensorFault::Stuck => fault::SensorFault::Stuck,
                s::SensorFault::Fixed(v) => fault::SensorFault::Fixed { value: *v },
                s::SensorFault::Garbage { min, max } => fault::SensorFault::Garbage { min: *min, max: *max },
                s::SensorFault::Fail(k) => fault::SensorFault::Fail { failure: fk(*k) },
            };
            (dev, FaultKind::Sensor { sensor: *sensor, fault: sf }, Schedule::always())
        }
        Fault::Spectrum(sf) => {
            let sf = match sf {
                s::SpectrumFault::Stuck(c) => fault::SpectrumFault::Stuck { counts: *c },
                s::SpectrumFault::Saturated => fault::SpectrumFault::Saturated,
                s::SpectrumFault::Garbage => fault::SpectrumFault::Garbage,
                s::SpectrumFault::Fail(k) => fault::SpectrumFault::Fail { failure: fk(*k) },
            };
            (dev, FaultKind::Spectrum { fault: sf }, Schedule::always())
        }
        Fault::IdUnreadable => (dev, FaultKind::IdUnreadable, Schedule::always()),
        Fault::Unplug => (dev, FaultKind::Unplugged, Schedule::always()),
        Fault::Engine(e) => {
            let target = if e.bus_wide { FaultTarget::Bus } else { dev };
            (target, e.kind, e.schedule)
        }
    };
    FaultSpec { target, fault: kind, schedule }
}

// ---------------------------------------------------------------------------
// The web's live stream
// ---------------------------------------------------------------------------

/// One event of the web's live stream (`GET /api/v2/stream`).
#[derive(Clone, Debug)]
pub struct SseEvent {
    /// Rig seconds at which it was read.
    pub t: f64,
    pub event: String,
    pub data: serde_json::Value,
}

/// A browser stand-in: reads the web's live stream in a thread for as long
/// as it lives, and connects again (after 1 s, as the page does) when the
/// connection ends or cannot be made. Connection attempts and ends are kept
/// as events `_connected` / `_closed` (data: the reason).
pub struct WebStream {
    events: std::sync::Arc<std::sync::Mutex<Vec<SseEvent>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl WebStream {
    /// Everything read so far.
    pub fn events(&self) -> Vec<SseEvent> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// `(t, seq, full)` of the manager's items about `device` in the
    /// stream's `items` events (`state`: the checkpoint's `seq` and whether
    /// it is the whole state; `records`: the highest record `seq`).
    pub fn updates(&self, device: &DeviceId) -> Vec<(f64, u64, bool)> {
        let mut out = Vec::new();
        for e in self.events().into_iter().filter(|e| e.event == "items") {
            for it in e.data["items"].as_array().into_iter().flatten() {
                if it["device"].as_str() != Some(device.as_str()) {
                    continue;
                }
                match it["kind"].as_str() {
                    Some("state") => out.push((e.t, it["seq"].as_u64().unwrap_or(0), it["full"].as_bool().unwrap_or(false))),
                    Some("records") => {
                        if let Some(seq) = it["records"].as_array().into_iter().flatten().filter_map(|r| r["seq"].as_u64()).max() {
                            out.push((e.t, seq, false));
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }
}

impl Drop for WebStream {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn read_stream(port: u16, start: Instant, events: &std::sync::Mutex<Vec<SseEvent>>, stop: &std::sync::atomic::AtomicBool) {
    use std::io::BufRead;
    let push = |event: &str, data: serde_json::Value| {
        let e = SseEvent { t: start.elapsed().as_secs_f64(), event: event.to_string(), data };
        events.lock().unwrap_or_else(|e| e.into_inner()).push(e);
    };
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let reason = match std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
            Err(e) => format!("connect: {e}"),
            Ok(mut s) => {
                // Short reads, so that the stop flag is seen; HTTP/1.0, so
                // that the body comes without chunked encoding.
                s.set_read_timeout(Some(Duration::from_millis(500))).ok();
                let req = "GET /api/v2/stream HTTP/1.0\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n";
                if let Err(e) = s.write_all(req.as_bytes()) {
                    format!("request: {e}")
                } else {
                    push("_connected", serde_json::Value::Null);
                    let mut r = std::io::BufReader::new(s);
                    let mut line = Vec::new();
                    let mut event = String::new();
                    loop {
                        if stop.load(std::sync::atomic::Ordering::SeqCst) {
                            return;
                        }
                        // A timeout leaves the partial line in `line`.
                        match r.read_until(b'\n', &mut line) {
                            Ok(0) => break "end of stream".to_string(),
                            Ok(_) if line.ends_with(b"\n") => {
                                let l = String::from_utf8_lossy(&line).trim_end().to_string();
                                line.clear();
                                if let Some(v) = l.strip_prefix("event:") {
                                    event = v.trim().to_string();
                                } else if let Some(v) = l.strip_prefix("data:") {
                                    let data = serde_json::from_str(v.trim()).unwrap_or(serde_json::Value::String(v.into()));
                                    push(&event, data);
                                }
                            }
                            Ok(_) => {}
                            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                            Err(e) => break format!("read: {e}"),
                        }
                    }
                }
            }
        };
        push("_closed", serde_json::Value::String(reason));
        std::thread::sleep(Duration::from_secs(1));
    }
}

// ---------------------------------------------------------------------------
// Rig
// ---------------------------------------------------------------------------

impl Rig for StackRig {
    fn tier(&self) -> Tier {
        if self.opts.real_backend { Tier::T3 } else { Tier::T2 }
    }

    fn seed(&self) -> u64 {
        self.opts.seed
    }

    fn reactors(&self) -> usize {
        self.devices.len()
    }

    fn safety(&self) -> SafetyConfig {
        self.safety.clone()
    }

    fn now(&self) -> Duration {
        self.start.elapsed()
    }

    fn advance(&mut self, d: Duration) -> Result<(), RigError> {
        let end = Instant::now() + d;
        loop {
            self.maintain();
            self.run_hooks();
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(50)));
        }
    }

    fn apply(&mut self, action: &Action) -> Result<Applied, RigError> {
        self.actions.push((self.start.elapsed().as_secs_f64(), format!("{action:?}")));
        if let (Action::Activate { script, .. }, false) = (action, self.in_preamble) {
            let now = self.start.elapsed().as_secs_f64();
            self.activated.entry(script.clone()).or_insert(now);
            for h in &mut self.hooks {
                if h.due.is_none() && h.script == *script {
                    h.due = Some(now + h.delay);
                }
            }
        }
        let n = self.devices.len();
        if let Some(r) = action.reactor() {
            if r >= n {
                return Err(RigError::Failed(format!("{action:?}: no reactor {r}")));
            }
        }
        match action {
            Action::Set { reactor, name, value } => {
                VarName::new(name.clone()).map_err(|e| err("variable name", e))?;
                self.reactors_ctl[*reactor]
                    .set_value(&format!("var/{name}"), chibio_api::stream::PlainValue::from(value.clone()))
                    .map_err(|e| err(&format!("set {name}"), e))?;
            }
            Action::Activate { reactor, script } => {
                self.reactors_ctl[*reactor].activate_script(script).map_err(|e| err(&format!("activate {script}"), e))?;
            }
            Action::Deactivate { reactor, script } => {
                self.reactors_ctl[*reactor].deactivate_script(script).map_err(|e| err(&format!("deactivate {script}"), e))?;
            }
            Action::AllOff { reactor } => {
                self.reactors_ctl[*reactor].deactivate_all().map_err(|e| err("all-off", e))?;
            }
            Action::End { reactor } => {
                // Stops the reactor's current run.
                let r = &self.reactors_ctl[*reactor];
                let l = r.lifecycle_state().map_err(|e| err("lifecycle state", e))?;
                if let (Some(e), Some(g)) = (l.experiment, l.generation) {
                    r.stop(&e, g).map_err(|e| err("stop", e))?;
                }
            }
            Action::SimOd { reactor, od } => {
                self.hal_ctl.sim_set_od(&self.devices[*reactor], *od).map_err(|e| err("sim_set_od", e))?;
            }
            Action::SimTemp { .. } | Action::SimAmbient { .. } => {
                return Ok(Applied::Skipped("no RPC for the simulated temperature (use StackOptions::initial_temp_c)".into()));
            }
            Action::Inject { reactor, fault, .. } => self.inject_fault(*reactor, fault)?,
            Action::Clear { reactor, fault } => self.clear_fault(*reactor, fault)?,
            Action::Signal { process, sig } => {
                if let Process::Reactor(r) = process {
                    if *r >= n {
                        return Err(RigError::Failed(format!("no reactor {r}")));
                    }
                }
                self.signal(*process, *sig)?;
            }
            Action::RestartReactor { reactor, how } => match how {
                Restart::Clean => self.sup_ctl.restart_reactor(&self.devices[*reactor]).map_err(|e| err("restart_reactor", e))?,
                Restart::Crash => self.signal(Process::Reactor(*reactor), Sig::Kill)?,
            },
        }
        Ok(Applied::Done)
    }

    fn observe(&mut self) -> Result<Observation, RigError> {
        self.maintain();
        self.run_hooks();
        let t = self.now().as_secs_f64();
        self.refresh_pids(false);
        let n = self.devices.len();

        // The HAL.
        let hal_up = !self.stopped.contains("hal");
        let manager_up = !self.stopped.contains("manager");
        let health: Option<HalHealth> = if hal_up { self.hal.health().ok() } else { None };
        let hal_reachable = health.is_some();
        let (kicks, healthy) = match (&health, self.hal_gap) {
            (Some(h), false) => (h.watchdog.as_ref().map(|w| w.kicks), Some(h.healthy)),
            _ => (None, None),
        };
        if hal_reachable {
            self.hal_gap = false;
        }

        let mut reactors = Vec::new();
        let mut new_records = Vec::new();
        let mut samples = Vec::new();
        for i in 0..n {
            let dev = self.devices[i].clone();
            let (info, snap) = if hal_reachable {
                // The real backend has no ground truth.
                (self.hal.device(&dev).info().ok(), if self.opts.real_backend { None } else { self.hal.sim_snapshot(&dev).ok() })
            } else {
                (None, None)
            };
            let truth = snap.as_ref().map(truth_of);
            // The reactor process.
            let up = !self.stopped.contains(&format!("reactor{i}"));
            let mut reachable = false;
            if up {
                let pid = self.pids.get(&format!("reactor{i}")).copied();
                if let Ok(l) = self.reactors_obs[i].lifecycle_state() {
                    reachable = true;
                    let db = self.db_path().ok();
                    let c = &mut self.caches[i];
                    // A new process continues after the highest seq the
                    // datalogger has seen, and the rig reads committed
                    // records only: nothing to rewind.
                    c.pid = pid;
                    // Records, then the state (the manager's), then the
                    // records again until nothing new shows up: the
                    // variables then belong to the records read.
                    let mut after = c.last_seq;
                    let dev = &self.devices[i];
                    for _ in 0..4 {
                        fetch_records(db.as_deref(), dev, &mut after, self.origin_wall, i, &mut new_records);
                        // (Not while the manager is stopped: the call would wait for its deadline.)
                        let state = if manager_up { self.manager_obs.state(Some(dev.clone()), String::new()).ok() } else { None };
                        match state {
                            Some(entries) => {
                                c.status = status_from_keys(dev, &entries, Some(l.phase));
                                c.vars = vars_from_keys(&entries);
                            }
                            // (The manager or the datalogger is down: the
                            // last state, the phase now.)
                            None => {
                                let paused = matches!(c.status.run_state, RunState::Paused { .. });
                                c.status.run_state = match l.phase {
                                    LifecyclePhase::Running if paused => c.status.run_state.clone(),
                                    LifecyclePhase::Running => RunState::Running,
                                    LifecyclePhase::Loaded => RunState::Loaded,
                                    LifecyclePhase::Idle => RunState::Idle,
                                };
                            }
                        }
                        let n = new_records.len();
                        fetch_records(db.as_deref(), dev, &mut after, self.origin_wall, i, &mut new_records);
                        if new_records.len() == n {
                            break;
                        }
                    }
                    c.last_seq = after;
                }
            }
            let c = &self.caches[i];
            samples.push(ReactorSample {
                reachable,
                boot_epoch: info.as_ref().map(|x| x.boot_epoch),
                hal_state: info.as_ref().map(|x| x.state.clone()),
                leases: info.as_ref().map(|x| x.leases.len()),
                run_state: Some(c.status.run_state.clone()),
                powered: snap.as_ref().map(|s| s.powered),
                temp_c: snap.as_ref().map(|s| s.temp_c),
                heat: snap.as_ref().and_then(|s| s.output(Output::Heat)).map(|o| o.level),
                stir: snap.as_ref().and_then(|s| s.output(Output::Stir)).map(|o| o.level),
                pumps_on: snap.as_ref().map(|s| PumpId::ALL.map(|p| s.pump(p).is_some_and(|x| x.drive != PumpDrive::Off))),
                pump_on_total_s: snap.as_ref().map(|s| PumpId::ALL.map(|p| s.pump(p).map(|x| x.on_total_s).unwrap_or(0.0))),
                consecutive_failures: info.as_ref().map(|x| x.consecutive_failures),
            });
            reactors.push(ReactorObs { index: i, device: dev.to_string(), status: c.status.clone(), vars: c.vars.clone(), hal: info, truth });
        }

        let pids: Vec<(String, u32)> = self.pids.iter().map(|(k, v)| (k.clone(), *v)).collect();
        let process = ProcessObs {
            rss_kb: pids.iter().filter_map(|(k, p)| rss_kb(*p).map(|r| (k.clone(), r))).collect(),
            pids: pids.clone(),
            watchdog_kicks: kicks,
            hal_healthy: healthy,
        };
        self.trace.push(Sample {
            t,
            hal_reachable,
            kicks: health.as_ref().and_then(|h| h.watchdog.as_ref()).map(|w| w.kicks),
            hal_healthy: health.as_ref().map(|h| h.healthy),
            stopped_reason: health.as_ref().and_then(|h| h.watchdog.as_ref()).and_then(|w| w.stopped_reason.clone()),
            pids,
            reactors: samples,
        });
        self.last_obs_t = t;
        self.all_records.extend(new_records.iter().cloned());
        if let Some(h) = self.opts.history_s {
            // Trim in chunks, not on every observation.
            let cut = t - h;
            if self.trace.first().is_some_and(|s| s.t < cut - h / 4.0) {
                self.trace.retain(|s| s.t >= cut);
                self.all_records.retain(|r| r.t >= cut);
            }
        }
        let new_logs = self.read_new_logs(t);
        Ok(Observation { t, reactors, new_records, shots: Vec::new(), hal: health, process: Some(process), new_logs })
    }

    fn process_logs(&self) -> Vec<(String, String)> {
        self.logs()
    }

    fn preamble(&mut self, on: bool) {
        self.in_preamble = on;
    }
}

/// Reads the committed records after `*after` from the experiment
/// database into `out` (the datalogger commits every second here).
fn fetch_records(db: Option<&Path>, device: &DeviceId, after: &mut u64, origin_wall: i64, reactor: usize, out: &mut Vec<ObsRecord>) {
    let Some(db) = db else { return };
    let Ok(recs) = chibio_manager::storage::db::DbReader::open(db).and_then(|r| r.records(device, *after, None)) else {
        return;
    };
    for r in recs {
        *after = r.seq;
        // (Real time, from the experiment's time base; a record of a boot
        // whose time base isn't anchored yet: none, the rig's time is then
        // unknown and 0.)
        let rt = r.t_real.map_or(0.0, |t| (t.0 - origin_wall) as f64 / 1000.0);
        out.push(ObsRecord { t: rt, reactor, record: r });
    }
}

/// The cells of a CSV line (quoted cells with `""` for a quote; no line
/// breaks in cells).
fn csv_cells(line: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                chars.next();
                out.last_mut().expect("one").push('"');
            }
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(String::new()),
            c => out.last_mut().expect("one").push(c),
        }
    }
    out
}

/// The highest committed seq of `device`.
pub fn newest_committed_seq(db: &Path, device: &DeviceId) -> Option<u64> {
    let r = chibio_manager::storage::db::DbReader::open(db).ok()?;
    r.records(device, 0, None).ok()?.last().map(|r| r.seq)
}

fn truth_of(s: &fault::SimSnapshot) -> Truth {
    let drive = |p: PumpId| s.pump(p).map(|x| x.drive).unwrap_or(PumpDrive::Off);
    Truth {
        temp_c: s.temp_c,
        ambient_c: s.ambient_c,
        od: s.od,
        volume_ml: s.volume_ml,
        overflow_ml: s.overflow_ml,
        powered: s.powered,
        outputs: s.outputs.iter().map(|o| (o.output, o.level)).collect(),
        pumps: [drive(PumpId::P1), drive(PumpId::P2), drive(PumpId::P3), drive(PumpId::P4)],
    }
}

impl Drop for StackRig {
    fn drop(&mut self) {
        if std::thread::panicking() {
            for (n, l) in self.logs() {
                eprintln!("==== {n} (tail) ====\n{l}");
            }
        }
        // Leave nothing running; SIGKILL works on stopped processes too.
        self.refresh_pids(false);
        let mut pids: Vec<u32> = self.pids.values().copied().collect();
        if let Some(c) = &self.sup.child {
            pids.push(c.id());
        }
        if let Some(c) = &self.web.child {
            pids.push(c.id());
        }
        // The supervisor first, so that it does not respawn what dies.
        if let Some(c) = &mut self.sup.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(c) = &mut self.web.child {
            let _ = c.kill();
            let _ = c.wait();
        }
        for p in pids {
            kill(p, libc::SIGKILL);
        }
    }
}

// ---------------------------------------------------------------------------
// Running scenarios
// ---------------------------------------------------------------------------

impl Scenario {
    /// Runs the scenario on a fresh stack of real processes (tier T2) and
    /// returns the result with the rig, for post-hoc checks on the trace.
    /// If `CHIBIO_FAULT_REPORT_DIR` is set, the result is appended to
    /// `fault-report.jsonl` there.
    pub fn run_on_stack(&self) -> (ScenarioResult, StackRig) {
        let mut rig = StackRig::for_scenario(self);
        let result = self.run(&mut rig);
        if let Ok(dir) = std::env::var("CHIBIO_FAULT_REPORT_DIR") {
            let _ = std::fs::create_dir_all(&dir);
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(Path::new(&dir).join("fault-report.jsonl")) {
                let _ = writeln!(f, "{}", serde_json::to_string(&result).unwrap_or_default());
            }
        }
        (result, rig)
    }
}
