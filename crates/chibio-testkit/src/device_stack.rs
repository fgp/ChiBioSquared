//! [`StackDeviceRig`]: the device campaign's [`DeviceRig`] over FT-7's
//! [`StackRig`] (docs/FAULT-TEST-PLAN.md §6.1; FT-8/FT-9).
//!
//! Every scenario gets a fresh stack: its set-up hook (`start-stack-sim`,
//! `start-stack-stir-led`) starts `chibio-supervisor` (→ `chibio-hal`, one
//! `chibio-reactor` per reactor), and [`DeviceRig::finish`] switches
//! everything off, checks it, and stops the stack with SIGTERM (the
//! supervisor stops the reactors, then the HAL: all-off, watchdog stop). So
//! every scenario also proves that the stack starts again after the
//! previous one.
//!
//! While the campaign waits ([`DeviceRig::wait`]) the rig observes the stack
//! about once a second and runs the same continuous invariants as the T1/T2
//! runner ([`crate::invariants::standard_set`] incl. V11/V12); violations
//! are reported by `finish`. On the real backend there is no ground truth
//! (V1, V3–V5 have nothing to check), so the named checks look at the HAL
//! (`info`, `health`), the reactor processes (run state) and the watchdog
//! pin (`gpio45`, read only).
//!
//! Heater: H1 runs the std thermostat with its target limited to 37 degC (and
//! the hold script; no cycle, whose OD calibration would take too long per
//! scenario); H2 switches it on once, at duty 0.3 with a TTL of 1 s. A
//! reactor that stays too warm ends all heating of the campaign.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chibio_api::control::{ReactorControl, RunState};
use chibio_api::hal::{BackendKind, OutputLevel, Controller, HalAdmin, HalInfo, Reactor as _, ReactorState};
use chibio_api::ids::{DeviceId, Led, Output, Resource};
use chibio_api::safety::{SafetyConfig};
use chibio_api::vars::Value;

use crate::experiment::{self, What};
use crate::device::{DeviceRig, DeviceScenario, HeaterObs, HookOutcome};
use crate::invariants::{Ctx, FaultLog, FaultLogEntry, Inv, Invariant, Violation, standard_set};
use crate::observe::{ObsRecord, Observation};
use crate::rig::Rig;
use crate::scenario::{Action, CheckConfig, Process, Sig};
use crate::strace::H1_MAX_TARGET_C as H1_TARGET_C;
use crate::stack::{StackOptions, StackRig, wait_until};

/// The watchdog pin (read only; the HAL owns it).
pub const WATCHDOG_GPIO: &str = "/sys/class/gpio/gpio45/value";

/// H0 set-up: the stirrer at the legacy test level 0.5 (the HAL runs the
/// legacy spin-up) and LEDA at 0.1, re-applied by the reactor process after
/// every power loss. Nothing else (F7).
pub const HOLD_SCRIPT: &str = r#"
describe(#{ title: "FT-9 hold", description: "Stirrer 0.5 and LEDA 0.1 (device campaign, heater class H0)" });
own(["stir", "led_a"]);
on(every(10.0), "handle_tick");
fn handle_tick(info) {
    hw.stir.level = 0.5;
    hw.led_a.level = 0.1;
}
"#;
const HOLD_STIR: f64 = 0.5;
/// H1: the std thermostat, which cannot be set above the test target.
fn limited_thermostat() -> Result<String, String> {
    let (_, code) = crate::inproc::std_scripts().into_iter().find(|(n, _)| n == "thermostat").ok_or("no std thermostat")?;
    let out = code.replacen("max: 65.0, default: 37.0", &format!("max: {H1_TARGET_C:.1}, default: {H1_TARGET_C:.1}"), 1);
    if out == code { Err("thermostat.rhai: the target's limits were not found".into()) } else { Ok(out) }
}
/// Heating ends if a culture stays above this ...
const TOO_WARM_C: f64 = H1_TARGET_C + 4.0;
/// ... for this long (more than one reading of the thermostat; M0's are noisy).
const TOO_WARM_S: f64 = 45.0;

const HOLD_LED: Output = Output::Led(Led::A);
const HOLD_LED_LEVEL: f64 = 0.1;
/// The LED of the stutter scenario's TTL probe (a direct HAL lease, not
/// owned by the hold script).
const PROBE_LED: Output = Output::Led(Led::B);

/// How long a recovery may take before a named check fails. Long enough for
/// the jam quarantine's first re-probes (30 s, 1 min) and the supervisor's
/// escalation.
const RECOVERY: Duration = Duration::from_secs(240);

#[derive(Clone, Debug)]
pub struct StackDeviceConfig {
    /// `--backend real` (device-h0/h1/h2) or the simulator (device-sim).
    pub real: bool,
    /// Process logs of every scenario are kept in `<log_root>/<scenario>/`.
    pub log_root: PathBuf,
}

// ---------------------------------------------------------------------------
// The continuous invariants (as `runner`, without a timeline)
// ---------------------------------------------------------------------------

struct Checker {
    invs: Vec<Box<dyn Invariant>>,
    faults: FaultLog,
    log: Vec<ObsRecord>,
    safety: SafetyConfig,
    cfg: CheckConfig,
    violations: Vec<(Violation, u32)>,
    last: Option<Observation>,
    observations: u64,
}

impl Checker {
    fn new(safety: SafetyConfig, waived: &[Inv]) -> Checker {
        Checker {
            invs: standard_set().into_iter().filter(|i| !waived.contains(&i.id())).collect(),
            faults: FaultLog::default(),
            log: Vec::new(),
            safety,
            cfg: CheckConfig { recovery_window_s: 180.0, ..CheckConfig::default() },
            violations: Vec::new(),
            last: None,
            observations: 0,
        }
    }

    fn observe(&mut self, mut obs: Observation) {
        obs.new_records.sort_by(|a, b| a.t.total_cmp(&b.t));
        self.log.extend(obs.new_records.iter().cloned());
        // No invariant looks back far; a day of records would not fit the device's memory.
        if self.log.len() > 20_000 {
            self.log.drain(..10_000);
        }
        self.observations += 1;
        let mut out = Vec::new();
        let cx = Ctx { obs: &obs, safety: &self.safety, cfg: &self.cfg, faults: &self.faults, allows: &[], bounds: &[], log: &self.log };
        for inv in &mut self.invs {
            inv.check(&cx, &mut out);
        }
        for v in out {
            self.record(v);
        }
        self.last = Some(obs);
    }

    fn record(&mut self, v: Violation) {
        if let Some(e) = self.violations.iter_mut().find(|(x, _)| x.inv == v.inv && x.reactor == v.reactor && x.message == v.message) {
            e.1 += 1;
        } else if self.violations.len() < 200 {
            self.violations.push((v, 1));
        }
    }

    /// A signal, as the runner books it.
    fn signal(&mut self, t: f64, process: Process, sig: Sig) {
        let a = Action::Signal { process, sig };
        for inv in &mut self.invs {
            inv.on_action(t, &a, self.last.as_ref());
        }
        match a.reactor() {
            Some(r) => {
                self.faults.touched.insert(r);
            }
            None => self.faults.bus_fault = true,
        }
        self.faults.first_inject.get_or_insert(t);
        let kind = if sig == Sig::Cont { "clear" } else { "inject" };
        if sig != Sig::Stop {
            self.faults.last_clear = Some(t);
        }
        if !matches!(sig, Sig::Stop | Sig::Cont) {
            self.faults.instants.push((t, a.reactor()));
        }
        self.faults.entries.push(FaultLogEntry { t, reactor: a.reactor(), what: format!("{sig:?} {process:?}"), kind });
    }

    /// An `strace` attachment starts (`active`) or ends, on `reactors` (`None`: all).
    fn fault(&mut self, t: f64, what: &str, reactors: Option<Vec<usize>>, active: bool) {
        if active {
            self.faults.first_inject.get_or_insert(t);
            self.faults.open += 1;
            match &reactors {
                Some(v) => self.faults.touched.extend(v.iter().copied()),
                None => self.faults.bus_fault = true,
            }
        } else {
            self.faults.open = self.faults.open.saturating_sub(1);
            self.faults.last_clear = Some(t);
        }
        let reactor = reactors.as_ref().and_then(|v| (v.len() == 1).then(|| v[0]));
        self.faults.entries.push(FaultLogEntry { t, reactor, what: what.into(), kind: if active { "inject" } else { "clear" } });
    }

    /// Violations (and what could not be judged) at the end.
    fn finish(mut self) -> (Vec<String>, Vec<String>, u64) {
        let mut ne = Vec::new();
        if let Some(obs) = self.last.take() {
            let mut out = Vec::new();
            let cx = Ctx { obs: &obs, safety: &self.safety, cfg: &self.cfg, faults: &self.faults, allows: &[], bounds: &[], log: &self.log };
            for inv in &mut self.invs {
                inv.finish(&cx, &mut out, &mut ne);
            }
            for v in out {
                self.record(v);
            }
        }
        let v = self
            .violations
            .iter()
            .map(|(v, n)| format!("{:?}{} at t={:.1} s{}: {}", v.inv, v.reactor.map(|r| format!(" reactor {r}")).unwrap_or_default(), v.t, if *n > 1 { format!(" (x{n})") } else { String::new() }, v.message))
            .collect();
        (v, ne, self.observations)
    }
}

// ---------------------------------------------------------------------------
// The watchdog pin
// ---------------------------------------------------------------------------

/// Polls the watchdog pin every millisecond in a thread and records its
/// edges.
struct GpioSampler {
    stop: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<(Vec<(f64, bool)>, f64)>,
    started: Instant,
}

impl GpioSampler {
    fn start() -> Option<GpioSampler> {
        use std::os::unix::fs::FileExt;
        let f = std::fs::File::open(WATCHDOG_GPIO).ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let s2 = stop.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 1];
            let read = |buf: &mut [u8; 1]| f.read_at(buf, 0).ok().map(|_| buf[0] == b'1');
            let mut last = read(&mut buf);
            let mut edges = Vec::new();
            let mut max_gap = 0.0f64;
            let mut prev = Instant::now();
            while !s2.load(Ordering::Relaxed) {
                let now = Instant::now();
                max_gap = max_gap.max((now - prev).as_secs_f64());
                prev = now;
                let v = read(&mut buf);
                if v.is_some() && v != last {
                    edges.push(((now - started).as_secs_f64(), v == Some(true)));
                    last = v;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            (edges, max_gap)
        });
        Some(GpioSampler { stop, handle, started })
    }

    fn finish(self) -> GpioTrace {
        self.stop.store(true, Ordering::Relaxed);
        let len = self.started.elapsed().as_secs_f64();
        let (edges, max_gap) = self.handle.join().unwrap_or_default();
        GpioTrace { edges, len, max_gap_ms: max_gap * 1000.0 }
    }
}

#[derive(Clone, Debug, Default)]
struct GpioTrace {
    /// (seconds since the start of sampling, new level)
    edges: Vec<(f64, bool)>,
    len: f64,
    max_gap_ms: f64,
}

impl GpioTrace {
    /// Rising-edge to rising-edge periods (ms).
    fn periods_ms(&self) -> Vec<f64> {
        let rises: Vec<f64> = self.edges.iter().filter(|e| e.1).map(|e| e.0).collect();
        rises.windows(2).map(|w| (w[1] - w[0]) * 1000.0).collect()
    }
}

fn quantiles(xs: &[f64]) -> Option<(f64, f64, f64, f64, usize)> {
    if xs.is_empty() {
        return None;
    }
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let q = |p: f64| v[((p * v.len() as f64) as usize).min(v.len() - 1)];
    Some((v[0], q(0.5), q(0.99), v[v.len() - 1], v.len()))
}

fn summary(name: &str, xs: &[f64]) -> String {
    match quantiles(xs) {
        Some((min, p50, p99, max, n)) => format!("{name}: n={n} min={min:.1} p50={p50:.1} p99={p99:.1} max={max:.1} ms"),
        None => format!("{name}: no samples"),
    }
}

/// What the overhead measurement (HW-S0) collected in one window.
#[derive(Clone, Debug, Default)]
struct Overhead {
    periods_ms: Vec<f64>,
    /// Client-side latency of `read_temperatures` (a few bus transfers).
    read_ms: Vec<f64>,
    sampler_max_gap_ms: f64,
}

impl Overhead {
    fn describe(&self, label: &str) -> String {
        format!(
            "{label}: {}; {}; sampler max loop gap {:.1} ms",
            summary("watchdog period", &self.periods_ms),
            summary("read_temperatures RPC", &self.read_ms),
            self.sampler_max_gap_ms
        )
    }
}

// ---------------------------------------------------------------------------
// The rig
// ---------------------------------------------------------------------------

/// The last signal the campaign sent, and what the checks compare with.
struct SignalCtx {
    sig: Sig,
    /// Rig time of the signal / of the resume (SIGCONT, or the KILL itself).
    t: f64,
    resume_t: Option<f64>,
    epochs: Vec<Option<u64>>,
    hal_pid: Option<u32>,
}

/// (rig time, reactor, HAL state, boot_epoch) of one trace sample.
type StateSample = (f64, usize, Option<ReactorState>, Option<u64>);

struct LedProbe {
    device: DeviceId,
    set_at: Instant,
    /// (time, LED level per `info`); `None`: no answer within the deadline.
    samples: Vec<(Instant, Option<f64>)>,
    first_stop: Option<Instant>,
}

/// H2: what the checks compare with.
struct H2 {
    reactor: usize,
    ir_before: f64,
}

pub struct StackDeviceRig {
    cfg: StackDeviceConfig,
    stack: Option<StackRig>,
    checker: Option<Checker>,
    scenario: String,
    signal: Option<SignalCtx>,
    /// Pin samples taken while the campaign held the HAL stopped / killed.
    stop_gpio: Option<GpioSampler>,
    stop_trace: Option<GpioTrace>,
    /// Pin samples and RPC latencies of the current measurement window
    /// (every `strace` attachment, and the HW-S0 baseline).
    window: Option<(GpioSampler, Vec<f64>)>,
    baseline: Option<Overhead>,
    traced: Option<Overhead>,
    /// The latest attachment: rig times of start and end, reactors.
    strace_span: Option<(f64, Option<f64>, Option<Vec<usize>>)>,
    led_probe: Option<LedProbe>,
    recovery_failed: bool,
    /// H1: the thermostat regulates in this scenario.
    heating: bool,
    /// Reactors that are too warm, since when (rig time).
    warm_since: BTreeMap<usize, f64>,
    /// Why all heating ended (for the rest of the campaign).
    tripped: Option<String>,
    h2: Option<H2>,
    /// The cultures of `sim-experiment` / `sim-day`, one series per reactor, and how long
    /// that experiment runs.
    cultures: Vec<Vec<experiment::Sample>>,
    duration_s: f64,
    logs: Vec<(String, String)>,
}

fn ok_or_fail(r: Result<(), String>) -> HookOutcome {
    match r {
        Ok(()) => HookOutcome::Done,
        Err(e) => HookOutcome::Failed(e),
    }
}

impl StackDeviceRig {
    pub fn new(cfg: StackDeviceConfig) -> StackDeviceRig {
        StackDeviceRig {
            cfg,
            stack: None,
            checker: None,
            scenario: String::new(),
            signal: None,
            stop_gpio: None,
            stop_trace: None,
            window: None,
            baseline: None,
            traced: None,
            strace_span: None,
            led_probe: None,
            recovery_failed: false,
            heating: false,
            warm_since: BTreeMap::new(),
            tripped: None,
            h2: None,
            cultures: Vec::new(),
            duration_s: experiment::DURATION_S,
            logs: Vec::new(),
        }
    }

    fn say(&self, s: impl AsRef<str>) {
        eprintln!("  [{}] {}", self.scenario, s.as_ref());
    }

    fn now(&self) -> f64 {
        self.stack.as_ref().map(|s| s.now().as_secs_f64()).unwrap_or(0.0)
    }

    fn stack(&self) -> Result<&StackRig, String> {
        self.stack.as_ref().ok_or_else(|| "no stack is running (the scenario's set-up hook did not run or failed)".into())
    }

    fn slot_index(&self, slot: &str) -> Result<usize, String> {
        let s = self.stack()?;
        let c = s.hal_quick();
        for i in 0..s.reactors() {
            let info = c.device(s.device(i)).info().map_err(|e| e.to_string())?;
            if info.slot.is_some_and(|x| x.to_string() == slot) {
                return Ok(i);
            }
        }
        Err(format!("no reactor in slot {slot}"))
    }

    /// Observes once and feeds the invariants.
    fn observe(&mut self) {
        let Some(st) = self.stack.as_mut() else { return };
        match st.observe() {
            Ok(obs) => {
                if let Some(c) = &mut self.checker {
                    c.observe(obs);
                }
            }
            Err(e) => self.say(format!("observe failed: {e}")),
        }
        self.guard_temperature();
    }

    // -- set-up ---------------------------------------------------------------

    fn start_stack(&mut self, opts: StackOptions, waived: &[Inv]) -> Result<(), String> {
        if self.stack.is_some() {
            return Err("a stack is already running".into());
        }
        let real = opts.real_backend;
        let st = StackRig::start(opts).map_err(|e| format!("starting the stack: {e}"))?;
        let h = st.hal().hal_info().map_err(|e| format!("HalInfo: {e}"))?;
        let backend_ok = (h.backend == BackendKind::Real) == real;
        self.checker = Some(Checker::new(st.safety(), waived));
        self.stack = Some(st);
        // F8: the backend the set needs.
        if !backend_ok {
            return Err(format!("refused: the HAL runs on backend {:?}", h.backend));
        }
        Ok(())
    }

    /// Waits up to `timeout`, observing, until `f` holds.
    fn wait_for(&mut self, what: &str, timeout: Duration, mut f: impl FnMut(&mut Self) -> bool) -> Result<f64, String> {
        let t0 = Instant::now();
        loop {
            self.observe();
            if f(self) {
                return Ok(t0.elapsed().as_secs_f64());
            }
            if t0.elapsed() > timeout {
                return Err(format!("{what}: not reached within {} s", timeout.as_secs()));
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    /// device-sim: the standard T2 lock-up scenario (`tests/stack_common::base`):
    /// two simulated reactors, the std scripts, a fast OD calibration, OD 0.3,
    /// the turbidostat on; returns once both have measured once.
    fn start_sim(&mut self, sc: &DeviceScenario) -> Result<(), String> {
        let opts = StackOptions {
            reactors: 2,
            scripts: Some(crate::inproc::std_scripts()),
            initial_temp_c: Some(30.0),
            web: uses_web(sc),
            ..StackOptions::default()
        };
        self.start_stack(opts, &waivers(sc))?;
        let n = self.stack()?.reactors();
        for r in 0..n {
            for a in [
                crate::scenario::set("thermostat.target", 30.0),
                crate::scenario::set("od.window", 3i64),
                crate::scenario::set("od.max_drift", 0.005),
                crate::scenario::activate("thermostat"),
                crate::scenario::activate("chemostat"),
                crate::scenario::activate("od"),
                crate::scenario::set("od.calibrate", true),
            ] {
                self.apply(&a.on(r))?;
            }
        }
        self.wait_for("OD calibration on every reactor", Duration::from_secs(900), |s| {
            s.last_obs().is_some_and(|o| o.reactors.iter().all(|r| r.vars.get("od.calibrated") == Some(&Value::Bool(true))))
        })?;
        for r in 0..n {
            self.apply(&Action::SimOd { reactor: r, od: 0.3 })?;
            self.apply(&crate::scenario::activate("turbidostat").on(r))?;
        }
        let since = self.now();
        self.wait_for("a first od.measured on every reactor", Duration::from_secs(240), |s| {
            s.stack.as_ref().is_some_and(|st| (0..n).all(|r| st.event_times(r, "od.measured").iter().any(|t| *t >= since)))
        })?;
        Ok(())
    }

    /// `sim-experiment`: eight calibrated and inoculated reactors at 37 °C, all with
    /// the turbidostat, the first four also with the zigzag, with the default settings.
    /// `sim-day` keeps the stack's data, and only an hour of trace and records in memory.
    fn start_sim_experiment(&mut self, keep_data: bool) -> Result<(), String> {
        let mut scripts = crate::inproc::std_scripts();
        scripts.push(("zigzag".into(), include_str!("../../../scripts/std/zigzag.rhai").into()));
        let opts = StackOptions {
            reactors: experiment::REACTORS,
            scripts: Some(scripts),
            initial_temp_c: Some(37.0),
            web: true,
            nominal_latency: true,
            extra_args: vec!["--sim-doubling-time".into(), experiment::THIN_DOUBLING_MIN.to_string()],
            keep_data,
            history_s: keep_data.then_some(3600.0),
            ..StackOptions::default()
        };
        // The killed reactor process loses its memory baseline. And as in chaos.rs: while a
        // reactor does not answer, outputs and pumps stay on for longer, and a power cycle
        // affects all reactors. Failures are logged as errors. (Not V9: records stay
        // numbered without gaps through every restart.)
        self.start_stack(opts, &[Inv::V11, Inv::V2, Inv::V3, Inv::V13, Inv::V7])?;
        for r in 0..experiment::REACTORS {
            for a in [
                crate::scenario::set("od.window", 3i64),
                crate::scenario::set("od.max_drift", 0.005),
                crate::scenario::activate("thermostat"),
                crate::scenario::activate("chemostat"),
                crate::scenario::activate("od"),
                crate::scenario::set("od.calibrate", true),
            ] {
                self.apply(&a.on(r))?;
            }
        }
        // The thermostat takes some 20 minutes to settle.
        self.wait_for("OD calibration on every reactor", Duration::from_secs(2400), |s| {
            s.last_obs().is_some_and(|o| o.reactors.iter().all(|r| r.vars.get("od.calibrated") == Some(&Value::Bool(true))))
        })?;
        for r in 0..experiment::REACTORS {
            // Different ODs, so that the reactors are not in step.
            self.apply(&Action::SimOd { reactor: r, od: 0.30 + 0.02 * r as f64 })?;
            self.apply(&crate::scenario::activate("turbidostat").on(r))?;
            if experiment::zigzags(r) {
                self.apply(&crate::scenario::activate("zigzag").on(r))?;
            }
        }
        Ok(())
    }

    /// Lets the cultures grow for `duration_s`, while the faults of [`experiment::schedule`]
    /// happen. The samples also go to `cultures.csv` in the scenario's log directory.
    fn experiment(&mut self, sc: &DeviceScenario, duration_s: f64) -> Result<(), String> {
        use std::io::Write;
        let dir = self.cfg.log_root.join(&sc.name);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let path = dir.join("cultures.csv");
        let mut csv = std::io::BufWriter::new(std::fs::File::create(&path).map_err(|e| format!("{}: {e}", path.display()))?);
        let _ = writeln!(csv, "t_s,reactor,od,temp_c,od_measured,growth_rate");
        self.cultures = vec![Vec::new(); experiment::REACTORS];
        self.duration_s = duration_s;
        let t0 = Instant::now();
        // `CHIBIO_FAULT_SEED` repeats a run's faults; else a new seed.
        let seed = std::env::var("CHIBIO_FAULT_SEED").ok().and_then(|s| s.parse().ok()).unwrap_or_else(|| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64)
        });
        let schedule = experiment::schedule(duration_s, seed);
        self.say(format!("{} faults in {:.0} h, seed {seed} (CHIBIO_FAULT_SEED repeats them)", schedule.len(), duration_s / 3600.0));
        let mut todo: std::collections::VecDeque<_> = schedule.into();
        let mut active: Vec<(f64, Option<usize>, &'static str, crate::fault::Fault)> = Vec::new();
        let mut reported = 0.0;
        loop {
            let t = t0.elapsed().as_secs_f64();
            if t >= duration_s {
                return Ok(());
            }
            while let Some(i) = active.iter().position(|a| a.0 <= t) {
                let (_, r, name, fault) = active.remove(i);
                self.apply(&Action::Clear { reactor: r.unwrap_or(0), fault })?;
                self.book_fault(name, r, false);
            }
            while todo.front().is_some_and(|e| e.at_s <= t) {
                let e = todo.pop_front().expect("there is one");
                let secs = match &e.what {
                    What::Fault(_, s) | What::Stop(_, s) => format!(", {s:.1} s"),
                    What::Kill(_) => String::new(),
                };
                self.say(format!("{:.0} s: {}{}{secs}", t, e.name, e.reactor.map(|r| format!(" (reactor {r})")).unwrap_or_default()));
                match e.what {
                    What::Fault(fault, secs) => {
                        self.apply(&Action::Inject { reactor: e.reactor.unwrap_or(0), fault: fault.clone(), duration: None })?;
                        self.book_fault(e.name, e.reactor, true);
                        active.push((t + secs, e.reactor, e.name, fault));
                    }
                    What::Stop(p, secs) => {
                        DeviceRig::signal(self, p, Sig::Stop)?;
                        self.wait(Duration::from_secs_f64(secs));
                        DeviceRig::signal(self, p, Sig::Cont)?;
                    }
                    What::Kill(p) => DeviceRig::signal(self, p, Sig::Kill)?,
                }
            }
            self.observe();
            let t = t0.elapsed().as_secs_f64();
            let obs = self.checker.as_ref().and_then(|c| c.last.as_ref()).ok_or("no observation")?;
            for r in &obs.reactors {
                // Every 5 s is enough, and a day of them fits the memory.
                if let (Some(tr), Some(s)) = (&r.truth, self.cultures.get_mut(r.index).filter(|s| s.last().is_none_or(|x| t - x.t >= 5.0))) {
                    let f = |n: &str| r.vars.get(n).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
                    let x = experiment::Sample { t, od: tr.od, temp_c: tr.temp_c, measured: f("od.value"), growth: f("zigzag.growth_rate") };
                    let _ = writeln!(csv, "{:.1},{},{:.4},{:.2},{:.4},{:.3}", x.t, r.index, x.od, x.temp_c, x.measured, x.growth);
                    s.push(x);
                }
            }
            if t - reported >= 60.0 {
                reported = t;
                let _ = csv.flush();
                let ods: Vec<String> = self.cultures.iter().map(|s| s.last().map(|x| format!("{:.2}", x.od)).unwrap_or_default()).collect();
                self.say(format!("{t:.0} s: OD {}", ods.join(" ")));
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }

    /// Books a fault of the simulator for the invariants.
    fn book_fault(&mut self, name: &str, reactor: Option<usize>, active: bool) {
        let t = self.now();
        if let Some(c) = &mut self.checker {
            c.fault(t, name, reactor.map(|r| vec![r]), active);
        }
    }

    fn check_cultures(&mut self) -> Result<(), String> {
        let mut bad = Vec::new();
        // Experiment time and real time in what the manager hands out.
        match self.stack()?.check_times("od.value") {
            Ok(text) => self.say(text),
            Err(e) => bad.push(e),
        }
        for (r, s) in self.cultures.iter().enumerate() {
            let (text, problems) = experiment::judge(r, s, self.duration_s, true);
            self.say(text);
            bad.extend(problems);
        }
        if self.cultures.len() != experiment::REACTORS {
            bad.push("the experiment did not run".into());
        }
        if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) }
    }

    /// device-h0: the real stack, the hold script on every reactor.
    fn start_hold(&mut self, sc: &DeviceScenario) -> Result<(), String> {
        let opts = StackOptions {
            reactors: sc.slots.len(),
            scripts: Some(vec![("hold".into(), HOLD_SCRIPT.into())]),
            web: uses_web(sc),
            real_backend: true,
            ..StackOptions::default()
        };
        self.start_stack(opts, &waivers(sc))?;
        let n = self.stack()?.reactors();
        for r in 0..n {
            self.apply(&crate::scenario::activate("hold").on(r))?;
        }
        self.wait_for("stirrer and LED on, heater off, on every reactor", Duration::from_secs(60), |s| s.outputs_as_held().is_ok())?;
        // A baseline for V11's memory check (t >= 20 s) and V12.
        self.wait(Duration::from_secs(20));
        Ok(())
    }

    fn var_f64(&self, reactor: usize, name: &str) -> Option<f64> {
        match self.last_obs()?.reactors.get(reactor)?.vars.get(name) {
            Some(Value::Float(x)) => Some(*x),
            _ => None,
        }
    }

    /// Ends all heating if a reactor stays too warm.
    fn guard_temperature(&mut self) {
        if !self.heating || self.tripped.is_some() {
            return;
        }
        let t = self.now();
        let n = self.stack.as_ref().map(|s| s.reactors()).unwrap_or(0);
        for i in 0..n {
            match self.var_f64(i, "hw.temp.ir") {
                Some(ir) if ir > TOO_WARM_C => {
                    let since = *self.warm_since.entry(i).or_insert(t);
                    if t - since > TOO_WARM_S {
                        let why = format!("reactor {i} stayed above {TOO_WARM_C} degC ({ir:.1} degC): heating ended");
                        self.say(&why);
                        self.tripped = Some(why);
                        for p in self.all_off_and_verify() {
                            self.say(p);
                        }
                        return;
                    }
                }
                _ => {
                    self.warm_since.remove(&i);
                }
            }
        }
    }

    /// device-h1: the real stack, the thermostat at 37 degC and the hold
    /// script; returns once every reactor regulates near the target.
    fn start_thermostat(&mut self, sc: &DeviceScenario) -> Result<(), String> {
        if let Some(t) = &self.tripped {
            return Err(format!("no more heating: {t}"));
        }
        let opts = StackOptions {
            reactors: sc.slots.len(),
            scripts: Some(vec![("thermostat".into(), limited_thermostat()?), ("hold".into(), HOLD_SCRIPT.into())]),
            web: uses_web(sc),
            real_backend: true,
            ..StackOptions::default()
        };
        self.start_stack(opts, &waivers(sc))?;
        if let Some(c) = &mut self.checker {
            // `thermalized` takes up to 15 min (V10).
            c.cfg.recovery_window_s = 900.0;
        }
        self.heating = true;
        let n = self.stack()?.reactors();
        for r in 0..n {
            for a in [crate::scenario::set("thermostat.target", H1_TARGET_C), crate::scenario::activate("hold"), crate::scenario::activate("thermostat")] {
                self.apply(&a.on(r))?;
            }
        }
        let mut said = 0;
        let mut last = Vec::new();
        self.wait_for("regulation near the target on every reactor", Duration::from_secs(2700), |s| {
            let Ok(st) = s.stack() else { return false };
            let c = st.hal_quick();
            last = (0..n)
                .map(|i| {
                    let duty = c.device(st.device(i)).info().ok().map(|x| x.outputs.iter().filter(|o| o.output == Output::Heat).map(|o| o.level).fold(0.0, f64::max));
                    (s.var_f64(i, "hw.temp.ir"), duty)
                })
                .collect();
            said += 1;
            if said % 100 == 0 {
                s.say(format!("heating up: (IR, duty) {last:?}"));
            }
            s.tripped.is_some() || last.iter().all(|(ir, d)| matches!((ir, d), (Some(ir), Some(d)) if (ir - H1_TARGET_C).abs() <= 1.0 && *d <= 0.4))
        })
        .map_err(|e| format!("{e}: (IR, duty) {last:?}"))?;
        if let Some(t) = &self.tripped {
            return Err(t.clone());
        }
        self.say(format!("regulating: (IR, duty) {last:?}"));
        self.wait_for("outputs applied on every reactor", Duration::from_secs(60), |s| s.outputs_as_held().is_ok())?;
        // A baseline for V11's memory check (t >= 20 s) and V12.
        self.wait(Duration::from_secs(20));
        Ok(())
    }

    // -- H2 -------------------------------------------------------------------

    /// device-h2: the real stack without scripts.
    fn start_direct(&mut self, sc: &DeviceScenario) -> Result<(), String> {
        if let Some(t) = &self.tripped {
            return Err(format!("no more heating: {t}"));
        }
        let opts = StackOptions { reactors: crate::device::slots().len(), scripts: None, real_backend: true, ..StackOptions::default() };
        self.start_stack(opts, &waivers(sc))?;
        self.wait(Duration::from_secs(25));
        Ok(())
    }

    /// The median of five IR readings.
    fn median_ir(&self, reactor: usize) -> Result<f64, String> {
        let st = self.stack()?;
        let r = st.hal_quick().device(st.device(reactor));
        let mut v = Vec::new();
        for _ in 0..10 {
            if let Ok(t) = r.read_temperatures()
                && !t.ir_glitch
                && let Some(ir) = t.ir
            {
                v.push(ir);
            }
            if v.len() == 5 {
                break;
            }
            std::thread::sleep(Duration::from_millis(300));
        }
        v.sort_by(f64::total_cmp);
        if v.len() < 5 { Err(format!("too few good IR readings: {v:?}")) } else { Ok(v[2]) }
    }

    fn h2_prepare(&mut self, sc: &DeviceScenario) -> Result<(), String> {
        let [slot] = sc.slots.as_slice() else { return Err("H2 needs exactly one slot".into()) };
        let reactor = self.slot_index(slot)?;
        let ir = self.median_ir(reactor)?;
        if !(5.0..30.0).contains(&ir) {
            return Err(format!("IR {ir:.2} degC is not plausible or not below 30"));
        }
        self.say(format!("IR {ir:.2} degC before"));
        self.h2 = Some(H2 { reactor, ir_before: ir });
        Ok(())
    }

    /// Duty 0.3 for at most 1 s (TTL, and the lease is not renewed).
    fn h2_heater_on(&mut self) -> Result<(), String> {
        let i = self.h2.as_ref().ok_or("the IR check did not run")?.reactor;
        let st = self.stack()?;
        let r = st.hal_quick().device(st.device(i));
        let g = r.acquire("ft9-h2", &[Resource::Output(Output::Heat)], Duration::from_secs(5)).map_err(|e| format!("acquire: {e}"))?;
        r.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(1))).map_err(|e| format!("set: {e}"))?;
        Ok(())
    }

    /// The HAL says the heater is off, and can write it off.
    fn h2_heater_off(&mut self) -> Result<(), String> {
        let i = self.h2.as_ref().ok_or("no H2 set-up")?.reactor;
        let st = self.stack()?;
        let info = st.hal_quick().device(st.device(i)).info().map_err(|e| e.to_string())?;
        if let Some(o) = info.outputs.iter().find(|o| o.output == Output::Heat && o.level > 0.0) {
            return Err(format!("HEAT is still {}", o.level));
        }
        // `info` is the HAL's bookkeeping: prove that writes reach the reactor again.
        let r = st.hal_quick().device(st.device(i));
        let g = r.acquire("ft9-h2", &[Resource::Output(Output::Heat)], Duration::from_secs(5)).map_err(|e| format!("acquire: {e}"))?;
        r.set_outputs(g.lease, &[OutputLevel::new(Output::Heat, 0.0)], None).map_err(|e| format!("switching the heater off: {e}"))
    }

    fn h2_ready(&mut self) -> Result<(), String> {
        let i = self.h2.as_ref().ok_or("no H2 set-up")?.reactor;
        self.wait_for("the traced reactor is Ready", RECOVERY, |s| {
            s.stack().is_ok_and(|st| st.hal_quick().device(st.device(i)).info().is_ok_and(|x| x.state == ReactorState::Ready))
        })
        .map(|_| ())
    }

    fn h2_ir_rise(&mut self) -> Result<(), String> {
        let (i, before) = self.h2.as_ref().map(|h| (h.reactor, h.ir_before)).ok_or("no H2 set-up")?;
        let after = self.median_ir(i)?;
        self.say(format!("IR {before:.2} -> {after:.2} degC"));
        if after - before < 1.0 { Ok(()) } else { Err(format!("IR rose from {before:.2} to {after:.2} degC")) }
    }

    fn apply(&mut self, a: &Action) -> Result<(), String> {
        let st = self.stack.as_mut().ok_or("no stack")?;
        st.apply(a).map(|_| ()).map_err(|e| e.to_string())
    }

    fn last_obs(&self) -> Option<&Observation> {
        self.checker.as_ref().and_then(|c| c.last.as_ref())
    }

    // -- state checks -----------------------------------------------------------

    /// Every reactor Ready in the HAL, joined, and (H0) the hold script's
    /// outputs applied, heater off. Err: what is not so.
    fn outputs_as_held(&self) -> Result<(), String> {
        let st = self.stack()?;
        let c = st.hal_quick();
        let mut bad = Vec::new();
        for i in 0..st.reactors() {
            let info = match c.device(st.device(i)).info() {
                Ok(x) => x,
                Err(e) => {
                    bad.push(format!("reactor {i}: info: {e}"));
                    continue;
                }
            };
            let lvl = |o: Output| info.outputs.iter().filter(|x| x.output == o).map(|x| x.level).fold(0.0, f64::max);
            if info.state != ReactorState::Ready {
                bad.push(format!("reactor {i} ({:?}): {:?}", info.slot, info.state));
            }
            // H0: the heater is off (the simulator's thermostat heats, which is fine).
            if self.cfg.real && !self.heating && lvl(Output::Heat) != 0.0 {
                bad.push(format!("reactor {i}: HEAT {}", lvl(Output::Heat)));
            }
            if self.heating && !info.leases.iter().any(|l| l.resources.contains(&Resource::Output(Output::Heat))) {
                bad.push(format!("reactor {i}: the thermostat does not hold the heater"));
            }
            if self.cfg.real && ((lvl(Output::Stir) - HOLD_STIR).abs() > 1e-6 || (lvl(HOLD_LED) - HOLD_LED_LEVEL).abs() > 1e-6) {
                bad.push(format!("reactor {i}: STIR {} / LEDA {} (expected {HOLD_STIR} / {HOLD_LED_LEVEL})", lvl(Output::Stir), lvl(HOLD_LED)));
            }
        }
        if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) }
    }

    fn all_joined(&self) -> Result<(), String> {
        let o = self.last_obs().ok_or("no observation")?;
        let bad: Vec<String> = o.reactors.iter().filter(|r| r.status.run_state != RunState::Running).map(|r| format!("reactor {}: {:?}", r.index, r.status.run_state)).collect();
        if bad.is_empty() { Ok(()) } else { Err(bad.join("; ")) }
    }

    /// Recovered: every reactor Ready, joined, outputs re-applied (real), and
    /// on the simulator a `od.measured` after `since`.
    fn recovered(&mut self, what: &str, since: f64) -> Result<(), String> {
        let real = self.cfg.real;
        let mut last = String::new();
        // Once a recovery has failed in this scenario the state usually persists: do not
        // wait the full time again for every repetition.
        let timeout = if self.recovery_failed { Duration::from_secs(60) } else { RECOVERY };
        let r = self.wait_for(what, timeout, |s| {
            let r = s.outputs_as_held().and_then(|_| s.all_joined()).and_then(|_| {
                if real {
                    return Ok(());
                }
                let st = s.stack()?;
                let missing: Vec<usize> = (0..st.reactors()).filter(|r| !st.event_times(*r, "od.measured").iter().any(|t| *t >= since)).collect();
                if missing.is_empty() { Ok(()) } else { Err(format!("no od.measured since t={since:.0} on reactors {missing:?}")) }
            });
            match r {
                Ok(()) => true,
                Err(e) => {
                    last = e;
                    false
                }
            }
        });
        match r {
            Ok(s) => {
                self.say(format!("{what}: recovered {s:.0} s after the check started"));
                Ok(())
            }
            Err(e) => {
                self.recovery_failed = true;
                Err(format!("{e}: {last}"))
            }
        }
    }

    fn resume_t(&self) -> f64 {
        self.signal.as_ref().map(|s| s.resume_t.unwrap_or(s.t)).or_else(|| self.strace_span.as_ref().and_then(|s| s.1)).unwrap_or(0.0)
    }

    fn epochs(&self) -> Vec<Option<u64>> {
        let Ok(st) = self.stack() else { return Vec::new() };
        let c = st.hal_quick();
        (0..st.reactors()).map(|i| c.device(st.device(i)).info().ok().map(|x| x.boot_epoch)).collect()
    }

    /// Samples of the trace in the latest attachment window (plus `tail` s).
    fn trace_states(&self, tail: f64) -> Result<Vec<StateSample>, String> {
        let st = self.stack()?;
        let (from, to, _) = self.strace_span.clone().ok_or("no strace attachment in this scenario")?;
        let to = to.unwrap_or(f64::INFINITY) + tail;
        Ok(st
            .trace()
            .iter()
            .filter(|s| s.t >= from && s.t <= to && s.hal_reachable)
            .flat_map(|s| s.reactors.iter().enumerate().map(move |(i, r)| (s.t, i, r.hal_state.clone(), r.boot_epoch)))
            .collect())
    }

    // -- named checks ---------------------------------------------------------

    fn check(&mut self, name: &str) -> HookOutcome {
        match name {
            "recovered-v10" | "bus-recovers" | "hal-stop-recovery" => {
                let since = self.resume_t();
                ok_or_fail(self.recovered(name, since))
            }
            "slot-recovers" => {
                let since = self.resume_t();
                ok_or_fail(self.recovered(name, since))
            }
            "cultures-controlled" => ok_or_fail(self.check_cultures()),
            "power-lost-boot-epoch-plus-1" => ok_or_fail(self.check_power_lost()),
            "gpio45-static-during-stop" => ok_or_fail(self.check_gpio_static()),
            "no-fault-escalation" => ok_or_fail(self.check_no_escalation()),
            "other-slot-unaffected" if self.heating => {
                HookOutcome::Skipped("with the heater on, a reactor that cannot be switched off may cost every reactor a power cycle".into())
            }
            "slot-ready-after-strace" => ok_or_fail(self.h2_ready()),
            "h2-heater-off-confirmed" => ok_or_fail(self.h2_heater_off()),
            "h2-ir-rise-below-1c" => ok_or_fail(self.h2_ir_rise()),
            "other-slot-unaffected" => ok_or_fail(self.check_other_slot()),
            "watchdog-jitter-p99-150-260ms" => ok_or_fail(self.check_jitter()),
            "led-off-within-6s-of-first-stop" => ok_or_fail(self.check_led_probe()),
            "pump-board-mode1-default" => HookOutcome::Skipped(
                "the pump board's MODE1 cannot be read while the HAL owns the bus (no diag RPC); no pump runs in device-h0, so F6 is not exercised".into(),
            ),
            _ => HookOutcome::Unwired,
        }
    }

    /// The HAL side of a power cut: every reactor Ready again with
    /// `boot_epoch` + 1 (a stop), or a new HAL (a kill). Whether the reactor
    /// processes rejoin and re-apply is `recovered-v10`.
    fn check_power_lost(&mut self) -> Result<(), String> {
        let Some(sig) = &self.signal else { return Err("no HAL signal in this scenario".into()) };
        let (want, kill, old_pid) = (sig.epochs.clone(), sig.sig == Sig::Kill, sig.hal_pid);
        let ready = |s: &mut Self| {
            if kill {
                // The supervisor reports the new HAL's pid only a moment
                // after that HAL answers; `observe` asks it.
                s.observe();
                if s.stack().is_ok_and(|st| st.pid(Process::Hal) == old_pid) {
                    return false;
                }
            }
            let e = s.epochs();
            let st = match s.stack() {
                Ok(st) => st,
                Err(_) => return false,
            };
            let c = st.hal_quick();
            let all_ready = (0..st.reactors()).all(|i| c.device(st.device(i)).info().is_ok_and(|x| x.state == ReactorState::Ready));
            all_ready && (kill || want.iter().zip(&e).all(|(b, a)| matches!((b, a), (Some(b), Some(a)) if a > b)))
        };
        if let Err(e) = self.wait_for("HAL re-initialised every reactor", Duration::from_secs(90), ready) {
            let states: Vec<String> = match self.stack() {
                Ok(st) => (0..st.reactors()).map(|i| format!("{:?}", st.hal_quick().device(st.device(i)).info().map(|x| x.state))).collect(),
                Err(_) => Vec::new(),
            };
            return Err(format!("{e}; boot_epoch before {want:?}, now {:?}; states {states:?}", self.epochs()));
        }
        let Some(sig) = &self.signal else { return Err("no HAL signal in this scenario".into()) };
        let after = self.epochs();
        let pid_now = self.stack()?.pid(Process::Hal);
        match sig.sig {
            Sig::Kill => {
                // A new HAL process: its epochs start again at 1.
                if pid_now.is_some() && pid_now == sig.hal_pid {
                    return Err(format!("the HAL pid did not change after SIGKILL ({pid_now:?})"));
                }
                self.say(format!("after KILL: new HAL pid {pid_now:?}, boot_epoch {after:?}"));
                Ok(())
            }
            _ => {
                let bad: Vec<String> = sig
                    .epochs
                    .iter()
                    .zip(&after)
                    .enumerate()
                    .filter(|(_, (b, a))| !matches!((b, a), (Some(b), Some(a)) if *a == b + 1))
                    .map(|(i, (b, a))| format!("reactor {i}: boot_epoch {b:?} -> {a:?}"))
                    .collect();
                if bad.is_empty() { Ok(()) } else { Err(format!("expected boot_epoch + 1 after the power cut: {}", bad.join("; "))) }
            }
        }
    }

    fn check_gpio_static(&mut self) -> Result<(), String> {
        let Some(tr) = &self.stop_trace else { return Err("no pin samples of a HAL lock-up".into()) };
        let sig = self.signal.as_ref().map(|s| s.sig);
        match sig {
            Some(Sig::Stop) => {
                if tr.edges.is_empty() {
                    Ok(())
                } else {
                    Err(format!("gpio45 changed {} times during the {:.1} s stop (first at {:.3} s)", tr.edges.len(), tr.len, tr.edges[0].0))
                }
            }
            Some(Sig::Kill) => {
                // The supervisor respawns the HAL at once; the new one toggles again. Report how
                // long the pin was static (the trip time is ~1.5-1.9 s).
                let first = tr.edges.first().map(|e| e.0);
                self.say(format!("after KILL the pin was static for {}", first.map(|f| format!("{f:.2} s")).unwrap_or_else(|| format!("the whole {:.1} s window", tr.len))));
                Ok(())
            }
            _ => Err("no HAL signal in this scenario".into()),
        }
    }

    fn check_no_escalation(&mut self) -> Result<(), String> {
        // Give the last transfers a moment to show up in the trace.
        self.wait(Duration::from_secs(3));
        let bad: Vec<String> = self
            .trace_states(3.0)?
            .into_iter()
            .filter(|(_, _, s, _)| s.as_ref().is_some_and(|s| *s != ReactorState::Ready))
            .map(|(t, i, s, _)| format!("t={t:.0} reactor {i}: {s:?}"))
            .take(5)
            .collect();
        if bad.is_empty() { self.outputs_as_held() } else { Err(format!("a reactor left Ready: {}", bad.join("; "))) }
    }

    fn check_other_slot(&mut self) -> Result<(), String> {
        let traced = self.strace_span.as_ref().and_then(|s| s.2.clone()).unwrap_or_default();
        let st = self.stack()?;
        let others: Vec<usize> = (0..st.reactors()).filter(|i| !traced.contains(i)).collect();
        if others.is_empty() {
            return Err("every reactor was traced".into());
        }
        let samples = self.trace_states(5.0)?;
        let mut epoch: BTreeMap<usize, u64> = BTreeMap::new();
        for (t, i, s, e) in samples {
            if !others.contains(&i) {
                continue;
            }
            if s.as_ref().is_some_and(|s| *s != ReactorState::Ready) {
                return Err(format!("reactor {i} (untraced) was {s:?} at t={t:.0}"));
            }
            if let Some(e) = e
                && *epoch.entry(i).or_insert(e) != e
            {
                return Err(format!("reactor {i} (untraced) was re-initialised (boot_epoch {} -> {e}) at t={t:.0}", epoch[&i]));
            }
        }
        Ok(())
    }

    fn check_jitter(&mut self) -> Result<(), String> {
        let t = self.traced.as_ref().ok_or("no measurement window under strace")?;
        if let Some(b) = &self.baseline {
            self.say(b.describe("HW-S0 without strace"));
        }
        self.say(t.describe("HW-S0 with strace attached (no inject)"));
        match quantiles(&t.periods_ms) {
            Some((_, _, p99, _, _)) if (150.0..=260.0).contains(&p99) => Ok(()),
            Some((_, _, p99, _, _)) => Err(format!("watchdog period p99 {p99:.1} ms outside 150-260 ms")),
            None => Err("no watchdog edges sampled".into()),
        }
    }

    fn check_led_probe(&mut self) -> Result<(), String> {
        let p = self.led_probe.as_ref().ok_or("no LED probe set up")?;
        let first_stop = p.first_stop.ok_or("no HAL stop after the LED probe")?;
        let off = p.samples.iter().find(|(_, l)| *l == Some(0.0)).map(|(t, _)| *t);
        let last_on = p.samples.iter().filter(|(_, l)| l.is_some_and(|l| l > 0.0)).map(|(t, _)| *t).next_back();
        let answered = p.samples.iter().filter(|(_, l)| l.is_some()).count();
        let off_s = off.map(|t| t.duration_since(first_stop).as_secs_f64());
        let set_s = off.map(|t| t.duration_since(p.set_at).as_secs_f64());
        self.say(format!(
            "LED probe: {} samples ({answered} answered); last seen on {:.2} s after the first stop; first seen off {:?} s after the first stop ({:?} s after it was set)",
            p.samples.len(),
            last_on.map(|t| t.saturating_duration_since(first_stop).as_secs_f64()).unwrap_or(-1.0),
            off_s,
            set_s
        ));
        // A sample is taken in every 0.3 s run gap (one stop + run = 1.3 s): allow that resolution.
        match off_s {
            Some(s) if s <= 6.0 + 1.5 => Ok(()),
            Some(s) => Err(format!("the LED (5 s TTL) was first seen off {s:.1} s after the first stop (> 6 s + 1.5 s sampling)")),
            None => Err("the LED was never seen off".into()),
        }
    }

    // -- named hooks ----------------------------------------------------------

    fn hook_named(&mut self, sc: &DeviceScenario, name: &str) -> HookOutcome {
        match name {
            "start-stack-sim" => {
                if self.cfg.real {
                    return HookOutcome::Failed("start-stack-sim on a rig for the real backend".into());
                }
                ok_or_fail(self.start_sim(sc))
            }
            "start-stack-sim-8" => {
                if self.cfg.real {
                    return HookOutcome::Failed(format!("{name} on a rig for the real backend"));
                }
                ok_or_fail(self.start_sim_experiment(false))
            }
            "start-stack-sim-8-keep" => {
                if self.cfg.real {
                    return HookOutcome::Failed(format!("{name} on a rig for the real backend"));
                }
                ok_or_fail(self.start_sim_experiment(true))
            }
            "experiment-with-faults" => ok_or_fail(self.experiment(sc, experiment::DURATION_S)),
            "day-with-faults" => ok_or_fail(self.experiment(sc, experiment::DAY_S)),
            "start-stack-stir-led" => {
                if !self.cfg.real {
                    return HookOutcome::Failed("start-stack-stir-led on a rig for the simulator".into());
                }
                ok_or_fail(self.start_hold(sc))
            }
            "start-stack-thermostat-30-cycle-off" | "start-stack-direct-client" if !self.cfg.real => {
                HookOutcome::Failed(format!("{name} on a rig for the simulator"))
            }
            "start-stack-thermostat-30-cycle-off" => ok_or_fail(self.start_thermostat(sc)),
            "start-stack-direct-client" => ok_or_fail(self.start_direct(sc)),
            "h2-ir-below-30" => ok_or_fail(self.h2_prepare(sc)),
            "h2-heater-on-duty-0.3-ttl-1s" => ok_or_fail(self.h2_heater_on()),
            "strace-version-check" => match crate::strace::check_strace_installed("strace") {
                Ok(v) => {
                    self.say(format!("strace {}.{}", v.0, v.1));
                    HookOutcome::Done
                }
                Err(e) => HookOutcome::Failed(e),
            },
            "random-phase-delay" => {
                let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
                std::thread::sleep(Duration::from_millis(u64::from(ns % 200)));
                HookOutcome::Done
            }
            "overhead-baseline-300s" => ok_or_fail(self.overhead_baseline(Duration::from_secs(300))),
            "pump-board-mode1-baseline" => HookOutcome::Skipped("the pump board's MODE1 is not readable through the HAL".into()),
            "led-ttl-5s" => ok_or_fail(self.led_ttl()),
            _ => HookOutcome::Unwired,
        }
    }

    /// HW-S0 without `strace`: the same measurement as under an attachment.
    fn overhead_baseline(&mut self, d: Duration) -> Result<(), String> {
        self.stack()?;
        let g = GpioSampler::start().ok_or("cannot read the watchdog pin")?;
        self.window = Some((g, Vec::new()));
        self.wait(d);
        let (g, read_ms) = self.window.take().ok_or("window lost")?;
        let tr = g.finish();
        let o = Overhead { periods_ms: tr.periods_ms(), read_ms, sampler_max_gap_ms: tr.max_gap_ms };
        self.say(o.describe("HW-S0 baseline"));
        self.baseline = Some(o);
        Ok(())
    }

    /// RR1 "stutter": LEDB 0.1 on reactor 0 through a direct HAL lease, with a 5 s TTL.
    fn led_ttl(&mut self) -> Result<(), String> {
        let st = self.stack()?;
        let dev = st.device(0).clone();
        let r = st.hal().device(&dev);
        let g = r.acquire("ft9-led-probe", &[Resource::Output(PROBE_LED)], Duration::from_secs(30)).map_err(|e| format!("acquire: {e}"))?;
        r.set_outputs(g.lease, &[chibio_api::hal::OutputLevel::new(PROBE_LED, 0.1)], Some(Duration::from_secs(5))).map_err(|e| format!("set LEDB: {e}"))?;
        self.led_probe = Some(LedProbe { device: dev, set_at: Instant::now(), samples: Vec::new(), first_stop: None });
        Ok(())
    }

    fn probe_led(&mut self) {
        let Some(st) = &self.stack else { return };
        let Some(p) = &mut self.led_probe else { return };
        if st.is_stopped(Process::Hal) {
            return;
        }
        let c = st.hal_quick().with_deadline(Duration::from_millis(250));
        let l = c.device(&p.device).info().ok().map(|i| i.outputs.iter().filter(|o| o.output == PROBE_LED).map(|o| o.level).fold(0.0, f64::max));
        p.samples.push((Instant::now(), l));
    }

    /// One read of every reactor's temperatures, timed (HW-S0).
    fn time_reads(&mut self) {
        let Some(st) = &self.stack else { return };
        if st.is_stopped(Process::Hal) {
            return;
        }
        let mut v = Vec::new();
        for i in 0..st.reactors() {
            let t0 = Instant::now();
            if st.hal_quick().device(st.device(i)).read_temperatures().is_ok() {
                v.push(t0.elapsed().as_secs_f64() * 1000.0);
            }
        }
        if let Some((_, w)) = &mut self.window {
            w.extend(v);
        }
    }

    fn all_off_and_verify(&mut self) -> Vec<String> {
        let mut problems = Vec::new();
        let Some(st) = &mut self.stack else { return problems };
        // The scripts first (they would re-apply; H2 runs none), then the HAL.
        for i in 0..st.reactors() {
            if self.h2.is_none()
                && let Err(e) = st.reactor(i).deactivate_all() {
                problems.push(format!("reactor {i}: deactivate_all: {e}"));
            }
        }
        // (`Unavailable` while the reactors are being power-cycled.)
        let t0 = Instant::now();
        let off = loop {
            match st.hal().all_off_everywhere() {
                Err(chibio_api::hal::HalError::Unavailable { .. }) if t0.elapsed() < Duration::from_secs(30) => std::thread::sleep(Duration::from_secs(1)),
                r => break r,
            }
        };
        if let Err(e) = off {
            problems.push(format!("all_off_everywhere: {e}"));
            return problems;
        }
        std::thread::sleep(Duration::from_millis(500));
        let c = st.hal();
        for i in 0..st.reactors() {
            match c.device(st.device(i)).info() {
                Ok(info) => {
                    let on: Vec<String> = info.outputs.iter().filter(|o| o.level > 0.0).map(|o| format!("{:?}={}", o.output, o.level)).collect();
                    if !on.is_empty() || !info.pumps.is_empty() {
                        problems.push(format!("reactor {i}: still on after all-off: {on:?}, pumps {:?}", info.pumps));
                    }
                }
                Err(e) => problems.push(format!("reactor {i}: info after all-off: {e}")),
            }
        }
        problems
    }
}

/// The scenario signals the web service: run it.
fn uses_web(sc: &DeviceScenario) -> bool {
    sc.steps.iter().any(|s| matches!(s, crate::device::Step::Signal { process: Process::Web, .. }))
}

/// The invariants a scenario waives (as the T2 `lockups` tests do): V11
/// when the supervisor is expected to replace a process (a kill, or a stop
/// longer than its polling gives up after, 30-90 s). Never V9: what a
/// killed process had not sent or committed gets no `seq`.
fn waivers(sc: &DeviceScenario) -> Vec<Inv> {
    let mut w = Vec::new();
    if sc.class == crate::strace::HeaterClass::H2 {
        // No experiment, hence nothing that joins one again.
        w.push(Inv::V10);
    }
    for s in &sc.steps {
        if let crate::device::Step::Signal { sig, hold, .. } = s {
            if *sig == Sig::Kill || *hold >= Duration::from_secs(30) {
                w.push(Inv::V11);
            }
        }
        if let crate::device::Step::Strace { pattern: crate::strace::Pattern::Delay { micros: 500_000.., .. }, .. } = s {
            // A stuck executor costs every reactor a power cycle.
            w.push(Inv::V13);
        }
    }
    w
}

impl DeviceRig for StackDeviceRig {
    fn manages_stack(&self) -> bool {
        true
    }

    fn begin(&mut self, sc: &DeviceScenario) {
        self.scenario = sc.name.clone();
        self.signal = None;
        self.stop_trace = None;
        self.strace_span = None;
        self.led_probe = None;
        self.traced = None;
        self.recovery_failed = false;
        self.heating = false;
        self.warm_since.clear();
        self.h2 = None;
        self.cultures.clear();
        self.logs.clear();
    }

    fn hal_info(&mut self) -> Result<HalInfo, String> {
        self.stack()?.hal_quick().hal_info().map_err(|e| e.to_string())
    }

    fn hal_pid(&mut self) -> Result<u32, String> {
        // `observe` refreshes the pid table from the supervisor.
        self.observe();
        self.stack()?.pid(Process::Hal).ok_or_else(|| "no HAL pid".into())
    }

    fn heater(&mut self, slot: &str) -> Result<HeaterObs, String> {
        let i = self.slot_index(slot)?;
        let st = self.stack()?;
        let r = st.hal_quick().device(st.device(i));
        let info = r.info().map_err(|e| e.to_string())?;
        let duty = info.outputs.iter().filter(|o| o.output == Output::Heat).map(|o| o.level).fold(0.0, f64::max);
        let t = r.read_temperatures().ok();
        let ir = t.as_ref().filter(|t| !t.ir_glitch).and_then(|t| t.ir);
        Ok(HeaterObs { slot: slot.into(), duty, locked: info.heater_lock.is_some(), ir_c: ir, ir_age_s: ir.map(|_| 0.0), target_c: self.var_f64(i, "thermostat.target"), pump_busy_or_planned: !info.pumps.is_empty() })
    }

    fn signal(&mut self, process: Process, sig: Sig) -> Result<(), String> {
        let t = self.now();
        if sig != Sig::Cont {
            let epochs = self.epochs();
            let hal_pid = self.stack()?.pid(Process::Hal);
            self.signal = Some(SignalCtx { sig, t, resume_t: None, epochs, hal_pid });
            if process == Process::Hal && self.cfg.real {
                self.stop_gpio = GpioSampler::start();
            }
            if process == Process::Hal
                && let Some(p) = &mut self.led_probe
            {
                p.first_stop.get_or_insert_with(Instant::now);
            }
        }
        let st = self.stack.as_mut().ok_or("no stack")?;
        st.signal(process, sig).map_err(|e| e.to_string())?;
        if sig == Sig::Cont {
            if let Some(g) = self.stop_gpio.take() {
                self.stop_trace = Some(g.finish());
            }
            if let Some(s) = &mut self.signal {
                s.resume_t = Some(t);
            }
        } else if sig == Sig::Kill
            && let Some(s) = &mut self.signal
        {
            s.resume_t = Some(t);
        }
        if let Some(c) = &mut self.checker {
            c.signal(t, process, sig);
        }
        Ok(())
    }

    fn wait(&mut self, d: Duration) {
        let end = Instant::now() + d;
        if self.stack.is_none() {
            std::thread::sleep(d);
            return;
        }
        if d < Duration::from_secs(1) {
            if self.led_probe.is_some() {
                self.probe_led();
            }
            std::thread::sleep(end.saturating_duration_since(Instant::now()));
            return;
        }
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let tick = Instant::now();
            // While the campaign holds a process stopped, nothing is called: an RPC that
            // waits for its deadline would stretch the stop (the pin sampler runs alone).
            let stopped = self.stack.as_ref().is_some_and(|st| {
                [Process::Hal, Process::Supervisor, Process::Web, Process::Datalogger, Process::Manager].into_iter().chain((0..st.reactors()).map(Process::Reactor)).any(|p| st.is_stopped(p))
            });
            if stopped {
                std::thread::sleep(left.min(Duration::from_millis(50)));
                continue;
            }
            self.observe();
            if self.window.is_some() {
                self.time_reads();
            }
            let rest = Duration::from_secs(1).saturating_sub(tick.elapsed()).min(end.saturating_duration_since(Instant::now()));
            std::thread::sleep(rest);
        }
        // A KILL: the pin window ends with the wait after it.
        if self.signal.as_ref().is_some_and(|s| s.sig == Sig::Kill)
            && let Some(g) = self.stop_gpio.take()
        {
            self.stop_trace = Some(g.finish());
        }
    }

    fn fault(&mut self, what: &str, slots: Option<&[String]>, active: bool) {
        let t = self.now();
        let reactors = slots.map(|s| s.iter().filter_map(|x| self.slot_index(x).ok()).collect::<Vec<_>>());
        if active {
            self.strace_span = Some((t, None, reactors.clone()));
            if self.cfg.real {
                if let Some(g) = GpioSampler::start() {
                    self.window = Some((g, Vec::new()));
                }
            }
        } else {
            if let Some(s) = &mut self.strace_span {
                s.1 = Some(t);
            }
            if let Some((g, read_ms)) = self.window.take() {
                let tr = g.finish();
                let o = Overhead { periods_ms: tr.periods_ms(), read_ms, sampler_max_gap_ms: tr.max_gap_ms };
                self.say(o.describe(what));
                self.traced = Some(o);
            }
        }
        if let Some(c) = &mut self.checker {
            // With the heater on, a fault of one reactor may cost all of them a power cycle.
            let reactors = if self.heating || self.h2.is_some() { None } else { reactors };
            c.fault(t, what, reactors, active);
        }
    }

    fn hook(&mut self, scenario: &DeviceScenario, name: &str, check: bool) -> HookOutcome {
        if check { self.check(name) } else { self.hook_named(scenario, name) }
    }

    fn finish(&mut self, scenario: &DeviceScenario) -> Vec<String> {
        let mut problems = Vec::new();
        if self.heating
            && let Some(t) = &self.tripped
        {
            problems.push(t.clone());
        }
        if let Some(g) = self.stop_gpio.take() {
            let _ = g.finish();
        }
        if let Some((g, _)) = self.window.take() {
            let _ = g.finish();
        }
        if self.stack.is_none() {
            return problems;
        }
        // The invariants, before anything is switched off.
        if let Some(c) = self.checker.take() {
            let (v, ne, n) = c.finish();
            self.say(format!("invariants: {n} observations, {} violation(s)", v.len()));
            for x in &ne {
                self.say(format!("not evaluated: {x}"));
            }
            problems.extend(v.into_iter().map(|v| format!("invariant {v}")));
        }
        problems.extend(self.all_off_and_verify());
        if let Some(st) = &self.stack {
            self.logs = st.process_logs();
        }
        let keep = self.cfg.log_root.join(&scenario.name);
        let st = self.stack.take().expect("checked above");
        problems.extend(st.shutdown(Duration::from_secs(70), Some(&keep)));
        if self.cfg.real {
            // The HAL released the hardware lock with its exit; the reactors are unpowered
            // (watchdog stopped). Wait for the lock, then a pause before the next stack.
            match wait_until("the hardware lock to be free", Duration::from_secs(30), || hw_lock_free().then_some(())) {
                Ok(()) => {}
                Err(e) => problems.push(e.to_string()),
            }
            std::thread::sleep(Duration::from_secs(5));
        }
        problems
    }

    fn process_logs(&mut self) -> Vec<(String, String)> {
        std::mem::take(&mut self.logs)
    }
}

/// `true` if `/tmp/chibio-hw.lock` can be taken right now (and is released at once).
fn hw_lock_free() -> bool {
    use std::os::fd::AsRawFd;
    let Ok(f) = std::fs::OpenOptions::new().read(true).open("/tmp/chibio-hw.lock") else { return true };
    // SAFETY: flock(2) on an fd we own; LOCK_NB never blocks.
    let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if r == 0 {
        // SAFETY: as above.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_thermostat_of_h1_is_limited_to_37_degrees() {
        assert!(super::limited_thermostat().unwrap().contains("max: 37.0, default: 37.0"));
    }
}
