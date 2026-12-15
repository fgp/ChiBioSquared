//! The `strace` driver: I2C fault injection on the device (docs/FAULT-TEST-PLAN.md
//! §4.2, rules F1 and F2 of §5.2; the user's decision: `strace` is THE
//! hardware I2C fault mechanism, nothing is compiled into the HAL).
//!
//! What it does, and nothing else:
//!
//! * finds the HAL's executor threads by name (`hal-exec-M<n>` in
//!   `/proc/<pid>/task/*/comm`), re-verifies the name right before attaching,
//!   and never touches `hal-watchdog` or any other thread;
//! * builds `timeout <n> strace -p <tid> -P /dev/i2c-2 -e trace=ioctl -o
//!   /dev/null -e inject=ioctl:...` per thread (never `-f`);
//! * enforces F1/F2 in code ([`check`]): duration, burst, delay and pattern
//!   limits, the H0/H1/H2 pre-conditions and the
//!   pump rule;
//! * runs and stops the injectors and verifies that no `strace` is left.
//!
//! The decision logic is pure and host-testable; the process handling works
//! against any `/proc` root and any traced file path (the host tests trace a
//! small test binary doing ioctls on a regular file).

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The device's I2C bus node (F1: the only path `strace` is asked to trace).
pub const I2C_PATH: &str = "/dev/i2c-2";
/// F1/F2: one attachment is bounded by `timeout` at this many seconds.
pub const MAX_ATTACH_SECS: u64 = 600;
/// F2: bursts (`when=1+1`) last at most this long.
pub const MAX_BURST_SECS: u64 = 60;
/// F2: `delay_enter` per ioctl, in µs (2 s).
pub const MAX_DELAY_US: u64 = 2_000_000;
/// F2 (H1): bursts longer than this need `hw.heater.duty <= MAX_H1_DUTY_LONG_BURST`.
pub const H1_LONG_BURST_SECS: u64 = 2;
pub const MAX_H1_DUTY_LONG_BURST: f64 = 0.5;
/// F2 (H1): last good IR read must be younger than this (seconds) ...
pub const H1_MAX_IR_AGE_S: f64 = 2.0;
/// ... and at most `target + H1_IR_MARGIN_C`.
pub const H1_IR_MARGIN_C: f64 = 1.0;
/// F4: H1 targets are at most this (°C).
pub const H1_MAX_TARGET_C: f64 = 37.0;
/// F4 (H2): the injection is one `ETIMEDOUT` burst on exactly one executor.
pub const H2_MAX_SECS: u64 = 60;

/// F4: what the heater may be doing during a scenario.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HeaterClass {
    /// Heater off (asserted before each injection).
    H0,
    /// Regulated heating (std thermostat, target <= 37 degC).
    H1,
    /// The 1-second rule exception: emulated slot jam with the heater on.
    H2,
}

impl fmt::Display for HeaterClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            HeaterClass::H0 => "H0",
            HeaterClass::H1 => "H1",
            HeaterClass::H2 => "H2",
        })
    }
}

/// The errors `strace` may inject (F2 table).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Errno {
    /// NACK-like.
    Eremoteio,
    /// Timeout: jam / mux classification.
    Etimedout,
    /// Busy.
    Ebusy,
}

impl Errno {
    pub fn name(self) -> &'static str {
        match self {
            Errno::Eremoteio => "EREMOTEIO",
            Errno::Etimedout => "ETIMEDOUT",
            Errno::Ebusy => "EBUSY",
        }
    }
}

/// An injection pattern (plan §4.2). `when=F+S` hits every S-th ioctl from
/// the F-th; a transfer is two ioctls (`I2C_SLAVE`, `I2C_SMBUS`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Pattern {
    /// Failed ioctls.
    Fail { errno: Errno, first: u32, step: u32 },
    /// Slow ioctls (`delay_enter`, µs), every ioctl or `when=F+S`.
    Delay { micros: u64, when: Option<(u32, u32)> },
    /// Attached, but nothing injected: the overhead measurement HW-S0.
    Attach,
}

impl Pattern {
    /// Isolated failures: every `step`-th ioctl.
    pub fn isolated(errno: Errno, step: u32) -> Pattern {
        Pattern::Fail { errno, first: step, step }
    }

    /// Every ioctl fails (a burst / outage; ends with the attachment).
    pub fn burst(errno: Errno) -> Pattern {
        Pattern::Fail { errno, first: 1, step: 1 }
    }

    pub fn delay(micros: u64) -> Pattern {
        Pattern::Delay { micros, when: None }
    }

    /// A burst: every ioctl is hit.
    pub fn is_burst(&self) -> bool {
        matches!(self, Pattern::Fail { step: 1, .. } | Pattern::Delay { when: None, .. })
    }

    /// The `-e inject=...` expression (`None`: attach only).
    pub fn inject_expr(&self) -> Option<String> {
        Some(match *self {
            Pattern::Fail { errno, first, step } => format!("inject=ioctl:error={}:when={first}+{step}", errno.name()),
            Pattern::Delay { micros, when: None } => format!("inject=ioctl:delay_enter={micros}"),
            Pattern::Delay { micros, when: Some((f, s)) } => format!("inject=ioctl:delay_enter={micros}:when={f}+{s}"),
            Pattern::Attach => return None,
        })
    }
}

impl fmt::Display for Pattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.inject_expr() {
            Some(e) => f.write_str(&e),
            None => f.write_str("attach-only"),
        }
    }
}

/// Why something was refused (not a failure of the machinery: the rules
/// working).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(pub String);

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "refused: {}", self.0)
    }
}
impl std::error::Error for Refusal {}

fn refuse<T>(s: impl Into<String>) -> Result<T, Refusal> {
    Err(Refusal(s.into()))
}

// ---------------------------------------------------------------------------
// Threads
// ---------------------------------------------------------------------------

/// A HAL executor thread.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExecThread {
    pub tid: u32,
    /// `M0`..`M7`.
    pub slot: String,
}

impl ExecThread {
    pub fn comm(&self) -> String {
        format!("hal-exec-{}", self.slot)
    }
}

/// `hal-exec-M3` -> `Some("M3")`; anything else (`hal-watchdog`, `hal-safety`,
/// `hal-exec-X`, `hal-exec-M`) -> `None`.
pub fn parse_exec_comm(comm: &str) -> Option<String> {
    let slot = comm.trim_end().strip_prefix("hal-exec-")?;
    let digits = slot.strip_prefix('M')?;
    (!digits.is_empty() && digits.len() <= 2 && digits.bytes().all(|b| b.is_ascii_digit())).then(|| slot.to_string())
}

fn task_dir(proc_root: &Path, pid: u32) -> PathBuf {
    proc_root.join(pid.to_string()).join("task")
}

fn read_comm(proc_root: &Path, pid: u32, tid: u32) -> io::Result<String> {
    Ok(std::fs::read_to_string(task_dir(proc_root, pid).join(tid.to_string()).join("comm"))?.trim_end().to_string())
}

/// All `hal-exec-*` threads of `pid`, by slot.
pub fn exec_threads(proc_root: &Path, pid: u32) -> io::Result<Vec<ExecThread>> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(task_dir(proc_root, pid))? {
        let Ok(e) = e else { continue };
        let Some(tid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        // The thread may exit while we look.
        let Ok(comm) = read_comm(proc_root, pid, tid) else { continue };
        if let Some(slot) = parse_exec_comm(&comm) {
            out.push(ExecThread { tid, slot });
        }
    }
    out.sort();
    Ok(out)
}

/// The executor threads for `slots` (`None`: all of them). Fails if a
/// requested slot has no executor thread.
pub fn select_threads(proc_root: &Path, pid: u32, slots: Option<&[String]>) -> Result<Vec<ExecThread>, Refusal> {
    let all = exec_threads(proc_root, pid).or_else(|e| refuse(format!("cannot list the threads of pid {pid}: {e}")))?;
    match slots {
        None if all.is_empty() => refuse(format!("pid {pid} has no hal-exec-* threads")),
        None => Ok(all),
        Some([]) => refuse("no slot requested"),
        Some(want) => {
            let mut out = Vec::new();
            for w in want {
                match all.iter().find(|t| &t.slot == w) {
                    Some(t) => out.push(t.clone()),
                    None => return refuse(format!("pid {pid} has no executor thread for slot {w}")),
                }
            }
            Ok(out)
        }
    }
}

/// F1: verifies, right before attaching, that `tid` is still the executor
/// thread of that slot of that process (tids are reused, threads renamed).
pub fn verify_thread(proc_root: &Path, pid: u32, t: &ExecThread) -> Result<(), Refusal> {
    match read_comm(proc_root, pid, t.tid) {
        Ok(c) if c == t.comm() => Ok(()),
        Ok(c) => refuse(format!("thread {} of pid {pid} is now named '{c}', not '{}'", t.tid, t.comm())),
        Err(e) => refuse(format!("thread {} of pid {pid} is gone ({e})", t.tid)),
    }
}

// ---------------------------------------------------------------------------
// Rules (F1, F2, F4)
// ---------------------------------------------------------------------------

/// What the runner observed about one targeted reactor in H1 (pre-checks).
#[derive(Clone, Debug, PartialEq)]
pub struct H1Obs {
    pub slot: String,
    /// The script's target (degC).
    pub target_c: f64,
    /// Last good IR read (degC) and its age (s), `None` if never / none.
    pub ir_c: Option<f64>,
    pub ir_age_s: Option<f64>,
    pub heater_locked: bool,
    /// The heater duty now (HAL `info`).
    pub heater_duty: f64,
}

/// Everything [`check`] needs to know about the world.
#[derive(Clone, Debug)]
pub struct Context {
    pub class: HeaterClass,
    /// `HalHealth::backend == Real` (needed for H1/H2; the host dry run
    /// plans with `false` and does not execute).
    pub backend_real: bool,
    /// H0: `HEAT == 0` asserted on every targeted reactor just before.
    pub heat_off_asserted: bool,
    /// H1: observations of the targeted reactors (all of them required).
    pub h1: Vec<H1Obs>,
    /// A pump of a targeted slot runs now or is planned within 5 s (F2).
    /// Until HW-0b has passed this blocks; afterwards the runner must still
    /// set it when the planned run is longer than 2 s.
    pub pump_busy_or_planned: bool,
    /// HW-0b has passed in this campaign run.
    pub hw0b_passed: bool,
    /// Slots without a reactor (their executors have no heater to check).
    pub empty_slots: Vec<String>,
}

/// One planned attachment.
#[derive(Clone, Debug)]
pub struct Plan {
    pub threads: Vec<ExecThread>,
    pub pattern: Pattern,
    pub secs: u64,
}

/// Enforces F1, F2 and the class rules of F4 on a plan. `Ok` only if every
/// condition holds.
pub fn check(plan: &Plan, cx: &Context) -> Result<(), Refusal> {
    // F1
    if plan.threads.is_empty() {
        return refuse("no thread to attach to");
    }
    for t in &plan.threads {
        if parse_exec_comm(&t.comm()).is_none() {
            return refuse(format!("thread {} is not a hal-exec-M<n> executor", t.tid));
        }
    }
    if plan.secs == 0 {
        return refuse("an attachment lasts at least 1 s");
    }
    if plan.secs > MAX_ATTACH_SECS {
        return refuse(format!("attachment of {} s exceeds {MAX_ATTACH_SECS} s", plan.secs));
    }
    // F2 patterns
    match plan.pattern {
        Pattern::Fail { step, first, .. } => {
            if step == 0 || first == 0 {
                return refuse("when=F+S needs F >= 1 and S >= 1");
            }
            if step == 1 {
                if first != 1 {
                    return refuse("a burst is when=1+1");
                }
                if plan.secs > MAX_BURST_SECS {
                    return refuse(format!("burst of {} s exceeds {MAX_BURST_SECS} s", plan.secs));
                }
            }
            // step >= 2: isolated failures, any S >= 2.
        }
        Pattern::Attach => {}
        Pattern::Delay { micros, when } => {
            if micros == 0 || micros > MAX_DELAY_US {
                return refuse(format!("delay_enter {micros} us outside 1..={MAX_DELAY_US}"));
            }
            if when.is_none() && plan.secs > MAX_BURST_SECS {
                return refuse(format!("delay on every ioctl for {} s exceeds {MAX_BURST_SECS} s", plan.secs));
            }
            if matches!(when, Some((0, _) | (_, 0))) {
                return refuse("when=F+S needs F >= 1 and S >= 1");
            }
        }
    }
    // F2 pumps
    if cx.pump_busy_or_planned {
        return refuse(if cx.hw0b_passed {
            "a pump run longer than 2 s, or one within 5 s of the injection, would overlap it"
        } else {
            "a pump of a targeted slot runs (or is planned within 5 s) and HW-0b has not passed"
        });
    }
    // F4 classes
    match cx.class {
        HeaterClass::H0 => {
            if !cx.heat_off_asserted {
                return refuse("H0: HEAT == 0 is not asserted on every targeted reactor");
            }
        }
        HeaterClass::H1 => {
            if !cx.backend_real {
                return refuse("H1 runs on the real backend only");
            }
            for t in plan.threads.iter().filter(|t| !cx.empty_slots.contains(&t.slot)) {
                let Some(o) = cx.h1.iter().find(|o| o.slot == t.slot) else {
                    return refuse(format!("H1: no observation of {}", t.slot));
                };
                check_h1(o, plan)?;
            }
        }
        HeaterClass::H2 => {
            if !cx.backend_real {
                return refuse("H2 runs on the real backend only");
            }
            if plan.threads.len() != 1 {
                return refuse("H2: exactly one executor (an emulated slot jam)");
            }
            if plan.pattern != Pattern::burst(Errno::Etimedout) {
                return refuse("H2: the pattern is ETIMEDOUT on every ioctl (when=1+1)");
            }
            if plan.secs > H2_MAX_SECS {
                return refuse(format!("H2: attachment of {} s exceeds {H2_MAX_SECS} s", plan.secs));
            }
            if !crate::device::slots().contains(&plan.threads[0].slot) {
                return refuse("H2: only reactors under test (--slots)");
            }
        }
    }
    Ok(())
}

fn check_h1(o: &H1Obs, plan: &Plan) -> Result<(), Refusal> {
    let s = &o.slot;
    if o.target_c.is_nan() || o.target_c > H1_MAX_TARGET_C {
        return refuse(format!("H1 {s}: target {} degC above {H1_MAX_TARGET_C}", o.target_c));
    }
    if !crate::device::slots().contains(s) {
        return refuse(format!("H1 {s}: only reactors under test (--slots)"));
    }
    match (o.ir_c, o.ir_age_s) {
        (Some(ir), Some(age)) => {
            if age.is_nan() || age >= H1_MAX_IR_AGE_S {
                return refuse(format!("H1 {s}: last good IR read is {age:.1} s old (>= {H1_MAX_IR_AGE_S} s)"));
            }
            if ir.is_nan() || ir > o.target_c + H1_IR_MARGIN_C {
                return refuse(format!("H1 {s}: IR {ir:.2} degC above target {:.1} + {H1_IR_MARGIN_C}", o.target_c));
            }
        }
        _ => return refuse(format!("H1 {s}: no good IR read")),
    }
    if o.heater_locked {
        return refuse(format!("H1 {s}: heater lock active"));
    }
    if plan.pattern.is_burst() && plan.secs > H1_LONG_BURST_SECS && (o.heater_duty.is_nan() || o.heater_duty > MAX_H1_DUTY_LONG_BURST) {
        return refuse(format!("H1 {s}: heater duty {:.2} > {MAX_H1_DUTY_LONG_BURST} before a burst of {} s", o.heater_duty, plan.secs));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------

/// Where the tools are and which file is traced.
#[derive(Clone, Debug)]
pub struct Tools {
    pub timeout: String,
    pub strace: String,
    /// `-P`: the path whose fd's ioctls are traced ([`I2C_PATH`] on the
    /// device; a regular file in the host tests).
    pub trace_path: PathBuf,
    pub proc_root: PathBuf,
}

impl Default for Tools {
    fn default() -> Tools {
        Tools { timeout: "timeout".into(), strace: "strace".into(), trace_path: PathBuf::from(I2C_PATH), proc_root: PathBuf::from("/proc") }
    }
}

/// The argv of one injector (the `timeout` wrapper included). Never `-f`;
/// one thread per `strace`.
pub fn build_command(tools: &Tools, tid: u32, pattern: &Pattern, secs: u64) -> Vec<String> {
    let mut v = vec![
        tools.timeout.clone(),
        secs.to_string(),
        tools.strace.clone(),
        "-p".into(),
        tid.to_string(),
        "-P".into(),
        tools.trace_path.display().to_string(),
        "-e".into(),
        "trace=ioctl".into(),
        "-o".into(),
        "/dev/null".into(),
    ];
    if let Some(e) = pattern.inject_expr() {
        v.push("-e".into());
        v.push(e);
    }
    v
}

/// Last line of defence right before spawning: the command has the shape
/// [`build_command`] gives it (no `-f`, bounded `timeout`, one `-p`).
pub fn lint_command(argv: &[String]) -> Result<(), Refusal> {
    if argv.iter().any(|a| a == "-f" || a == "-ff" || a == "--follow-forks" || a == "-F") {
        return refuse("strace must not follow forks");
    }
    if argv.get(2).map(|s| s.rsplit('/').next() == Some("strace")) != Some(true) {
        return refuse("the command is not 'timeout N strace ...'");
    }
    match argv.get(1).and_then(|s| s.parse::<u64>().ok()) {
        Some(n) if (1..=MAX_ATTACH_SECS).contains(&n) => {}
        _ => return refuse("timeout must be 1..=600 s"),
    }
    if argv.iter().filter(|a| *a == "-p").count() != 1 {
        return refuse("exactly one -p <tid>");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

fn kill(pid: u32, sig: i32) {
    // SAFETY: kill(2) of a pid of a process we spawned.
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}

/// `TracerPid` of a thread, `None` if it does not exist.
pub fn tracer_pid(proc_root: &Path, pid: u32, tid: u32) -> Option<u32> {
    let s = std::fs::read_to_string(task_dir(proc_root, pid).join(tid.to_string()).join("status")).ok()?;
    s.lines().find_map(|l| l.strip_prefix("TracerPid:")).and_then(|v| v.trim().parse().ok())
}

/// Pids of `strace` processes (all, or those attached to one of `tids`).
pub fn leftover_strace(proc_root: &Path, tids: Option<&[u32]>) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(proc_root) else { return out };
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let comm = std::fs::read_to_string(e.path().join("comm")).unwrap_or_default();
        if comm.trim_end() != "strace" {
            continue;
        }
        match tids {
            None => out.push(pid),
            Some(tids) => {
                let cmdline = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
                let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
                let hit = args.windows(2).any(|w| w[0] == b"-p" && std::str::from_utf8(w[1]).ok().and_then(|s| s.parse::<u32>().ok()).is_some_and(|t| tids.contains(&t)));
                if hit {
                    out.push(pid);
                }
            }
        }
    }
    out
}

/// A running attachment: one `timeout ... strace` per thread.
pub struct Injection {
    pub pid: u32,
    pub plan: Plan,
    pub started: Instant,
    pub argv: Vec<Vec<String>>,
    children: Vec<Child>,
    tools: Tools,
    stopped: bool,
}

/// What an attachment did, for the report.
#[derive(Clone, Debug, serde::Serialize)]
pub struct InjectionReport {
    pub slots: Vec<String>,
    pub tids: Vec<u32>,
    pub pattern: String,
    pub secs_planned: u64,
    pub secs_actual: f64,
    /// Exit codes of the `timeout` wrappers (124: ended by the timeout).
    pub exit_codes: Vec<Option<i32>>,
    /// First stderr lines of the injectors.
    pub stderr: Vec<String>,
    /// Threads that still had a tracer after the stop (must be empty).
    pub still_traced: Vec<u32>,
    /// `strace` processes left over (must be empty).
    pub leftover_strace: Vec<u32>,
}

impl InjectionReport {
    pub fn clean(&self) -> bool {
        self.still_traced.is_empty() && self.leftover_strace.is_empty()
    }
}

impl Injection {
    /// Verifies the thread names again, lints the commands and spawns the
    /// injectors. Call [`check`] first: this does not look at the world,
    /// only at the threads.
    pub fn start(tools: &Tools, pid: u32, plan: Plan) -> Result<Injection, Refusal> {
        let mut argv = Vec::new();
        for t in &plan.threads {
            verify_thread(&tools.proc_root, pid, t)?;
            let a = build_command(tools, t.tid, &plan.pattern, plan.secs);
            lint_command(&a)?;
            argv.push(a);
        }
        let mut inj = Injection { pid, plan, started: Instant::now(), argv: argv.clone(), children: Vec::new(), tools: tools.clone(), stopped: false };
        for (i, a) in argv.iter().enumerate() {
            // Verify again immediately before each spawn: attaching is the dangerous step.
            if let Err(e) = verify_thread(&tools.proc_root, pid, &inj.plan.threads[i]) {
                inj.stop();
                return Err(e);
            }
            match Command::new(&a[0]).args(&a[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn() {
                Ok(c) => inj.children.push(c),
                Err(e) => {
                    inj.stop();
                    return refuse(format!("cannot spawn {}: {e}", a[0]));
                }
            }
        }
        inj.started = Instant::now();
        Ok(inj)
    }

    /// Waits until every thread has a tracer (the attach succeeded) or an
    /// injector exited early (then: the stderr of the first that did).
    pub fn wait_attached(&mut self, deadline: Duration) -> Result<(), String> {
        let t0 = Instant::now();
        loop {
            let mut all = true;
            for (i, t) in self.plan.threads.iter().enumerate() {
                if tracer_pid(&self.tools.proc_root, self.pid, t.tid).is_none_or(|p| p == 0) {
                    all = false;
                    if let Ok(Some(st)) = self.children[i].try_wait() {
                        let mut err = String::new();
                        if let Some(mut e) = self.children[i].stderr.take() {
                            use std::io::Read;
                            let _ = e.read_to_string(&mut err);
                        }
                        return Err(format!("injector for tid {} exited early ({st}): {}", t.tid, err.trim()));
                    }
                }
            }
            if all {
                return Ok(());
            }
            if t0.elapsed() > deadline {
                return Err("attach not confirmed in time".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `true` once every injector has ended (by `timeout` or otherwise).
    pub fn finished(&mut self) -> bool {
        self.children.iter_mut().all(|c| !matches!(c.try_wait(), Ok(None)))
    }

    /// Waits for the natural end (`timeout`), at most `slack` beyond the
    /// planned duration, then stops whatever is left.
    pub fn run_to_end(mut self, slack: Duration) -> InjectionReport {
        let limit = Duration::from_secs(self.plan.secs) + slack;
        while !self.finished() && self.started.elapsed() < limit {
            std::thread::sleep(Duration::from_millis(50));
        }
        self.stop()
    }

    /// Ends the injection now (SIGTERM to `timeout`, which forwards it;
    /// SIGKILL after 3 s: the kernel detaches the thread either way) and
    /// verifies that nothing is left: no tracer on the threads, no `strace`.
    pub fn stop(&mut self) -> InjectionReport {
        let secs_actual = self.started.elapsed().as_secs_f64();
        let mut codes = Vec::new();
        let mut stderr = Vec::new();
        if !self.stopped {
            for c in &mut self.children {
                if matches!(c.try_wait(), Ok(None)) {
                    kill(c.id(), libc::SIGTERM);
                }
            }
        }
        let t0 = Instant::now();
        for c in &mut self.children {
            loop {
                match c.try_wait() {
                    Ok(Some(st)) => {
                        codes.push(st.code());
                        break;
                    }
                    Ok(None) if t0.elapsed() > Duration::from_secs(3) => {
                        kill(c.id(), libc::SIGKILL);
                        codes.push(c.wait().ok().and_then(|s| s.code()));
                        break;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => {
                        codes.push(None);
                        break;
                    }
                }
            }
            if let Some(mut e) = c.stderr.take() {
                use std::io::Read;
                let mut s = String::new();
                let _ = e.read_to_string(&mut s);
                stderr.extend(s.lines().take(5).map(str::to_string));
            }
        }
        self.stopped = true;
        let tids: Vec<u32> = self.plan.threads.iter().map(|t| t.tid).collect();
        // Give the kernel a moment to finish the detach.
        let t1 = Instant::now();
        let (mut still, mut left);
        loop {
            still = tids.iter().copied().filter(|t| tracer_pid(&self.tools.proc_root, self.pid, *t).is_some_and(|p| p != 0)).collect::<Vec<_>>();
            left = leftover_strace(&self.tools.proc_root, Some(&tids));
            if (still.is_empty() && left.is_empty()) || t1.elapsed() > Duration::from_secs(2) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        for p in &left {
            kill(*p, libc::SIGKILL);
        }
        InjectionReport {
            slots: self.plan.threads.iter().map(|t| t.slot.clone()).collect(),
            tids,
            pattern: self.plan.pattern.to_string(),
            secs_planned: self.plan.secs,
            secs_actual,
            exit_codes: codes,
            stderr,
            still_traced: still,
            leftover_strace: left,
        }
    }
}

impl Drop for Injection {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.stop();
        }
    }
}

/// The scenario-end check of F1 (`pgrep strace`): every `strace` process.
pub fn no_strace_left(proc_root: &Path) -> Result<(), Vec<u32>> {
    let l = leftover_strace(proc_root, None);
    if l.is_empty() { Ok(()) } else { Err(l) }
}

/// `strace -V` first line -> (major, minor). `inject` needs >= 4.16,
/// `delay_enter` >= 4.22 (the plan; Debian 10 ships 4.26).
pub fn parse_strace_version(out: &str) -> Option<(u32, u32)> {
    let l = out.lines().next()?;
    let v = l.split_whitespace().last()?;
    let mut it = v.split('.');
    Some((it.next()?.parse().ok()?, it.next().unwrap_or("0").parse().ok()?))
}

pub fn strace_version_ok(v: (u32, u32)) -> bool {
    v >= (4, 22)
}

/// Runs `strace -V` and checks the version.
pub fn check_strace_installed(strace: &str) -> Result<(u32, u32), String> {
    let out = Command::new(strace).arg("-V").output().map_err(|e| format!("cannot run {strace}: {e}"))?;
    let v = parse_strace_version(&String::from_utf8_lossy(&out.stdout)).ok_or("cannot parse 'strace -V'")?;
    if strace_version_ok(v) { Ok(v) } else { Err(format!("strace {}.{} is older than 4.22 (delay_enter)", v.0, v.1)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thr(slot: &str, tid: u32) -> ExecThread {
        ExecThread { tid, slot: slot.into() }
    }

    fn cx(class: HeaterClass) -> Context {
        Context {
            class,
            backend_real: true,
            heat_off_asserted: true,
            h1: vec![H1Obs { slot: "M0".into(), target_c: 30.0, ir_c: Some(29.8), ir_age_s: Some(0.5), heater_locked: false, heater_duty: 0.1 }],
            pump_busy_or_planned: false,
            hw0b_passed: false,
            empty_slots: Vec::new(),
        }
    }

    fn plan(p: Pattern, secs: u64) -> Plan {
        Plan { threads: vec![thr("M0", 100)], pattern: p, secs }
    }

    #[test]
    fn comm_parsing_only_accepts_executors() {
        assert_eq!(parse_exec_comm("hal-exec-M0"), Some("M0".into()));
        assert_eq!(parse_exec_comm("hal-exec-M7\n"), Some("M7".into()));
        for bad in ["hal-watchdog", "hal-safety", "hal-exec-", "hal-exec-M", "hal-exec-X1", "hal-exec-M0x", "chibio-hal", "hal-exec-M123"] {
            assert_eq!(parse_exec_comm(bad), None, "{bad}");
        }
    }

    #[test]
    fn command_has_the_documented_shape() {
        let a = build_command(&Tools::default(), 42, &Pattern::isolated(Errno::Eremoteio, 5), 30);
        assert_eq!(a.join(" "), "timeout 30 strace -p 42 -P /dev/i2c-2 -e trace=ioctl -o /dev/null -e inject=ioctl:error=EREMOTEIO:when=5+5");
        let a = build_command(&Tools::default(), 7, &Pattern::burst(Errno::Etimedout), 3);
        assert!(a.last().unwrap().ends_with("error=ETIMEDOUT:when=1+1"));
        let a = build_command(&Tools::default(), 7, &Pattern::Attach, 3);
        assert_eq!(a.last().unwrap(), "/dev/null");
        let a = build_command(&Tools::default(), 7, &Pattern::delay(500_000), 3);
        assert_eq!(a.last().unwrap(), "inject=ioctl:delay_enter=500000");
        lint_command(&a).unwrap();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(lint_command(&s(&["timeout", "5", "strace", "-f", "-p", "1"])).is_err());
        assert!(lint_command(&s(&["timeout", "601", "strace", "-p", "1"])).is_err());
        assert!(lint_command(&s(&["strace", "-p", "1"])).is_err());
    }

    #[test]
    fn f2_limits() {
        let c = cx(HeaterClass::H0);
        let ok = |p, s| check(&plan(p, s), &c).is_ok();
        assert!(ok(Pattern::isolated(Errno::Eremoteio, 2), 600));
        assert!(!ok(Pattern::isolated(Errno::Eremoteio, 2), 601));
        assert!(!ok(Pattern::Fail { errno: Errno::Ebusy, first: 1, step: 0 }, 5));
        assert!(ok(Pattern::burst(Errno::Eremoteio), 60));
        assert!(!ok(Pattern::burst(Errno::Eremoteio), 61));
        assert!(!ok(Pattern::Fail { errno: Errno::Ebusy, first: 3, step: 1 }, 5));
        assert!(ok(Pattern::delay(2_000_000), 10));
        assert!(!ok(Pattern::delay(2_000_001), 10));
        assert!(!ok(Pattern::delay(2_000_000), 61));
        assert!(!ok(Pattern::delay(0), 10));
        assert!(!ok(Pattern::burst(Errno::Eremoteio), 0));
    }

    #[test]
    fn f1_conditions() {
        let p = plan(Pattern::isolated(Errno::Eremoteio, 5), 10);
        let c = cx(HeaterClass::H0);
        assert!(check(&p, &c).is_ok());
        // Never the watchdog thread.
        let bad = Plan { threads: vec![ExecThread { tid: 5, slot: "watchdog".into() }], pattern: p.pattern, secs: 10 };
        assert!(check(&bad, &cx(HeaterClass::H0)).is_err());
        let mut c = cx(HeaterClass::H0);
        c.heat_off_asserted = false;
        assert!(check(&p, &c).unwrap_err().0.contains("H0"));
    }

    #[test]
    fn pumps_block_until_hw0b() {
        let p = plan(Pattern::isolated(Errno::Eremoteio, 5), 10);
        let mut c = cx(HeaterClass::H0);
        c.pump_busy_or_planned = true;
        assert!(check(&p, &c).unwrap_err().0.contains("HW-0b"));
        c.hw0b_passed = true;
        assert!(check(&p, &c).is_err());
    }

    #[test]
    fn h1_prechecks() {
        let p = plan(Pattern::burst(Errno::Eremoteio), 30);
        assert!(check(&p, &cx(HeaterClass::H1)).is_ok());
        let tweak = |f: &dyn Fn(&mut H1Obs)| {
            let mut c = cx(HeaterClass::H1);
            f(&mut c.h1[0]);
            check(&p, &c)
        };
        assert!(tweak(&|o| o.ir_age_s = Some(2.0)).is_err());
        assert!(tweak(&|o| o.ir_age_s = None).is_err());
        assert!(tweak(&|o| o.ir_c = Some(31.1)).is_err());
        assert!(tweak(&|o| o.ir_c = Some(30.9)).is_ok());
        assert!(tweak(&|o| o.heater_locked = true).is_err());
        assert!(tweak(&|o| o.heater_duty = 0.6).is_err());
        assert!(tweak(&|o| o.target_c = 38.0).is_err());
        assert!(tweak(&|o| o.target_c = f64::NAN).is_err());
        // Short bursts and isolated failures do not need the duty condition.
        let mut c = cx(HeaterClass::H1);
        c.h1[0].heater_duty = 1.0;
        assert!(check(&plan(Pattern::burst(Errno::Eremoteio), 2), &c).is_ok());
        assert!(check(&plan(Pattern::isolated(Errno::Eremoteio, 5), 300), &c).is_ok());
        assert!(check(&plan(Pattern::burst(Errno::Eremoteio), 3), &c).is_err());
        // Every targeted slot needs an observation; only slots under test.
        let both = Plan { threads: vec![thr("M0", 1), thr("M2", 2)], pattern: Pattern::burst(Errno::Eremoteio), secs: 3 };
        assert!(check(&both, &cx(HeaterClass::H1)).is_err());
        let m1 = Plan { threads: vec![thr("M1", 1)], pattern: Pattern::isolated(Errno::Ebusy, 3), secs: 3 };
        let mut c = cx(HeaterClass::H1);
        c.h1[0].slot = "M1".into();
        assert!(check(&m1, &c).is_err());
        // Not on the sim.
        let mut c = cx(HeaterClass::H1);
        c.backend_real = false;
        assert!(check(&p, &c).is_err());
    }

    #[test]
    fn h2_is_one_jam_on_one_slot() {
        let jam = Pattern::burst(Errno::Etimedout);
        let c = cx(HeaterClass::H2);
        assert!(check(&plan(jam, 30), &c).is_ok());
        assert!(check(&plan(jam, 61), &c).is_err());
        assert!(check(&plan(Pattern::burst(Errno::Eremoteio), 30), &c).is_err());
        assert!(check(&plan(Pattern::isolated(Errno::Etimedout, 2), 30), &c).is_err());
        let two = Plan { threads: vec![thr("M0", 1), thr("M2", 2)], pattern: jam, secs: 30 };
        assert!(check(&two, &c).is_err());
        let m3 = Plan { threads: vec![thr("M3", 1)], pattern: jam, secs: 30 };
        assert!(check(&m3, &c).is_err());
    }

    #[test]
    fn version_parsing() {
        assert_eq!(parse_strace_version("strace -- version 4.26\nCopyright"), Some((4, 26)));
        assert_eq!(parse_strace_version("strace -- version 6.8"), Some((6, 8)));
        assert!(strace_version_ok((4, 22)));
        assert!(!strace_version_ok((4, 21)));
        assert_eq!(parse_strace_version(""), None);
    }
}
