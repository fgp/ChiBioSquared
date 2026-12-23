//! Stress on the whole stack (stage 5 of docs/datasink.md, widened for
//! the experiment ids): whole experiments (create, a member added later,
//! scripts on and off, a script added, manual overrides that expire, the
//! end with its wait for the stop reports) with faults in every phase, each
//! drawn by the seed, on every process of the stack:
//!
//! * `SIGSTOP` for a while, then `SIGCONT`: the datalogger (its senders'
//!   sockets fill up), the manager, a reactor, the HAL (the adapters
//!   thread's calls hang);
//! * `SIGTERM` and `SIGKILL`: the datalogger, the manager, a reactor (also
//!   during its resume, and while the manager is down), the HAL;
//! * inside a reactor: a script stuck in a long handler (`spin`), a slow or
//!   hanging HAL operation (the simulator's faults: the adapters thread
//!   waits), a busy API lane;
//! * the database locked by another writer;
//! * during the create, the join of the second member and the end (also
//!   during the end's wait for the values the stops released), one of
//!   those faults on a helper thread.
//!
//! Every member runs several scripts at once, so every kind of reactor
//! thread is busy: the std chemostat, `od` (uncalibrated: it measures) and
//! the stirring monitor, a thermostat stand-in, a probe, a noisy writer of
//! history, the user's inputs and the spinner. After each step, once
//! healed, and after each end, the data are checked against the design:
//!
//! * the run converges: every member running in the experiment, its join
//!   confirmed, its scripts on and none stalled, the value the user set last
//!   in the live view (also after a resume: it was durable before the
//!   fault);
//! * the manager's live view agrees with the datalogger's, the stored state
//!   with both (the user's value, every live variable stored, the values
//!   that did not change around a flush stored as they are live); every
//!   variable of a member carries the experiment's id; the stirrer's level
//!   in the live view is the HAL's;
//! * no item of another experiment arrives at the datalogger during a run
//!   (its foreign-id warning); at the ends they are counted;
//! * while the datalogger is stopped no owner blocks: the reactors answer
//!   RPCs at once, their HAL leases are renewed (the adapters thread runs),
//!   the scripts go on (the probe's count jumps by the stall);
//! * history: a probe that counts once a second has no gap outside a fault
//!   that may lose data, and the steps lost to a stopped datalogger are at
//!   most what the senders counted (`datalogger/dropped_updates`); the
//!   records' `seq` has no gap but those `records_lost` marks (V9: only
//!   stored items are numbered); the user's value's history holds only
//!   values the user set; the CSV export is in `t_exp` order (G7);
//! * the end leaves nothing running: no current experiment, every reactor
//!   idle without script threads, no script key in either live view;
//! * memory: the processes' resident memory, reported (and bounded).
//!
//! `#[ignore]`d: real time, minutes per experiment. `STRESS_SECS` (default
//! 600: experiments are started until then), `STRESS_STEPS` (faults per
//! experiment, default 6), `STRESS_SEED` (default: the time).
//!
//! **On the device** (`CHIBIO_STACK_BACKEND=real`, `CHIBIO_STACK_REACTORS`
//! = the number of connected reactors, `CHIBIO_BIN_DIR`, `CHIBIO_SCRIPT_DIR`;
//! the deploy-and-run-on-device skill applies): every connected reactor is
//! a member (the first at the create, the others added one by one, each
//! with a fault). The scripts are the std thermostat (its target set before
//! it is switched on: `STRESS_TARGET`, at most 30 °C, and 10 °C, below the
//! ambient temperature, on the slots in `STRESS_COLD_SLOTS`, default `M7`:
//! no heating there), a copy of the std chemostat without its pumps (it
//! stirs at 0.5 and emits the conditions `od`, the stirring monitor and the
//! fluorescence measure on), the std `od` (uncalibrated: it measures), the
//! stirring monitor and the fluorescence, and the test's own. The HAL has
//! no fault injection there: a hung thread is emulated with `strace`
//! (`delay_enter` on every syscall of one thread of a reactor or of the
//! HAL). The HAL's faults are short and rare: a HAL stopped longer than
//! about 2 s or killed lets the hardware watchdog cut the reactors' power.
//! A safety thread reads the temperatures and the heaters from the HAL
//! every 5 s and stops the stack (`SIGTERM` to the supervisor: all off) if
//! a culture is warmer than 33.5 °C, a cold reactor heats, or a heater is
//! locked; the outputs and temperatures are also checked against the live
//! view after every step.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};

use chibio_api::control::{ExperimentCondition, ScriptState};
use chibio_api::hal::Reactor as _;
use chibio_api::ids::ManualSession;
use chibio_api::stream::{ClearPattern, ListenRequest, StreamItem, keys};
use chibio_api::vars::VarName;
use chibio_cq::services::datalogger as dl;

use super::*;

/// Four recorded variables, written once a second (load on the sinks).
const NOISY: &str = r#"
declare_variable("a", #{ defaultvalue: 0.0, record: true });
declare_variable("b", #{ defaultvalue: 0.0, record: true });
declare_variable("c", #{ defaultvalue: 0.0, record: true });
declare_variable("d", #{ defaultvalue: 0.0, record: true });
on(every(1.0), "tick");
state.i = 0;
fn tick(info) { state.i += 1; noisy.a = state.i * 1.0; noisy.b = state.i * 2.0; noisy.c = state.i * 3.0; noisy.d = state.i * 0.5; }
"#;

/// The user's inputs, never switched on (its thread sends them).
const WRITER: &str = r#"
declare_variable("x", #{ direction: "input", defaultvalue: 0, record: true });
declare_variable("y", #{ direction: "input", defaultvalue: 0 });
"#;

/// A second probe, added to a running member.
const PROBE2: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe2.n = state.n; }
"#;

fn scripts() -> Vec<ScriptSpec> {
    let spec = |n: &str, path: &str| ScriptSpec { name: n.into(), path: path.into() };
    if real_backend() {
        return vec![
            spec("thermostat", "std/thermostat.rhai"),
            spec("chemostat", "test/chemostat.rhai"),
            spec("od", "std/od.rhai"),
            spec("stirring_monitor", "std/stirring_monitor.rhai"),
            spec("fluorescence", "std/fluorescence.rhai"),
            spec("probe", "test/probe.rhai"),
            spec("noisy", "test/noisy.rhai"),
            spec("writer", "test/writer.rhai"),
            spec("spin", "test/spin.rhai"),
        ];
    }
    vec![
        spec("thermostat", "test/thermostat.rhai"),
        spec("chemostat", "std/chemostat.rhai"),
        spec("od", "std/od.rhai"),
        spec("stirring_monitor", "std/stirring_monitor.rhai"),
        spec("probe", "test/probe.rhai"),
        spec("noisy", "test/noisy.rhai"),
        spec("writer", "test/writer.rhai"),
        spec("spin", "test/spin.rhai"),
    ]
}

/// The scripts the test switches on, in the order their `needs` allow.
const ACTIVE_SIM: [&str; 7] = ["thermostat", "chemostat", "od", "stirring_monitor", "probe", "noisy", "spin"];
const ACTIVE_REAL: [&str; 8] = ["thermostat", "chemostat", "od", "stirring_monitor", "fluorescence", "probe", "noisy", "spin"];

fn active() -> &'static [&'static str] {
    if real_backend() { &ACTIVE_REAL } else { &ACTIVE_SIM }
}

/// The std chemostat without its pumps, for the device (its tubing is not
/// connected): it owns only the stirrer, stirs at 0.5 (the test level) and
/// goes on stirring where the std one would pump. Made from the std script
/// so that its cycle (and the conditions the measuring scripts wait for)
/// stays the std one.
fn chemostat_without_pumps(std: &str) -> String {
    let mut s = std.to_string();
    let mut rep = |old: &str, new: &str| {
        assert_eq!(s.matches(old).count(), 1, "std/chemostat.rhai changed: {old:?}");
        s = s.replace(old, new);
    };
    rep(r#"own(["stir", "pump1", "pump2"]);"#, r#"own(["stir"]);"#);
    rep(
        r#"declare_variable("stir_level", #{ direction: "input", defaultvalue: 0.9, min: 0.0, max: 1.0,"#,
        r#"declare_variable("stir_level", #{ direction: "input", defaultvalue: 0.5, min: 0.0, max: 0.5,"#,
    );
    rep(
        r#"    if waste > 0.0 { pump_run("pump2", waste, #{ done: "pumped_out" }); } else { stir(); }
    if medium > 0.0 { pump_run("pump1", run_time(medium)); }"#,
        "    stir();   // the device test: no pumps",
    );
    assert!(!s.contains("pump_run"), "a pump left in the test chemostat");
    s
}

/// The thermostat's target on the device: `STRESS_TARGET` (default and at
/// most 30 °C), on the cold slots 10 °C (below the ambient temperature).
const COLD_TARGET: f64 = 10.0;
/// The safety thread stops the stack above this culture temperature.
const MAX_IR: f64 = 33.5;

/// The datalogger's warning for an item of another experiment than the
/// open one (or of one while none is open).
const FOREIGN: &str = "relayed, not stored";

/// A process of the stack.
enum Proc {
    Datalogger,
    Manager,
    Hal,
    Reactor(DeviceId),
}

/// A signal: `SIGTERM`, or `SIGSTOP` for a while then `SIGCONT`.
#[derive(Clone, Copy)]
enum Sig {
    Term,
    Stop(Duration),
}

/// The kinds of [`Stress::fault_soon`].
const FAULT_KINDS: u64 = 12;

/// `pid` exited (no process, or a zombie not reaped yet).
fn gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(s) => s.rsplit_once(") ").is_some_and(|(_, rest)| rest.starts_with('Z') || rest.starts_with('X')),
    }
}

/// SIGTERM to `pid`.
fn sigterm_pid(pid: u32) {
    // SAFETY: kill(2) on a pid of this test's stack.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
}

fn wall_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as i64
}

/// A small deterministic generator.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n.max(1)
    }
    fn secs(&mut self, from: f64, to: f64) -> Duration {
        Duration::from_millis((from * 1000.0) as u64 + self.below(((to - from) * 1000.0) as u64 + 1))
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
}

fn sigstop(pid: u32) {
    // SAFETY: kill(2) on a pid of this test's stack.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGSTOP) };
}

fn sigcont(pid: u32) {
    // SAFETY: as above.
    unsafe { libc::kill(pid as libc::pid_t, libc::SIGCONT) };
}

fn rss_kb(pid: u32) -> Option<u64> {
    let st = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    st.lines().find_map(|l| l.strip_prefix("VmRSS:")).and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
}

/// A fault and when it may have lost data (wall ms).
#[derive(Clone, Debug)]
struct Window {
    what: String,
    /// The device it hit (`None`: every device).
    device: Option<DeviceId>,
    from: i64,
    to: i64,
    /// History steps may be missing in it (marked or counted).
    loses: bool,
    /// The datalogger stopped (its senders' drops are counted).
    stall: bool,
    /// A reactor process restarted: a counter may go back.
    restart: bool,
}

/// What a run of the stress keeps.
#[derive(Default)]
struct Log {
    windows: Vec<Window>,
    /// `datalogger/dropped_updates` gained during the stalls.
    dropped_in_stalls: u64,
    /// Reactor RPC latencies while the datalogger was stopped (ms).
    rpc_ms: Vec<u64>,
    /// The smallest time left on a reactor's HAL lease while the
    /// datalogger was stopped (ms), and the largest seen.
    lease_min_ms: Option<u64>,
    lease_max_ms: u64,
    /// Per stall: its length (s), the probe's advance over it, and how
    /// long after it the live view showed that (s).
    stall_advance: Vec<(f64, i64, f64)>,
    rss_max: BTreeMap<String, u64>,
    counts: BTreeMap<String, u32>,
    /// Missing probe steps per kind.
    gaps: BTreeMap<String, i64>,
    experiments: u32,
    /// Foreign-id warnings of the datalogger at the ends (a member stopped
    /// late, absent, or one whose report the end did not wait for).
    foreign_at_ends: usize,
    /// The datalogger had a fault (kill, term, stop, a hung thread, the
    /// database lock) since the last end: a script thread's last values or
    /// a lane's stop items may then miss the end (its sink reconnects only
    /// after the retry interval).
    datalogger_faulted: bool,
}

impl Log {
    fn count(&mut self, what: &str) {
        *self.counts.entry(what.to_string()).or_default() += 1;
    }
    fn window(&mut self, what: &str, device: Option<&DeviceId>, from: i64, to: i64, loses: bool) {
        let stall = what.starts_with("datalogger stop") || what.starts_with("datalogger thread");
        // (A reactor stopped or stuck long enough is killed by the
        // supervisor: a restart too.)
        let restart = what.starts_with("reactor ") || what.starts_with("spin");
        if what.starts_with("datalogger") || what.starts_with("db lock") {
            self.datalogger_faulted = true;
        }
        self.windows.push(Window { what: what.into(), device: device.cloned(), from, to, loses, stall, restart });
        self.count(what.split(' ').take(2).collect::<Vec<_>>().join(" ").as_str());
    }
    fn list(&self) -> String {
        self.windows.iter().map(|w| format!("\n  {} {:?} {}..{}", w.what, w.device, w.from, w.to)).collect()
    }
    /// Extends the windows still open (to = 0) to now: the run converged.
    fn healed(&mut self) {
        let now = wall_ms();
        for w in self.windows.iter_mut().filter(|w| w.to == 0) {
            w.to = now;
        }
    }
}

/// The live views of a subscription's snapshot: per device (`None`: the
/// system), key → value; nulls left out.
fn dl_view(st: &Stack) -> Option<BTreeMap<Option<DeviceId>, BTreeMap<String, PlainValue>>> {
    dl_view_of(st, None)
}

/// [`dl_view`] of `devices` only (`None`: all).
fn dl_view_of(st: &Stack, devices: Option<Vec<DeviceId>>) -> Option<BTreeMap<Option<DeviceId>, BTreeMap<String, PlainValue>>> {
    let req = ListenRequest { devices, ..ListenRequest::default() };
    let mut l = dl::DataloggerListen::connect(dl::ext_socket_path(st.sock.path()), "stress", req).ok()?;
    let mut m: BTreeMap<Option<DeviceId>, BTreeMap<String, PlainValue>> = BTreeMap::new();
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        match l.next(Duration::from_millis(300)).ok()? {
            Some(StreamItem::Values { device, entries }) => {
                let d = m.entry(device).or_default();
                for e in entries {
                    match e.value {
                        Some(v) => d.insert(e.key, v),
                        None => d.remove(&e.key),
                    };
                }
            }
            Some(StreamItem::Cleared { device, keys }) => {
                let d = m.entry(Some(device)).or_default();
                for k in keys {
                    d.remove(&k);
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    Some(m)
}

fn dropped_updates(st: &Stack) -> Option<u64> {
    match dl_view(st)?.get(&None)?.get(keys::DATALOGGER_DROPPED_UPDATES)? {
        PlainValue::Int(i) => Some(*i as u64),
        _ => None,
    }
}

/// The manager's live view of `device`, nulls left out.
fn manager_view_of(st: &Stack, device: &DeviceId) -> Option<BTreeMap<String, PlainValue>> {
    let e = st.control().state(Some(device.clone()), String::new()).ok()?;
    Some(e.into_iter().filter_map(|e| Some((e.key, e.value?))).collect())
}

/// Equal values, floats within an ulp or so: the manager's API is JSON,
/// and `serde_json` (without its `float_roundtrip` feature) may read a
/// float one ulp off.
fn same(a: Option<&PlainValue>, b: Option<&PlainValue>) -> bool {
    fn close(a: &serde_json::Value, b: &serde_json::Value) -> bool {
        use serde_json::Value as J;
        match (a, b) {
            (J::Number(x), J::Number(y)) if x.is_f64() || y.is_f64() => {
                let (x, y) = (x.as_f64().unwrap_or(f64::NAN), y.as_f64().unwrap_or(f64::NAN));
                (x - y).abs() <= 1e-12 * x.abs().max(y.abs())
            }
            // SQLite has no booleans: an undeclared one reads back as 0/1.
            (J::Bool(x), J::Number(y)) | (J::Number(y), J::Bool(x)) => y.as_i64() == Some(i64::from(*x)),
            (J::Object(x), J::Object(y)) => x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| close(v, w))),
            (J::Array(x), J::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(v, w)| close(v, w)),
            _ => a == b,
        }
    }
    match (a, b) {
        (Some(a), Some(b)) => close(&a.to_json(), &b.to_json()),
        (a, b) => a == b,
    }
}

/// The manager's join status of `device`: the folder of its confirmed run.
fn joined_to(st: &Stack, device: &DeviceId) -> Option<String> {
    let e = st.control().state(None, format!("manager/join/{device}")).ok()?;
    let j = e.into_iter().next()?.value?.to_json();
    j.get("experiment")?.as_str().map(String::from)
}

fn int_of(v: Option<&PlainValue>) -> Option<i64> {
    match v? {
        PlainValue::Int(i) => Some(*i),
        PlainValue::Float(f) => Some(*f as i64),
        _ => None,
    }
}

fn reactor_pid(st: &Stack, d: &DeviceId) -> Option<u32> {
    chibio_cq::pidlock::holder(&reactor_wire::lock_path(st.sock.path(), d))
}

/// Script threads of process `pid`.
fn script_threads(pid: u32) -> Vec<String> {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
        .map(|c| c.trim_end().to_string())
        .filter(|c| c.starts_with("script:"))
        .collect()
}

/// One experiment's state in the test.
struct Exp {
    folder: String,
    id: chibio_api::ids::ExperimentId,
    db: PathBuf,
    members: Vec<DeviceId>,
    /// The user's last value of `writer.x` per member (durable: seen in the
    /// live view), and every value set.
    x: BTreeMap<DeviceId, i64>,
    x_set: BTreeSet<i64>,
    next_x: i64,
    probe2: BTreeSet<DeviceId>,
}

struct Stress {
    st: Stack,
    rng: Rng,
    log: Log,
    devices: Vec<DeviceId>,
    /// Foreign-id warnings seen in the logs so far.
    foreign: usize,
    /// The datalogger's process at the last check.
    dl_pid: Option<u32>,
    /// The logs' lengths at the last check.
    marks: BTreeMap<PathBuf, usize>,
    /// On the device (`--backend real`).
    real: bool,
    /// The thermostat's target per device (on the device).
    targets: BTreeMap<DeviceId, f64>,
}

impl Stress {
    fn rx(&self, d: &DeviceId) -> Rx {
        self.st.reactor(d)
    }

    /// On the device: the thermostat's target is the test's (a resume
    /// restores it as stored) before the thermostat is switched on again.
    fn check_target(&self, r: &Rx, d: &DeviceId) {
        if !self.real {
            return;
        }
        let want = self.targets[d];
        let got = wait_for("thermostat.target in the live view", Duration::from_secs(60), || var(r, "thermostat.target").and_then(|v| v.to_json().as_f64()));
        assert!(got <= want, "{d}: thermostat.target is {got}, the test set {want}: stopping");
    }

    /// A hung thread on the device: every syscall of thread `name` (a
    /// prefix of its `comm`) of `pid` delayed by `delay` (`strace`
    /// `delay_enter`), for `len`.
    fn hang_thread(&mut self, pid: u32, name: &str, delay: Duration, len: Duration) -> String {
        let tids: Vec<(i32, String)> = std::fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let tid: i32 = e.file_name().to_str()?.parse().ok()?;
                let comm = std::fs::read_to_string(e.path().join("comm")).ok()?.trim_end().to_string();
                comm.starts_with(name).then_some((tid, comm))
            })
            .collect();
        if tids.is_empty() {
            return format!("no thread {name} in {pid}");
        }
        let (tid, comm) = self.rng.pick(&tids).clone();
        let child = std::process::Command::new("strace")
            .args(["-qq", "-o", "/dev/null", "-p", &tid.to_string(), "-e", "trace=all", "-e"])
            .arg(format!("inject=all:delay_enter={}", delay.as_micros()))
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return "strace not started".into() };
        std::thread::sleep(len);
        sigterm_pid(child.id());
        let t0 = Instant::now();
        while child.try_wait().ok().flatten().is_none() {
            if t0.elapsed() > Duration::from_secs(30) {
                let _ = child.kill();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        format!("thread {comm} hung ({delay:?} per syscall) {len:?}")
    }

    fn sample_rss(&mut self) {
        let mut procs: Vec<(String, Option<u32>)> =
            vec![("datalogger".into(), self.st.datalogger_pid()), ("manager".into(), self.st.manager_pid()), ("hal".into(), self.st.hal_pid())];
        for d in &self.devices {
            procs.push((format!("reactor {d}"), reactor_pid(&self.st, d)));
        }
        for (n, p) in procs {
            if let Some(kb) = p.and_then(rss_kb) {
                let e = self.log.rss_max.entry(n).or_default();
                *e = (*e).max(kb);
            }
        }
    }

    /// Sets `writer.x` of `d` to a new value and waits until the live view
    /// shows it (the datalogger read it: it is durable within a commit).
    fn set_x(&mut self, e: &mut Exp, d: &DeviceId) {
        e.next_x += 1;
        let v = e.next_x;
        e.x_set.insert(v);
        let r = self.rx(d);
        wait_for("writer.x set", Duration::from_secs(60), || r.set_value("var/writer.x", PlainValue::Int(v)).ok());
        wait_for("writer.x in the live view", Duration::from_secs(60), || (var(&r, "writer.x") == Some(PlainValue::Int(v))).then_some(()));
        // Committed (the datalogger commits every second).
        std::thread::sleep(Duration::from_millis(1500));
        e.x.insert(d.clone(), v);
    }

    /// Waits until every member runs the experiment with its join
    /// confirmed, its probe advancing and the user's value restored; the
    /// open fault windows end here. Then the views are compared.
    fn converge(&mut self, e: &mut Exp, what: &str) {
        let t0 = Instant::now();
        for d in e.members.clone() {
            let r = self.rx(&d);
            wait_for(&format!("{what}: {d} running and confirmed"), Duration::from_secs(240), || {
                let l = r.lifecycle_state().ok()?;
                (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())?;
                (joined_to(&self.st, &d).as_deref() == Some(e.folder.as_str())).then_some(())
            });
            // The scripts the test switched on, on again (a resume after a
            // kill restores the active set as last committed).
            let lv = live(&r).unwrap_or_default();
            for &n in active() {
                if script_status_in(&lv, n).is_some_and(|s| matches!(s.state, ScriptState::Inactive)) {
                    if n == "thermostat" {
                        self.check_target(&r, &d);
                    }
                    let _ = r.activate_script(n);
                }
            }
            // Not spinning (a stuck handler healed), none stalled.
            let _ = r.set_value("var/spin.running", PlainValue::Bool(false));
            wait_for(&format!("{what}: {d}'s scripts on, none stalled"), Duration::from_secs(60), || {
                let live = live(&r)?;
                let on = active().iter().all(|n| script_status_in(&live, n).is_some_and(|s| !matches!(s.state, ScriptState::Inactive | ScriptState::Loaded)));
                let stalled = live.keys().any(|k| k.starts_with("status/stalled/"));
                (on && !stalled).then_some(())
            });
            if e.probe2.contains(&d) && script_status(&r, "probe2").is_some_and(|s| matches!(s.state, ScriptState::Inactive)) {
                let _ = r.activate_script("probe2");
            }
            probe_advances(&r, 2, &format!("{what}: {d}'s probe"));
            let want = e.x.get(&d).copied().unwrap_or(0);
            let got = wait_for(&format!("{what}: {d}'s writer.x"), Duration::from_secs(30), || {
                let v = int_of(var(&r, "writer.x").as_ref())?;
                (v == want).then_some(v)
            });
            assert_eq!(got, want);
        }
        // The supervisor's own sink: its system keys show every reactor's
        // current process (after a datalogger restart too).
        wait_for(&format!("{what}: the supervisor's system keys"), Duration::from_secs(60), || {
            let v = manager_view(&self.st)?;
            self.devices.iter().all(|d| reactor_pid(&self.st, d).is_some_and(|p| v.get(d) == Some(&p))).then_some(())
        });
        self.log.healed();
        let t1 = Instant::now();
        self.check_views(e, what);
        let t2 = Instant::now();
        self.check_ids_and_outputs(e, what);
        eprintln!(
            "[stress] {what}: converged in {:.1} s, views {:.1} s, ids {:.1} s",
            (t1 - t0).as_secs_f64(),
            (t2 - t1).as_secs_f64(),
            t2.elapsed().as_secs_f64()
        );
        // Items of another experiment during a run: only the shadows an
        // idle reactor resends to a restarted datalogger (its values of the
        // last experiment: what it released at that stop).
        let n = self.foreign_warnings();
        let pid = self.st.datalogger_pid();
        if n > self.foreign {
            assert!(pid != self.dl_pid, "{what}: {} foreign-id warnings during the run without a datalogger restart", n - self.foreign);
            eprintln!("[stress] {what}: {} foreign-id warnings after a datalogger restart", n - self.foreign);
            self.print_warnings_since(&self.marks.clone());
            *self.log.counts.entry("foreign-id warnings after a datalogger restart".into()).or_default() += (n - self.foreign) as u32;
        }
        self.foreign = n;
        self.dl_pid = pid;
        self.marks = self.log_marks();
        self.sample_rss();
    }

    /// The length of each of the stack's logs.
    fn log_marks(&self) -> BTreeMap<PathBuf, usize> {
        std::fs::read_dir(&self.st.log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| (e.path(), std::fs::metadata(e.path()).map(|m| m.len() as usize).unwrap_or(0)))
            .collect()
    }

    /// The warnings and errors logged since `marks` (what explains a
    /// foreign-id warning: a stop report not seen, a member unreachable).
    fn print_warnings_since(&self, marks: &BTreeMap<PathBuf, usize>) {
        for (path, _) in self.log_marks() {
            let text = std::fs::read(&path).unwrap_or_default();
            let from = marks.get(&path).copied().unwrap_or(0).min(text.len());
            for l in String::from_utf8_lossy(&text[from..]).lines().filter(|l| l.contains(" WARN ") || l.contains(" ERROR ")).take(40) {
                eprintln!("[stress]   {l}");
            }
        }
    }

    /// The datalogger's foreign-id warnings in the stack's logs.
    fn foreign_warnings(&self) -> usize {
        std::fs::read_dir(&self.st.log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default().matches(FOREIGN).count())
            .sum()
    }

    /// Every key of a member carries the experiment's id (in the
    /// manager's live view); its stirrer's level in the live view is the
    /// HAL's (the od cycle and the monitor change it: until they agree).
    fn check_ids_and_outputs(&mut self, e: &Exp, what: &str) {
        let hal = self.st.hal();
        for d in &e.members {
            let mut last = String::new();
            let ok = (0..40).any(|_| {
                let Ok(entries) = self.st.control().state(Some(d.clone()), String::new()) else {
                    last = "no live view".into();
                    std::thread::sleep(Duration::from_millis(500));
                    return false;
                };
                let foreign: Vec<String> = entries
                    .iter()
                    .filter(|x| x.experiment != Some(e.id))
                    .map(|x| format!("{} {:?}", x.key, x.experiment))
                    .collect();
                let live = entries.iter().find(|x| x.key == "var/hw.stir.level").and_then(|x| x.value.clone());
                let hal_level = hal
                    .device(d)
                    .info()
                    .ok()
                    .and_then(|i| i.outputs.iter().find(|o| o.output == chibio_api::ids::Output::Stir).map(|o| o.level))
                    .unwrap_or(0.0);
                let live_level = match live {
                    Some(PlainValue::Float(x)) => x,
                    Some(PlainValue::Int(x)) => x as f64,
                    _ => 0.0,
                };
                last = format!("not the experiment's: {foreign:?}; stir live {live_level}, HAL {hal_level}");
                let mut ok = foreign.is_empty() && (live_level - hal_level).abs() < 1e-9;
                if self.real {
                    // The heater's duty as the HAL has it (the thermostat
                    // changes it every 30 s: until they agree); the
                    // temperatures sane.
                    let num = |k: &str| entries.iter().find(|x| x.key == k).and_then(|x| x.value.as_ref()).and_then(|v| v.to_json().as_f64());
                    let live_duty = num("var/hw.heater.duty").unwrap_or(0.0);
                    let hal_duty = hal
                        .device(d)
                        .info()
                        .ok()
                        .and_then(|i| i.outputs.iter().find(|o| o.output == chibio_api::ids::Output::Heat).map(|o| o.level))
                        .unwrap_or(0.0);
                    let ir = num("var/hw.temp.ir");
                    let target = self.targets[d];
                    last = format!("{last}; heater live {live_duty}, HAL {hal_duty}; IR {ir:?}, target {target}");
                    assert!(ir.is_none_or(|t| t < MAX_IR), "{what}: {d}: {last}");
                    assert!(target > COLD_TARGET || hal_duty == 0.0, "{what}: {d} heats with a target below the ambient: {last}");
                    ok = ok && (live_duty - hal_duty).abs() < 1e-9 && ir.is_some_and(|t| t > 5.0);
                }
                if !ok {
                    std::thread::sleep(Duration::from_millis(500));
                }
                ok
            });
            assert!(ok, "{what}: {d}: {last}");
        }
    }

    /// The manager's live view agrees with the datalogger's (keys that did
    /// not change between two snapshots of the datalogger); the stored
    /// state holds the user's value and every live variable.
    fn check_views(&mut self, e: &Exp, what: &str) {
        for d in &e.members {
            let mut last = String::new();
            let ok = (0..8).any(|_| {
                let only = || dl_view_of(&self.st, Some(vec![d.clone()]));
                let (Some(a), Some(m), Some(b)) = (only(), manager_view_of(&self.st, d), only()) else {
                    last = "a view unavailable".into();
                    return false;
                };
                let (a, b) = (a.get(&Some(d.clone())).cloned().unwrap_or_default(), b.get(&Some(d.clone())).cloned().unwrap_or_default());
                let mut bad = Vec::new();
                for k in a.keys().chain(b.keys()).chain(m.keys()).collect::<BTreeSet<_>>() {
                    if a.get(k) == b.get(k) && !same(m.get(k), a.get(k)) {
                        bad.push(format!("{k}: datalogger {:?}, manager {:?}", a.get(k), m.get(k)));
                    }
                }
                last = bad.join("\n");
                bad.is_empty()
            });
            assert!(ok, "{what}: the manager's live view of {d} differs from the datalogger's:\n{last}");
        }
        // The stored state: the values that did not change around a flush
        // are stored as they are live (tries: values change all the time).
        let mut last = String::new();
        let ok = (0..8).any(|_| {
            let Some(before) = dl_view(&self.st) else { return false };
            if dl::DataloggerClient::new(dl::ext_socket_path(self.st.sock.path()), "stress").flush(true).is_err() {
                return false;
            }
            let reader = chibio_store_read::DbReader::open(&e.db).unwrap();
            let stored: BTreeMap<DeviceId, BTreeMap<String, Option<PlainValue>>> = e
                .members
                .iter()
                .map(|d| (d.clone(), reader.state(d).unwrap().into_iter().map(|s| (s.key, s.value)).collect()))
                .collect();
            drop(reader);
            let Some(after) = dl_view(&self.st) else { return false };
            let mut bad = Vec::new();
            for d in &e.members {
                let st = &stored[d];
                let want = e.x.get(d).copied().unwrap_or(0);
                assert_eq!(int_of(st.get("var/writer.x").and_then(|v| v.as_ref())), Some(want), "{what}: {d}'s stored writer.x");
                let (a, b) = (before.get(&Some(d.clone())).cloned().unwrap_or_default(), after.get(&Some(d.clone())).cloned().unwrap_or_default());
                let missing: Vec<&String> = b.keys().filter(|k| k.starts_with("var/") && !st.contains_key(*k)).collect();
                if !missing.is_empty() {
                    bad.push(format!("{d}: live variables not stored: {missing:?}"));
                }
                for (k, v) in &a {
                    if b.get(k) == Some(v) && !same(st.get(k).and_then(|x| x.as_ref()), Some(v)) {
                        bad.push(format!("{d}: {k}: live {v:?}, stored {:?}", st.get(k)));
                    }
                }
            }
            last = bad.join("\n");
            bad.is_empty()
        });
        assert!(ok, "{what}: the stored state differs from the live view:\n{last}");
    }

    /// Runs `f` while the datalogger is stopped for `d`: probes the reactors'
    /// RPCs and HAL leases meanwhile; the probe's advance over the stall.
    fn stall(&mut self, e: &Exp, d: Duration, mut during: impl FnMut(&mut Stress, Duration)) {
        let Some(pid) = self.st.datalogger_pid() else { return };
        let before = dropped_updates(&self.st).unwrap_or(0);
        let n0: BTreeMap<DeviceId, i64> = e.members.iter().map(|m| (m.clone(), probe_n(&self.rx(m)))).collect();
        let from = wall_ms();
        sigstop(pid);
        let t0 = Instant::now();
        let hal = self.st.hal();
        while t0.elapsed() < d {
            during(self, t0.elapsed());
            for m in &e.members {
                let r = self.rx(m);
                let t = Instant::now();
                let ok = r.set_value("var/writer.y", PlainValue::Int(t0.elapsed().as_millis() as i64)).is_ok();
                let ok = ok && r.lifecycle_state().is_ok();
                if ok {
                    self.log.rpc_ms.push(t.elapsed().as_millis() as u64);
                }
                if let Ok(i) = hal.device(m).info() {
                    for l in i.leases.iter().filter(|l| l.holder.starts_with(&m.to_string())) {
                        let ms = l.expires_in.as_millis() as u64;
                        self.log.lease_min_ms = Some(self.log.lease_min_ms.map_or(ms, |x| x.min(ms)));
                        self.log.lease_max_ms = self.log.lease_max_ms.max(ms);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let stalled = t0.elapsed();
        sigcont(pid);
        self.log.window(&format!("datalogger stop {:.1}s", stalled.as_secs_f64()), None, from, 0, true);
        // The probes went on meanwhile (unless their process was killed):
        // how long until the live view shows it (the senders' back-off
        // after a long stall, docs/datasink.md 4).
        let t1 = Instant::now();
        let until = t1 + Duration::from_secs(30);
        let want = (stalled.as_secs_f64() - 2.0) as i64;
        for m in &e.members {
            let r = self.rx(m);
            while Instant::now() < until && n0[m] >= 0 {
                let n = probe_n(&r);
                if n >= n0[m] + want {
                    self.log.stall_advance.push((stalled.as_secs_f64(), n - n0[m], t1.elapsed().as_secs_f64()));
                    break;
                }
            }
        }
        // The senders' counts come with their next checkpoints, after their
        // back-off (at most 4 s).
        std::thread::sleep(Duration::from_secs(6));
        if let Some(after) = dropped_updates(&self.st) {
            self.log.dropped_in_stalls += after.saturating_sub(before);
        }
    }

    fn kill_reactor(&mut self, d: &DeviceId, what: &str) {
        if let Some(p) = reactor_pid(&self.st, d) {
            sigkill(p);
            let now = wall_ms();
            self.log.window(&format!("reactor kill {what}"), Some(d), now - 2000, 0, true);
        }
    }

    fn kill_datalogger(&mut self) {
        if let Some(p) = self.st.datalogger_pid() {
            sigkill(p);
            self.log.window("datalogger kill", None, wall_ms() - 2000, 0, true);
            wait_for("a new datalogger", Duration::from_secs(60), || self.st.datalogger_pid().filter(|&q| q != p));
        }
    }

    fn lock_db(&mut self, db: &Path, d: Duration) {
        let c = rusqlite::Connection::open(db).unwrap();
        c.busy_timeout(Duration::from_secs(10)).unwrap();
        let from = wall_ms();
        c.execute_batch("BEGIN IMMEDIATE").unwrap();
        std::thread::sleep(d);
        c.execute_batch("ROLLBACK").unwrap();
        self.log.window(&format!("db lock {:.1}s", d.as_secs_f64()), None, from - 1000, wall_ms() + 2000, true);
    }

    /// A fault on a helper thread at `at` from now, while the caller makes
    /// a call (create, add, end). Returns the thread; its window is logged
    /// by the caller.
    fn fault_soon(&mut self, at: Duration, kind: u64, target: Option<&DeviceId>, db: Option<&Path>) -> (String, std::thread::JoinHandle<(i64, i64)>) {
        let dlp = self.st.datalogger_pid();
        let mp = self.st.manager_pid();
        let rp = target.and_then(|d| reactor_pid(&self.st, d));
        // On the device the HAL is killed rarely, and stopped mostly for less
        // than the hardware watchdog's ~2 s (longer: the reactors lose power).
        let kind = if self.real && kind == 11 && self.rng.below(3) != 0 { 10 } else { kind };
        let len = if self.real && kind == 10 { self.hal_stop_len() } else { self.rng.secs(1.0, 12.0) };
        let db = db.map(Path::to_path_buf);
        let hp = self.st.hal_pid();
        let what = match kind {
            0 => format!("datalogger stop {:.1}s", len.as_secs_f64()),
            1 => "datalogger kill".into(),
            2 => "reactor kill".into(),
            3 => "manager kill".into(),
            4 => format!("db lock {:.1}s", len.as_secs_f64()),
            5 => "datalogger term".into(),
            6 => "manager term".into(),
            7 => "reactor term".into(),
            8 => format!("reactor stop {:.1}s", len.as_secs_f64()),
            9 => format!("manager stop {:.1}s", len.as_secs_f64()),
            10 => format!("hal stop {:.1}s", len.as_secs_f64()),
            _ => "hal kill".into(),
        };
        let h = std::thread::spawn(move || {
            std::thread::sleep(at);
            let from = wall_ms();
            match kind {
                0 => {
                    if let Some(p) = dlp {
                        sigstop(p);
                        std::thread::sleep(len);
                        sigcont(p);
                    }
                }
                1 => dlp.into_iter().for_each(sigkill),
                2 => rp.into_iter().for_each(sigkill),
                3 => mp.into_iter().for_each(sigkill),
                5 => dlp.into_iter().for_each(sigterm_pid),
                6 => mp.into_iter().for_each(sigterm_pid),
                7 => rp.into_iter().for_each(sigterm_pid),
                8..=10 => {
                    let p = match kind {
                        8 => rp,
                        9 => mp,
                        _ => hp,
                    };
                    if let Some(p) = p {
                        sigstop(p);
                        std::thread::sleep(len);
                        sigcont(p);
                    }
                }
                11 => hp.into_iter().for_each(sigkill),
                4 | 12.. => {
                    if let Some(db) = db {
                        let c = rusqlite::Connection::open(db).unwrap();
                        c.busy_timeout(Duration::from_secs(10)).unwrap();
                        c.execute_batch("BEGIN IMMEDIATE").unwrap();
                        std::thread::sleep(len);
                        c.execute_batch("ROLLBACK").unwrap();
                    }
                }
            }
            let to = wall_ms();
            // A process killed or terminated: gone before the checks (they
            // must not talk to it while it ends).
            let killed = match kind {
                1 | 5 => dlp,
                2 | 7 => rp,
                3 | 6 => mp,
                11 => hp,
                _ => None,
            };
            if let Some(p) = killed {
                wait_for("the process gone", Duration::from_secs(60), || gone(p).then_some(()));
            }
            (from, to)
        });
        (what, h)
    }

    /// How long the HAL is stopped on the device: mostly below the
    /// hardware watchdog's ~2 s, now and then longer (the reactors lose
    /// power, the HAL re-initialises them).
    fn hal_stop_len(&mut self) -> Duration {
        if self.rng.below(4) == 0 { self.rng.secs(2.0, 6.0) } else { self.rng.secs(0.3, 1.5) }
    }

    fn note_fault(&mut self, what: &str, device: Option<&DeviceId>, from: i64, to: i64) {
        if what.starts_with("manager") {
            self.log.count(&what.split(' ').take(2).collect::<Vec<_>>().join(" "));
            return;
        }
        // A datalogger's fault hits every device.
        let device = if what.starts_with("reactor") { device } else { None };
        // A process that dies: open until the run converged again.
        let to = if what.contains("kill") || what.contains("term") || what.starts_with("reactor") { 0 } else { to + 2000 };
        self.log.window(what, device, from - 2000, to, !what.starts_with("hal"));
    }

    /// Creates the experiment, a fault on the way; the half-created ones a
    /// killed manager leaves are deleted and the create repeated.
    fn create(&mut self, i: u32) -> Exp {
        let m0 = self.devices[0].clone();
        let kind = self.rng.below(FAULT_KINDS + 3);
        let fault = (kind < FAULT_KINDS && kind != 4).then(|| {
            let at = self.rng.secs(0.0, 3.0);
            self.fault_soon(at, kind, Some(&m0), None)
        });
        let name = format!("stress {i}");
        let created = self.st.control_long().create_experiment(CreateExperiment {
            name: name.clone(),
            confirm_time: None,
            default_config: None,
            members: vec![MemberSpec { device: m0.clone(), scripts: scripts() }],
        });
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] create with {what}: {:?}", created.as_ref().map(|_| ()));
            self.note_fault(&format!("{what} at create"), Some(&m0), from, to);
            if what.contains("datalogger kill") {
                wait_for("a new datalogger", Duration::from_secs(60), || self.st.datalogger_pid());
            }
        }
        let info = match created {
            Ok(info) => info,
            Err(err) => {
                let ctl = wait_for("the manager", Duration::from_secs(60), || {
                    let c = self.st.control_long();
                    c.current_experiment().ok().map(|_| c)
                });
                match ctl.current_experiment().unwrap() {
                    Some(info) => info,
                    None => {
                        eprintln!("[stress] create failed ({err:?}); cleaning up and again");
                        // (Until the datalogger serves again.)
                        wait_for("the create", Duration::from_secs(120), || {
                            for x in ctl.experiments().ok()? {
                                if x.condition == ExperimentCondition::HalfCreated {
                                    ctl.delete_experiment(x.info.file.folder).ok()?;
                                }
                            }
                            let r = ctl.create_experiment(CreateExperiment {
                                name: name.clone(),
                                confirm_time: None,
                                default_config: None,
                                members: vec![MemberSpec { device: m0.clone(), scripts: scripts() }],
                            });
                            if r.is_err() {
                                std::thread::sleep(Duration::from_secs(1));
                            }
                            r.ok()
                        })
                    }
                }
            }
        };
        let mut e = Exp {
            folder: info.file.folder.clone(),
            id: info.file.id,
            db: PathBuf::from(&info.db_path),
            members: vec![m0.clone()],
            x: BTreeMap::new(),
            x_set: [0].into(),
            next_x: 1000 * i as i64,
            probe2: BTreeSet::new(),
        };
        // The join switches nothing on: the test does.
        let r = self.rx(&m0);
        wait_for("M0 runs", Duration::from_secs(240), || {
            let l = r.lifecycle_state().ok()?;
            (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())
        });
        self.converge_first(&mut e, &m0);
        e
    }

    /// A member's first activation and value.
    fn converge_first(&mut self, e: &mut Exp, d: &DeviceId) {
        let r = self.rx(d);
        if self.real {
            // The thermostat's target before it is switched on (it is
            // durable once the live view shows it).
            let t = self.targets[d];
            wait_for("thermostat.target set", Duration::from_secs(60), || r.set_value("var/thermostat.target", PlainValue::Float(t)).ok());
            wait_for("thermostat.target in the live view", Duration::from_secs(60), || {
                (var(&r, "thermostat.target").and_then(|v| v.to_json().as_f64()) == Some(t)).then_some(())
            });
            std::thread::sleep(Duration::from_millis(1500));
        }
        for &n in active() {
            if n == "thermostat" {
                self.check_target(&r, d);
            }
            wait_for("activated", Duration::from_secs(60), || r.activate_script(n).ok().or_else(|| {
                // Already on (a resume after a fault).
                script_status(&r, n).filter(|s| !matches!(s.state, ScriptState::Inactive)).map(|_| ())
            }));
        }
        self.set_x(e, d);
        self.converge(e, "the join");
    }

    /// The next device joins, a fault on the way.
    fn add_member(&mut self, e: &mut Exp, m2: DeviceId) {
        let kind = self.rng.below(FAULT_KINDS + 3);
        let fault = (kind < FAULT_KINDS).then(|| {
            let at = self.rng.secs(0.0, 4.0);
            self.fault_soon(at, kind, Some(&m2), Some(&e.db.clone()))
        });
        let r = wait_for("add_device", Duration::from_secs(120), || {
            match self.st.control().add_device(MemberSpec { device: m2.clone(), scripts: scripts() }) {
                Ok(()) => Some(Ok(())),
                Err(ControlError::InvalidState { message }) => Some(Err(message)),
                Err(_) => None,
            }
        });
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] add {m2} with {what}: {r:?}");
            self.note_fault(&format!("{what} at add"), Some(&m2), from, to);
        }
        e.members.push(m2.clone());
        let rx = self.rx(&m2);
        wait_for("the added member runs", Duration::from_secs(240), || {
            let l = rx.lifecycle_state().ok()?;
            (l.phase == LifecyclePhase::Running && l.experiment.as_deref() == Some(e.folder.as_str())).then_some(())
        });
        self.converge_first(e, &m2);
    }

    /// One fault mid-run, then healed and checked.
    fn step(&mut self, e: &mut Exp, k: u32) {
        let d = self.rng.pick(&e.members).clone();
        for m in e.members.clone() {
            self.set_x(e, &m);
        }
        // On the device a hung thread (17) is drawn more often: 5 in 26.
        let action = self.rng.below(if self.real { 26 } else { 22 });
        let action = if action >= 22 { 17 } else { action };
        let what = match action {
            0 | 1 => {
                let len = self.rng.secs(3.0, 25.0);
                // Now and then a reactor or the HAL dies during the stall.
                let extra = self.rng.below(5);
                let at = self.rng.secs(0.5, len.as_secs_f64() - 0.5);
                let mut done = false;
                let dd = d.clone();
                self.stall(e, len, |s, t| {
                    if !done && t >= at {
                        done = true;
                        match extra {
                            0 => s.kill_reactor(&dd, "in a datalogger stop"),
                            1 => {
                                if let Some(p) = s.st.hal_pid() {
                                    sigkill(p);
                                    s.log.count("hal kill in a datalogger stop");
                                }
                            }
                            _ => {}
                        }
                    }
                });
                format!("datalogger stop {len:?} (+{extra})")
            }
            2 => {
                self.kill_datalogger();
                "datalogger kill".into()
            }
            3 => {
                let len = self.rng.secs(2.0, 9.0);
                let db = e.db.clone();
                self.lock_db(&db, len);
                format!("db lock {len:?}")
            }
            4 => {
                self.kill_reactor(&d, "mid-run");
                // Again during its resume, now and then.
                if self.rng.below(2) == 0 {
                    let old = reactor_pid(&self.st, &d);
                    let new = wait_for("the reactor respawned", Duration::from_secs(60), || reactor_pid(&self.st, &d).filter(|p| Some(*p) != old));
                    std::thread::sleep(self.rng.secs(0.0, 2.5));
                    if reactor_pid(&self.st, &d) == Some(new) {
                        self.kill_reactor(&d, "during its resume");
                    }
                }
                format!("reactor kill {d}")
            }
            5 => {
                // The manager dies; a reactor dies while it is down, now
                // and then.
                let mp = self.st.manager_pid();
                if let Some(p) = mp {
                    sigkill(p);
                    self.log.count("manager kill");
                }
                if self.rng.below(2) == 0 {
                    self.kill_reactor(&d, "while the manager is down");
                }
                wait_for("a new manager", Duration::from_secs(60), || {
                    self.st.manager_pid().filter(|q| Some(*q) != mp)?;
                    self.st.control().current_experiment().ok()
                });
                "manager kill".into()
            }
            6 if !e.probe2.contains(&d) => {
                wait_for("add_script", Duration::from_secs(60), || {
                    self.st.control().add_script(d.clone(), ScriptSpec { name: "probe2".into(), path: "test/probe2.rhai".into() }).ok()
                });
                let r = self.rx(&d);
                wait_for("probe2 on", Duration::from_secs(60), || r.activate_script("probe2").ok());
                e.probe2.insert(d.clone());
                self.log.count("add_script");
                "add_script probe2".into()
            }
            7 => {
                // A manual override, left to expire.
                let r = self.rx(&d);
                let s = ManualSession::new(format!("stress-{k}")).unwrap();
                let name = VarName::new("hw.led_a.level").unwrap();
                r.manual_set(&s, &name, chibio_api::vars::Value::Float(0.2)).unwrap();
                wait_for("the manual value in the live view", Duration::from_secs(10), || {
                    (var(&r, "hw.led_a.level") == Some(PlainValue::Float(0.2))).then_some(())
                });
                let t0 = Instant::now();
                wait_for("the manual session expired", Duration::from_secs(40), || {
                    (var(&r, "hw.led_a.level") != Some(PlainValue::Float(0.2))).then_some(())
                });
                let took = t0.elapsed();
                assert!(took >= Duration::from_secs(5), "expired after {took:?}");
                self.log.count("manual expiry");
                "manual expiry".into()
            }
            8 if self.real && self.rng.below(3) != 0 => {
                let len = self.hal_stop_len();
                self.signal(Proc::Hal, Sig::Stop(len))
            }
            8 => {
                if let Some(p) = self.st.hal_pid() {
                    sigkill(p);
                    self.log.window("hal kill", None, wall_ms() - 1000, 0, false);
                }
                "hal kill".into()
            }
            9 => {
                let r = self.rx(&d);
                let _ = r.deactivate_script("noisy");
                std::thread::sleep(self.rng.secs(0.5, 3.0));
                let _ = r.activate_script("noisy");
                self.log.count("noisy off/on");
                "noisy off/on".into()
            }
            10 => self.signal(Proc::Datalogger, Sig::Term),
            11 => self.signal(Proc::Manager, Sig::Term),
            12 => self.signal(Proc::Reactor(d.clone()), Sig::Term),
            13 => self.signal(Proc::Hal, Sig::Term),
            14 => {
                let len = self.rng.secs(1.0, 12.0);
                self.signal(Proc::Manager, Sig::Stop(len))
            }
            15 => {
                let len = self.rng.secs(1.0, 12.0);
                self.signal(Proc::Reactor(d.clone()), Sig::Stop(len))
            }
            16 => {
                let len = if self.real { self.hal_stop_len() } else { self.rng.secs(1.0, 12.0) };
                self.signal(Proc::Hal, Sig::Stop(len))
            }
            17 if self.real => {
                // A hung thread (the real HAL has no fault injection): a
                // reactor's thread, the HAL's thread of the device, a
                // thread of the datalogger or of the manager.
                let len = self.rng.secs(2.0, 15.0);
                let delay = self.rng.secs(0.05, 0.8);
                let reactor_threads = ["adapters", "script:", "cq-lane-api", "cq-lane-lifecyc", "cq-lane-measure", "script-monitor", "cq-dispatch"];
                let from = wall_ms();
                let pick = self.rng.below(10);
                if pick < 3 {
                    // The datalogger: its senders may drop (counted) as in a stall.
                    let threads = ["cq-lane-store", "ds-committer", "cq-dispatch", "ds-clock-watch"];
                    let t = *self.rng.pick(&threads);
                    let before = dropped_updates(&self.st).unwrap_or(0);
                    let what = match self.st.datalogger_pid() {
                        Some(p) => self.hang_thread(p, t, delay, len),
                        None => "no datalogger".into(),
                    };
                    self.log.window(&format!("datalogger thread {what}"), None, from - 2000, wall_ms() + 2000, true);
                    std::thread::sleep(Duration::from_secs(6));
                    if let Some(after) = dropped_updates(&self.st) {
                        self.log.dropped_in_stalls += after.saturating_sub(before);
                    }
                    return self.converge(e, &format!("step {k}: datalogger {what}"));
                }
                if pick == 3 {
                    let what = match self.st.manager_pid() {
                        Some(p) => {
                            let t = *self.rng.pick(&["cq-dispatch", "manager-live", "manager-rt", "chibio-manager"]);
                            self.hang_thread(p, t, delay, len)
                        }
                        None => "no manager".into(),
                    };
                    self.log.count("manager thread");
                    return self.converge(e, &format!("step {k}: manager {what}"));
                }
                let what = if pick < 6 {
                    let slot = self.st.hal().devices().ok().and_then(|l| l.into_iter().find(|x| x.device_id == d)).map(|x| x.slot);
                    match (self.st.hal_pid(), slot) {
                        (Some(p), Some(slot)) => self.hang_thread(p, &format!("hal-exec-{slot}"), delay, len),
                        _ => "no HAL".into(),
                    }
                } else {
                    let t = *self.rng.pick(&reactor_threads);
                    match reactor_pid(&self.st, &d) {
                        Some(p) => self.hang_thread(p, t, delay, len),
                        None => "no reactor".into(),
                    }
                };
                // Steps (and the history rows of the scripts) may be late,
                // and a script stuck long enough gets its process restarted.
                self.log.window(&format!("reactor thread {what}"), Some(&d), from - 2000, 0, true);
                what
            }
            17 => {
                // A slow HAL for the device: the adapters thread's calls
                // take long; or hang until a timeout.
                use chibio_api::fault::{FaultKind, FaultSpec, FaultTarget};
                use chibio_api::hal::HalAdmin;
                let len = self.rng.secs(2.0, 15.0);
                let fault = if self.rng.below(2) == 0 {
                    FaultKind::Slow { delay: self.rng.secs(0.05, 0.8) }
                } else {
                    FaultKind::Hang { timeout: Some(self.rng.secs(0.5, 6.0)) }
                };
                let what = format!("hal {fault:?} {len:?}");
                let hal = self.st.hal();
                let from = wall_ms();
                match hal.fault_inject(FaultSpec::new(FaultTarget::Device { device: d.clone() }, fault)) {
                    Ok(id) => {
                        std::thread::sleep(len);
                        wait_for("the HAL fault cleared", Duration::from_secs(60), || self.st.hal().fault_clear(Some(id)).ok());
                    }
                    Err(err) => eprintln!("[stress] {what}: not injected: {err:?}"),
                }
                self.log.window("hal fault", Some(&d), from, 0, false);
                what
            }
            18 => {
                // A script stuck in a long handler (the monitor says so; a
                // process kept wedged is restarted).
                let len = self.rng.secs(2.0, 20.0);
                let r = self.rx(&d);
                let from = wall_ms();
                let _ = r.set_value("var/spin.running", PlainValue::Bool(true));
                std::thread::sleep(len);
                let _ = r.set_value("var/spin.running", PlainValue::Bool(false));
                self.log.window(&format!("spin {len:?}"), Some(&d), from, 0, true);
                format!("spin {len:?}")
            }
            19 => {
                // A busy API lane: writes and reads as fast as it answers.
                let len = self.rng.secs(2.0, 10.0);
                let r = self.rx(&d);
                let t0 = Instant::now();
                let mut n = 0;
                while t0.elapsed() < len {
                    let _ = r.set_value("var/writer.y", PlainValue::Int(n));
                    let _ = r.lifecycle_state();
                    n += 1;
                }
                self.log.count("api lane busy");
                format!("api lane busy {len:?} ({n} calls)")
            }
            _ => {
                // A reactor killed, and a fault elsewhere during its resume.
                let old = reactor_pid(&self.st, &d);
                self.kill_reactor(&d, "before a fault in its resume");
                wait_for("the reactor respawned", Duration::from_secs(60), || reactor_pid(&self.st, &d).filter(|p| Some(*p) != old));
                std::thread::sleep(self.rng.secs(0.0, 2.0));
                let kind = self.rng.below(FAULT_KINDS);
                let (what, h) = self.fault_soon(Duration::ZERO, kind, Some(&d), Some(&e.db.clone()));
                let (from, to) = h.join().unwrap();
                self.note_fault(&format!("{what} in a resume"), Some(&d), from, to);
                format!("{what} in {d}'s resume")
            }
        };
        self.converge(e, &format!("step {k}: {what}"));
    }

    /// `sig` to `p`; for a stop, `SIGCONT` after its time. Waits for the
    /// process to be back (a terminated one respawned).
    fn signal(&mut self, p: Proc, sig: Sig) -> String {
        let (name, pid, device) = match &p {
            Proc::Datalogger => ("datalogger", self.st.datalogger_pid(), None),
            Proc::Manager => ("manager", self.st.manager_pid(), None),
            Proc::Hal => ("hal", self.st.hal_pid(), None),
            Proc::Reactor(d) => ("reactor", reactor_pid(&self.st, d), Some(d.clone())),
        };
        let Some(pid) = pid else { return format!("{name}: no process") };
        let from = wall_ms();
        let what = match sig {
            Sig::Term => {
                sigterm_pid(pid);
                format!("{name} term")
            }
            Sig::Stop(len) => {
                sigstop(pid);
                std::thread::sleep(len);
                sigcont(pid);
                format!("{name} stop {:.1}s", len.as_secs_f64())
            }
        };
        match name {
            "manager" => self.log.count(&what.split(' ').take(2).collect::<Vec<_>>().join(" ")),
            _ => self.log.window(&what, device.as_ref(), from - 2000, 0, name != "hal"),
        }
        if matches!(sig, Sig::Term) {
            let back = || match &p {
                Proc::Datalogger => self.st.datalogger_pid(),
                Proc::Manager => self.st.manager_pid(),
                Proc::Hal => self.st.hal_pid(),
                Proc::Reactor(d) => reactor_pid(&self.st, d),
            };
            wait_for(&format!("{name} back after SIGTERM"), Duration::from_secs(90), || back().filter(|q| *q != pid));
        }
        if name == "manager" {
            wait_for("the manager answers", Duration::from_secs(90), || self.st.control().current_experiment().ok());
        }
        what
    }

    /// The end, a fault on the way, repeated until done; then the checks.
    fn end(&mut self, e: &Exp) {
        let d = self.rng.pick(&e.members).clone();
        let kind = self.rng.below(FAULT_KINDS + 3);
        let fault = (kind < FAULT_KINDS).then(|| {
            // Early: during the stops and the end's wait for their reports.
            let at = if self.rng.below(2) == 0 { self.rng.secs(0.0, 1.5) } else { self.rng.secs(0.0, 6.0) };
            self.fault_soon(at, kind, Some(&d), Some(&e.db.clone()))
        });
        let foreign = self.foreign_warnings();
        let marks = self.log_marks();
        let mut r = self.st.control_long().end_experiment();
        let fault_what = fault.as_ref().map(|(w, _)| w.clone()).unwrap_or_default();
        if let Some((what, h)) = fault {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] end with {what}: {:?}", r.as_ref().map(|_| ()));
            self.note_fault(&format!("{what} at the end"), Some(&d), from, to);
        }
        let mut tries = 0;
        while let Err(err) = &r {
            tries += 1;
            assert!(tries < 10, "the end failed: {err:?}");
            eprintln!("[stress] end: {err:?}; again");
            std::thread::sleep(Duration::from_secs(2));
            let ctl = wait_for("the manager", Duration::from_secs(60), || {
                let c = self.st.control_long();
                c.current_experiment().ok().map(|_| c)
            });
            r = match ctl.current_experiment().unwrap() {
                None => Ok(ctl.experiments().unwrap().into_iter().find(|x| x.info.file.folder == e.folder).unwrap().info),
                Some(_) => ctl.end_experiment(),
            };
        }
        self.log.healed();
        let ended = r.unwrap();
        assert!(ended.file.ended.is_some(), "ended: {ended:?}");
        self.check_end(e);
        // Late items of the ended experiment (a member stopped late, killed
        // or stopped during the end) are only relayed, with a warning.
        let n = self.foreign_warnings();
        if n > foreign {
            eprintln!("[stress] end of {}: {} foreign-id warnings", e.folder, n - foreign);
            self.print_warnings_since(&marks);
            // Explained: a fault on a process the data pass through (at
            // the end, or on the datalogger earlier in the experiment), or
            // the manager's word for a stop report not seen or a failed
            // stop.
            let logged = self.log_marks().keys().any(|p| {
                let text = std::fs::read(p).unwrap_or_default();
                let from = marks.get(p).copied().unwrap_or(0).min(text.len());
                let new = String::from_utf8_lossy(&text[from..]).into_owned();
                new.contains("they may not be stored") || new.contains("stop at the end failed")
            });
            let by_fault =
                ["datalogger", "reactor", "hal"].iter().any(|p| fault_what.starts_with(p)) || self.log.datalogger_faulted;
            assert!(logged || by_fault, "end of {}: foreign-id warnings without a reason (fault: {fault_what:?})", e.folder);
        }
        self.log.foreign_at_ends += n - foreign;
        self.log.datalogger_faulted = false;
        self.foreign = n;
        self.dl_pid = self.st.datalogger_pid();
        self.marks = self.log_marks();
    }

    fn check_end(&mut self, e: &Exp) {
        let ctl = self.st.control();
        let cur = wait_for("the manager", Duration::from_secs(60), || ctl.current_experiment().ok());
        assert!(cur.is_none(), "{cur:?}");
        // Every reactor idle (one killed during the end comes back idle,
        // or is stopped by the manager), without script threads.
        for d in &self.devices {
            let r = self.rx(d);
            wait_for(&format!("{d} idle after the end"), Duration::from_secs(120), || {
                (r.lifecycle_state().ok()?.phase == LifecyclePhase::Idle).then_some(())
            });
            let pid = reactor_pid(&self.st, d).unwrap();
            wait_for("no script threads", Duration::from_secs(10), || script_threads(pid).is_empty().then_some(()));
        }
        // No script key in either live view.
        let script_key = |k: &str| ClearPattern::script_keys().matches(k);
        for d in &self.devices {
            let mut last = Vec::new();
            let ok = (0..30).any(|_| {
                let v = dl_view(&self.st).and_then(|v| v.get(&Some(d.clone())).cloned()).unwrap_or_default();
                let m = manager_view_of(&self.st, d).unwrap_or_default();
                last = v.keys().chain(m.keys()).filter(|k| script_key(k)).cloned().collect();
                last.is_empty() || {
                    std::thread::sleep(Duration::from_millis(500));
                    false
                }
            });
            assert!(ok, "{d}: script keys left in a live view after the end: {last:?}");
        }
        self.check_history(e);
    }

    /// The ended experiment's records.
    fn check_history(&mut self, e: &Exp) {
        let reader = chibio_store_read::DbReader::open(&e.db).unwrap();
        for d in &e.members {
            let recs = reader.records(d, 0, None).unwrap();
            // V9: no unmarked gap in seq (rows of a failed commit are
            // marked by a `records_lost` with their seqs).
            let lost: Vec<(u64, u64)> = recs
                .iter()
                .filter_map(|r| match &r.body {
                    RecordBody::Event { event, data } if event == "records_lost" => {
                        let l: chibio_api::stream::RecordsLostData = serde_json::from_value(data.clone()).ok()?;
                        Some((l.first_seq?, l.last_seq?))
                    }
                    _ => None,
                })
                .collect();
            for w in recs.windows(2) {
                let explained = (w[0].seq + 1..w[1].seq).all(|s| lost.iter().any(|(a, b)| (*a..=*b).contains(&s)));
                assert!(explained, "{d}: seq gap {} -> {} not marked (lost ranges {lost:?})", w[0].seq, w[1].seq);
                if w[1].seq != w[0].seq + 1 {
                    *self.log.gaps.entry("seq marked".into()).or_default() += (w[1].seq - w[0].seq - 1) as i64;
                }
            }
            // The user's value: only values set. The thermometers, never
            // measured here, are gaps, never their declared default (review
            // G10, nulls).
            for r in &recs {
                if let RecordBody::Sample { values } = &r.body {
                    if let Some(Value::Int(x)) = values.get("writer.x") {
                        assert!(e.x_set.contains(x), "{d}: writer.x {x} was never set");
                    }
                    let temps: Vec<_> = values.iter().filter(|(k, _)| k.starts_with("hw.temp.")).collect();
                    assert!(self.real || temps.is_empty(), "{d}: a temperature recorded that was never measured: {temps:?} (seq {})", r.seq);
                }
            }
            // The clears were the live view's only: the stored state keeps
            // the scripts' keys.
            let stored: BTreeSet<String> = reader.state(d).unwrap().into_iter().map(|s| s.key).collect();
            for k in ["var/probe.n", "script/probe/n", "run/active/probe", "var/writer.x"] {
                assert!(stored.contains(k), "{d}: {k} not in the stored state after the end");
            }
            // The probe: steps of one, but in a fault that may lose data.
            for name in ["probe.n", "probe2.n"] {
                let pts: Vec<(i64, i64)> = recs
                    .iter()
                    .filter_map(|r| match &r.body {
                        RecordBody::Sample { values } => match values.get(name) {
                            Some(Value::Int(n)) => Some((*n, r.t_real.map_or(0, |t| t.0))),
                            _ => None,
                        },
                        _ => None,
                    })
                    .collect();
                for w in pts.windows(2) {
                    let ((n1, t1), (n2, t2)) = (w[0], w[1]);
                    if n2 == n1 + 1 || n2 == n1 {
                        continue;
                    }
                    let hit: Vec<&Window> = self
                        .log
                        .windows
                        .iter()
                        .filter(|x| x.device.as_ref().is_none_or(|x| x == d) && x.from <= t2 && t1 <= x.to.max(x.from) + 15_000)
                        .collect();
                    if n2 < n1 {
                        assert!(hit.iter().any(|x| x.restart), "{d}: {name} went back {n1} -> {n2} at {t1}..{t2} outside a reactor restart: {}", self.log.list());
                        continue;
                    }
                    assert!(
                        hit.iter().any(|x| x.loses),
                        "{d}: {name} skipped {} steps ({n1} -> {n2}, {t1}..{t2}) outside every fault: {}",
                        n2 - n1 - 1,
                        self.log.list()
                    );
                    let kind = if hit.iter().all(|x| x.stall) { "stall".to_string() } else {
                        let kinds: BTreeSet<String> = hit.iter().filter(|x| x.loses).map(|x| x.what.split(' ').take(2).collect::<Vec<_>>().join(" ")).collect();
                        kinds.into_iter().collect::<Vec<_>>().join("+")
                    };
                    eprintln!("[stress] {d}: {name} {n1} -> {n2} ({t1}..{t2}) in {kind}");
                    // Lost by the datalogger (a kill, a failed commit) and
                    // not by a sender: marked by a `records_lost` event.
                    if !hit.iter().any(|x| x.restart || x.stall) {
                        let marked = recs.iter().any(|r| {
                            matches!(&r.body, RecordBody::Event { event, .. } if event == "records_lost")
                                && r.t_real.is_some_and(|t| t.0 >= t1 - 15_000 && t.0 <= t2 + 15_000)
                        });
                        assert!(marked, "{d}: {name} lost {} steps ({t1}..{t2}) in {kind} without a records_lost mark", n2 - n1 - 1);
                    }
                    *self.log.gaps.entry(format!("{name} {kind}")).or_default() += n2 - n1 - 1;
                }
            }
        }
        drop(reader);
        // The CSV export in t_exp order (G7), as a download streams it
        // (pages of 2000 rows: the cursor follows the time order).
        let mut ctl = self.st.control_long();
        for d in &e.members {
            let mut out = Vec::new();
            let w = chibio_manager::download::csv(&mut ctl, &e.folder, d, &mut out).unwrap();
            let (f, text) = (w.file, String::from_utf8(out).unwrap());
            let mut lines = text.lines();
            let header: Vec<&str> = lines.next().unwrap().split(',').collect();
            let col = header.iter().position(|h| *h == "t_exp_s").expect("a t_exp_s column");
            let mut prev = f64::MIN;
            for l in lines {
                let t: f64 = l.split(',').nth(col).unwrap().parse().unwrap();
                assert!(t >= prev, "{f}: t_exp {t} after {prev}");
                prev = t;
            }
        }
    }
}

/// On the device: every 5 s the HAL's temperatures and heaters. A culture
/// warmer than [`MAX_IR`], a heating reactor whose target is below the
/// ambient temperature, or a locked heater stop the stack (`SIGTERM` to the
/// supervisor: the HAL switches everything off) and the test.
fn safety_thread(st: &Stack, targets: BTreeMap<DeviceId, f64>) {
    use chibio_api::hal::Controller as _;
    let hal = st.hal();
    let sup = st.sup_pid();
    std::thread::spawn(move || {
        let stop = |why: String| -> ! {
            eprintln!("[stress] SAFETY: {why}: stopping the stack");
            sigterm_pid(sup);
            let t0 = Instant::now();
            while !gone(sup) && t0.elapsed() < Duration::from_secs(90) {
                std::thread::sleep(Duration::from_millis(200));
            }
            if !gone(sup) {
                eprintln!("[stress] SAFETY: the supervisor did not stop: SIGKILL (the watchdog cuts the power)");
                sigkill(sup);
            }
            std::process::exit(3);
        };
        loop {
            std::thread::sleep(Duration::from_secs(5));
            for (d, target) in &targets {
                let r = hal.reactor(d);
                if let Ok(t) = r.read_temperatures() {
                    if t.ir.is_some_and(|ir| ir > MAX_IR) {
                        stop(format!("{d}: IR {:?} degC", t.ir));
                    }
                }
                if let Ok(i) = r.info() {
                    if let Some(l) = &i.heater_lock {
                        stop(format!("{d}: heater locked: {l:?}"));
                    }
                    let duty = i.outputs.iter().find(|o| o.output == chibio_api::ids::Output::Heat).map_or(0.0, |o| o.level);
                    if *target <= COLD_TARGET && duty > 0.0 {
                        stop(format!("{d}: heats ({duty}) with its target {target} below the ambient"));
                    }
                }
            }
        }
    });
}

#[test]
#[ignore = "stress on the full stack, by hand (minutes)"]
fn stress_whole_experiments_with_faults_in_every_phase() {
    let secs = env_u64("STRESS_SECS", 600);
    let steps = env_u64("STRESS_STEPS", 6) as u32;
    let seed = env_u64("STRESS_SEED", SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros() as u64 | 1);
    eprintln!("[stress] seed {seed}, {secs} s, {steps} steps per experiment");
    let mut st = Stack::new();
    std::fs::write(st.library.join("test/noisy.rhai"), NOISY).unwrap();
    std::fs::write(st.library.join("test/writer.rhai"), WRITER).unwrap();
    std::fs::write(st.library.join("test/probe2.rhai"), PROBE2).unwrap();
    let real = real_backend();
    if real {
        let std = std::fs::read_to_string(st.library.join("std/chemostat.rhai")).unwrap();
        std::fs::write(st.library.join("test/chemostat.rhai"), chemostat_without_pumps(&std)).unwrap();
    }
    st.set_ntp(true);
    st.start();
    let l = st.reactors_up();
    let devices: Vec<DeviceId> = l.iter().map(|u| u.device_id.clone()).collect();
    let mut targets = BTreeMap::new();
    if real {
        let target = std::env::var("STRESS_TARGET").ok().and_then(|t| t.parse().ok()).unwrap_or(30.0_f64);
        assert!(target <= 30.0, "STRESS_TARGET {target} above 30 degC");
        let cold = std::env::var("STRESS_COLD_SLOTS").unwrap_or_else(|_| "M7".into());
        let slots = st.hal().devices().unwrap();
        for d in &devices {
            let slot = slots.iter().find(|x| &x.device_id == d).map(|x| x.slot).map(|s| s.to_string()).unwrap_or_default();
            let t = if cold.split(',').any(|c| c == slot) { COLD_TARGET } else { target };
            eprintln!("[stress] {d} in {slot}: thermostat target {t}");
            targets.insert(d.clone(), t);
        }
        safety_thread(&st, targets.clone());
    }
    let mut s = Stress { st, rng: Rng(seed), log: Log::default(), devices, foreign: 0, dl_pid: None, marks: BTreeMap::new(), real, targets };
    s.dl_pid = s.st.datalogger_pid();
    let t0 = Instant::now();
    let mut i = 0;
    while t0.elapsed() < Duration::from_secs(secs) {
        i += 1;
        let tx = Instant::now();
        let mut e = s.create(i);
        for d in s.devices.clone().into_iter().skip(1) {
            s.add_member(&mut e, d);
        }
        for k in 0..steps {
            s.step(&mut e, k);
        }
        s.end(&e);
        s.log.experiments += 1;
        s.st.control().delete_experiment(e.folder.clone()).unwrap();
        s.log.windows.clear();
        eprintln!(
            "[stress] experiment {i} ok in {:.0} s; counts {:?}; gaps {:?}; dropped in stalls {}",
            tx.elapsed().as_secs_f64(),
            s.log.counts,
            s.log.gaps,
            s.log.dropped_in_stalls
        );
    }
    let log = &s.log;
    let mut rpc = log.rpc_ms.clone();
    rpc.sort();
    let pct = |p: f64| rpc.get(((rpc.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    eprintln!(
        "[stress] done: {} experiments in {:.0} s (seed {seed}); faults {:?}; probe steps missing {:?}; \
         dropped_updates in stalls {}; reactor RPCs in stalls: {} calls, median {} ms, p99 {} ms, max {} ms; \
         HAL lease time left in stalls: min {:?} ms of max {} ms; stalls (s, probe steps, s until live): {:?}; RSS max kB {:?}; \
         foreign-id warnings at the ends {}",
        log.experiments,
        t0.elapsed().as_secs_f64(),
        log.counts,
        log.gaps,
        log.dropped_in_stalls,
        rpc.len(),
        pct(0.5),
        pct(0.99),
        rpc.last().copied().unwrap_or(0),
        log.lease_min_ms,
        log.lease_max_ms,
        log.stall_advance,
        log.rss_max,
        log.foreign_at_ends
    );
    let stall_gaps: i64 = log.gaps.iter().filter(|(k, _)| k.ends_with("stall")).map(|(_, v)| v).sum();
    assert!(stall_gaps as u64 <= log.dropped_in_stalls, "{stall_gaps} probe steps lost in stalls, {} counted", log.dropped_in_stalls);
    assert!(pct(0.99) < 1000, "reactor RPCs blocked in a datalogger stall");
    for (n, kb) in &log.rss_max {
        assert!(*kb < 150_000, "{n}: {kb} kB");
    }
    s.st.stop();
}
