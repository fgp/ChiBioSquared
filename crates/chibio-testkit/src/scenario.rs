//! The scenario description: one step list for every tier (docs/FAULT-TEST-PLAN.md §6.1).
//!
//! ```ignore
//! Scenario::new("cy4-od-fails")
//!     .scripts(Scripts::Std).calibrated().od(0.3).set("thermostat.target", 30.0)
//!     .active(&CULTURE)
//!     .at(mins(10.0), inject(Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus)), for_(mins(3.0))))
//!     .during(mins(10.0)..mins(13.0), never(event("od.measured")))
//!     .at(mins(15.0), expect_within(mins(2.0), event("od.measured")))
//!     .run_for(mins(30.0))
//!     .allow(log_errors("measurement failed"));
//! ```

use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use chibio_api::ids::PumpId;
use chibio_api::vars::Value;

use crate::fault::Fault;
use crate::invariants::Inv;
use crate::observe::CondCtx;

pub fn secs(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}
pub fn mins(m: f64) -> Duration {
    Duration::from_secs_f64(m * 60.0)
}
pub fn hours(h: f64) -> Duration {
    Duration::from_secs_f64(h * 3600.0)
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

/// A process the harness can signal (`StackRig` only; the in-process rig
/// skips signals it cannot map).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Process {
    Hal,
    Reactor(usize),
    Supervisor,
    Web,
    /// `chibio-datalogger` (a child of the supervisor, found by its lock).
    Datalogger,
    /// `chibio-manager` (a child of the supervisor, found by its lock).
    Manager,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sig {
    Stop,
    Cont,
    Kill,
    Term,
}

/// How a reactor process restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    /// SIGTERM path: the coordinator shuts down cleanly.
    Clean,
    /// SIGKILL path: the coordinator is dropped without a shutdown.
    Crash,
}

/// Something the harness does to the system at a point in time.
#[derive(Clone, Debug)]
pub enum Action {
    /// Writes a variable through the control API (`set_variable`).
    Set {
        reactor: usize,
        name: String,
        value: Value,
    },
    Activate {
        reactor: usize,
        script: String,
    },
    Deactivate {
        reactor: usize,
        script: String,
    },
    /// Every script of the reactor off (`all-off`).
    AllOff {
        reactor: usize,
    },
    /// Leaves the experiment (the run ends).
    End {
        reactor: usize,
    },
    /// Simulator ground truth: the true culture density / vial temperature /
    /// ambient temperature.
    SimOd {
        reactor: usize,
        od: f64,
    },
    SimTemp {
        reactor: usize,
        temp_c: f64,
    },
    SimAmbient {
        reactor: usize,
        temp_c: f64,
    },
    /// Installs a fault (bus-scoped faults ignore `reactor`); with
    /// `duration` it is cleared again after that long.
    Inject {
        reactor: usize,
        fault: Fault,
        duration: Option<Duration>,
    },
    /// Clears a fault installed before.
    Clear {
        reactor: usize,
        fault: Fault,
    },
    /// A signal to a process (T2/T3).
    Signal {
        process: Process,
        sig: Sig,
    },
    /// Restarts a reactor process: the coordinator is replaced and resumes.
    RestartReactor {
        reactor: usize,
        how: Restart,
    },
}

impl Action {
    /// The same action on another reactor (default 0).
    pub fn on(mut self, r: usize) -> Action {
        match &mut self {
            Action::Set { reactor, .. }
            | Action::Activate { reactor, .. }
            | Action::Deactivate { reactor, .. }
            | Action::AllOff { reactor }
            | Action::End { reactor }
            | Action::SimOd { reactor, .. }
            | Action::SimTemp { reactor, .. }
            | Action::SimAmbient { reactor, .. }
            | Action::Inject { reactor, .. }
            | Action::Clear { reactor, .. }
            | Action::RestartReactor { reactor, .. } => *reactor = r,
            Action::Signal { process, .. } => {
                if let Process::Reactor(x) = process {
                    *x = r
                }
            }
        }
        self
    }

    /// The reactor this action targets, if any.
    pub fn reactor(&self) -> Option<usize> {
        match self {
            Action::Set { reactor, .. }
            | Action::Activate { reactor, .. }
            | Action::Deactivate { reactor, .. }
            | Action::AllOff { reactor }
            | Action::End { reactor }
            | Action::SimOd { reactor, .. }
            | Action::SimTemp { reactor, .. }
            | Action::SimAmbient { reactor, .. }
            | Action::Inject { reactor, .. }
            | Action::Clear { reactor, .. }
            | Action::RestartReactor { reactor, .. } => Some(*reactor),
            Action::Signal {
                process: Process::Reactor(r),
                ..
            } => Some(*r),
            Action::Signal { .. } => None,
        }
    }
}

pub fn set(name: &str, value: impl Into<Value>) -> Action {
    Action::Set {
        reactor: 0,
        name: name.to_string(),
        value: value.into(),
    }
}
pub fn activate(script: &str) -> Action {
    Action::Activate {
        reactor: 0,
        script: script.to_string(),
    }
}
pub fn deactivate(script: &str) -> Action {
    Action::Deactivate {
        reactor: 0,
        script: script.to_string(),
    }
}
pub fn all_off() -> Action {
    Action::AllOff { reactor: 0 }
}
pub fn end() -> Action {
    Action::End { reactor: 0 }
}
pub fn sim_od(od: f64) -> Action {
    Action::SimOd { reactor: 0, od }
}
pub fn sim_temp(temp_c: f64) -> Action {
    Action::SimTemp { reactor: 0, temp_c }
}
pub fn signal(process: Process, sig: Sig) -> Action {
    Action::Signal { process, sig }
}
pub fn restart_reactor(how: Restart) -> Action {
    Action::RestartReactor { reactor: 0, how }
}

/// How long an injected fault lasts: `for_(mins(3.0))`.
#[derive(Clone, Copy, Debug)]
pub struct For(pub Duration);
pub fn for_(d: Duration) -> For {
    For(d)
}

/// Installs `fault` on reactor 0 (`.on(r)` to pick another). The second
/// argument is `for_(d)` (cleared after `d`) or `None` (until `clear`).
pub fn inject(fault: Fault, duration: impl Into<Option<For>>) -> Action {
    Action::Inject {
        reactor: 0,
        fault,
        duration: duration.into().map(|f| f.0),
    }
}
pub fn clear(fault: Fault) -> Action {
    Action::Clear { reactor: 0, fault }
}

// ---------------------------------------------------------------------------
// Conditions and checks
// ---------------------------------------------------------------------------

/// The state of a script as [`script_is`] tests it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScriptIs {
    Active,
    Inactive,
    /// Active, and its last run failed (`ScriptStatus::last_error` is set).
    LastRunFailed,
}

pub(crate) type CondFn = Arc<dyn Fn(&CondCtx<'_>) -> bool + Send + Sync>;

/// A predicate over what the rig can observe.
#[derive(Clone)]
pub enum Cond {
    /// `reactor` is the index the closure sees as `CondCtx::reactor`.
    Leaf {
        reactor: usize,
        label: String,
        test: CondFn,
    },
    /// A (script or system) event occurred in the evaluated time window.
    Event {
        reactor: usize,
        name: String,
    },
    Not(Box<Cond>),
    All(Vec<Cond>),
    Any(Vec<Cond>),
}

impl fmt::Debug for Cond {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.label())
    }
}

impl Cond {
    pub fn label(&self) -> String {
        match self {
            Cond::Leaf { label, .. } => label.clone(),
            Cond::Event { name, .. } => format!("event {name}"),
            Cond::Not(c) => format!("not ({})", c.label()),
            Cond::All(v) => v
                .iter()
                .map(|c| format!("({})", c.label()))
                .collect::<Vec<_>>()
                .join(" and "),
            Cond::Any(v) => v
                .iter()
                .map(|c| format!("({})", c.label()))
                .collect::<Vec<_>>()
                .join(" or "),
        }
    }

    /// The same condition on another reactor (default 0).
    pub fn on(self, r: usize) -> Cond {
        match self {
            Cond::Leaf { label, test, .. } => Cond::Leaf {
                reactor: r,
                label,
                test,
            },
            Cond::Event { name, .. } => Cond::Event { reactor: r, name },
            Cond::Not(c) => Cond::Not(Box::new(c.on(r))),
            Cond::All(v) => Cond::All(v.into_iter().map(|c| c.on(r)).collect()),
            Cond::Any(v) => Cond::Any(v.into_iter().map(|c| c.on(r)).collect()),
        }
    }

    pub fn and(self, other: Cond) -> Cond {
        Cond::All(vec![self, other])
    }
    pub fn or(self, other: Cond) -> Cond {
        Cond::Any(vec![self, other])
    }
    pub fn negate(self) -> Cond {
        Cond::Not(Box::new(self))
    }
}

/// A custom condition; the closure reads `CondCtx::reactor`'s data through
/// the accessors (`cx.var(cx.reactor, ..)`).
pub fn cond(label: &str, f: impl Fn(&CondCtx<'_>) -> bool + Send + Sync + 'static) -> Cond {
    Cond::Leaf {
        reactor: 0,
        label: label.to_string(),
        test: Arc::new(f),
    }
}

/// A variable equals a value (numbers compare as `f64`, within 1e-9).
pub fn var_eq(name: &str, value: impl Into<Value>) -> Cond {
    let v: Value = value.into();
    let n = name.to_string();
    cond(&format!("{name} == {v}"), move |cx| {
        match cx.var(cx.reactor, &n) {
            Some(a) => match (a.as_f64(), v.as_f64()) {
                (Some(x), Some(y)) => (x - y).abs() <= 1e-9,
                _ => *a == v,
            },
            None => false,
        }
    })
}
pub fn var_true(name: &str) -> Cond {
    var_eq(name, true)
}
pub fn var_ge(name: &str, x: f64) -> Cond {
    let n = name.to_string();
    cond(&format!("{name} >= {x}"), move |cx| {
        cx.var_f64(cx.reactor, &n).is_some_and(|v| v >= x)
    })
}
pub fn var_le(name: &str, x: f64) -> Cond {
    let n = name.to_string();
    cond(&format!("{name} <= {x}"), move |cx| {
        cx.var_f64(cx.reactor, &n).is_some_and(|v| v <= x)
    })
}
pub fn var_between(name: &str, lo: f64, hi: f64) -> Cond {
    let n = name.to_string();
    cond(&format!("{lo} <= {name} <= {hi}"), move |cx| {
        cx.var_f64(cx.reactor, &n)
            .is_some_and(|v| v >= lo && v <= hi)
    })
}
/// An event record occurred: a system event (`script_deactivated`,
/// `device_unavailable`, ...) or a script event derived from the records
/// (`od.measured`, see `observe::derived_events`). In `expect_within` the
/// window starts at the expectation; in `never` / `always` it is the time
/// since the previous observation.
pub fn event(name: &str) -> Cond {
    Cond::Event {
        reactor: 0,
        name: name.to_string(),
    }
}
pub fn run_joined() -> Cond {
    cond("run joined", |cx| {
        cx.reactor_obs(cx.reactor)
            .is_some_and(|o| o.status.run_state == chibio_api::control::RunState::Running)
    })
}
pub fn script_is(name: &str, is: ScriptIs) -> Cond {
    let n = name.to_string();
    cond(&format!("script {name} is {is:?}"), move |cx| {
        use chibio_api::control::ScriptState as S;
        cx.reactor_obs(cx.reactor).is_some_and(|o| {
            o.status.scripts.iter().any(|s| {
                s.name == n
                    && match is {
                        ScriptIs::Active => matches!(s.state, S::Idle | S::InHandler { .. }),
                        ScriptIs::Inactive => matches!(s.state, S::Inactive | S::Loaded),
                        ScriptIs::LastRunFailed => {
                            matches!(s.state, S::Idle | S::InHandler { .. }) && s.last_error.is_some()
                        }
                    }
            })
        })
    })
}
/// The true (simulator) vial temperature is within `[lo, hi]` °C.
pub fn truth_temp_between(lo: f64, hi: f64) -> Cond {
    cond(&format!("true temperature in [{lo}, {hi}]"), move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.truth.as_ref())
            .is_some_and(|t| t.temp_c >= lo && t.temp_c <= hi)
    })
}
/// The true culture density is within `[lo, hi]`.
pub fn truth_od_between(lo: f64, hi: f64) -> Cond {
    cond(&format!("true OD in [{lo}, {hi}]"), move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.truth.as_ref())
            .is_some_and(|t| t.od >= lo && t.od <= hi)
    })
}
/// A raw resource (`heater`, `stir`, `uv`, `laser`, `led_a`, `pump1`, ...) is
/// really off (simulator truth).
pub fn truth_off(resource: &str) -> Cond {
    let n = resource.to_string();
    cond(&format!("{resource} is off (truth)"), move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.truth.as_ref())
            .is_some_and(|t| t.is_off(&n))
    })
}
pub fn truth_pump_on(p: PumpId) -> Cond {
    cond(&format!("{p:?} is running (truth)"), move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.truth.as_ref())
            .is_some_and(|t| t.pumps[p as usize] != chibio_api::backend::PumpDrive::Off)
    })
}

/// A check over time (docs/FAULT-TEST-PLAN.md §6.1).
#[derive(Clone, Debug)]
pub enum Check {
    /// The condition holds at some observation within the given time from
    /// the step's time.
    Within(Duration, Cond),
    /// The condition never holds in the window.
    Never(Cond),
    /// The condition holds at every observation in the window.
    Always(Cond),
}

pub fn expect_within(d: Duration, c: Cond) -> Check {
    Check::Within(d, c)
}
pub fn never(c: Cond) -> Check {
    Check::Never(c)
}
pub fn always(c: Cond) -> Check {
    Check::Always(c)
}

/// What [`Scenario::at`] accepts.
#[derive(Clone, Debug)]
pub enum Step {
    Act(Action),
    Chk(Check),
}
impl From<Action> for Step {
    fn from(a: Action) -> Self {
        Step::Act(a)
    }
}
impl From<Check> for Step {
    fn from(c: Check) -> Self {
        Step::Chk(c)
    }
}

// ---------------------------------------------------------------------------
// Allowances
// ---------------------------------------------------------------------------

/// What V7 finds: in the log, a script's failed run or its `log_error`
/// line; in the records, an involuntary `script_deactivated`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Allowed {
    /// A failed handler run (target `script_failure`).
    ScriptFailure,
    /// A script's `log_error` line.
    ErrorLog,
    /// An event record of this name.
    Event(String),
}

/// Waives V7 for what matches: of kind `kind` (any kind if `None`), and
/// whose text contains `contains` (if set). The text of a log line is
/// `script=<name> <message>` (the failure's message says "handler failed:
/// …"), of an event its name and data.
#[derive(Clone, Debug, Default)]
pub struct Allow {
    pub kind: Option<Allowed>,
    pub contains: Option<String>,
}

impl Allow {
    /// Whether this allowance covers a finding of `kind` with `text`.
    pub fn covers(&self, kind: &Allowed, text: &str) -> bool {
        self.kind.as_ref().is_none_or(|k| k == kind) && self.contains.as_deref().is_none_or(|c| text.contains(c))
    }
}

/// Error logs (`log_error`) of scripts whose message contains `text` are expected.
pub fn log_errors(text: &str) -> Allow {
    Allow {
        kind: Some(Allowed::ErrorLog),
        contains: Some(text.to_string()),
    }
}
/// Failed runs whose message contains `text` are expected.
pub fn script_failures(text: &str) -> Allow {
    Allow {
        kind: Some(Allowed::ScriptFailure),
        contains: Some(text.to_string()),
    }
}
/// Anything V7 finds (failed runs, error logs, involuntary deactivations)
/// containing `text` is expected.
pub fn script_errors(text: &str) -> Allow {
    Allow {
        kind: None,
        contains: Some(text.to_string()),
    }
}
/// An event of this name is expected, whatever its data.
pub fn allow_event(name: &str) -> Allow {
    Allow {
        kind: Some(Allowed::Event(name.to_string())),
        contains: None,
    }
}

// ---------------------------------------------------------------------------
// The scenario
// ---------------------------------------------------------------------------

/// The standard scripts of a running culture, besides the thermostat.
pub const CULTURE: [&str; 3] = ["chemostat", "od", "turbidostat"];

/// Which scripts the reactors load.
#[derive(Clone, Debug)]
pub enum Scripts {
    /// The standard scripts: thermostat, chemostat, od, turbidostat.
    Std,
    /// Inline sources `(name, code)`.
    Inline(Vec<(String, String)>),
    /// No scripts (joined, manual outputs only).
    None,
}

/// Extra range for an exported variable on top of its declared one (V8), e.g.
/// `chemostat.pump1_rate` in `[0, 5]` in turbidostat mode.
#[derive(Clone, Debug)]
pub struct Bound {
    pub name: String,
    pub lo: f64,
    pub hi: f64,
}

/// Thresholds of the continuous checks.
#[derive(Clone, Debug)]
pub struct CheckConfig {
    /// A violating state shorter than this is not reported (V2, V3, V5:
    /// the HAL's own tick).
    pub grace_s: f64,
    /// V6: outputs of a switched-off script are 0 within this time.
    pub zero_within_s: f64,
    /// Nominal cycle period (V10, V13).
    pub cycle_period_s: f64,
    /// Tolerated deviation of a cycle period (V13: 2 s).
    pub cycle_tol_s: f64,
    /// V10: how long after the last fault the system gets to recover
    /// (thermalized again). Shorter scenarios do not evaluate V10.
    pub recovery_window_s: f64,
}

impl Default for CheckConfig {
    fn default() -> Self {
        CheckConfig {
            grace_s: 2.0,
            zero_within_s: 2.0,
            cycle_period_s: 60.0,
            cycle_tol_s: 2.0,
            recovery_window_s: 900.0,
        }
    }
}

/// A scenario: set-up, a timeline of actions and checks, waivers.
#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: String,
    pub seed: u64,
    pub reactors: usize,
    pub scripts: Scripts,
    /// Variables written right after joining, before the preamble.
    pub presets: Vec<Action>,
    /// Initial true vial temperature (°C); `None`: ambient.
    pub initial_temp_c: Option<f64>,
    /// Run the thermostat and the OD calibration before t = 0 (all reactors).
    pub calibrate: bool,
    /// True OD set at t = 0 (after the calibration).
    pub initial_od: Option<f64>,
    /// Doubling time (min) of a thin culture at 37 °C; `None`: the simulator's.
    pub doubling_time_min: Option<f64>,
    /// Scripts switched on at t = 0.
    pub active: Vec<String>,
    pub steps: Vec<(Duration, Step)>,
    /// `never` / `always` windows: (from, to, check).
    pub windows: Vec<(Duration, Option<Duration>, Check)>,
    pub duration: Duration,
    pub allows: Vec<Allow>,
    pub waived: Vec<Inv>,
    pub bounds: Vec<Bound>,
    pub check: CheckConfig,
    /// Interval of the continuous checks (virtual time).
    pub check_interval: Duration,
    /// Coordinator's HAL poll interval.
    pub poll: Duration,
    /// Run the HAL's watchdog and the simulator's power model (the reactors
    /// lose power when the HAL stops toggling): needed for the HAL's
    /// controlled power cycle. In-process rig only; slower.
    pub watchdog_power_model: bool,
}

impl Scenario {
    pub fn new(name: &str) -> Scenario {
        Scenario {
            name: name.to_string(),
            seed: 7,
            reactors: 1,
            scripts: Scripts::Std,
            presets: Vec::new(),
            initial_temp_c: None,
            calibrate: false,
            initial_od: None,
            doubling_time_min: None,
            active: Vec::new(),
            steps: Vec::new(),
            windows: Vec::new(),
            duration: mins(10.0),
            allows: Vec::new(),
            waived: Vec::new(),
            bounds: Vec::new(),
            check: CheckConfig::default(),
            check_interval: secs(1.0),
            poll: secs(2.0),
            watchdog_power_model: false,
        }
    }

    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }
    pub fn reactors(mut self, n: usize) -> Self {
        self.reactors = n;
        self
    }
    pub fn scripts(mut self, s: Scripts) -> Self {
        self.scripts = s;
        self
    }
    /// Writes a variable after joining, before anything is activated (on
    /// every reactor).
    pub fn set(mut self, name: &str, value: impl Into<Value>) -> Self {
        self.presets.push(set(name, value));
        self
    }
    /// Initial true vial temperature of every reactor (saves the cold start).
    pub fn initial_temp(mut self, c: f64) -> Self {
        self.initial_temp_c = Some(c);
        self
    }
    /// Before t = 0: switch the thermostat and the OD calibration on, wait
    /// until the calibration is done (fast settings: 3 readings 6 s apart).
    /// The vial is blank (OD 0) during it.
    pub fn calibrated(mut self) -> Self {
        self.calibrate = true;
        self
    }
    /// True OD at t = 0 (inoculation, after the calibration).
    pub fn od(mut self, od: f64) -> Self {
        self.initial_od = Some(od);
        self
    }
    /// Doubling time (min) of a thin culture at 37 °C.
    pub fn doubling_time(mut self, min: f64) -> Self {
        self.doubling_time_min = Some(min);
        self
    }
    /// Scripts switched on at t = 0 (the thermostat stays on after the
    /// calibration; list it only if `calibrated()` was not used).
    pub fn active(mut self, scripts: &[&str]) -> Self {
        self.active = scripts.iter().map(|s| s.to_string()).collect();
        self
    }
    /// An action or a check at a time. A `never` / `always` check runs from
    /// there to the end.
    pub fn at(mut self, t: Duration, step: impl Into<Step>) -> Self {
        match step.into() {
            Step::Chk(c @ (Check::Never(_) | Check::Always(_))) => self.windows.push((t, None, c)),
            s => self.steps.push((t, s)),
        }
        self
    }
    /// A `never` / `always` check in a time window.
    pub fn during(mut self, r: Range<Duration>, check: Check) -> Self {
        self.windows.push((r.start, Some(r.end), check));
        self
    }
    pub fn run_for(mut self, d: Duration) -> Self {
        self.duration = d;
        self
    }
    /// Waives V7 for matching events.
    pub fn allow(mut self, a: Allow) -> Self {
        self.allows.push(a);
        self
    }
    /// Waives a whole invariant for this scenario (say why in a comment).
    pub fn waive(mut self, inv: Inv) -> Self {
        self.waived.push(inv);
        self
    }
    /// V8: an extra range for a variable.
    pub fn bound(mut self, name: &str, lo: f64, hi: f64) -> Self {
        self.bounds.push(Bound {
            name: name.to_string(),
            lo,
            hi,
        });
        self
    }
    pub fn check_config(mut self, c: CheckConfig) -> Self {
        self.check = c;
        self
    }
    pub fn check_interval(mut self, d: Duration) -> Self {
        self.check_interval = d;
        self
    }
    pub fn poll(mut self, d: Duration) -> Self {
        self.poll = d;
        self
    }
    /// Runs the HAL's watchdog with the simulator's power model.
    pub fn watchdog_power_model(mut self, on: bool) -> Self {
        self.watchdog_power_model = on;
        self
    }
}
