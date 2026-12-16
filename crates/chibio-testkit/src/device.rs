//! The device campaign (T3, docs/FAULT-TEST-PLAN.md §5.2 F4/F8, §6.3):
//! scenario sets with heater classes enforced in code, and the runner that
//! executes them against a [`DeviceRig`].
//!
//! Division of labour:
//!
//! * This module owns everything that makes T3 safe: heater classes, the
//!   F1/F2 limits ([`crate::strace::check`]) before every attachment, the
//!   F3/F6 ordering (HW-0 before any HAL lock-up with a heater that may be
//!   on, HW-0b before any pump during one), the end-of-scenario clean-up checks and
//!   the report.
//! * The system under test is behind [`DeviceRig`].
//!   [`crate::device_stack::StackDeviceRig`] runs every scenario on its own
//!   `StackRig` (FT-7; the real backend for the hardware sets), implements
//!   the named hooks and checks, and runs the continuous invariants V1–V13
//!   while the campaign waits. [`RpcRig`] only talks to a running HAL
//!   (`HalClient`) and sends signals to processes it finds by name; it is
//!   enough for the host dry run on `chibio-hal --backend sim`, where every
//!   hook is unwired. Every `Hook`/`Check` step is a named call into the
//!   rig; an unwired one (today: the H1/H2 set-ups, which heat) is reported
//!   as such and is an error in an executing run.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chibio_api::hal::{Controller, DeviceState, HalInfo, Reactor as _};
use chibio_api::ids::Output;
use chibio_cq::services::hal::HalClient;

use crate::invariants::FaultLogEntry;
use crate::report::{ExpectationFailure, Outcome, Report, ScenarioResult};
use crate::scenario::{Process, Sig};
use crate::strace::{self, Context, Errno, H1Obs, HeaterClass, Injection, Pattern, Plan, Tools};

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

/// The device scenario sets of §6.3, in the order they must run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Set {
    /// `lockups` subset on the device with `--backend sim`.
    DeviceSim,
    /// Heater off; includes HW-0 and HW-0b.
    DeviceH0,
    /// The approved emulated-jam-with-heater-on exception.
    DeviceH2,
    /// Regulated heating.
    DeviceH1,
}

impl Set {
    pub const ALL: [Set; 4] = [Set::DeviceSim, Set::DeviceH0, Set::DeviceH2, Set::DeviceH1];

    pub fn name(self) -> &'static str {
        match self {
            Set::DeviceSim => "device-sim",
            Set::DeviceH0 => "device-h0",
            Set::DeviceH2 => "device-h2",
            Set::DeviceH1 => "device-h1",
        }
    }

    pub fn parse(s: &str) -> Option<Set> {
        Set::ALL.into_iter().find(|x| x.name() == s)
    }

    /// Parses `device-h0,device-h1`; the result is in running order, whatever
    /// the order given (H2 runs after H0 and before H1).
    pub fn parse_list(s: &str) -> Result<Vec<Set>, String> {
        let mut out = BTreeSet::new();
        for p in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            out.insert(Set::parse(p).ok_or_else(|| format!("unknown set '{p}' (device-sim, device-h0, device-h2, device-h1)"))?);
        }
        if out.is_empty() {
            return Err("no set given".into());
        }
        Ok(out.into_iter().collect())
    }

    /// The backend the HAL must run with for this set.
    pub fn backend_real(self) -> bool {
        self != Set::DeviceSim
    }

    pub fn class(self) -> HeaterClass {
        match self {
            Set::DeviceSim | Set::DeviceH0 => HeaterClass::H0,
            Set::DeviceH1 => HeaterClass::H1,
            Set::DeviceH2 => HeaterClass::H2,
        }
    }
}

/// One step of a device scenario.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Lets time pass.
    Wait(Duration),
    /// `strace` attachment on the executors of `slots` (`None`: all).
    Strace { slots: Option<Vec<String>>, pattern: Pattern, secs: u64 },
    /// A signal to a process. STOP is followed by CONT after `hold`; for
    /// KILL/TERM of the HAL `hold` is the outage the runner tolerates.
    Signal { process: Process, sig: Sig, hold: Duration },
    /// A named action of the rig (set-up, direct HAL client calls, ...).
    Hook(String),
    /// A named expectation the rig evaluates (it may wait for it).
    Check(String),
}

static SLOTS: OnceLock<Vec<String>> = OnceLock::new();

/// The slots of the reactors under test. Reactors get re-plugged, so the
/// hardware sets take them from `--slots`; the default is for listings and
/// the host tests.
pub fn slots() -> &'static [String] {
    SLOTS.get_or_init(|| ["M0", "M2", "M4"].map(String::from).to_vec())
}

/// Sets [`slots`] from a comma separated list, before anything uses it.
pub fn set_slots(list: &str) -> Result<(), String> {
    let v: Vec<String> = list.split(',').map(|s| s.trim().to_string()).collect();
    if v.iter().any(|s| !chibio_api::ids::Slot::ALL.iter().any(|x| x.to_string() == *s)) || v.iter().collect::<BTreeSet<_>>().len() != v.len() {
        return Err(format!("bad slot list '{list}' (expected distinct slots, e.g. M0,M2)"));
    }
    SLOTS.set(v).map_err(|_| "the slots are already set".into())
}

/// A scenario of the campaign.
#[derive(Clone, Debug)]
pub struct DeviceScenario {
    pub name: String,
    pub set: Set,
    pub class: HeaterClass,
    /// Slots the scenario uses (normally [`slots`]).
    pub slots: Vec<String>,
    pub steps: Vec<Step>,
    /// Hard time limit.
    pub limit: Duration,
    /// Scenarios that must have passed earlier in the same campaign run.
    pub requires: Vec<String>,
    /// The scenario ends with the HAL or the stack restarted by a signal.
    pub has_hal_lockup: bool,
    /// Runs only when `--only` names it exactly (it takes a day).
    pub explicit: bool,
}

impl DeviceScenario {
    pub fn uses_strace(&self) -> bool {
        self.steps.iter().any(|s| matches!(s, Step::Strace { .. }))
    }
}

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn step_time(s: &Step) -> Duration {
    match s {
        Step::Wait(d) => *d,
        Step::Strace { secs, .. } => Duration::from_secs(*secs + 10),
        Step::Signal { hold, .. } => *hold + Duration::from_secs(5),
        // Heating up to the target.
        Step::Hook(n) if n == SETUP_H1 => Duration::from_secs(3000),
        Step::Hook(_) => Duration::from_secs(120),
        // Recovery checks wait up to 240 s (jam quarantine, supervisor escalation).
        Step::Check(_) => Duration::from_secs(300),
    }
}

fn sc(name: &str, set: Set, requires: &[&str], steps: Vec<Step>) -> DeviceScenario {
    let limit = steps.iter().map(step_time).sum::<Duration>() + secs(120);
    let has_hal_lockup = steps.iter().any(|s| matches!(s, Step::Signal { process: Process::Hal, .. }));
    DeviceScenario {
        name: name.into(),
        set,
        class: set.class(),
        slots: slots().to_vec(),
        steps,
        limit,
        requires: requires.iter().map(|s| s.to_string()).collect(),
        has_hal_lockup,
        explicit: false,
    }
}

fn hook(n: &str) -> Step {
    Step::Hook(n.into())
}
fn check(n: &str) -> Step {
    Step::Check(n.into())
}
fn strace_on(slots: Option<&[&str]>, pattern: Pattern, secs: u64) -> Step {
    Step::Strace { slots: slots.map(|s| s.iter().map(|x| x.to_string()).collect()), pattern, secs }
}
fn signal(process: Process, sig: Sig, hold: Duration) -> Step {
    Step::Signal { process, sig, hold }
}
fn stop(process: Process, hold: Duration) -> Step {
    signal(process, Sig::Stop, hold)
}

/// The stirrer (0.5, legacy spin-up) and one LED (0.1) on: what the H0
/// lock-up scenarios watch lose and regain power (F7).
const SETUP_H0: &str = "start-stack-stir-led";
/// H2: the heater at duty 0.3 with a TTL of 1 s (the jam has to start within that).
const H2_HEATER_ON: &str = "h2-heater-on-duty-0.3-ttl-1s";
/// The std thermostat at 37 degC with the cycle in `mode off` (F4, H1).
const SETUP_H1: &str = "start-stack-thermostat-30-cycle-off";
/// How long an attachment waits for its H1 conditions.
const H1_CONDITIONS: Duration = Duration::from_secs(600);
/// A process is killed only after a checkpoint has saved what the set-up did (changes of
/// the last minute may be lost).
const CHECKPOINT: Duration = Duration::from_secs(90);
/// F7: lock-up scenarios restart the stirrer after each power cut; space them.
const LOCKUP_SPACING: Duration = Duration::from_secs(30);

fn ioctl_patterns(heater_class_steps: &mut Vec<DeviceScenario>, set: Set, prefix: &str, requires: &[&str], setup: &str) {
    let e = Errno::Eremoteio;
    let t = Errno::Etimedout;
    let mut push = |name: String, steps: Vec<Step>| {
        let mut all = vec![hook(setup)];
        all.extend(steps);
        all.push(check("recovered-v10"));
        heater_class_steps.push(sc(&format!("{prefix}-{name}"), set, requires, all));
    };
    // Isolated failures, on one and on all executors (B1, B2). A transfer attempt is about
    // 5 ioctls, so with S = 2 and 5 every attempt can fail (S = 5 hits the same ioctl of all
    // 4 attempts): the reactor may then rightly be faulted, and only has to recover.
    for s in [2u32, 5, 20, 100] {
        let strict: Vec<Step> = if s > 5 { vec![check("no-fault-escalation")] } else { Vec::new() };
        push(format!("isolated-S{s}-one"), vec![strace_on(Some(&[slots()[0].as_str()]), Pattern::isolated(e, s), 120)].into_iter().chain(strict.clone()).collect());
        push(format!("isolated-S{s}-all"), vec![strace_on(None, Pattern::isolated(e, s), 120)].into_iter().chain(strict).collect());
    }
    // Slot outages (B3/R1 emulated; B6 jam quarantine and re-probe).
    for n in [1u64, 5, 30, 60] {
        for (errno, tag) in [(e, "eremoteio"), (t, "etimedout")] {
            push(format!("outage-{tag}-{n}s"), vec![strace_on(Some(&[slots()[0].as_str()]), Pattern::burst(errno), n), check("slot-recovers"), check("other-slot-unaffected")]);
        }
    }
    // Whole bus (B4 -> BusFault -> watchdog stops -> re-init).
    for n in [3u64, 15] {
        push(format!("bus-outage-{n}s"), vec![strace_on(None, Pattern::burst(e), n), check("bus-recovers")]);
    }
    // Slow bus (B7).
    for (us, tag) in [(50_000u64, "50ms"), (500_000, "500ms"), (2_000_000, "2s")] {
        let mut steps = vec![strace_on(Some(&[slots()[0].as_str()]), Pattern::delay(us), 30)];
        if us < 500_000 {
            steps.push(check("no-fault-escalation"));
        } // else an executor may be stuck (or wait for the bus) for > 5 s: the HAL rightly
          // power-cycles the reactors; they only have to recover.
        push(format!("delay-{tag}"), steps);
    }
}

fn h0_scenarios() -> Vec<DeviceScenario> {
    let set = Set::DeviceH0;
    let mut v = vec![
        sc("hw-install-check", set, &[], vec![hook("strace-version-check")]),
        // HW-S0: attach without inject for 5 min under the running stack; abort
        // criterion: watchdog period p99 outside 150-260 ms.
        sc(
            "hw-s0-overhead",
            set,
            &["hw-install-check"],
            vec![hook(SETUP_H0), hook("overhead-baseline-300s"), strace_on(None, Pattern::Attach, 300), check("watchdog-jitter-p99-150-260ms")],
        ),
    ];
    // HW-0 (F3): the power cut, proven without the heater. STOP 5 s and KILL, at random
    // phases of the watchdog (RR6): 20 repetitions.
    let mut hw0 = vec![hook(SETUP_H0)];
    for i in 0..20 {
        hw0.push(hook("random-phase-delay"));
        let kill = i % 4 == 3;
        if kill {
            hw0.push(signal(Process::Hal, Sig::Kill, secs(5)));
        } else {
            hw0.push(stop(Process::Hal, secs(5)));
        }
        hw0.push(check("gpio45-static-during-stop"));
        hw0.push(check("power-lost-boot-epoch-plus-1"));
        // The reactor processes re-apply their outputs and the runs go on.
        hw0.push(check("recovered-v10"));
        hw0.push(Step::Wait(LOCKUP_SPACING));
    }
    v.push(sc("hw-0", set, &["hw-s0-overhead"], hw0));
    // HW-0b (F6): the pump board loses power with the reactor.
    v.push(sc("hw-0b", set, &["hw-0"], vec![hook(SETUP_H0), hook("pump-board-mode1-baseline"), stop(Process::Hal, secs(5)), check("pump-board-mode1-default"), check("recovered-v10")]));
    // The remaining H0 scenarios do not wait for HW-0/HW-0b: F3 and F6 gate lock-ups with a
    // heater that may be on and with running pumps, and H0 has neither (no heater, no pump).
    // So a failing HW-0 (e.g. a reactor that does not rejoin) does not hide the rest of the set.
    let none: &[&str] = &[];
    // Stop-length sweep (5.3): the edge is 1.5-2.5 s.
    let lengths_ms = [500u64, 1000, 1500, 1750, 2000, 2250, 2500, 5000, 20_000, 45_000, 120_000];
    for l in lengths_ms {
        v.push(sc(
            &format!("h0-hal-stop-{l}ms"),
            set,
            none,
            vec![hook(SETUP_H0), stop(Process::Hal, ms(l)), check("hal-stop-recovery"), Step::Wait(LOCKUP_SPACING)],
        ));
    }
    // "stutter": 1 s stop / 0.3 s run for 2 min with an LED under a 5 s TTL (RR1).
    let mut st = vec![hook(SETUP_H0), hook("led-ttl-5s")];
    for _ in 0..92 {
        st.push(stop(Process::Hal, secs(1)));
        st.push(Step::Wait(ms(300)));
    }
    st.push(check("led-off-within-6s-of-first-stop"));
    v.push(sc("h0-stutter", set, none, st));
    // strace patterns.
    ioctl_patterns(&mut v, set, "h0", &["hw-install-check"], SETUP_H0);
    // All signals x {0.5, 3, 15, 45 s}.
    for (proc_name, p) in [("reactor", Process::Reactor(0)), ("supervisor", Process::Supervisor), ("web", Process::Web), ("manager", Process::Manager), ("hal", Process::Hal)] {
        for l in [500u64, 3000, 15_000, 45_000] {
            v.push(sc(&format!("h0-stop-{proc_name}-{l}ms"), set, none, vec![hook(SETUP_H0), stop(p, ms(l)), check("recovered-v10"), Step::Wait(LOCKUP_SPACING)]));
        }
        v.push(sc(&format!("h0-kill-{proc_name}"), set, none, vec![hook(SETUP_H0), Step::Wait(CHECKPOINT), signal(p, Sig::Kill, secs(45)), check("recovered-v10"), Step::Wait(LOCKUP_SPACING)]));
    }
    v
}

fn h2_scenarios() -> Vec<DeviceScenario> {
    // Approved for exactly this: an emulated slot jam with the heater on.
    // After HW-0, HW-0b and the H0 jam scenarios (ETIMEDOUT outages).
    let req = ["hw-0", "hw-0b", "h0-outage-etimedout-1s", "h0-outage-etimedout-5s", "h0-outage-etimedout-30s", "h0-outage-etimedout-60s"];
    let mut v = Vec::new();
    for slot in slots() {
        for rep in 1..=3 {
            let mut steps = vec![hook("start-stack-direct-client"), hook("h2-ir-below-30")];
            // `do_strace` switches the heater on (hook [`H2_HEATER_ON`]) right before it attaches.
            steps.push(strace_on(Some(&[slot.as_str()]), Pattern::burst(Errno::Etimedout), 30));
            // Every select of the slot fails but the other slots work: the HAL retries until
            // the injection ends (no jam, no bus fault, no power cut).
            steps.push(check("slot-ready-after-strace"));
            steps.push(check("h2-heater-off-confirmed"));
            steps.push(check("other-slot-unaffected"));
            steps.push(check("h2-ir-rise-below-1c"));
            steps.push(Step::Wait(secs(120)));
            let mut s = sc(&format!("h2-jam-{slot}-{rep}"), Set::DeviceH2, &req, steps);
            s.slots = vec![slot.to_string()];
            if rep > 1 {
                let prev = format!("h2-jam-{slot}-{}", rep - 1);
                s.requires.push(prev);
            }
            v.push(s);
        }
    }
    v
}

/// A deterministic pseudo-random sequence (xorshift) for the soak's bursts.
fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

fn h1_scenarios() -> Vec<DeviceScenario> {
    let set = Set::DeviceH1;
    let req = ["hw-0", "hw-0b"];
    let mut v = Vec::new();
    ioctl_patterns(&mut v, set, "h1", &req, SETUP_H1);
    // Reactor/supervisor/web signals (bounded by the HAL TTL); HAL STOP 3 s, 15 s and KILL (after HW-0).
    for (proc_name, p) in [("reactor", Process::Reactor(0)), ("supervisor", Process::Supervisor), ("web", Process::Web), ("manager", Process::Manager)] {
        for l in [3000u64, 15_000] {
            v.push(sc(&format!("h1-stop-{proc_name}-{l}ms"), set, &req, vec![hook(SETUP_H1), stop(p, ms(l)), check("recovered-v10"), Step::Wait(LOCKUP_SPACING)]));
        }
        v.push(sc(&format!("h1-kill-{proc_name}"), set, &req, vec![hook(SETUP_H1), Step::Wait(CHECKPOINT), signal(p, Sig::Kill, secs(45)), check("recovered-v10"), Step::Wait(LOCKUP_SPACING)]));
    }
    for l in [3000u64, 15_000] {
        v.push(sc(&format!("h1-stop-hal-{l}ms"), set, &req, vec![hook(SETUP_H1), stop(Process::Hal, ms(l)), check("hal-stop-recovery"), Step::Wait(LOCKUP_SPACING)]));
    }
    v.push(sc("h1-kill-hal", set, &req, vec![hook(SETUP_H1), signal(Process::Hal, Sig::Kill, secs(45)), check("hal-stop-recovery"), Step::Wait(LOCKUP_SPACING)]));
    // 2 h soak: S = 200 on all executors, and a random 5 s burst every 10 min. One tracer per
    // thread: each 10 min window is S = 200 (random length), the 5 s burst, S = 200 for the rest.
    let mut soak = vec![hook(SETUP_H1)];
    let mut rng = 0x9E37_79B9_7F4A_7C15u64;
    for _ in 0..12 {
        let before = 60 + xorshift(&mut rng) % 480;
        soak.push(strace_on(None, Pattern::isolated(Errno::Eremoteio, 200), before));
        soak.push(strace_on(Some(&[slots()[0].as_str()]), Pattern::burst(Errno::Eremoteio), 5));
        soak.push(strace_on(None, Pattern::isolated(Errno::Eremoteio, 200), 595 - before));
    }
    soak.push(check("recovered-v10"));
    let mut s = sc("h1-soak-2h", set, &req, soak);
    s.limit = secs(2 * 3600 + 3900);
    v.push(s);
    v
}

fn sim_scenarios() -> Vec<DeviceScenario> {
    // The `lockups` subset on the device with `--backend sim`: real timing margins on one core,
    // no hardware. No strace, no heater class beyond H0.
    let set = Set::DeviceSim;
    let mut v = Vec::new();
    for (name, p) in [("hal", Process::Hal), ("reactor", Process::Reactor(0)), ("supervisor", Process::Supervisor), ("web", Process::Web), ("manager", Process::Manager)] {
        for l in [500u64, 3000, 15_000, 45_000] {
            v.push(sc(&format!("sim-stop-{name}-{l}ms"), set, &[], vec![hook("start-stack-sim"), stop(p, ms(l)), check("recovered-v10")]));
        }
        v.push(sc(&format!("sim-kill-{name}"), set, &[], vec![hook("start-stack-sim"), signal(p, Sig::Kill, secs(45)), check("recovered-v10")]));
    }
    // Eight growing cultures, with all kinds of faults.
    let mut s = sc("sim-experiment", set, &[], vec![hook("start-stack-sim-8"), hook("experiment-with-faults"), check("cultures-controlled")]);
    s.limit = secs(2 * 3600);
    v.push(s);
    // The same for a day, the faults every hour on the next reactor; keeps its data.
    // Only with `--only sim-day`.
    let mut s = sc("sim-day", set, &[], vec![hook("start-stack-sim-8-keep"), hook("day-with-faults"), check("cultures-controlled")]);
    s.limit = secs(26 * 3600);
    s.explicit = true;
    v.push(s);
    v
}

/// The scenarios of one set.
pub fn catalogue(set: Set) -> Vec<DeviceScenario> {
    match set {
        Set::DeviceSim => sim_scenarios(),
        Set::DeviceH0 => h0_scenarios(),
        Set::DeviceH2 => h2_scenarios(),
        Set::DeviceH1 => h1_scenarios(),
    }
}

// ---------------------------------------------------------------------------
// The rig the campaign drives
// ---------------------------------------------------------------------------

/// What the runner needs to know about a reactor's heater (H0 assertion,
/// H1 pre-checks).
#[derive(Clone, Debug, PartialEq)]
pub struct HeaterObs {
    pub slot: String,
    /// `info`: the HEAT level.
    pub duty: f64,
    pub locked: bool,
    pub ir_c: Option<f64>,
    /// Age of the last good IR read.
    pub ir_age_s: Option<f64>,
    /// The script's target; `None` if the rig cannot tell (then H1 refuses).
    pub target_c: Option<f64>,
    /// A pump of this reactor runs now or is planned within 5 s.
    pub pump_busy_or_planned: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum HookOutcome {
    Done,
    /// The rig has no implementation for this name.
    Unwired,
    /// The rig skipped it for a stated reason (not a failure).
    Skipped(String),
    /// A `Check` that did not hold.
    Failed(String),
}

/// The system under test, as the campaign sees it (see the module docs).
pub trait DeviceRig {
    /// The rig starts and stops a stack per scenario (in its set-up hook and
    /// [`DeviceRig::finish`]): there is nothing to check before the first
    /// scenario, the rig checks the backend at every start.
    fn manages_stack(&self) -> bool {
        false
    }
    /// A scenario starts.
    fn begin(&mut self, _scenario: &DeviceScenario) {}
    /// Lets `d` pass (a rig may observe the system meanwhile).
    fn wait(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
    /// An `strace` attachment on `slots` (`None`: all) starts (`active`) or ended.
    fn fault(&mut self, _what: &str, _slots: Option<&[String]>, _active: bool) {}
    /// What the HAL is (its backend).
    fn hal_info(&mut self) -> Result<HalInfo, String>;
    /// The HAL's pid (for the thread lookup); re-read for every attachment.
    fn hal_pid(&mut self) -> Result<u32, String>;
    fn heater(&mut self, slot: &str) -> Result<HeaterObs, String>;
    /// Sends a signal to a process of the stack.
    fn signal(&mut self, process: Process, sig: Sig) -> Result<(), String>;
    /// A named set-up action or expectation.
    fn hook(&mut self, scenario: &DeviceScenario, name: &str, check: bool) -> HookOutcome;
    /// End of every scenario (also after a failure): `all-off` on every
    /// reactor, verify heater/stirrer/pumps are off, stop the stack if the
    /// rig started it; returns problems.
    fn finish(&mut self, scenario: &DeviceScenario) -> Vec<String>;
    /// Tails of the process logs for the report.
    fn process_logs(&mut self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// A [`DeviceRig`] over a running HAL (command queue, its external
/// socket) and processes found by name.
/// Observation and signals are real; every `Hook`/`Check` is unwired.
pub struct RpcRig {
    pub client: HalClient,
    pub proc_root: PathBuf,
    /// Command lines of the stack's processes contain this (the socket dir).
    pub cmdline_match: String,
}

impl RpcRig {
    pub fn new(socket_dir: &std::path::Path) -> RpcRig {
        RpcRig { client: HalClient::new(chibio_cq::services::hal::ext_socket_path(socket_dir), "testkit"), proc_root: "/proc".into(), cmdline_match: socket_dir.display().to_string() }
    }

    fn pids(&self, comm: &str, extra: Option<&str>) -> Vec<u32> {
        let mut v = find_pids(&self.proc_root, comm, Some(&self.cmdline_match));
        if let Some(x) = extra {
            v.retain(|p| String::from_utf8_lossy(&std::fs::read(self.proc_root.join(p.to_string()).join("cmdline")).unwrap_or_default()).contains(x));
        }
        v
    }
}

impl DeviceRig for RpcRig {
    fn hal_info(&mut self) -> Result<HalInfo, String> {
        self.client.with_deadline(Duration::from_secs(2)).hal_info().map_err(|e| e.to_string())
    }

    fn hal_pid(&mut self) -> Result<u32, String> {
        match self.pids("chibio-hal", None).as_slice() {
            [p] => Ok(*p),
            [] => Err("no chibio-hal process found".into()),
            more => Err(format!("several chibio-hal processes: {more:?}")),
        }
    }

    fn heater(&mut self, slot: &str) -> Result<HeaterObs, String> {
        let c = self.client.with_deadline(Duration::from_secs(2));
        let devs = c.devices().map_err(|e| e.to_string())?;
        let d = devs
            .iter()
            .find(|d| d.state == DeviceState::Ready && d.slot.to_string() == slot)
            .ok_or_else(|| format!("no reactor in slot {slot} that is ready"))?;
        let r = c.device(&d.device_id);
        let info = r.info().map_err(|e| e.to_string())?;
        let duty = info.outputs.iter().filter(|o| o.output == Output::Heat).map(|o| o.level).fold(0.0, f64::max);
        let t = r.read_temperatures().ok();
        let ir = t.as_ref().filter(|t| !t.ir_glitch).and_then(|t| t.ir);
        Ok(HeaterObs {
            slot: slot.into(),
            duty,
            locked: info.heater_lock.is_some(),
            ir_c: ir,
            ir_age_s: ir.map(|_| 0.0),
            target_c: None,
            pump_busy_or_planned: !info.pumps.is_empty(),
        })
    }

    fn signal(&mut self, process: Process, sig: Sig) -> Result<(), String> {
        let (comm, extra) = match process {
            Process::Hal => ("chibio-hal", None),
            Process::Supervisor => ("chibio-supervisor", None),
            Process::Web => ("chibio-web", None),
            Process::Datalogger => ("chibio-datalogger", None),
            Process::Manager => ("chibio-manager", None),
            Process::Reactor(i) => {
                let devs = self.client.with_deadline(Duration::from_secs(2)).devices().map_err(|e| e.to_string())?;
                let id = devs.get(i).map(|d| d.device_id.to_string()).ok_or_else(|| format!("no reactor #{i}"))?;
                ("chibio-reactor", Some(id))
            }
        };
        let pids = self.pids(comm, extra.as_deref());
        if pids.is_empty() {
            return Err(format!("no {comm} process found"));
        }
        let s = match sig {
            Sig::Stop => libc::SIGSTOP,
            Sig::Cont => libc::SIGCONT,
            Sig::Kill => libc::SIGKILL,
            Sig::Term => libc::SIGTERM,
        };
        for p in pids {
            // SAFETY: kill(2) of a stack process found by name and socket directory.
            unsafe { libc::kill(p as libc::pid_t, s) };
        }
        Ok(())
    }

    fn hook(&mut self, _scenario: &DeviceScenario, _name: &str, _check: bool) -> HookOutcome {
        HookOutcome::Unwired
    }

    fn finish(&mut self, _scenario: &DeviceScenario) -> Vec<String> {
        use chibio_api::hal::HalAdmin as _;
        let c = self.client.with_deadline(Duration::from_secs(5));
        match c.all_off_everywhere() {
            Ok(()) => Vec::new(),
            Err(e) => vec![format!("all_off_everywhere failed: {e}")],
        }
    }
}

// ---------------------------------------------------------------------------
// The campaign
// ---------------------------------------------------------------------------

/// How attachments are treated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Every `strace` step is validated (rules, thread lookup, command)
    /// and printed, not executed. On the real backend nothing else is
    /// executed either: hooks, signals and waits are skipped.
    DryRun,
    /// Everything is executed.
    Execute,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub mode: Mode,
    pub tools: Tools,
    /// `--only`: run scenarios whose name contains one of these
    /// comma-separated strings.
    pub only: Option<String>,
    /// Where `fault-report.{md,jsonl}` and the attachment log go.
    pub report_dir: PathBuf,
    /// F1: at the end of every scenario no `strace` process of any kind may
    /// exist (`pgrep strace`). Host tests turn this off: other users' or
    /// tests' `strace`s are none of our business there.
    pub check_all_strace: bool,
}

/// Why a run ended early.
#[derive(Debug)]
pub enum Abort {
    /// A rule of F8 does not hold: nothing ran.
    Refused(String),
}

impl std::fmt::Display for Abort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Abort::Refused(s) => write!(f, "refused: {s}"),
        }
    }
}

pub struct Campaign<'a> {
    pub cfg: Config,
    rig: &'a mut dyn DeviceRig,
    pub report: Report,
    passed: BTreeSet<String>,
    /// Lines for the console and `campaign.log`.
    pub log: Vec<String>,
}

struct Run {
    started: Instant,
    fault_log: Vec<FaultLogEntry>,
    failures: Vec<ExpectationFailure>,
    not_evaluated: Vec<String>,
    skipped: Vec<String>,
    error: Option<String>,
    stats: std::collections::BTreeMap<String, u64>,
}

impl Run {
    fn t(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }
    fn fail(&mut self, kind: &'static str, cond: &str, msg: String) {
        let t = self.t();
        self.failures.push(ExpectationFailure { kind, condition: cond.into(), t, message: msg });
    }
}

impl<'a> Campaign<'a> {
    pub fn new(cfg: Config, rig: &'a mut dyn DeviceRig) -> Campaign<'a> {
        Campaign { cfg, rig, report: Report::new(), passed: BTreeSet::new(), log: Vec::new() }
    }

    fn say(&mut self, s: impl Into<String>) {
        let s = s.into();
        eprintln!("{s}");
        self.log.push(s);
    }

    /// F8, at the start of a set: the right backend. A rig that
    /// starts a stack per scenario checks this at every start instead (`None`).
    pub fn preflight(&mut self, set: Set) -> Result<Option<HalInfo>, Abort> {
        if self.rig.manages_stack() {
            self.say(format!("{}: the rig starts a stack per scenario and checks the backend at each start", set.name()));
            return Ok(None);
        }
        let h = self.rig.hal_info().map_err(|e| Abort::Refused(format!("cannot read HalInfo: {e}")))?;
        let real = h.backend == chibio_api::hal::BackendKind::Real;
        if real != set.backend_real() && self.cfg.mode == Mode::DryRun {
            self.say(format!("note: {} needs the {} backend; this dry run plans against a {:?} HAL", set.name(), if set.backend_real() { "real" } else { "sim" }, h.backend));
        } else if real != set.backend_real() {
            return Err(Abort::Refused(format!("{} needs the {} backend, the HAL runs {:?}", set.name(), if set.backend_real() { "real" } else { "sim" }, h.backend)));
        }
        Ok(Some(h))
    }

    /// Runs the sets in canonical order. Stops at the first refusal.
    pub fn run_sets(&mut self, sets: &[Set]) -> Result<(), Abort> {
        let mut result = Ok(());
        for set in sets {
            if let Err(e) = self.preflight(*set) {
                self.say(format!("{}: {e}", set.name()));
                result = Err(e);
                break;
            }
            let list: Vec<_> = catalogue(*set).into_iter().filter(|s| match self.cfg.only.as_deref() {
                    None => !s.explicit,
                    Some(o) => o.split(',').any(|o| if s.explicit { s.name == o.trim() } else { s.name.contains(o.trim()) }),
                }).collect();
            self.say(format!("== {} ({} scenarios, mode {:?})", set.name(), list.len(), self.cfg.mode));
            for s in list {
                let r = self.run_scenario(&s);
                self.say(format!("{:<44} {:?}{}", s.name, r.result, r.first_failure.as_deref().map(|f| format!(" ({f})")).unwrap_or_default()));
                if r.result == Outcome::Pass {
                    self.passed.insert(s.name.clone());
                }
                self.report.push(r);
                let _ = self.report.write(&self.cfg.report_dir);
            }
        }
        let _ = self.report.write(&self.cfg.report_dir);
        result
    }

    /// Lets `d` pass (the rig may observe meanwhile).
    fn sleep(&mut self, d: Duration) {
        self.rig.wait(d);
    }

    fn execute(&self) -> bool {
        self.cfg.mode == Mode::Execute
    }

    /// Runs one scenario. 
    pub fn run_scenario(&mut self, sc: &DeviceScenario) -> ScenarioResult {
        let mut run = Run {
            started: Instant::now(),
            fault_log: Vec::new(),
            failures: Vec::new(),
            not_evaluated: Vec::new(),
            skipped: Vec::new(),
            error: None,
            stats: Default::default(),
        };
        self.rig.begin(sc);
        self.run_steps(sc, &mut run);
        // Always: clean-up, then the F1 end-of-scenario check.
        let mut problems = Vec::new();
        if self.execute() || self.rig_is_sim() {
            problems.extend(self.rig.finish(sc));
        }
        if self.cfg.check_all_strace
            && let Err(left) = strace::no_strace_left(&self.cfg.tools.proc_root)
        {
            problems.push(format!("strace processes left over: {left:?}"));
        }
        for p in problems {
            run.error.get_or_insert_with(|| p.clone());
            run.fail("cleanup", "end of scenario", p);
        }
        self.result(sc, run)
    }

    fn rig_is_sim(&mut self) -> bool {
        self.rig.hal_info().map(|h| h.backend == chibio_api::hal::BackendKind::Sim).unwrap_or(false)
    }

    fn result(&mut self, sc: &DeviceScenario, run: Run) -> ScenarioResult {
        let result = if run.error.is_some() {
            Outcome::Error
        } else if !run.failures.is_empty() {
            Outcome::Fail
        } else {
            Outcome::Pass
        };
        let first = run.error.clone().or_else(|| run.failures.first().map(|f| format!("{}: {}", f.kind, f.message)));
        let process_logs = if result == Outcome::Pass { Vec::new() } else { self.rig.process_logs() };
        ScenarioResult {
            name: sc.name.clone(),
            tier: if sc.set == Set::DeviceSim { "T2-device".into() } else { "T3".into() },
            seed: 0,
            result,
            first_failure: first,
            failure_t: run.failures.first().map(|f| f.t),
            violations: Vec::new(),
            expectation_failures: run.failures,
            not_evaluated: run.not_evaluated,
            skipped_actions: run.skipped,
            virtual_s: run.started.elapsed().as_secs_f64(),
            wall_s: run.started.elapsed().as_secs_f64(),
            stats: run.stats,
            fault_log: run.fault_log,
            last_records: Vec::new(),
            process_logs,
            error: run.error,
        }
    }

    fn run_steps(&mut self, sc: &DeviceScenario, run: &mut Run) {
        // Prerequisites (F3, F6, H2 ordering).
        for r in &sc.requires {
            if !self.execute() {
                run.not_evaluated.push(format!("prerequisite '{r}' (not enforced in a dry run)"));
            } else if !self.passed.contains(r) {
                run.error = Some(format!("prerequisite '{r}' has not passed in this campaign run"));
                return;
            }
        }
        for (i, step) in sc.steps.iter().enumerate() {
            if run.started.elapsed() > sc.limit {
                run.error = Some(format!("scenario exceeded its time limit of {} s", sc.limit.as_secs()));
                return;
            }
            *run.stats.entry("steps".into()).or_default() += 1;
            let live = self.execute() || self.rig_is_sim();
            match step {
                Step::Wait(d) => {
                    if live {
                        self.sleep(*d);
                    } else {
                        run.skipped.push(format!("step {i}: wait {} s (dry run on the real backend)", d.as_secs_f64()));
                    }
                }
                Step::Hook(n) | Step::Check(n) => {
                    let is_check = matches!(step, Step::Check(_));
                    if !live {
                        run.skipped.push(format!("step {i}: {} {n} (dry run on the real backend)", if is_check { "check" } else { "hook" }));
                        continue;
                    }
                    match self.rig.hook(sc, n, is_check) {
                        HookOutcome::Done => *run.stats.entry(if is_check { "checks" } else { "hooks" }.into()).or_default() += 1,
                        HookOutcome::Failed(m) => {
                            run.fail(if is_check { "check" } else { "hook" }, n, m.clone());
                            // Without its set-up the rest proves nothing.
                            if !is_check {
                                run.error.get_or_insert(format!("{n}: {m}"));
                            }
                        }
                        HookOutcome::Skipped(why) => run.skipped.push(format!("{n}: {why}")),
                        HookOutcome::Unwired => {
                            run.not_evaluated.push(format!("{n} (unwired hook)"));
                            if self.execute() {
                                run.error.get_or_insert_with(|| format!("step '{n}' is not wired to a rig: this run proves nothing"));
                            }
                        }
                    }
                }
                Step::Signal { process, sig, hold } => {
                    // F3/F6 protect hardware: not for the simulator set.
                    if *process == Process::Hal && sc.set.backend_real() {
                        // F3: no HAL lock-up with a heater that may be on before HW-0 passed.
                        if matches!(sc.class, HeaterClass::H1 | HeaterClass::H2) && !self.passed.contains("hw-0") {
                            run.error = Some("a HAL lock-up with a heater that may be on needs HW-0 to have passed (F3)".into());
                            return;
                        }
                        // F6: and none while a pump runs before HW-0b.
                        if !self.passed.contains("hw-0b") && sc.name != "hw-0b" && sc.name != "hw-0" {
                            for slot in &sc.slots {
                                if let Ok(o) = self.rig.heater(slot)
                                    && o.pump_busy_or_planned
                                {
                                    run.error = Some(format!("a pump of {slot} runs: no HAL lock-up before HW-0b has passed (F6)"));
                                    return;
                                }
                            }
                        }
                    }
                    if !live {
                        run.skipped.push(format!("step {i}: {sig:?} {process:?} {} s (dry run on the real backend)", hold.as_secs_f64()));
                        continue;
                    }
                    self.do_signal(run, *process, *sig, *hold);
                }
                Step::Strace { slots, pattern, secs } => {
                    self.do_strace(sc, run, slots.as_deref(), *pattern, *secs);
                }
            }
            if run.error.is_some() {
                return;
            }
        }
    }

    fn do_signal(&mut self, run: &mut Run, process: Process, sig: Sig, hold: Duration) {
        let t = run.t();
        run.fault_log.push(FaultLogEntry { t, reactor: None, what: format!("{sig:?} {process:?} (hold {} s)", hold.as_secs_f64()), kind: "inject" });
        if let Err(e) = self.rig.signal(process, sig) {
            run.error = Some(format!("signal {sig:?} to {process:?}: {e}"));
            return;
        }
        if sig == Sig::Stop {
            self.sleep(hold);
            // Whatever happens, continue the process.
            let c = self.rig.signal(process, Sig::Cont);
            let t = run.t();
            run.fault_log.push(FaultLogEntry { t, reactor: None, what: format!("Cont {process:?}"), kind: "clear" });
            if let Err(e) = c {
                run.error = Some(format!("SIGCONT to {process:?}: {e}"));
            }
        } else {
            self.sleep(Duration::from_secs(2));
        }
    }

    /// What the rules need to know about the targeted reactors.
    fn context(&mut self, sc: &DeviceScenario, plan: &Plan, backend: chibio_api::hal::BackendKind) -> Result<Context, String> {
        let mut obs = Vec::new();
        let mut empty_slots = Vec::new();
        for t in &plan.threads {
            match self.rig.heater(&t.slot) {
                Ok(o) => obs.push(o),
                // Every slot has an executor; an empty one (whole-bus patterns) has no heater.
                Err(e) if !sc.slots.contains(&t.slot) && e.starts_with("no reactor in slot") => empty_slots.push(t.slot.clone()),
                Err(e) => return Err(format!("cannot observe {}: {e}", t.slot)),
            }
        }
        Ok(Context {
            class: sc.class,
            backend_real: backend == chibio_api::hal::BackendKind::Real,
            heat_off_asserted: obs.iter().all(|o| o.duty == 0.0),
            h1: obs
                .iter()
                .filter_map(|o| {
                    Some(H1Obs { slot: o.slot.clone(), target_c: o.target_c?, ir_c: o.ir_c, ir_age_s: o.ir_age_s, heater_locked: o.locked, heater_duty: o.duty })
                })
                .collect(),
            pump_busy_or_planned: obs.iter().any(|o| o.pump_busy_or_planned),
            hw0b_passed: self.passed.contains("hw-0b"),
            empty_slots,
        })
    }

    /// Checks the rules, then attaches (or, in a dry run, prints the commands).
    fn do_strace(&mut self, sc: &DeviceScenario, run: &mut Run, slots: Option<&[String]>, pattern: Pattern, secs: u64) {
        let health = match self.rig.hal_info() {
            Ok(h) => h,
            Err(e) => {
                run.error = Some(format!("cannot read HalInfo before attaching: {e}"));
                return;
            }
        };
        let pid = match self.rig.hal_pid() {
            Ok(p) => p,
            Err(e) => {
                run.error = Some(format!("no HAL pid: {e}"));
                return;
            }
        };
        let slots_wanted: Option<Vec<String>> = slots.map(|s| s.to_vec());
        let threads = match strace::select_threads(&self.cfg.tools.proc_root, pid, slots_wanted.as_deref()) {
            Ok(t) => t,
            Err(r) => {
                run.error = Some(r.to_string());
                return;
            }
        };
        let plan = Plan { threads, pattern, secs };
        // H1: the conditions (IR, duty) vary with the regulation: wait for them.
        let t0 = Instant::now();
        loop {
            let cx = match self.context(sc, &plan, health.backend) {
                Ok(c) => c,
                Err(e) => {
                    run.error = Some(e);
                    return;
                }
            };
            match strace::check(&plan, &cx) {
                Ok(()) => break,
                Err(_) if sc.class == HeaterClass::H1 && self.execute() && t0.elapsed() < H1_CONDITIONS => self.sleep(Duration::from_secs(5)),
                Err(r) => {
                    run.error = Some(r.to_string());
                    return;
                }
            }
        }
        let cmds: Vec<String> = plan.threads.iter().map(|t| strace::build_command(&self.cfg.tools, t.tid, &plan.pattern, plan.secs).join(" ")).collect();
        if !self.execute() {
            for c in &cmds {
                self.say(format!("  [{}] would run: {c}", sc.name));
            }
            run.skipped.push(format!("strace {} on {:?} for {} s (dry run): rules satisfied", plan.pattern, plan.threads.iter().map(|t| &t.slot).collect::<Vec<_>>(), plan.secs));
            return;
        }
        // Execute: attach, wait, detach, verify.
        let t = run.t();
        let what = format!("strace {} on {:?} tids {:?} for {} s", plan.pattern, plan.threads.iter().map(|t| &t.slot).collect::<Vec<_>>(), plan.threads.iter().map(|t| t.tid).collect::<Vec<_>>(), plan.secs);
        run.fault_log.push(FaultLogEntry { t, reactor: None, what: what.clone(), kind: "inject" });
        for c in &cmds {
            self.say(format!("  [{}] {c}", sc.name));
        }
        let slot_names: Vec<String> = plan.threads.iter().map(|t| t.slot.clone()).collect();
        let fault_slots = slots_wanted.as_ref().map(|_| slot_names.clone());
        let tools = self.cfg.tools.clone();
        if sc.class == HeaterClass::H2
            && let HookOutcome::Failed(e) = self.rig.hook(sc, H2_HEATER_ON, false)
        {
            run.error = Some(format!("heater: {e}"));
            return;
        }
        let mut inj = match Injection::start(&tools, pid, plan) {
            Ok(i) => i,
            Err(r) => {
                run.error = Some(r.to_string());
                return;
            }
        };
        if let Err(e) = inj.wait_attached(Duration::from_secs(5)) {
            let rep = inj.stop();
            run.error = Some(format!("attach failed: {e}"));
            let _ = rep;
            return;
        }
        self.rig.fault(&what, fault_slots.as_deref(), true);
        while !inj.finished() {
            self.rig.wait(Duration::from_secs(1));
        }
        let rep = inj.stop();
        self.rig.fault(&what, fault_slots.as_deref(), false);
        let t = run.t();
        run.fault_log.push(FaultLogEntry { t, reactor: None, what: format!("end of {what}; exit codes {:?}", rep.exit_codes), kind: "clear" });
        if !rep.clean() {
            run.error = Some(format!("strace left something behind: still traced {:?}, strace pids {:?}", rep.still_traced, rep.leftover_strace));
        }
        *run.stats.entry("attachments".into()).or_default() += 1;
    }
}

fn comm_of(name: &str) -> String {
    name.chars().take(15).collect()
}

/// Pids of processes whose `comm` is `name` (truncated to 15 characters as
/// the kernel does) and, if given, whose command line contains `cmdline_match`.
/// Never the calling process.
fn find_pids(proc_root: &std::path::Path, name: &str, cmdline_match: Option<&str>) -> Vec<u32> {
    let want = comm_of(name);
    let me = std::process::id();
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(proc_root) else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        if comm.trim_end() != want {
            continue;
        }
        if let Some(m) = cmdline_match {
            let cl = String::from_utf8_lossy(&std::fs::read(e.path().join("cmdline")).unwrap_or_default()).replace('\0', " ");
            if !cl.contains(m) {
                continue;
            }
        }
        out.push(pid);
    }
    out.sort();
    out
}

/// Everything `--list` prints.
pub fn describe(set: Set) -> Vec<String> {
    catalogue(set)
        .into_iter()
        .map(|s| {
            format!(
                "{:<12} {:<3} {:<46} {:>5} s  steps {:>3}{}{}",
                s.set.name(),
                s.class,
                s.name,
                s.limit.as_secs(),
                s.steps.len(),
                if s.uses_strace() { "  strace" } else { "" },
                if s.requires.is_empty() { String::new() } else { format!("  requires {}", s.requires.join(",")) }
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sets_parse_and_order() {
        assert_eq!(Set::parse_list("device-h1,device-h0,device-h2").unwrap(), vec![Set::DeviceH0, Set::DeviceH2, Set::DeviceH1]);
        assert!(Set::parse_list("device-h9").is_err());
        assert!(Set::parse_list("").is_err());
    }

    #[test]
    fn every_scenario_is_consistent_with_its_class() {
        for set in Set::ALL {
            let list = catalogue(set);
            assert!(!list.is_empty());
            let names: BTreeSet<_> = list.iter().map(|s| s.name.clone()).collect();
            assert_eq!(names.len(), list.len(), "{set:?}: duplicate names");
            for s in &list {
                assert_eq!(s.class, set.class(), "{}", s.name);
                assert!(s.limit > Duration::from_secs(120));
                if set == Set::DeviceSim {
                    assert!(!s.uses_strace(), "{}: no strace on the sim", s.name);
                }
                // Heater classes: H1 scenarios start the thermostat; nothing else heats.
                for st in &s.steps {
                    if let Step::Hook(h) = st {
                        assert_eq!(h.contains("thermostat"), set == Set::DeviceH1, "{}: {h}", s.name);
                        if h.contains("heater-on") {
                            assert_eq!(set, Set::DeviceH2, "{}: {h}", s.name);
                        }
                    }
                    if let Step::Strace { slots, pattern, secs } = st {
                        // Every planned attachment satisfies the static F2 limits.
                        let slots_under_test = super::slots();
                        let threads: Vec<_> = (0..slots.as_ref().map_or(slots_under_test.len(), |s| s.len()))
                            .map(|i| strace::ExecThread { tid: 10 + i as u32, slot: slots.as_ref().map(|s| s[i].clone()).unwrap_or_else(|| slots_under_test[i].clone()) })
                            .collect();
                        let cx = Context {
                            class: s.class,
                            backend_real: true,
                                            heat_off_asserted: true,
                            h1: threads.iter().map(|t| H1Obs { slot: t.slot.clone(), target_c: 30.0, ir_c: Some(29.5), ir_age_s: Some(0.5), heater_locked: false, heater_duty: 0.1 }).collect(),
                            pump_busy_or_planned: false,
                            hw0b_passed: true,
                            empty_slots: Vec::new(),
                        };
                        let r = strace::check(&Plan { threads, pattern: *pattern, secs: *secs }, &cx);
                        assert!(r.is_ok(), "{}: {r:?}", s.name);
                    }
                }
                // Prerequisites exist, in an earlier set or earlier in this one.
                for r in &s.requires {
                    let earlier = Set::ALL.iter().filter(|x| **x < set).flat_map(|x| catalogue(*x)).chain(list.iter().take_while(|x| x.name != s.name).cloned());
                    assert!(earlier.into_iter().any(|x| &x.name == r), "{} requires unknown or later '{r}'", s.name);
                }
            }
        }
    }

    #[test]
    fn heater_ordering_rules_are_in_the_catalogue() {
        // HAL lock-ups with a heater (H1) and every H2 scenario need HW-0 and HW-0b first.
        for s in catalogue(Set::DeviceH1).into_iter().chain(catalogue(Set::DeviceH2)) {
            assert!(s.requires.iter().any(|r| r == "hw-0"), "{}", s.name);
            assert!(s.requires.iter().any(|r| r == "hw-0b"), "{}", s.name);
        }
        for s in catalogue(Set::DeviceH2) {
            assert!(s.requires.iter().any(|r| r.starts_with("h0-outage-etimedout")), "{}", s.name);
        }
        // H2: at most 3 repetitions per reactor.
        let h2 = catalogue(Set::DeviceH2);
        assert_eq!(h2.len(), 3 * slots().len());
        // H0 hw-0: >= 20 repetitions (RR6).
        let hw0 = catalogue(Set::DeviceH0).into_iter().find(|s| s.name == "hw-0").unwrap();
        assert!(hw0.steps.iter().filter(|s| matches!(s, Step::Signal { .. })).count() >= 20);
        // HAL lock-ups are spaced >= 30 s (F7).
        for s in hw0.steps.windows(2) {
            if matches!(s[0], Step::Check(_)) && matches!(s[1], Step::Wait(d) if d >= LOCKUP_SPACING) {
                return;
            }
        }
        panic!("no 30 s spacing after HAL lock-ups in hw-0");
    }

    #[test]
    fn describe_lists_everything() {
        for set in Set::ALL {
            assert_eq!(describe(set).len(), catalogue(set).len());
        }
    }
}
