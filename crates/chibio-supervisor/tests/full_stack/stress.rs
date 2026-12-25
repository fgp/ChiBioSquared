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
//! thread is busy: the std chemostat, `od` (uncalibrated: it measures), the
//! turbidostat (it sets the chemostat's rates from the OD) and the stirring
//! monitor, a thermostat stand-in, a probe, a noisy writer of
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
//!   variable of a member carries the experiment's id (a `var/hw.*` one
//!   written before a resume none); the stirrer's level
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
//! * timed actions: the pulser asks for an LED pulse every 5 s and a short
//!   pump run every 2 min; every start the HAL reports (its completions,
//!   read beside the reactor's) came at most 10 s (the start's deadline)
//!   after its request; a reactor process restarts only in a fault on it
//!   (no script wedges while the HAL is stopped or killed), and one whose
//!   adapters thread truly hangs is restarted by the stall rule;
//! * the datalogger restarted while its open fails (the database locked,
//!   or the new process stopped): `datalogger/alert/open` while it cannot
//!   open, cleared at the open by its retry, the gap marked;
//! * the end: the outputs the scripts owned are stored released (0, owner
//!   none), unless the manager says a member's stop report was not seen.
//!
//! `#[ignore]`d: real time, minutes per experiment. `STRESS_SECS` (default
//! 600: experiments are started until then), `STRESS_STEPS` (faults per
//! experiment, default 6), `STRESS_SEED` (default: the time),
//! `STRESS_ACTIONS` (a focused run: the steps' faults drawn only from
//! these numbers of [`Stress::step`]).
//!
//! **On the device** (`CHIBIO_STACK_BACKEND=real`, `CHIBIO_STACK_REACTORS`
//! = the number of connected reactors, `CHIBIO_BIN_DIR`, `CHIBIO_SCRIPT_DIR`;
//! the deploy-and-run-on-device skill applies): every connected reactor is
//! a member (the first at the create, the others added one by one, each
//! with a fault). The scripts are the std thermostat (its target set before
//! it is switched on: `STRESS_TARGET`, at most 30 °C, and 10 °C, below the
//! ambient temperature, on the slots in `STRESS_COLD_SLOTS`, default `M7`:
//! no heating there), a copy of the std chemostat without its pumps (it
//! stirs at 0.5, waits a pump's run time instead of running it, and emits
//! the conditions `od`, the stirring monitor and the fluorescence measure
//! on; the turbidostat only sets its rates), the std `od` (uncalibrated: it measures), the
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
//!
//! Also on the device (it has no fault injection in the HAL, and the
//! adapters thread's calls are split calls there): the HAL stopped for
//! 15-60 s (the reactors answer meanwhile and their runs pause; past the
//! supervisor's liveness limit the HAL is replaced; a fault during the
//! resume now and then), at most one HAL kill in 90 s, bursts of two or
//! three overlapping faults on different processes (also at the end), the
//! adapters thread hung while its HAL calls are out (the HAL stopped), the
//! measure lane hung during manual measurements, a HAL executor slowed
//! (13). More load: `fast` (eight recorded variables once a second),
//! a churn thread that switches it on and off, sets manual overrides and
//! writes an input all the time (paused while the views are checked), and
//! with `CHIBIO_STACK_WEB=<port>` a `chibio-web` with two clients of its
//! stream (the manager's live view; it must go on after every fault). The
//! safety thread's readings must go on too.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead as _, Write as _};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use chibio_api::control::{ExperimentCondition, MeasureRequest, ScriptState};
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

/// Eight recorded variables, written once a second (`every` takes at
/// least 1 s; on the device: more load on the script threads and the
/// sinks; switched on and off all the time by the churn thread).
const FAST: &str = r#"
declare_variable("a", #{ defaultvalue: 0.0, record: true });
declare_variable("b", #{ defaultvalue: 0.0, record: true });
declare_variable("c", #{ defaultvalue: 0.0, record: true });
declare_variable("d", #{ defaultvalue: 0.0, record: true });
declare_variable("e", #{ defaultvalue: 0.0, record: true });
declare_variable("f", #{ defaultvalue: 0.0, record: true });
declare_variable("g", #{ defaultvalue: 0.0, record: true });
declare_variable("h", #{ defaultvalue: 0.0, record: true });
on(every(1.0), "tick");
state.i = 0;
fn tick(info) {
    state.i += 1;
    let x = state.i * 1.0;
    fast.a = x; fast.b = x * 2.0; fast.c = x * 3.0; fast.d = x * 4.0; fast.e = x * 5.0; fast.f = x * 6.0; fast.g = x * 7.0; fast.h = x * 8.0;
}
"#;

/// A second probe, added to a running member.
const PROBE2: &str = r#"
declare_variable("n", #{ defaultvalue: 0, record: true });
on(every(1.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe2.n = state.n; }
"#;

/// Timed actions all the time (docs/controlscripts.md 5.3): a pulse of LED D
/// every 5 s (2 s, level 0.10-0.19: the request's number mod 10 in its
/// level), a pump 3 run every 30 s (0.5-1.4 s, the number mod 10 in its
/// duration: on the device the tubing is not connected, so at most 2 s).
/// `pulser.req` / `pulser.preq` are recorded at each request: its number
/// and its experiment time (`n * 1e5 + now()`: a history row lost and its
/// value sent again later keeps the request's own time); the test matches
/// the HAL's completions to them (a start never later than its deadline).
const PULSER: &str = r#"
own(["led_d", "pump3"]);
declare_variable("n", #{ defaultvalue: 0, record: true });
declare_variable("p", #{ defaultvalue: 0, record: true });
declare_variable("req", #{ defaultvalue: 0.0, record: true });
declare_variable("preq", #{ defaultvalue: 0.0, record: true });
declare_variable("done", #{ defaultvalue: 0, record: true });
declare_event("lit");
declare_event("pumped");
on(every(5.0), "tick");
on(event("pulser.lit"), "on_done");
on(event("pulser.pumped"), "on_done");
state.n = 0;
state.p = 0;
state.d = 0;
fn tick(info) {
    state.n += 1;
    pulser.n = state.n;
    pulser.req = state.n * 100000.0 + now();
    pulse("led_d", 0.10 + 0.01 * (state.n % 10), 2.0, #{ done: "lit" });
    if state.n % 6 == 0 {
        state.p += 1;
        pulser.p = state.p;
        pulser.preq = state.p * 100000.0 + now();
        pump_run("pump3", 0.5 + 0.1 * (state.p % 10), #{ done: "pumped" });
    }
}
fn on_done(info) { state.d += 1; pulser.done = state.d; }
"#;

/// The longest a timed action may start after its request: the start's
/// deadline (`ACTION_START_DEADLINE`, 10 s) and a margin for the stamps.
const ACTION_START_LIMIT_MS: i64 = 11_000;

fn scripts() -> Vec<ScriptSpec> {
    let spec = |n: &str, path: &str| ScriptSpec { name: n.into(), path: path.into() };
    if real_backend() {
        return vec![
            spec("thermostat", "std/thermostat.rhai"),
            spec("chemostat", "test/chemostat.rhai"),
            spec("od", "std/od.rhai"),
            spec("turbidostat", "std/turbidostat.rhai"),
            spec("stirring_monitor", "std/stirring_monitor.rhai"),
            spec("fluorescence", "std/fluorescence.rhai"),
            spec("probe", "test/probe.rhai"),
            spec("noisy", "test/noisy.rhai"),
            spec("writer", "test/writer.rhai"),
            spec("spin", "test/spin.rhai"),
            spec("fast", "test/fast.rhai"),
            spec("pulser", "test/pulser.rhai"),
        ];
    }
    vec![
        spec("thermostat", "test/thermostat.rhai"),
        spec("chemostat", "std/chemostat.rhai"),
        spec("od", "std/od.rhai"),
        spec("turbidostat", "std/turbidostat.rhai"),
        spec("stirring_monitor", "std/stirring_monitor.rhai"),
        spec("probe", "test/probe.rhai"),
        spec("noisy", "test/noisy.rhai"),
        spec("writer", "test/writer.rhai"),
        spec("spin", "test/spin.rhai"),
        spec("pulser", "test/pulser.rhai"),
    ]
}

/// The scripts the test switches on, in the order their `needs` allow.
const ACTIVE_SIM: [&str; 9] = ["thermostat", "chemostat", "od", "turbidostat", "stirring_monitor", "probe", "noisy", "spin", "pulser"];
const ACTIVE_REAL: [&str; 10] = ["thermostat", "chemostat", "od", "turbidostat", "stirring_monitor", "fluorescence", "probe", "noisy", "spin", "pulser"];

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
    // The device test: no pumps; each pump's run is a timer of its length
    // (the cycle and its phases stay the std ones).
    rep(
        r#"pump_run("pump1", state.medium, #{ done: "medium_in" });"#,
        r#"on(after(state.medium), "handle_medium_in");"#,
    );
    rep(
        r#"if state.waste > 0.0 { pump_run("pump2", state.waste, #{ done: "pumped_out" }); }"#,
        r#"if state.waste > 0.0 { on(after(state.waste), "handle_pumped_out"); }"#,
    );
    let medium = r#"&& state.medium > 0.0 { pump_run("pump1", state.medium); }"#;
    assert_eq!(s.matches(medium).count(), 2, "std/chemostat.rhai changed: {medium:?}");
    s = s.replace(medium, "&& state.medium > 0.0 { }");
    assert!(!s.contains("pump_run"), "a pump left in the test chemostat");
    s
}

/// The thermostat's target on the device: `STRESS_TARGET` (default and at
/// most 30 °C), on the cold slots 10 °C (below the ambient temperature).
const COLD_TARGET: f64 = 10.0;
/// The safety thread stops the stack above this culture temperature.
const MAX_IR: f64 = 33.5;

/// The datalogger's warning for an item of another experiment than the
/// open one, written since the open one began (design.md 7.3): never
/// expected.
const FOREIGN: &str = "items of another experiment than the open one";
/// Its warning for a late item of the experiment it closed last (a member
/// stopped late at the end).
const LATE: &str = "items of the experiment ended last";
/// Its warning for an item of the current experiment while it could not
/// be opened (the open's retry; its gap is marked as lost).
const UNOPENED: &str = "items of an experiment while none is open";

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

/// The kinds of [`Stress::fault_soon`] (on the device two more: a long HAL
/// stop and a slow HAL executor).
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
    /// Reactor RPC latencies while the HAL was stopped long (ms).
    hal_rpc_ms: Vec<u64>,
    /// Per long HAL stop and member: how long until the run paused (s).
    pause_s: Vec<f64>,
    experiments: u32,
    /// Foreign-id warnings of the datalogger at the ends (a member stopped
    /// late, absent, or one whose report the end did not wait for).
    foreign_at_ends: usize,
    /// The pulser's timed actions: started and checked against their
    /// request, not judged (its request's record lost, or ambiguous), the
    /// latest start after its request (ms).
    starts_checked: u64,
    starts_unjudged: u64,
    start_late_max_ms: i64,
    /// Starts more than 1 s, more than 5 s after their request.
    starts_late_1s: u64,
    starts_late_5s: u64,
    /// Per step kind: the reactor processes restarted (by the test's fault,
    /// or by the stall rule for a wedged script).
    restarts: BTreeMap<String, u32>,
    /// The datalogger's open blocked: steps with the alert seen, without.
    open_alert_seen: u32,
    open_alert_missed: u32,
    /// Reactors restarted as wedged in a HAL pause (a script's wait for a
    /// timed action's start past the stall limit), with no fault on them.
    wedged_in_hal_pause: u32,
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
    /// The same, of items written during a run (never expected).
    foreign_run: usize,
    /// The warnings about items while the experiment was not open.
    unopened: usize,
    /// The datalogger's process at the last check.
    dl_pid: Option<u32>,
    /// The logs' lengths at the last check.
    marks: BTreeMap<PathBuf, usize>,
    /// On the device (`--backend real`).
    real: bool,
    /// The thermostat's target per device (on the device).
    targets: BTreeMap<DeviceId, f64>,
    /// On the device: the churn thread and the web service's clients.
    churn: Option<Churn>,
    web: Option<Web>,
    /// The HAL's last kill by the test (on the device at most one in 90 s).
    last_hal_kill: Option<Instant>,
    /// The HAL's completions of timed actions.
    actions: ActionWatch,
}

/// On the device: a thread that switches `fast` on and off, sets manual
/// overrides (left to expire) and writes the user's `writer.y`, on random
/// members, all the time. It pauses while the test checks the views or
/// ends the experiment (`gate`).
struct Churn {
    gate: Arc<Mutex<()>>,
    members: Arc<Mutex<Vec<DeviceId>>>,
    ops: Arc<AtomicU64>,
}

impl Churn {
    fn start(sock: PathBuf, seed: u64) -> Churn {
        let gate = Arc::new(Mutex::new(()));
        let members = Arc::new(Mutex::new(Vec::<DeviceId>::new()));
        let ops = Arc::new(AtomicU64::new(0));
        let (g, m, o) = (gate.clone(), members.clone(), ops.clone());
        std::thread::spawn(move || {
            let mut rng = Rng(seed | 1);
            let led = VarName::new("hw.led_b.level").unwrap();
            for n in 0u64..=u64::MAX {
                std::thread::sleep(rng.secs(0.2, 1.5));
                let _held = g.lock().unwrap_or_else(|e| e.into_inner());
                let list = m.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if list.is_empty() {
                    continue;
                }
                let d = rng.pick(&list).clone();
                let r = ReactorClient::new(reactor_wire::ext_socket_path(&sock, &d), "churn").with_deadline(Duration::from_secs(10));
                let ok = match rng.below(5) {
                    0 => r.deactivate_script("fast").is_ok(),
                    1 => r.activate_script("fast").is_ok(),
                    2 | 3 => {
                        let s = ManualSession::new(format!("churn-{n}")).unwrap();
                        let level = 0.1 + 0.05 * rng.below(5) as f64;
                        r.manual_set(&s, &led, chibio_api::vars::Value::Float(level)).is_ok()
                    }
                    _ => r.set_value("var/writer.y", PlainValue::Int(n as i64)).is_ok(),
                };
                if ok {
                    o.fetch_add(1, Ordering::Relaxed);
                }
            }
        });
        Churn { gate, members, ops }
    }
}

/// On the device: a `chibio-web` on the stack's sockets and two clients
/// reading its `/api/v2/stream` all the time (the manager's live view
/// under load); they count the `items` events.
struct Web {
    child: Child,
    items: Arc<AtomicU64>,
    reconnects: Arc<AtomicU64>,
}

impl Web {
    fn start(st: &Stack, port: u16) -> Web {
        let log = std::fs::File::create(st.log_dir.join("web.log")).unwrap();
        let child = Command::new(bin_dir().join("chibio-web"))
            .arg("--listen")
            .arg(format!("127.0.0.1:{port}"))
            .arg("--socket-dir")
            .arg(st.sock.path())
            .env("RUST_LOG", "info")
            .stdin(Stdio::null())
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("spawning chibio-web");
        let items = Arc::new(AtomicU64::new(0));
        let reconnects = Arc::new(AtomicU64::new(0));
        for _ in 0..2 {
            let (items, reconnects) = (items.clone(), reconnects.clone());
            std::thread::spawn(move || loop {
                if let Ok(mut c) = std::net::TcpStream::connect(("127.0.0.1", port)) {
                    let _ = c.set_read_timeout(Some(Duration::from_secs(60)));
                    if c.write_all(b"GET /api/v2/stream HTTP/1.1\r\nHost: localhost\r\nAccept: text/event-stream\r\n\r\n").is_ok() {
                        let mut r = std::io::BufReader::new(c);
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match r.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) if line.starts_with("event: items") => {
                                    items.fetch_add(1, Ordering::Relaxed);
                                }
                                Ok(_) => {}
                            }
                        }
                    }
                    reconnects.fetch_add(1, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_secs(1));
            });
        }
        Web { child, items, reconnects }
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A timed action the HAL ran, from its completion events: when it
/// started (wall ms: the event's arrival less its age and its on-time),
/// what and how long.
#[derive(Clone, Debug)]
struct Ran {
    start_ms: i64,
    action: chibio_api::hal::TimedAction,
    requested: Duration,
    ran: Duration,
    reason: chibio_api::hal::CompletionReason,
}

/// A thread per device reading the HAL's completions of timed actions
/// (`wait_events`, beside the reactor's own reader: the buffer is read by
/// seq, nobody consumes it).
struct ActionWatch {
    ran: Arc<Mutex<BTreeMap<DeviceId, Vec<Ran>>>>,
}

impl ActionWatch {
    fn start(st: &Stack, devices: &[DeviceId]) -> ActionWatch {
        use chibio_api::hal::Controller as _;
        let ran: Arc<Mutex<BTreeMap<DeviceId, Vec<Ran>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        for d in devices {
            let (hal, d, ran) = (st.hal(), d.clone(), ran.clone());
            std::thread::spawn(move || {
                let r = hal.reactor(&d);
                let (mut after, mut instance) = (0u64, None);
                loop {
                    let ev = match r.wait_events(after, Duration::from_secs(2)) {
                        Ok(ev) => ev,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(500));
                            continue;
                        }
                    };
                    let now = wall_ms();
                    if instance != Some(ev.instance_id) {
                        // A new HAL: its buffer starts over (this reply was
                        // filtered by the old one's seq: read it again).
                        let restarted = instance.is_some();
                        instance = Some(ev.instance_id);
                        if restarted {
                            after = 0;
                            continue;
                        }
                    }
                    let mut g = ran.lock().unwrap();
                    let v = g.entry(d.clone()).or_default();
                    for e in ev.events {
                        after = after.max(e.seq);
                        v.push(Ran {
                            start_ms: now - (e.age + e.ran).as_millis() as i64,
                            action: e.action,
                            requested: e.requested,
                            ran: e.ran,
                            reason: e.reason,
                        });
                    }
                }
            });
        }
        ActionWatch { ran }
    }
}

/// The request number a completion of the pulser's carries: an LED D
/// pulse's level (0.10 + 0.01 k), a pump 3 run's duration (0.5 + 0.1 k).
fn pulser_code(r: &Ran) -> Option<(&'static str, i64)> {
    use chibio_api::hal::TimedAction;
    use chibio_api::ids::{Led, Output};
    match &r.action {
        TimedAction::Pulse { output: Output::Led(Led::D), level } => Some(("pulser.req", ((level - 0.10) / 0.01).round() as i64)),
        TimedAction::Pump { .. } => Some(("pulser.preq", ((r.requested.as_secs_f64() - 0.5) / 0.1).round() as i64)),
        _ => None,
    }
}

/// A fault running on a helper thread: what, the device, its window.
type Pending = (String, Option<DeviceId>, std::thread::JoinHandle<(i64, i64)>);

/// The safety thread's last complete reading of every reactor (wall ms).
static SAFETY_READ_MS: AtomicI64 = AtomicI64::new(0);

/// What makes the safety thread stop the stack: a culture warmer than
/// [`MAX_IR`], a locked heater, a cold reactor that heats.
fn unsafe_reading(ir: Option<f64>, heater_lock: bool, duty: f64, target: f64) -> Option<String> {
    if ir.is_some_and(|ir| ir > MAX_IR) {
        return Some(format!("IR {ir:?} degC"));
    }
    if heater_lock {
        return Some("heater locked".into());
    }
    (target <= COLD_TARGET && duty > 0.0).then(|| format!("heats ({duty}) with its target {target} below the ambient"))
}

/// A hung thread: every syscall of a thread of `pid` whose `comm` starts
/// with `name` (the `pick`th of them) delayed by `delay` (`strace`
/// `delay_enter`), for `len`.
fn strace_hang(pid: u32, name: &str, delay: Duration, len: Duration, pick: u64) -> String {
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
    let (tid, comm) = tids[pick as usize % tids.len()].clone();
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
        let pick = self.rng.below(1000);
        strace_hang(pid, name, delay, len, pick)
    }

    fn fault_kinds(&self) -> u64 {
        if self.real { FAULT_KINDS + 2 } else { FAULT_KINDS }
    }

    /// Whether the test may kill the HAL now: on the device at most once
    /// in 90 s (the bus recovers in between).
    fn hal_kill_ok(&mut self) -> bool {
        if self.real && self.last_hal_kill.is_some_and(|t| t.elapsed() < Duration::from_secs(90)) {
            return false;
        }
        self.last_hal_kill = Some(Instant::now());
        true
    }

    /// The churn thread acts on these members (none: it pauses).
    fn churn_on(&self, members: &[DeviceId]) {
        if let Some(c) = &self.churn {
            *c.members.lock().unwrap() = members.to_vec();
            // (An operation in flight finished.)
            drop(c.gate.lock().unwrap());
        }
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
            self.probe_moves(&r, &d, &format!("{what}: {d}'s probe"));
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
        // On the device: the safety thread reads every reactor again, and
        // the web service's stream goes on.
        if self.real {
            let since = wall_ms();
            wait_for(&format!("{what}: the safety thread reads every reactor"), Duration::from_secs(60), || {
                (SAFETY_READ_MS.load(Ordering::Relaxed) > since).then_some(())
            });
        }
        if let Some(w) = &self.web {
            let n0 = w.items.load(Ordering::Relaxed);
            wait_for(&format!("{what}: items on the web stream"), Duration::from_secs(60), || (w.items.load(Ordering::Relaxed) > n0 + 1).then_some(()));
        }
        self.log.healed();
        // (The churn waits meanwhile.)
        let gate = self.churn.as_ref().map(|c| c.gate.clone());
        let held = gate.as_ref().map(|g| g.lock().unwrap_or_else(|e| e.into_inner()));
        let t1 = Instant::now();
        self.check_views(e, what);
        let t2 = Instant::now();
        self.check_ids_and_outputs(e, what);
        drop(held);
        eprintln!(
            "[stress] {what}: converged in {:.1} s, views {:.1} s, ids {:.1} s",
            (t1 - t0).as_secs_f64(),
            (t2 - t1).as_secs_f64(),
            t2.elapsed().as_secs_f64()
        );
        // Items of another experiment written during the run: never (an
        // idle reactor's shadow of the last experiment, resent to a
        // restarted datalogger, was written before this one began). Late
        // items of the last experiment (after its end's checks) and the
        // current experiment's items while it could not be opened are only
        // counted.
        let run = self.count_in_logs(FOREIGN);
        if run > self.foreign_run {
            self.print_warnings_since(&self.marks.clone());
            panic!("{what}: {} foreign-id warnings during the run", run - self.foreign_run);
        }
        self.foreign_run = run;
        let n = self.foreign_warnings();
        if n > self.foreign {
            eprintln!("[stress] {what}: {} warnings about late items of the last experiment", n - self.foreign);
            self.print_warnings_since(&self.marks.clone());
            *self.log.counts.entry("late items of the last experiment".into()).or_default() += (n - self.foreign) as u32;
        }
        self.foreign = n;
        let unopened = self.count_in_logs(UNOPENED);
        if unopened > self.unopened {
            *self.log.counts.entry("items while the experiment was not open".into()).or_default() += (unopened - self.unopened) as u32;
        }
        self.unopened = unopened;
        let pid = self.st.datalogger_pid();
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
        self.count_in_logs(FOREIGN) + self.count_in_logs(LATE)
    }

    /// How often `pattern` occurs in the stack's logs.
    fn count_in_logs(&self, pattern: &str) -> usize {
        std::fs::read_dir(&self.st.log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default().matches(pattern).count())
            .sum()
    }

    /// Every key of a member carries the experiment's id (in the
    /// manager's live view), but a `var/hw.*` key may carry none: a
    /// resume re-tags nothing, so what a restarted process wrote before
    /// it (`hw.id`, `hw.slot`, a sensor not measured since) keeps no id
    /// (design.md 6.10). Its stirrer's level in the live view is the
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
                    .filter(|x| x.experiment != Some(e.id) && !(x.experiment.is_none() && x.key.starts_with("var/hw.")))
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
        // On the device the HAL is killed at most once in 90 s, and stopped
        // mostly for less than the hardware watchdog's ~2 s (longer: the
        // reactors lose power), now and then for 15-45 s (12); 13: its
        // executor of the target slow (strace).
        let kind = if self.real && kind == 11 && (self.rng.below(2) != 0 || !self.hal_kill_ok()) { 10 } else { kind };
        let len = match kind {
            10 if self.real => self.hal_stop_len(),
            12 => self.rng.secs(15.0, 45.0),
            13 => self.rng.secs(2.0, 15.0),
            _ => self.rng.secs(1.0, 12.0),
        };
        let slot = if kind == 13 {
            target.and_then(|d| self.st.hal().devices().ok()?.into_iter().find(|x| &x.device_id == d).map(|x| x.slot.to_string()))
        } else {
            None
        };
        let delay = self.rng.secs(0.05, 0.8);
        let pick = self.rng.below(1000);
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
            10 | 12 => format!("hal stop {:.1}s", len.as_secs_f64()),
            11 => "hal kill".into(),
            _ => format!("reactor hal-exec slow {delay:?} {:.1}s", len.as_secs_f64()),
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
                13 => {
                    if let (Some(p), Some(slot)) = (hp, slot) {
                        strace_hang(p, &format!("hal-exec-{slot}"), delay, len, pick);
                    }
                }
                8..=10 | 12 => {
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
                4 | 14.. => {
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
        let kind = self.rng.below(self.fault_kinds() + 3);
        let fault = (kind < self.fault_kinds() && kind != 4).then(|| {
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
        self.churn_on(&e.members);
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
        let kind = self.rng.below(self.fault_kinds() + 3);
        let fault = (kind < self.fault_kinds()).then(|| {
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
        self.churn_on(&e.members);
    }

    /// One fault mid-run ([`step_fault`](Self::step_fault)), then healed and
    /// checked; a reactor process that restarted in it must have been hit
    /// by the fault (a kill, a stop, a hung thread or handler): none
    /// restarts for a HAL's stop or kill alone (no script wedges while it
    /// waits for the start of a timed action: its deadline bounds that).
    fn step(&mut self, e: &mut Exp, k: u32) {
        let pids: BTreeMap<DeviceId, Option<u32>> = e.members.iter().map(|d| (d.clone(), reactor_pid(&self.st, d))).collect();
        let w0 = self.log.windows.len();
        let marks = self.log_marks();
        let wedged0 = self.log_count(": restarting the process");
        let late_starts = |s: &Stress| {
            s.log_count("not started within its deadline")
                + s.log_count(": timeout: pulse: no reply by the deadline")
                + s.log_count(": timeout: run_pump: no reply by the deadline")
                + s.log_count("deadline passed before the operation started")
                + s.log_count("pulse: refused (Expired)")
                + s.log_count("run_pump: refused (Expired)")
        };
        let from = wall_ms();
        let wedged_dev0: BTreeMap<DeviceId, usize> =
            e.members.iter().map(|d| (d.clone(), self.log_count_with(": restarting the process", &d.to_string()))).collect();
        let deadline0 = late_starts(self);
        self.step_fault(e, k);
        let wedged = self.log_count(": restarting the process") - wedged0;
        let late = late_starts(self) - deadline0;
        if wedged > 0 {
            *self.log.restarts.entry("script wedged (log lines)".into()).or_default() += wedged as u32;
        }
        if late > 0 {
            *self.log.restarts.entry("action starts failed at their deadline (log lines)".into()).or_default() += late as u32;
        }
        // A script waiting for a timed action's start in a long HAL pause:
        // no client-side timeout (only the HAL checks the deadline), so the
        // wait may pass the 30 s stall limit and the reactor is restarted as
        // wedged. Recorded (not a fault the harness made on the reactor):
        // a restart window, so the checks expect what a restart does.
        let hal_paused = self.log.windows[w0.min(self.log.windows.len())..].iter().any(|w| w.what.starts_with("hal") || w.what.contains("HAL"));
        for (d, n0) in wedged_dev0 {
            let n = self.log_count_with(": restarting the process", &d.to_string()) - n0;
            if n == 0 || reactor_pid(&self.st, &d) == pids[&d] {
                continue;
            }
            let hit = self.log.windows[w0.min(self.log.windows.len())..].iter().any(|w| w.restart && w.device.as_ref().is_none_or(|x| *x == d));
            if !hit && hal_paused {
                eprintln!(
                    "[stress] step {k}: {d}'s reactor restarted as wedged ({n} lines) in a HAL pause: {}",
                    self.log.windows[w0..].iter().map(|w| w.what.as_str()).collect::<Vec<_>>().join(", ")
                );
                self.log.window("reactor wedged in a HAL pause", Some(&d), from - 2000, wall_ms(), true);
                self.log.wedged_in_hal_pause += 1;
            }
        }
        for (d, p) in pids {
            if reactor_pid(&self.st, &d) == p {
                continue;
            }
            let hit: Vec<&Window> = self.log.windows[w0.min(self.log.windows.len())..]
                .iter()
                .filter(|w| w.restart && w.device.as_ref().is_none_or(|x| *x == d))
                .collect();
            let kind = hit.first().map_or("none".to_string(), |w| w.what.split(' ').take(2).collect::<Vec<_>>().join(" "));
            *self.log.restarts.entry(format!("restart in {kind}")).or_default() += 1;
            if hit.is_empty() {
                self.print_warnings_since(&marks);
                panic!("step {k}: {d}'s reactor process restarted without a fault on it ({wedged} wedge lines); windows: {}", self.log.list());
            }
        }
    }

    /// `d`'s probe counts on (by 2), from a first good read: a read of the
    /// reactor's live view may fail (the reactor busy, the call timed out),
    /// and that is noted, not waited on for ever.
    fn probe_moves(&mut self, r: &Rx, d: &DeviceId, what: &str) {
        let n0 = probe_n(r);
        let n0 = if n0 >= 0 {
            n0
        } else {
            eprintln!("[stress] {what}: {d}'s live view not read ({:?}): read again", live(r).map(|_| ()));
            self.log.count("probe read failed");
            wait_for(&format!("{what} (a first read)"), Duration::from_secs(30), || Some(probe_n(r)).filter(|n| *n >= 0))
        };
        wait_for(what, Duration::from_secs(30), || (probe_n(r) >= n0 + 2).then_some(()));
    }

    /// Lines of the stack's logs with both `pat` and `also`.
    fn log_count_with(&self, pat: &str, also: &str) -> usize {
        std::fs::read_dir(&self.st.log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default().lines().filter(|l| l.contains(pat) && l.contains(also)).count())
            .sum()
    }

    /// Occurrences of `pat` in the stack's logs.
    fn log_count(&self, pat: &str) -> usize {
        std::fs::read_dir(&self.st.log_dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| std::fs::read_to_string(e.path()).unwrap_or_default().matches(pat).count())
            .sum()
    }

    /// One fault mid-run, then healed and checked.
    fn step_fault(&mut self, e: &mut Exp, k: u32) {
        let d = self.rng.pick(&e.members).clone();
        for m in e.members.clone() {
            self.set_x(e, &m);
        }
        // On the device a hung thread (17) is drawn more often (5 in 37),
        // a HAL kill too (at most one in 90 s),
        // and there are the long HAL stops, the bursts, the adapters thread
        // hung while its HAL calls are out and the measure lane hung in
        // manual measurements.
        let action = self.rng.below(if self.real { 43 } else { 22 });
        // `STRESS_ACTIONS`: only these (a focused run).
        let action = match std::env::var("STRESS_ACTIONS") {
            Ok(list) => {
                let list: Vec<u64> = list.split(',').filter_map(|a| a.trim().parse().ok()).collect();
                *self.rng.pick(&list)
            }
            Err(_) => action,
        };
        // The datalogger's open blocked after its restart (37, 38), the HAL
        // stopped for 3-20 s (39, 40), a script's wait for its timed
        // action's start truly hung (41, 42: the adapters thread hung).
        if action >= 37 {
            let what = match action {
                37 | 38 => self.datalogger_open_blocked(e),
                39 | 40 => {
                    let len = self.rng.secs(3.0, 20.0);
                    self.signal(Proc::Hal, Sig::Stop(len))
                }
                _ => self.adapters_wedged(&d),
            };
            return self.converge(e, &format!("step {k}: {what}"));
        }
        if self.real && action >= 26 {
            let what = match action {
                26 | 27 | 34 => return self.long_hal_stop(e, k),
                28 | 29 => self.burst_step(e),
                30 | 35 | 36 => self.adapters_in_hal_stop(&d),
                31 => self.measure_lane_hang(&d),
                _ if self.hal_kill_ok() => {
                    if let Some(p) = self.st.hal_pid() {
                        sigkill(p);
                        self.log.window("hal kill", None, wall_ms() - 1000, 0, false);
                    }
                    "hal kill".into()
                }
                _ => {
                    let len = self.hal_stop_len();
                    self.signal(Proc::Hal, Sig::Stop(len))
                }
            };
            return self.converge(e, &format!("step {k}: {what}"));
        }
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
                            1 if s.hal_kill_ok() => {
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
            8 if self.real && (self.rng.below(2) != 0 || !self.hal_kill_ok()) => {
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
            13 if self.real && !self.hal_kill_ok() => {
                let len = self.hal_stop_len();
                self.signal(Proc::Hal, Sig::Stop(len))
            }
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
                let kind = self.rng.below(self.fault_kinds());
                let (what, h) = self.fault_soon(Duration::ZERO, kind, Some(&d), Some(&e.db.clone()));
                let (from, to) = h.join().unwrap();
                self.note_fault(&format!("{what} in a resume"), Some(&d), from, to);
                format!("{what} in {d}'s resume")
            }
        };
        self.converge(e, &format!("step {k}: {what}"));
    }

    /// Two or three faults on different processes (the datalogger, the
    /// manager, the HAL, each member), each at 0-`spread` s from now.
    fn burst(&mut self, e: &Exp, spread: f64) -> Vec<Pending> {
        let mut groups: Vec<(&[u64], Option<DeviceId>)> = vec![(&[0, 1, 4, 5], None), (&[3, 6, 9], None), (&[10, 11, 12, 13], None)];
        for m in &e.members {
            groups.push((&[2, 7, 8], Some(m.clone())));
        }
        let n = 2 + self.rng.below(2) as usize;
        let mut out = Vec::new();
        for _ in 0..n {
            let (kinds, dev) = groups.swap_remove(self.rng.below(groups.len() as u64) as usize);
            let kind = *self.rng.pick(kinds);
            let dev = dev.or_else(|| (kind == 13).then(|| self.rng.pick(&e.members).clone()));
            let at = self.rng.secs(0.0, spread);
            let (what, h) = self.fault_soon(at, kind, dev.as_ref(), Some(&e.db.clone()));
            out.push((what, dev, h));
        }
        out
    }

    fn burst_step(&mut self, e: &Exp) -> String {
        let mut whats = Vec::new();
        for (what, dev, h) in self.burst(e, 4.0) {
            let (from, to) = h.join().unwrap();
            self.note_fault(&format!("{what} in a burst"), dev.as_ref(), from, to);
            whats.push(what);
        }
        format!("burst: {}", whats.join(" + "))
    }

    /// The HAL stopped for 15-65 s: the hardware watchdog cuts the
    /// reactors' power after about 2 s, and past the supervisor's liveness
    /// limit (5 polls: SIGTERM, which ends it at the `SIGCONT`, SIGKILL 30 s
    /// later) the HAL is replaced. Meanwhile the
    /// reactors answer at once (the adapters thread never waits for the
    /// HAL), and each run pauses after three failed polls; after it they
    /// resume. Half the time a fault during the resume.
    fn long_hal_stop(&mut self, e: &mut Exp, k: u32) {
        // (The supervisor sends SIGTERM after some 52 s: 5 polls.)
        let len = if self.rng.below(3) == 0 { self.rng.secs(50.0, 65.0) } else { self.rng.secs(15.0, 50.0) };
        let Some(hp) = self.st.hal_pid() else { return self.converge(e, &format!("step {k}: no HAL")) };
        let from = wall_ms();
        sigstop(hp);
        let t0 = Instant::now();
        let mut paused: BTreeMap<DeviceId, f64> = BTreeMap::new();
        while t0.elapsed() < len {
            for m in &e.members {
                let r = self.rx(m);
                let t = Instant::now();
                if r.set_value("var/writer.y", PlainValue::Int(t0.elapsed().as_millis() as i64)).is_ok() && r.lifecycle_state().is_ok() {
                    self.log.hal_rpc_ms.push(t.elapsed().as_millis() as u64);
                }
                if !paused.contains_key(m) && manager_view_of(&self.st, m).is_some_and(|v| v.contains_key("status/paused")) {
                    paused.insert(m.clone(), t0.elapsed().as_secs_f64());
                }
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        sigcont(hp);
        let stopped = t0.elapsed();
        // Killed by the supervisor, or ending by its pending SIGTERM.
        std::thread::sleep(Duration::from_secs(2));
        let replaced = gone(hp);
        self.log.window(&format!("hal stop {:.1}s", stopped.as_secs_f64()), None, from - 2000, 0, false);
        if replaced {
            self.log.count("hal replaced by the supervisor");
        }
        eprintln!("[stress] step {k}: HAL stopped {stopped:?} (replaced: {replaced}); paused after {paused:?}");
        self.log.pause_s.extend(paused.values());
        if stopped >= Duration::from_secs(30) {
            let missing: Vec<&DeviceId> = e.members.iter().filter(|m| !paused.contains_key(*m)).collect();
            assert!(missing.is_empty(), "step {k}: the HAL stopped {stopped:?}, but {missing:?} never paused");
        }
        let mut what = format!("hal long stop {:.1}s{}", stopped.as_secs_f64(), if replaced { " (replaced)" } else { "" });
        if self.rng.below(2) == 0 {
            std::thread::sleep(self.rng.secs(0.0, 3.0));
            let kind = *self.rng.pick(&[0, 1, 2, 3, 5, 7, 8]);
            let d = self.rng.pick(&e.members).clone();
            let (w, h) = self.fault_soon(Duration::ZERO, kind, Some(&d), Some(&e.db.clone()));
            let (from, to) = h.join().unwrap();
            self.note_fault(&format!("{w} in a resume after a HAL hang"), Some(&d), from, to);
            what = format!("{what}, then {w} in the resume");
        }
        self.converge(e, &format!("step {k}: {what}"));
        for m in &e.members {
            wait_for(&format!("step {k}: {m} not paused"), Duration::from_secs(30), || {
                (!manager_view_of(&self.st, m)?.contains_key("status/paused")).then_some(())
            });
        }
    }

    /// The HAL stopped for 1-12 s (its calls out), and meanwhile the
    /// adapters thread of `d` hung (it handles the late replies slowly);
    /// one time in three for 30-60 s, up to 2 s per syscall (its leases
    /// and the heater's TTL run out).
    fn adapters_in_hal_stop(&mut self, d: &DeviceId) -> String {
        let hlen = self.rng.secs(1.0, 12.0);
        let (alen, delay) = if self.rng.below(3) == 0 {
            (self.rng.secs(30.0, 60.0), self.rng.secs(0.5, 2.0))
        } else {
            (self.rng.secs(3.0, 15.0), self.rng.secs(0.05, 0.5))
        };
        let hp = self.st.hal_pid();
        let from = wall_ms();
        let h = std::thread::spawn(move || {
            if let Some(p) = hp {
                sigstop(p);
                std::thread::sleep(hlen);
                sigcont(p);
            }
        });
        std::thread::sleep(Duration::from_millis(500));
        let what = match reactor_pid(&self.st, d) {
            Some(p) => self.hang_thread(p, "adapters", delay, alen),
            None => "no reactor".into(),
        };
        h.join().unwrap();
        self.log.window(&format!("hal stop {:.1}s", hlen.as_secs_f64()), None, from - 2000, wall_ms() + 2000, false);
        self.log.window(&format!("reactor thread {what} in a HAL stop"), Some(d), from - 2000, 0, true);
        format!("{what} in a HAL stop of {:.1}s", hlen.as_secs_f64())
    }

    /// The datalogger restarted while its open of the current experiment
    /// fails: the database locked by another writer (its `BEGIN IMMEDIATE`
    /// waits 5 s, then the open fails) from before a `SIGKILL` (two in
    /// three; 8-25 s) or `SIGTERM` (35-50 s) of the datalogger; or, one time in
    /// four, killed and its successor stopped (`SIGSTOP`) at once for
    /// 3-12 s. While it cannot open, `datalogger/alert/open` must be up
    /// (seen once the new datalogger had 8 s), and it must clear with the
    /// experiment open again after the lock (its retry, every 5 s).
    fn datalogger_open_blocked(&mut self, e: &Exp) -> String {
        let Some(p) = self.st.datalogger_pid() else { return "no datalogger".into() };
        let alert = format!("{}alert/open", keys::DATALOGGER);
        let open_key = format!("{}experiment", keys::DATALOGGER);
        let from = wall_ms();
        if self.rng.below(4) == 0 {
            let len = self.rng.secs(3.0, 12.0);
            sigkill(p);
            let q = wait_for("a new datalogger", Duration::from_secs(60), || self.st.datalogger_pid().filter(|&q| q != p));
            sigstop(q);
            std::thread::sleep(len);
            sigcont(q);
            self.log.window("datalogger kill before a stop", None, from - 2000, 0, true);
            self.log.window(&format!("datalogger stop at its start {:.1}s", len.as_secs_f64()), None, from - 2000, wall_ms() + 2000, true);
            return format!("datalogger kill, its successor stopped {:.1}s", len.as_secs_f64());
        }
        // (A terminated one runs its stop sequence first: it waits up to
        // 30 s for the reactors' connections to end.)
        let term = self.rng.below(3) == 0;
        let len = if term { self.rng.secs(35.0, 50.0) } else { self.rng.secs(8.0, 25.0) };
        let c = rusqlite::Connection::open(&e.db).unwrap();
        c.busy_timeout(Duration::from_secs(10)).unwrap();
        wait_for("the database's write lock", Duration::from_secs(60), || c.execute_batch("BEGIN IMMEDIATE").ok());
        let t0 = Instant::now();
        if term { sigterm_pid(p) } else { sigkill(p) }
        let (mut new_at, mut seen) = (None, None);
        while t0.elapsed() < len {
            if new_at.is_none() && self.st.datalogger_pid().is_some_and(|q| q != p) {
                new_at = Some(Instant::now());
            }
            if seen.is_none() && new_at.is_some() {
                seen = dl_view(&self.st).and_then(|v| v.get(&None)?.get(&alert).cloned());
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        c.execute_batch("ROLLBACK").unwrap();
        drop(c);
        let released = Instant::now();
        let had = new_at.map(|t| released - t);
        let what = format!(
            "datalogger {} with its database locked {:.1}s (successor up for {:.1?} s of it; alert {:?})",
            if term { "term" } else { "kill" },
            len.as_secs_f64(),
            had.map(|h| h.as_secs_f64()),
            seen
        );
        self.log.window(&format!("datalogger open blocked {:.1}s", len.as_secs_f64()), None, from - 2000, 0, true);
        if seen.is_some() {
            self.log.open_alert_seen += 1;
        } else {
            self.log.open_alert_missed += 1;
            assert!(had.is_none_or(|h| h < Duration::from_secs(8)), "{what}: datalogger/alert/open never seen");
        }
        // Open again after the lock, in the new process: the alert gone.
        wait_for("a new datalogger", Duration::from_secs(90), || self.st.datalogger_pid().filter(|&q| q != p));
        wait_for(&format!("{what}: open again, the alert cleared"), Duration::from_secs(60), || {
            let v = dl_view(&self.st)?;
            let sys = v.get(&None)?;
            (sys.get(&alert).is_none() && sys.get(&open_key) == Some(&PlainValue::String(e.folder.clone()))).then_some(())
        });
        eprintln!("[stress] {what}: open {:.1} s after the lock", released.elapsed().as_secs_f64());
        what
    }

    /// The adapters thread of `d` hung for 40-60 s (10 s per syscall), the
    /// HAL healthy: the pulser's wait for its next action's start truly
    /// hangs (the start's deadline is the adapters thread's to answer), so
    /// the stall rule must find it wedged and restart the process.
    fn adapters_wedged(&mut self, d: &DeviceId) -> String {
        let Some(p) = reactor_pid(&self.st, d) else { return "no reactor".into() };
        let len = self.rng.secs(40.0, 60.0);
        let wedged0 = self.log_count(": restarting the process");
        let from = wall_ms();
        let t0 = Instant::now();
        let what = self.hang_thread(p, "adapters", Duration::from_secs(10), len);
        self.log.window(&format!("reactor thread {what} (wedged)"), Some(d), from - 2000, 0, true);
        let new = wait_for(&format!("{d}: restarted after its adapters thread hung {len:?}"), Duration::from_secs(90), || {
            reactor_pid(&self.st, d).filter(|&q| q != p)
        });
        let wedged = self.log_count(": restarting the process") - wedged0;
        assert!(wedged > 0, "{d}: restarted after its adapters thread hung {len:?}, but not for a wedged script");
        self.log.count("adapters wedged: restarted");
        format!("{what}: restarted after {:.1} s (pid {new}; {wedged} wedge lines)", t0.elapsed().as_secs_f64())
    }

    /// Manual measurements (temperatures, OD) on `d` one after the other,
    /// while its measure lane is hung for 5-20 s.
    fn measure_lane_hang(&mut self, d: &DeviceId) -> String {
        let len = self.rng.secs(5.0, 20.0);
        let delay = self.rng.secs(0.1, 1.0);
        let stop = Arc::new(AtomicBool::new(false));
        let (sock, dd, st) = (self.st.sock.path().to_path_buf(), d.clone(), stop.clone());
        let from = wall_ms();
        let h = std::thread::spawn(move || {
            let r = ReactorClient::new(reactor_wire::ext_socket_path(&sock, &dd), "measure").with_deadline(Duration::from_secs(60));
            let (mut ok, mut failed) = (0, 0);
            for i in 0u64..=u64::MAX {
                if st.load(Ordering::Relaxed) {
                    break;
                }
                let req = if i % 2 == 0 { MeasureRequest::Temperatures } else { MeasureRequest::Od { n: 4 } };
                match r.measure(req) {
                    Ok(_) => ok += 1,
                    Err(_) => failed += 1,
                }
            }
            (ok, failed)
        });
        std::thread::sleep(Duration::from_millis(300));
        let what = match reactor_pid(&self.st, d) {
            Some(p) => self.hang_thread(p, "cq-lane-measure", delay, len),
            None => "no reactor".into(),
        };
        std::thread::sleep(Duration::from_secs(1));
        stop.store(true, Ordering::Relaxed);
        let (ok, failed) = h.join().unwrap();
        let what = format!("{what} (manual measurements: {ok} ok, {failed} failed)");
        self.log.window(&format!("reactor thread {what}"), Some(d), from - 2000, 0, true);
        what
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
        self.churn_on(&[]);
        let d = self.rng.pick(&e.members).clone();
        let kind = self.rng.below(self.fault_kinds() + 3);
        // On the device a burst now and then.
        let faults = if self.real && self.rng.below(4) == 0 {
            self.burst(e, 6.0)
        } else if kind < self.fault_kinds() {
            // Early: during the stops and the end's wait for their reports.
            let at = if self.rng.below(2) == 0 { self.rng.secs(0.0, 1.5) } else { self.rng.secs(0.0, 6.0) };
            let (what, h) = self.fault_soon(at, kind, Some(&d), Some(&e.db.clone()));
            vec![(what, Some(d.clone()), h)]
        } else {
            Vec::new()
        };
        let foreign = self.foreign_warnings();
        let marks = self.log_marks();
        let mut r = self.st.control_long().end_experiment();
        let fault_what = faults.iter().map(|f| f.0.clone()).collect::<Vec<_>>().join(" + ");
        for (what, dev, h) in faults {
            let (from, to) = h.join().unwrap();
            eprintln!("[stress] end with {what}: {:?}", r.as_ref().map(|_| ()));
            self.note_fault(&format!("{what} at the end"), dev.as_ref().or(Some(&d)), from, to);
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
        self.check_released(e, &marks);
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
                fault_what.split(" + ").any(|w| ["datalogger", "reactor", "hal"].iter().any(|p| w.starts_with(p))) || self.log.datalogger_faulted;
            assert!(logged || by_fault, "end of {}: foreign-id warnings without a reason (fault: {fault_what:?})", e.folder);
        }
        self.log.foreign_at_ends += n - foreign;
        self.log.datalogger_faulted = false;
        self.foreign = n;
        self.foreign_run = self.count_in_logs(FOREIGN);
        self.dl_pid = self.st.datalogger_pid();
        self.marks = self.log_marks();
    }

    /// The pulser's timed actions the HAL ran in this experiment started at
    /// most [`ACTION_START_LIMIT_MS`] after their request (a start past its
    /// deadline is never made, design.md 6.5). The requests are the values
    /// of `pulser.req` / `pulser.preq` (number and time, in real time by
    /// their row's time base); a completion is matched to the newest
    /// request with its number (mod 10) before its start; it is judged
    /// only if the requests from that one to the first after the start
    /// count up by one (none lost) and no restart of the reactor's process
    /// came between.
    fn check_starts(&mut self, e: &Exp, d: &DeviceId, recs: &[Record]) {
        let samples = |name: &str| -> Vec<(i64, i64)> {
            let mut v: Vec<(i64, i64)> = recs
                .iter()
                .filter_map(|r| match &r.body {
                    RecordBody::Sample { values } => match values.get(name) {
                        Some(Value::Float(x)) if *x >= 100000.0 => {
                            let n = (x / 100000.0).floor();
                            let t = x - n * 100000.0;
                            let real = r.t_real?.0 as f64 - (r.t_exp - t) * 1000.0;
                            Some((n as i64, real.round() as i64))
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            v.sort_by_key(|&(n, t)| (t, n));
            v.dedup();
            v
        };
        let (pn, pp) = (samples("pulser.req"), samples("pulser.preq"));
        let Some(&(_, first)) = pn.first() else { return };
        let ran: Vec<Ran> = self.actions.ran.lock().unwrap().get(d).cloned().unwrap_or_default();
        for r in ran.iter().filter(|r| r.start_ms >= first && r.start_ms <= wall_ms()) {
            let Some((name, k)) = pulser_code(r) else { continue };
            let s = if name == "pulser.req" { &pn } else { &pp };
            let Some(c) = s.iter().rposition(|(n, t)| n.rem_euclid(10) == k && *t <= r.start_ms + 500) else {
                self.log.starts_unjudged += 1;
                continue;
            };
            let late = r.start_ms - s[c].1;
            if late <= ACTION_START_LIMIT_MS {
                self.log.starts_checked += 1;
                self.log.start_late_max_ms = self.log.start_late_max_ms.max(late);
                self.log.starts_late_1s += u64::from(late > 1000);
                self.log.starts_late_5s += u64::from(late > 5000);
                continue;
            }
            let after = s.iter().position(|(_, t)| *t > r.start_ms + 500);
            let unbroken = after.is_some_and(|j| (c..j).all(|i| s[i + 1].0 == s[i].0 + 1));
            // A restart in between: the new process resumes the count from
            // its checkpoint, so a request of the old one whose record was
            // lost has the number of a later one.
            let t_c = s[c].1;
            let restarted = self.log.windows.iter().any(|w| {
                w.restart && w.device.as_ref().is_none_or(|x| x == d) && w.from <= r.start_ms + 1000 && t_c <= w.to.max(w.from) + 15_000
            });
            if !unbroken || restarted {
                self.log.starts_unjudged += 1;
                continue;
            }
            panic!(
                "{d}: {name} {} ({:?} for {:?}, ran {:?}, {:?}) started at {} ms, {late} ms after its request at {} ms (exp {}): past its deadline; windows: {}",
                s[c].0, r.action, r.requested, r.ran, r.reason, r.start_ms, s[c].1, e.folder, self.log.list()
            );
        }
    }

    /// The ended experiment's stored state: the outputs the scripts owned
    /// were released, at their default (0) with owner none (the end waits
    /// for the stop report's exact entries, design.md 7.10). A member whose
    /// report the manager says it did not see, whose stop failed or that it
    /// did not stop (down or restarted idle during the end: what it sends
    /// then is not stored, design.md 7.10) is only counted.
    fn check_released(&mut self, e: &Exp, marks: &BTreeMap<PathBuf, usize>) {
        use chibio_api::vars::Owner;
        let mut excused = BTreeSet::new();
        let mut stopped = BTreeSet::new();
        for (p, _) in self.log_marks() {
            let text = std::fs::read(&p).unwrap_or_default();
            let from = marks.get(&p).copied().unwrap_or(0).min(text.len());
            for l in String::from_utf8_lossy(&text[from..]).lines() {
                let ex = l.contains("they may not be stored") || l.contains("stop at the end failed") || l.contains("not stopped at the end");
                let st = l.contains("chibio_manager::lifecycle") && l.contains(": reactor stopped");
                for d in &e.members {
                    if l.contains(&d.to_string()) {
                        if ex {
                            excused.insert(d.clone());
                        }
                        if st {
                            stopped.insert(d.clone());
                        }
                    }
                }
            }
        }
        let reader = chibio_store_read::DbReader::open(&e.db).unwrap();
        for d in &e.members {
            let st = reader.state(d).unwrap();
            let mut bad = Vec::new();
            for k in ["var/hw.heater.duty", "var/hw.stir.level", "var/hw.led_d.level", "var/hw.pump3.dir"] {
                let Some(x) = st.iter().find(|x| x.key == k) else {
                    bad.push(format!("{k} not stored"));
                    continue;
                };
                let zero = x.value.as_ref().and_then(|v| v.to_json().as_f64()) == Some(0.0);
                let owner = x.meta.as_ref().and_then(|m| m.owner.clone());
                if !zero || owner != Some(Owner::None) {
                    bad.push(format!("{k}: {:?}, owner {owner:?}", x.value));
                }
            }
            if bad.is_empty() {
                self.log.count("end: outputs released");
            } else if excused.contains(d) || !stopped.contains(d) {
                eprintln!("[stress] end of {}: {d}: outputs not released in the stored state (not stopped, or its stop report not seen): {bad:?}", e.folder);
                self.log.count("end: outputs not released, not stopped or report not seen");
            } else {
                self.print_warnings_since(marks);
                panic!("end of {}: {d}: the stored state after the end: {bad:?}", e.folder);
            }
        }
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
            self.check_starts(e, d, &recs);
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
            let mut all = true;
            for (d, target) in &targets {
                let r = hal.reactor(d);
                let ir = match r.read_temperatures() {
                    Ok(t) => t.ir,
                    Err(_) => {
                        all = false;
                        None
                    }
                };
                match r.info() {
                    Ok(i) => {
                        let duty = i.outputs.iter().find(|o| o.output == chibio_api::ids::Output::Heat).map_or(0.0, |o| o.level);
                        if let Some(why) = unsafe_reading(ir, i.heater_lock.is_some(), duty, *target) {
                            stop(format!("{d}: {why} (lock {:?})", i.heater_lock));
                        }
                    }
                    Err(_) => all = false,
                }
                if let Some(why) = unsafe_reading(ir, false, 0.0, *target) {
                    stop(format!("{d}: {why}"));
                }
            }
            if all {
                SAFETY_READ_MS.store(wall_ms(), Ordering::Relaxed);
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
    std::fs::write(st.library.join("test/fast.rhai"), FAST).unwrap();
    std::fs::write(st.library.join("test/pulser.rhai"), PULSER).unwrap();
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
        // (Its trigger.)
        assert!(unsafe_reading(Some(MAX_IR + 0.1), false, 0.0, 30.0).is_some() && unsafe_reading(Some(25.0), true, 0.0, 30.0).is_some());
        assert!(unsafe_reading(None, false, 0.1, COLD_TARGET).is_some() && unsafe_reading(Some(30.0), false, 0.3, 30.0).is_none());
        safety_thread(&st, targets.clone());
    }
    let churn = real.then(|| Churn::start(st.sock.path().to_path_buf(), seed.rotate_left(17)));
    let actions = ActionWatch::start(&st, &devices);
    let web = std::env::var("CHIBIO_STACK_WEB").ok().and_then(|p| p.parse().ok()).map(|port| Web::start(&st, port));
    let mut s = Stress {
        st,
        rng: Rng(seed),
        log: Log::default(),
        devices,
        foreign: 0,
        foreign_run: 0,
        unopened: 0,
        dl_pid: None,
        marks: BTreeMap::new(),
        real,
        targets,
        churn,
        web,
        last_hal_kill: None,
        actions,
    };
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
            "[stress] experiment {i} ok in {:.0} s; counts {:?}; gaps {:?}; dropped in stalls {}; starts checked {} (max {} ms, {} > 1 s), not judged {}; restarts {:?}",
            tx.elapsed().as_secs_f64(),
            s.log.counts,
            s.log.gaps,
            s.log.dropped_in_stalls,
            s.log.starts_checked,
            s.log.start_late_max_ms,
            s.log.starts_late_1s,
            s.log.starts_unjudged,
            s.log.restarts
        );
    }
    let log = &s.log;
    let mut rpc = log.rpc_ms.clone();
    rpc.sort();
    let pct = |p: f64| rpc.get(((rpc.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    let mut hal_rpc = log.hal_rpc_ms.clone();
    hal_rpc.sort();
    let hpct = |p: f64| hal_rpc.get(((hal_rpc.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
    eprintln!(
        "[stress] done: {} experiments in {:.0} s (seed {seed}); faults {:?}; probe steps missing {:?}; \
         dropped_updates in stalls {}; reactor RPCs in stalls: {} calls, median {} ms, p99 {} ms, max {} ms; \
         HAL lease time left in stalls: min {:?} ms of max {} ms; stalls (s, probe steps, s until live): {:?}; RSS max kB {:?}; \
         foreign-id warnings at the ends {}; reactor RPCs in long HAL stops: {} calls, p99 {} ms, max {} ms; \
         runs paused after (s): {:?}; churn operations {}; web stream items {}, reconnects {}; \
         timed-action starts checked {} (latest {} ms after the request; {} > 1 s, {} > 5 s), not judged {}; reactor restarts {:?}; \
         the open's alert seen {} times, missed {} (successor up < 8 s); \
         reactors restarted as wedged in a HAL pause {}",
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
        log.foreign_at_ends,
        hal_rpc.len(),
        hpct(0.99),
        hal_rpc.last().copied().unwrap_or(0),
        log.pause_s,
        s.churn.as_ref().map_or(0, |c| c.ops.load(Ordering::Relaxed)),
        s.web.as_ref().map_or(0, |w| w.items.load(Ordering::Relaxed)),
        s.web.as_ref().map_or(0, |w| w.reconnects.load(Ordering::Relaxed)),
        log.starts_checked,
        log.start_late_max_ms,
        log.starts_late_1s,
        log.starts_late_5s,
        log.starts_unjudged,
        log.restarts,
        log.open_alert_seen,
        log.open_alert_missed,
        log.wedged_in_hal_pause,
    );
    assert!(log.starts_checked > 0, "no timed action of the pulser checked");
    let stall_gaps: i64 = log.gaps.iter().filter(|(k, _)| k.ends_with("stall")).map(|(_, v)| v).sum();
    assert!(stall_gaps as u64 <= log.dropped_in_stalls, "{stall_gaps} probe steps lost in stalls, {} counted", log.dropped_in_stalls);
    assert!(pct(0.99) < 1000, "reactor RPCs blocked in a datalogger stall");
    assert!(hpct(0.99) < 1000, "reactor RPCs blocked in a long HAL stop");
    for (n, kb) in &log.rss_max {
        assert!(*kb < 150_000, "{n}: {kb} kB");
    }
    s.st.stop();
}
