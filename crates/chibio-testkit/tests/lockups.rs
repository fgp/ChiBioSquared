//! `lockups` (docs/FAULT-TEST-PLAN.md §3.5, §4.3, §5.3, §6.3; FT-7): SIGSTOP /
//! SIGCONT / SIGKILL of each process of the stack at defined phases of the
//! cycle, on the real binaries and the simulator with the watchdog power
//! model, in real time.
//!
//! All tests are `#[ignore]`d (about 3-8 minutes each, 4 stacks at a time:
//! `CHIBIO_T2_PARALLEL`):
//!
//! ```sh
//! cargo test -p chibio-testkit --test lockups -- --ignored --test-threads=4
//! ```
//!
//! Phases of the standard cycle (see `stack_common::base`; times are
//! scenario seconds, t = 0 is the activation of `chemostat`):
//!
//! | phase | t (cycle 1) | t (cycle 2) |
//! |---|---|---|
//! | settle (stirrer off, 5 s) | 0 .. 5 | 60 .. 65 |
//! | measurement handler | 5.0 .. 5.8 | 65.0 .. 65.8 |
//! | pump2 runs | (none yet) | 65.8 .. 73 (7 s) |
//! | stirrer spin-up | 6 .. 8 | 73 .. 75 |
//!
//! Every scenario runs the continuous invariants V1-V13 (V11 strict unless
//! the supervisor is expected to restart a process) plus post-hoc checks on
//! the rig's trace; a failing scenario is a finding, see the `finding:`
//! reasons of the ignored tests.

mod stack_common;


use chibio_api::control::ControlService;
use chibio_api::hal::ReactorState;
use chibio_testkit::*;
use stack_common::*;


/// One lock-up: `process` gets SIGSTOP at scenario time `at` and SIGCONT
/// `stop` seconds later; `stop == None`: SIGKILL.
#[derive(Clone)]
struct Case {
    name: &'static str,
    process: Process,
    at: f64,
    stop: Option<f64>,
    /// Time observed after the resume.
    tail: f64,
    reactors: usize,
    /// Script errors containing this text are allowed (V7).
    allow_script_error: Option<&'static str>,
}

impl Case {
    fn new(name: &'static str, process: Process, at: f64, stop: Option<f64>) -> Case {
        Case { name, process, at, stop, tail: 200.0, reactors: 1, allow_script_error: None }
    }
    fn tail(mut self, t: f64) -> Case {
        self.tail = t;
        self
    }
    fn reactors(mut self, n: usize) -> Case {
        self.reactors = n;
        self
    }
    fn allow_script_error(mut self, text: &'static str) -> Case {
        self.allow_script_error = Some(text);
        self
    }
    /// Scenario time of the resume (SIGCONT, or the SIGKILL itself).
    fn resume(&self) -> f64 {
        self.at + self.stop.unwrap_or(0.0)
    }
    fn scenario(&self) -> Scenario {
        let mut sc = base(self.name).reactors(self.reactors);
        match self.stop {
            Some(d) => {
                sc = sc.at(secs(self.at), signal(self.process, Sig::Stop)).at(secs(self.at + d), signal(self.process, Sig::Cont));
            }
            None => sc = sc.at(secs(self.at), signal(self.process, Sig::Kill)),
        }
        if let Some(t) = self.allow_script_error {
            sc = sc.allow(script_errors(t));
        }
        // Back to work: joined, and measuring again.
        let resume = self.resume();
        sc.at(secs(resume), expect_within(secs(self.tail), event("od.measured")))
            .at(secs(resume), expect_within(secs(60.0), run_joined()))
            .run_for(secs(resume + self.tail))
    }
}

/// The CPU starvation test loads every core: it runs alone (it takes this
/// lock for writing, every other scenario for reading), so that it does not
/// starve the scenarios that test something else.
static HOST_LOAD: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn quiet_host() -> std::sync::RwLockReadGuard<'static, ()> {
    HOST_LOAD.read().unwrap_or_else(|e| e.into_inner())
}

/// `Scenario::run_on_stack` on a host that no other test loads.
fn on_stack(sc: &Scenario) -> (ScenarioResult, StackRig) {
    let _quiet = quiet_host();
    sc.run_on_stack()
}

/// What a lock-up run leaves for the post-hoc checks.
struct Run {
    result: ScenarioResult,
    rig: StackRig,
    /// Rig time of t = 0.
    t0: f64,
    c: Case,
    problems: Vec<String>,
}

impl Run {
    /// Rig time of scenario time `t`.
    fn rt(&self, t: f64) -> f64 {
        self.t0 + t
    }
    fn problem(&mut self, p: String) {
        self.problems.push(p);
    }
    fn check(&mut self, r: Result<(), String>) {
        if let Err(e) = r {
            self.problems.push(e);
        }
    }
    /// Rig time the signal was actually sent.
    fn stop_t(&self) -> f64 {
        let n = match self.c.stop {
            Some(_) => "Stop",
            None => "Kill",
        };
        action_time(&self.rig, &format!("sig: {n}"), self.rt(self.c.at) - 1.0).expect("signal logged")
    }
    fn cont_t(&self) -> f64 {
        action_time(&self.rig, "sig: Cont", self.stop_t()).unwrap_or_else(|| self.stop_t())
    }
    fn finish(self) {
        verdict(&self.result, &self.problems);
    }
}

fn go(c: Case) -> Run {
    eprintln!("=== {} ===", c.name);
    let (result, rig) = on_stack(&c.scenario());
    let t0 = rig.activated_at("chemostat").expect("chemostat activated");
    let mut run = Run { result, rig, t0, c, problems: Vec::new() };
    // The cycle is back on its grid a period after the reactor works again:
    // what was due meanwhile runs once, late, and the next tick may still
    // find that chain at work and skip its minute.
    let cont = run.cont_t();
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(cont);
    if let (Some(reference), Some(healthy)) = (last_measured_before(&run.rig, 0, run.stop_t()), first_healthy_after(&run.rig, 0, cont)) {
        let r = on_grid(&run.rig, 0, reference, healthy + PERIOD, end, 3.0);
        run.check(r);
    }
    run
}

fn report_timing(run: &Run) {
    let (s, c) = (run.stop_t() - run.t0, run.cont_t() - run.t0);
    eprintln!("{}: signal at t={s:.1}, resume at t={c:.1}", run.c.name);
}

/// Outputs of reactor `r` that are really on, in the first sample at or
/// after rig time `t`.
fn outputs_on(rig: &StackRig, r: usize, t: f64) -> Option<String> {
    let s = rig.sample_at(t)?;
    if !s.hal_reachable {
        return Some(format!("HAL unreachable at t={:.1}", s.t));
    }
    let x = &s.reactors[r];
    let mut on = Vec::new();
    if x.heat.unwrap_or(0.0) > 1e-9 {
        on.push(format!("heater {:.2}", x.heat.unwrap_or(0.0)));
    }
    if x.stir.unwrap_or(0.0) > 1e-9 {
        on.push(format!("stirrer {:.2}", x.stir.unwrap_or(0.0)));
    }
    if let Some(p) = x.pumps_on {
        for (i, o) in p.iter().enumerate() {
            if *o {
                on.push(format!("pump{}", i + 1));
            }
        }
    }
    (!on.is_empty()).then(|| format!("{} at t={:.1}", on.join(", "), s.t))
}

/// Stirrer level of reactor `r` above 0 in some sample in `[a, b]`.
fn stirred_between(rig: &StackRig, r: usize, a: f64, b: f64) -> bool {
    rig.trace().iter().any(|s| s.t >= a && s.t <= b && s.reactors[r].stir.unwrap_or(0.0) > 0.0)
}

fn pid_changed(rig: &StackRig, name: &str) -> bool {
    let pids: Vec<u32> = rig.trace().iter().filter_map(|s| s.pids.iter().find(|(n, _)| n == name).map(|(_, p)| *p)).collect();
    pids.first() != pids.last() || pids.windows(2).any(|w| w[0] != w[1])
}

// ---------------------------------------------------------------------------
// The reactor process (P1)
// ---------------------------------------------------------------------------

/// 0.5 s is below every threshold: nothing may happen but a late timer.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_0_5s_during_settle() {
    let run = go(Case::new("reactor-stop-0.5s-settle", Process::Reactor(0), 62.0, Some(0.5)).tail(130.0));
    run.finish();
}

/// 3 s in the middle of the measurement handler (W3: a handler that was
/// running when the process stopped must not fail on SIGCONT).
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_3s_during_measurement() {
    let run = go(Case::new("reactor-stop-3s-measurement", Process::Reactor(0), 65.3, Some(3.0)));
    report_timing(&run);
    run.finish();
}

/// 15 s during pump2's run: the HAL ends the run at its deadline on its own.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_15s_during_pump_run() {
    let run = go(Case::new("reactor-stop-15s-pump-run", Process::Reactor(0), 67.5, Some(15.0)));
    report_timing(&run);
    run.finish();
}

/// 45 s during the stirrer spin-up: the leases (30 s) are gone, every
/// output of the reactor is 0 at the bound; after SIGCONT everything is
/// re-leased and re-applied. A freeze longer than the stall limit (30 s) may
/// make the monitor take a script for wedged and restart the process: an
/// accepted consequence, as long as the reactor recovers.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_45s_during_spin_up() {
    let mut run = go(Case::new("reactor-stop-45s-spin-up", Process::Reactor(0), 73.5, Some(45.0)).allow_script_error("wedged"));
    let stop = run.stop_t();
    // Leases are 30 s at most (docs/hal.md): by stop + 36 s everything is off.
    if let Some(on) = outputs_on(&run.rig, 0, stop + 36.0) {
        run.problem(format!("outputs still on 36 s after the reactor process stopped (leases expire <= 30 s): {on}"));
    }
    let cont = run.cont_t();
    if !stirred_between(&run.rig, 0, cont, cont + 130.0) {
        run.problem("the stirrer was not switched on again within 130 s of the resume".into());
    }
    run.finish();
}

/// 120 s: the supervisor escalates (6 failed pings, SIGTERM, 30 s, SIGKILL),
/// respawns the process, which resumes from its checkpoint.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_120s_supervisor_respawns() {
    let mut run = go(Case::new("reactor-stop-120s", Process::Reactor(0), 100.0, Some(120.0)).tail(220.0));
    if !pid_changed(&run.rig, "reactor0") {
        run.problem("the reactor process was not replaced during a 120 s stop".into());
    }
    let stop = run.stop_t();
    let respawn = run.rig.trace().iter().find(|s| s.t > stop && s.pids.iter().any(|(n, p)| n == "reactor0" && Some(*p) != run.rig.trace().iter().find(|x| x.t <= stop).and_then(|x| x.pids.iter().find(|(n, _)| n == "reactor0").map(|(_, p)| *p)))).map(|s| s.t - stop);
    eprintln!("reactor respawned {respawn:?} s after the stop");
    if !run.rig.event_times(0, "resume").iter().any(|t| *t > stop) {
        run.problem("no `resume` event after the respawn".into());
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_kill_during_settle() {
    let mut run = go(Case::new("reactor-kill-settle", Process::Reactor(0), 62.0, None));
    let kill = run.stop_t();
    if !pid_changed(&run.rig, "reactor0") {
        run.problem("the reactor process was not respawned".into());
    }
    if !run.rig.event_times(0, "resume").iter().any(|t| *t > kill) {
        run.problem("no `resume` event after the respawn".into());
    }
    // Everything the process had switched on was off at the lease bound at the latest.
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_kill_during_pump_run() {
    // V3 checks continuously that no pump runs beyond its HAL-timed end (the respawned
    // process starts a new cycle at once, so the totals cannot be compared).
    let run = go(Case::new("reactor-kill-pump-run", Process::Reactor(0), 67.5, None));
    run.finish();
}

/// V13: one reactor of two is killed; the other keeps its cycle timing.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor1_kill_leaves_reactor0_alone() {
    let run = go(Case::new("reactor1-kill-isolation", Process::Reactor(1), 62.0, None).reactors(2).tail(150.0));
    let mut run = run;
    // Reactor 0's cycle never lost a beat.
    let from = run.t0 + 5.0;
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(from);
    let r = period_ok(&run.rig, 0, from, end, 2.0, 3);
    run.check(r);
    run.finish();
}

// ---------------------------------------------------------------------------
// The HAL (P2, §5.3)
// ---------------------------------------------------------------------------

/// Checks a HAL stop of `d` seconds that started at `stop`: reactors power
/// loss and re-initialisation, recovery time, and what the logs say about
/// the first transfers after SIGCONT (W10).
fn hal_checks(run: &mut Run, d: f64) {
    let stop = run.stop_t();
    let cont = run.cont_t();
    let before = epoch_at(&run.rig, 0, stop - 0.5);
    let after = epoch_at(&run.rig, 0, run.rig.trace().last().map(|s| s.t).unwrap_or(cont));
    eprintln!("{}: boot_epoch {before:?} -> {after:?}", run.c.name);
    if d >= 2.5 {
        if before == after {
            run.problem(format!("the HAL was stopped for {d} s (> the 1.7 s trip) but the reactor's boot_epoch did not change: no power loss detected, no re-init"));
        }
    } else if d <= 1.0 && before != after {
        run.problem(format!("boot_epoch {before:?} -> {after:?} after a {d} s stop (below the trip: no power loss)"));
    }
    let healthy = first_healthy_after(&run.rig, 0, cont);
    let rec = healthy.map(|t| t - cont);
    eprintln!("{}: reactor healthy again {rec:?} s after the resume", run.c.name);
    // No time is promised (docs/hal.md 7.7: boot wait, re-initialisation; then the
    // reactor's next poll): a cycle period is "a reasonable time".
    let bound = PERIOD;
    match rec {
        Some(r) if r > bound => run.problem(format!("W10/RR2: recovery took {r:.0} s after a {d} s HAL stop (expected <= {bound:.0} s)")),
        None => run.problem("the reactor was never healthy again".into()),
        _ => {}
    }
    // Failed transfers / quarantine right after the resume (W10).
    let max_fail = run.rig.trace().iter().filter(|s| s.t >= cont && s.t <= cont + 30.0).filter_map(|s| s.reactors[0].consecutive_failures).max().unwrap_or(0);
    let faulted = run.rig.trace().iter().any(|s| s.t >= cont && matches!(s.reactors[0].hal_state, Some(ReactorState::Faulted { .. })));
    eprintln!("{}: consecutive_failures max {max_fail} in 30 s after the resume; Faulted seen: {faulted}", run.c.name);
    if faulted {
        run.problem(format!("W10: the reactor became Faulted after a {d} s HAL stop"));
    }
    let log = run.rig.log_text();
    let jam = log.lines().filter(|l| l.contains("jam") || l.contains("quarantin")).count();
    eprintln!("{}: {jam} HAL log lines mention jam/quarantine", run.c.name);
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_0_5s_idle() {
    let mut run = go(Case::new("hal-stop-0.5s", Process::Hal, 100.0, Some(0.5)).tail(130.0));
    hal_checks(&mut run, 0.5);
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_1s_idle() {
    let mut run = go(Case::new("hal-stop-1s", Process::Hal, 100.0, Some(1.0)).tail(130.0));
    hal_checks(&mut run, 1.0);
    run.finish();
}

/// 3 s: above the watchdog trip, below every RPC deadline. W9 / W10.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_3s_idle() {
    let mut run = go(Case::new("hal-stop-3s", Process::Hal, 100.0, Some(3.0)));
    hal_checks(&mut run, 3.0);
    run.finish();
}

/// 3 s while pump2 runs (cycle 2).
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_3s_during_pump_run() {
    let mut run = go(Case::new("hal-stop-3s-pump-run", Process::Hal, 67.0, Some(3.0)));
    hal_checks(&mut run, 3.0);
    run.finish();
}

/// 3 s during the stirrer spin-up (legacy sequence).
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_3s_during_spin_up() {
    let mut run = go(Case::new("hal-stop-3s-spin-up", Process::Hal, 73.5, Some(3.0)));
    hal_checks(&mut run, 3.0);
    run.finish();
}

/// 10 s during pump 2's run in minute 2: the pump must be cut by the
/// watchdog (on-time grows by at most trip + sampling), not run on.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_10s_pump_is_cut_by_the_watchdog() {
    let mut run = go(Case::new("hal-stop-10s-pump-run", Process::Hal, 67.0, Some(10.0)));
    hal_checks(&mut run, 10.0);
    let stop = run.stop_t();
    let cont = run.cont_t();
    let b = pump_total_at(&run.rig, 0, 1, stop);
    let a = run.rig.trace().iter().find(|s| s.t >= cont && s.hal_reachable).and_then(|s| s.reactors[0].pump_on_total_s.map(|v| v[1]));
    eprintln!("pump2 on-time before the stop {b:?}, first reading after the resume {a:?}");
    match (b, a) {
        // The trip, plus what the pump ran between the last reading and the stop (the
        // readings are 1 s apart, more on a busy host). Uncut it would run 6 s on.
        (Some(b), Some(a)) if a - b > 1.7 + 2.5 => run.problem(format!(
            "pump2 on-time grew by {:.1} s across a 10 s HAL stop: the simulated watchdog (1.7 s) did not cut it",
            a - b
        )),
        (Some(_), Some(_)) => {}
        _ => run.problem("no pump totals around the stop".into()),
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_15s_reactors_pause_and_recover() {
    let mut run = go(Case::new("hal-stop-15s", Process::Hal, 100.0, Some(15.0)));
    hal_checks(&mut run, 15.0);
    let (stop, cont) = (run.stop_t(), run.cont_t());
    // "Reactors: info deadline 3 s x 3: pause after about 15 s".
    if !run.rig.event_times(0, "device_unavailable").iter().any(|t| *t > stop && *t < cont + 20.0) {
        eprintln!("hal-stop-15s: no device_unavailable event (the run did not pause)");
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_45s_leases_and_ttls_expire() {
    let mut run = go(Case::new("hal-stop-45s", Process::Hal, 100.0, Some(45.0)));
    hal_checks(&mut run, 45.0);
    run.finish();
}

/// W6: how long does the supervisor take to replace a stopped HAL? Stop for
/// 150 s; measure from the stop to the new HAL's pid.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_150s_supervisor_replaces_the_hal() {
    let mut run = go(Case::new("hal-stop-150s", Process::Hal, 100.0, Some(150.0)).tail(240.0));
    let stop = run.stop_t();
    let first = run.rig.trace().iter().find(|s| s.t <= stop).and_then(|s| s.pids.iter().find(|(n, _)| n == "hal").map(|(_, p)| *p));
    let replaced = run.rig.trace().iter().find(|s| s.t > stop && s.pids.iter().any(|(n, p)| n == "hal" && Some(*p) != first)).map(|s| s.t - stop);
    eprintln!("W6: the stopped HAL was replaced {replaced:?} s after the stop (runs paused meanwhile)");
    match replaced {
        None => run.problem("W6: the supervisor never replaced the HAL that was stopped for 150 s".into()),
        // 6 failed polls (5 s apart, 10 s deadline each: 30-90 s), 30 s from SIGTERM to
        // SIGKILL, the respawn back-off, the new HAL's start and the rig's sampling.
        Some(r) if r > 135.0 => run.problem(format!("W6: the supervisor needed {r:.0} s to replace a stopped HAL (design: SIGTERM after 30-90 s + 30 s grace)")),
        Some(_) => {}
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_kill_idle_respawn_and_reapply() {
    let mut run = go(Case::new("hal-kill", Process::Hal, 100.0, None));
    let kill = run.stop_t();
    if !pid_changed(&run.rig, "hal") {
        run.problem("the HAL was not respawned".into());
    }
    if !run.rig.event_times(0, "outputs_reapplied").iter().any(|t| *t > kill) {
        run.problem("no `outputs_reapplied` after the HAL respawn".into());
    }
    if !stirred_between(&run.rig, 0, kill, kill + 150.0) {
        run.problem("the stirrer was not on again within 150 s of the HAL kill".into());
    }
    // The reactor processes survive a HAL restart.
    if pid_changed(&run.rig, "reactor0") {
        run.problem("the reactor process changed on a HAL kill".into());
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_kill_during_pump_run() {
    let mut run = go(Case::new("hal-kill-pump-run", Process::Hal, 67.5, None));
    if !pid_changed(&run.rig, "hal") {
        run.problem("the HAL was not respawned".into());
    }
    run.finish();
}

/// The edge of the watchdog trip: stops of 1.5 .. 2.5 s in steps of 0.25 s,
/// 25 s apart. `power_lost` must catch every reactor that dropped; those
/// that did not are untouched. Asserts only what is certain (<= 1.0 s: no
/// loss; >= 2.5 s: loss) and reports the edge.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_edge_sweep() {
    let durations = [1.5, 1.75, 2.0, 2.25, 2.5];
    let mut sc = base("hal-stop-edge-sweep").reactors(2);
    let mut t = 80.0;
    for d in durations {
        sc = sc.at(secs(t), signal(Process::Hal, Sig::Stop)).at(secs(t + d), signal(Process::Hal, Sig::Cont));
        t += 25.0;
    }
    let sc = sc.at(secs(t), expect_within(secs(60.0), event("od.measured"))).run_for(secs(t + 120.0));
    let (result, rig) = on_stack(&sc);
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    for (i, d) in durations.iter().enumerate() {
        let at = t0 + 80.0 + 25.0 * i as f64;
        for r in 0..2 {
            let b = epoch_at(&rig, r, at - 0.5);
            let a = epoch_at(&rig, r, at + 20.0);
            eprintln!("edge {d} s: reactor {r}: boot_epoch {b:?} -> {a:?}");
            if *d >= 2.5 && b == a {
                problems.push(format!("stop {d} s: reactor {r} kept boot_epoch {b:?} (no power loss seen)"));
            }
        }
    }
    verdict(&result, &problems);
}

/// RR1 "stutter": 1 s stop / 0.3 s run for 60 s. Each run lets the watchdog
/// toggle again, so the reactors never lose power while the HAL is mostly
/// frozen: the TTL / lease bookkeeping runs on monotonic time, the heater and
/// the stirrer are still released on time (V2 is the check).
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stutter_1s_stop_0_3s_run() {
    let mut sc = base("hal-stutter");
    let mut t = 100.0;
    while t < 160.0 {
        sc = sc.at(secs(t), signal(Process::Hal, Sig::Stop)).at(secs(t + 1.0), signal(Process::Hal, Sig::Cont));
        t += 1.3;
    }
    let sc = sc.at(secs(t), expect_within(secs(90.0), event("od.measured"))).run_for(secs(t + 200.0));
    let (result, rig) = on_stack(&sc);
    let mut problems = Vec::new();
    let t0 = rig.activated_at("chemostat").unwrap();
    let (a, b) = (epoch_at(&rig, 0, t0 + 99.0), epoch_at(&rig, 0, t0 + t));
    eprintln!("stutter: boot_epoch {a:?} -> {b:?}");
    if let (Some(reference), Some(healthy)) = (last_measured_before(&rig, 0, t0 + 100.0), first_healthy_after(&rig, 0, t0 + t)) {
        if let Err(e) = on_grid(&rig, 0, reference, healthy + PERIOD, t0 + t + 200.0, 3.0) {
            problems.push(e);
        }
    }
    verdict(&result, &problems);
}

// ---------------------------------------------------------------------------
// The supervisor (P3), the web service (P4), everything at once (P5)
// ---------------------------------------------------------------------------

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn supervisor_stop_45s_runs_are_unaffected() {
    let run = go(Case::new("supervisor-stop-45s", Process::Supervisor, 100.0, Some(45.0)));
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn supervisor_kill_new_supervisor_adopts_the_children() {
    let mut run = go(Case::new("supervisor-kill", Process::Supervisor, 100.0, None));
    // V11 (strict) already checks that the HAL and reactor pids did not change.
    let kill = run.stop_t();
    let s = run.rig.supervisor().list_reactors();
    match s {
        Ok(l) if l.len() == 1 => {}
        other => run.problem(format!("the new supervisor does not list the reactor: {other:?}")),
    }
    if !run.rig.trace().iter().any(|s| s.t > kill && s.pids.iter().any(|(n, p)| n == "supervisor" && *p != 0)) {
        run.problem("no supervisor pid after the kill".into());
    }
    run.finish();
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn web_stop_30s_control_is_unaffected() {
    let (result, rig) = {
        let sc = base("web-stop-30s")
            .at(secs(100.0), signal(Process::Web, Sig::Stop))
            .at(secs(130.0), signal(Process::Web, Sig::Cont))
            .at(secs(135.0), expect_within(secs(60.0), event("od.measured")))
            .run_for(secs(300.0));
        let _quiet = quiet_host();
        let mut rig = StackRig::start(StackOptions { web: true, ..StackOptions::for_scenario(&sc) }).expect("stack");
        let r = sc.run(&mut rig);
        (r, rig)
    };
    let mut problems = Vec::new();
    let t0 = rig.activated_at("chemostat").unwrap();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.0, 4) {
        problems.push(e);
    }
    match rig.web_get("/") {
        Ok(200) => {}
        other => problems.push(format!("the web service does not answer after SIGCONT: {other:?}")),
    }
    verdict(&result, &problems);
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn web_kill_control_is_unaffected_and_web_comes_back() {
    let sc = base("web-kill").at(secs(100.0), signal(Process::Web, Sig::Kill)).at(secs(105.0), expect_within(secs(60.0), event("od.measured"))).run_for(secs(300.0));
    let _quiet = quiet_host();
    let mut rig = StackRig::start(StackOptions { web: true, ..StackOptions::for_scenario(&sc) }).expect("stack");
    let result = sc.run(&mut rig);
    let mut problems = Vec::new();
    let t0 = rig.activated_at("chemostat").unwrap();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 300.0, 2.0, 4) {
        problems.push(e);
    }
    match rig.web_get("/") {
        Ok(200) => {}
        other => problems.push(format!("the restarted web service does not answer: {other:?}")),
    }
    verdict(&result, &problems);
}

/// P5: everything stopped at once (the CPU-starvation freeze) for 20 s.
/// After the resume nothing restarts and everything is back.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn whole_stack_freeze_20s() {
    let mut sc = base("whole-stack-freeze-20s");
    for p in [Process::Supervisor, Process::Hal, Process::Reactor(0)] {
        sc = sc.at(secs(100.0), signal(p, Sig::Stop));
    }
    for p in [Process::Reactor(0), Process::Hal, Process::Supervisor] {
        sc = sc.at(secs(120.0), signal(p, Sig::Cont));
    }
    let sc = sc.at(secs(121.0), expect_within(secs(200.0), event("od.measured"))).at(secs(121.0), expect_within(secs(60.0), run_joined())).run_for(secs(330.0));
    let (result, rig) = on_stack(&sc);
    let mut problems = Vec::new();
    let t0 = rig.activated_at("chemostat").unwrap();
    if let (Some(reference), Some(healthy)) = (last_measured_before(&rig, 0, t0 + 100.0), first_healthy_after(&rig, 0, t0 + 120.0)) {
        if let Err(e) = on_grid(&rig, 0, reference, healthy + PERIOD, t0 + 330.0, 3.0) {
            problems.push(e);
        }
    }
    verdict(&result, &problems);
}

// ---------------------------------------------------------------------------
// CPU starvation (P6, W3, W8)
// ---------------------------------------------------------------------------

/// Busy-loop processes at a lower priority than the stack's (it is a shared
/// host), twice as many as cores, for the whole scenario. The watchdog
/// must keep its rate (V12), no handler may miss its deadline (V7), the
/// cycle keeps its period. No other scenario runs meanwhile (`HOST_LOAD`).
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn cpu_starvation_busy_loops() {
    let _alone = HOST_LOAD.write().unwrap_or_else(|e| e.into_inner());
    let n = 2 * std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut spinners = Vec::new();
    for _ in 0..n {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "while :; do :; done"]);
        // SAFETY: setpriority(2) between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                // Relative to the test's own priority (it may be run with `nice`;
                // an absolute value below it would be refused).
                let own = libc::getpriority(libc::PRIO_PROCESS, 0);
                libc::setpriority(libc::PRIO_PROCESS, 0, (own + 5).min(19));
                Ok(())
            });
        }
        spinners.push(cmd.spawn().expect("spawning a busy loop"));
    }
    let sc = base("cpu-starvation").run_for(secs(200.0));
    let (result, rig) = sc.run_on_stack();
    for mut s in spinners {
        let _ = s.kill();
        let _ = s.wait();
    }
    let t0 = rig.activated_at("chemostat").unwrap();
    let mut problems = Vec::new();
    if let Err(e) = period_ok(&rig, 0, t0 + 5.0, t0 + 200.0, 3.0, 3) {
        problems.push(e);
    }
    verdict(&result, &problems);
}

