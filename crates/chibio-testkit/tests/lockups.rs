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
    waive: &'static [Inv],
}

impl Case {
    fn new(name: &'static str, process: Process, at: f64, stop: Option<f64>) -> Case {
        Case { name, process, at, stop, tail: 200.0, reactors: 1, allow_script_error: None, waive: &[] }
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
    fn waive(mut self, w: &'static [Inv]) -> Case {
        self.waive = w;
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
        for w in self.waive {
            sc = sc.waive(*w);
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
fn supervisor_kill_restarts_the_stack() {
    // Since WP13a a supervisor death restarts the whole stack (proposal 7):
    // the children exit through the parent pipe, the new supervisor starts
    // them afresh (V11's "pids unchanged" no longer holds for this case).
    let mut run = go(Case::new("supervisor-kill", Process::Supervisor, 100.0, None).waive(&[Inv::V11]));
    let kill = run.stop_t();
    // The records around each gap in the database (V9).
    if let Ok(db) = run.rig.db_path() {
        if let Ok(recs) = chibio_control::storage::db::DbReader::open(&db).and_then(|d| d.records(run.rig.device(0), 0, None)) {
            for w in recs.windows(2) {
                if w[1].seq != w[0].seq + 1 {
                    eprintln!("gap in the database: {:?} -> {:?}", w[0], w[1]);
                }
            }
        }
    }
    if let Err(e) = chibio_api::control::ReactorControl::ping(run.rig.reactor(0)) {
        run.problem(format!("the reactor does not answer after the stack restarted: {e}"));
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

// ---------------------------------------------------------------------------
// The datalogger (phase A of docs/proposal-rpc-redesign.md, WP9a)
// ---------------------------------------------------------------------------

/// Starts of the settling phases of reactor `r` (the stirrer going from on
/// to off) in the trace, rig seconds. Read from the simulator's ground
/// truth, so they show that control went on even where records were lost.
fn settle_starts(rig: &StackRig, r: usize) -> Vec<f64> {
    let mut out = Vec::new();
    let mut was_on = false;
    for s in rig.trace() {
        let Some(stir) = s.reactors[r].stir else { continue };
        let on = stir > 0.0;
        if was_on && !on {
            out.push(s.t);
        }
        was_on = on;
    }
    out
}

/// Control was unaffected by the datalogger in `[from, to]`: every reactor
/// answered every observation, and its settling phases kept the 60 s grid
/// (the measurement handler, the pumps and the stirrer are driven by the
/// cycle; a reactor waiting for the datalogger would show here).
fn control_unaffected(run: &mut Run, from: f64, to: f64) {
    for r in 0..run.c.reactors {
        let missed = run.rig.trace().iter().filter(|s| s.t >= from && s.t <= to && !s.reactors[r].reachable).count();
        if missed > 0 {
            run.problem(format!("reactor {r}: did not answer {missed} observations in [{from:.0}, {to:.0}]"));
        }
        let ts: Vec<f64> = settle_starts(&run.rig, r).into_iter().filter(|t| *t >= from && *t <= to).collect();
        if ts.len() < 3 {
            run.problem(format!("reactor {r}: only {} settling phases in [{from:.0}, {to:.0}]: {ts:.1?}", ts.len()));
        }
        for w in ts.windows(2) {
            if (w[1] - w[0] - PERIOD).abs() > 3.0 {
                run.problem(format!("reactor {r}: settling phases {:.1} s apart at t={:.0} (nominal {PERIOD} s)", w[1] - w[0], w[1]));
            }
        }
    }
}

/// The web's stream went on: for every reactor an `updates` event after
/// `after` (rig s) continues above the newest `seq` it had sent before
/// `before`, within `within` s of `after`.
fn web_stream_recovers(run: &mut Run, ws: &WebStream, before: f64, after: f64, within: f64) {
    for r in 0..run.c.reactors {
        let ups = ws.updates(run.rig.device(r));
        let old = ups.iter().filter(|u| u.0 < before).map(|u| u.1).max();
        let Some(old) = old else {
            run.problem(format!("reactor {r}: the web streamed no updates before t={before:.0}"));
            continue;
        };
        match ups.iter().find(|u| u.0 >= after && u.1 > old) {
            Some(u) if u.0 - after <= within => {
                eprintln!("reactor {r}: web updates continue {:.1} s after t={after:.0} (seq {old} -> {})", u.0 - after, u.1);
            }
            other => run.problem(format!("reactor {r}: no web update above seq {old} within {within} s of t={after:.0} (first after: {other:?})")),
        }
    }
    let closed: Vec<(f64, String)> =
        ws.events().into_iter().filter(|e| e.event == "_closed").map(|e| (e.t, e.data.to_string())).collect();
    if !closed.is_empty() {
        eprintln!("the web stream's connection ended {} times: {closed:?}", closed.len());
    }
}

/// The records of every device in the experiment database: `seq` strictly
/// increasing, each gap preceded by a `records_lost` marker covering it.
/// Returns the markers' `(reactor, from, to, reason)`.
fn db_gaps_marked(run: &mut Run) -> Vec<(usize, u64, u64, String)> {
    let mut markers = Vec::new();
    let db = match run.rig.db_path() {
        Ok(p) => p,
        Err(e) => {
            run.problem(format!("no experiment database: {e}"));
            return markers;
        }
    };
    for r in 0..run.c.reactors {
        let recs = match chibio_control::storage::db::DbReader::open(&db).and_then(|d| d.records(run.rig.device(r), 0, None)) {
            Ok(v) => v,
            Err(e) => {
                run.problem(format!("reading the records of reactor {r}: {e}"));
                continue;
            }
        };
        let mut covered = 0u64;
        for x in &recs {
            if x.seq <= covered {
                run.problem(format!("reactor {r}: seq {} after {covered} in the database (a duplicate)", x.seq));
            } else if x.seq != covered + 1 && covered > 0 {
                run.problem(format!("reactor {r}: seq {} follows {covered} without a records_lost marker", x.seq));
            }
            // The datalogger's own marker after an unclean stop counts no
            // records (`RecordsLostData`: a time span); a sender's names its seqs.
            if let Some(g) = chibio_api::data::RecordsLost::of(x) {
                markers.push((r, g.from, g.to, format!("{:?}", g.reason)));
            } else if let chibio_api::data::RecordBody::Event { event, data } = &x.body {
                if event == chibio_api::data::events::RECORDS_LOST {
                    markers.push((r, x.seq, x.seq, data.to_string()));
                }
            }
            covered = chibio_api::data::RecordsLost::covered_by(x);
        }
        eprintln!("reactor {r}: {} records in the database, up to seq {covered}", recs.len());
    }
    eprintln!("records_lost markers: {markers:?}");
    markers
}

/// A stack with the web service, a browser stand-in on the web's stream,
/// and `c`'s lock-up of the datalogger. `hooks` adds rig hooks (relative to
/// the activation of `chemostat`) before the run.
fn go_datalogger(c: Case, hooks: impl FnOnce(&mut StackRig)) -> (Run, WebStream) {
    eprintln!("=== {} ===", c.name);
    let sc = c.scenario();
    let mut rig = StackRig::start(StackOptions { web: true, ..StackOptions::for_scenario(&sc) }).expect("stack");
    let ws = rig.watch_web_stream();
    hooks(&mut rig);
    let result = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").expect("chemostat activated");
    (Run { result, rig, t0, c, problems: Vec::new() }, ws)
}

/// 20 s SIGSTOP of the datalogger while two reactors append and the web
/// streams: below the supervisor's escalation (6 failed polls of 5 s), so
/// nothing restarts (V11 strict). The reactors keep regulating and
/// answering (their send queue never blocks control); after SIGCONT the
/// records arrive (the send buffers hold 20 s of them: no gap expected)
/// and the web's stream continues.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn datalogger_stop_20s_reactors_append_web_streams() {
    let (mut run, ws) = go_datalogger(Case::new("datalogger-stop-20s", Process::Datalogger, 100.0, Some(20.0)).reactors(2), |_| {});
    let (stop, cont) = (run.stop_t(), run.cont_t());
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(cont);
    let from = run.t0 + 5.0;
    control_unaffected(&mut run, from, end);
    // The records of the stop arrived: every measurement is in the database.
    for r in 0..2 {
        let p = period_ok(&run.rig, r, run.t0 + 5.0, end, 3.0, 4);
        run.check(p);
    }
    let markers = db_gaps_marked(&mut run);
    if !markers.is_empty() {
        run.problem(format!("records lost in a 20 s stop (the send buffers should hold them): {markers:?}"));
    }
    web_stream_recovers(&mut run, &ws, stop, cont, 15.0);
    run.finish();
}

/// 45 s: below the non-RT liveness timeout (60 s, proposal 7): the
/// supervisor's polls fail, but it neither stops nor replaces the
/// datalogger (V11 strict). Control is unaffected, any gap is marked, the
/// web's stream continues.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn datalogger_stop_45s_below_the_liveness_timeout() {
    let c = Case::new("datalogger-stop-45s", Process::Datalogger, 100.0, Some(45.0)).reactors(2);
    let (mut run, ws) = go_datalogger(c, |_| {});
    let (stop, cont) = (run.stop_t(), run.cont_t());
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(cont);
    if pid_changed(&run.rig, "datalogger") {
        run.problem("the datalogger was replaced after a 45 s stop (the liveness timeout is 60 s)".into());
    }
    let from = run.t0 + 5.0;
    control_unaffected(&mut run, from, end);
    db_gaps_marked(&mut run);
    web_stream_recovers(&mut run, &ws, stop, cont, 30.0);
    run.finish();
}

/// 90 s: the supervisor escalates (SIGTERM after 60 s without an answer,
/// SIGKILL after the grace) and respawns the datalogger while the reactors keep
/// sending. What the killed one held is lost and marked as a gap; control
/// is unaffected throughout; the web's stream continues.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn datalogger_stop_90s_killed_and_replaced() {
    let c = Case::new("datalogger-stop-90s", Process::Datalogger, 100.0, Some(90.0)).reactors(2).waive(&[Inv::V11]);
    let (mut run, ws) = go_datalogger(c, |_| {});
    let stop = run.stop_t();
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(stop);
    if !pid_changed(&run.rig, "datalogger") {
        run.problem("the datalogger was not replaced during a 90 s stop".into());
    }
    let from = run.t0 + 5.0;
    control_unaffected(&mut run, from, end);
    let markers = db_gaps_marked(&mut run);
    if markers.is_empty() {
        run.problem("no records_lost marker after the stopped datalogger was killed".into());
    }
    // The new datalogger is up about 61 s after the stop.
    web_stream_recovers(&mut run, &ws, stop, stop + 60.0, 40.0);
    run.finish();
}

/// SIGKILL of the datalogger in the middle of a commit: another connection
/// holds the database's write lock, so the committer, which has copied its
/// round out of the board, waits in `BEGIN IMMEDIATE` (busy timeout 5 s)
/// when the kill comes. (A kill inside SQLite's own writes is covered by
/// the datalogger's multi-process crash tests.) The supervisor respawns it;
/// the experiment stays open (the new datalogger and the reactors carry on
/// in it); nothing is duplicated; the lost records are marked; the web's
/// stream continues.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn datalogger_kill_during_commit() {
    let c = Case::new("datalogger-kill-during-commit", Process::Datalogger, 104.0, None).reactors(2);
    let (mut run, ws) = go_datalogger(c, |rig| {
        rig.at_activation("chemostat", secs(100.0), "database write lock (5 s)", |rig| {
            let path = rig.db_path().expect("experiment database");
            std::thread::spawn(move || {
                let c = rusqlite::Connection::open(&path).expect("opening the database");
                c.execute_batch("BEGIN IMMEDIATE").expect("taking the write lock");
                std::thread::sleep(std::time::Duration::from_secs(5));
                let _ = c.execute_batch("ROLLBACK");
            });
        });
    });
    let kill = run.stop_t();
    let end = run.rig.trace().last().map(|s| s.t).unwrap_or(kill);
    if !pid_changed(&run.rig, "datalogger") {
        run.problem("the killed datalogger was not respawned".into());
    }
    if !run.rig.log_text().lines().any(|l| l.contains("chibio-datalogger exited")) {
        run.problem("the supervisor did not log the datalogger's exit".into());
    }
    match run.rig.manager().current_experiment() {
        Ok(Some(e)) if e.file.ended.is_none() => {}
        other => run.problem(format!("the experiment is not open after the datalogger's restart: {other:?}")),
    }
    let from = run.t0 + 5.0;
    control_unaffected(&mut run, from, end);
    let markers = db_gaps_marked(&mut run);
    if markers.is_empty() {
        run.problem("no records_lost marker: the records held by the killed datalogger were not marked".into());
    }
    // Committed again after the restart: the database grows well past the gap.
    for r in 0..2 {
        let newest = chibio_testkit::stack::newest_committed_seq(&run.rig.db_path().unwrap(), run.rig.device(r)).unwrap_or(0);
        if let Some(m) = markers.iter().rfind(|m| m.0 == r) {
            if newest <= m.2 + 10 {
                run.problem(format!("reactor {r}: the database stops at seq {newest}, just past the gap {}..={}", m.1, m.2));
            }
        }
    }
    web_stream_recovers(&mut run, &ws, kill, kill, 30.0);
    run.finish();
}


// ---------------------------------------------------------------------------
// WP9b (docs/proposal-rpc-redesign.md 12, 13): full buffers, connection
// counts, a stop behind a long manual measurement, the non-RT children
// under load
// ---------------------------------------------------------------------------

/// A stack with `c`'s lock-up and `hooks` added before the run (no web).
fn go_hooked(c: Case, hooks: impl FnOnce(&mut StackRig)) -> Run {
    eprintln!("=== {} ===", c.name);
    let sc = c.scenario();
    let _quiet = quiet_host();
    let mut rig = StackRig::start(StackOptions::for_scenario(&sc)).expect("stack");
    hooks(&mut rig);
    let result = sc.run(&mut rig);
    let t0 = rig.activated_at("chemostat").expect("chemostat activated");
    Run { result, rig, t0, c, problems: Vec::new() }
}

/// The socket inodes of process `pid` (its connections and listeners).
fn socket_inodes(pid: u32) -> std::collections::BTreeSet<u64> {
    let mut out = std::collections::BTreeSet::new();
    let Ok(dir) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return out };
    for e in dir.flatten() {
        if let Ok(l) = std::fs::read_link(e.path()) {
            let l = l.to_string_lossy();
            if let Some(n) = l.strip_prefix("socket:[").and_then(|s| s.strip_suffix(']')) {
                if let Ok(n) = n.parse() {
                    out.insert(n);
                }
            }
        }
    }
    out
}

/// Samples the sockets of some processes every 200 ms: for each, the time
/// (rig seconds) each socket was first seen. A reconnect is a new socket on
/// both ends.
#[derive(Clone, Default)]
struct SocketLog(std::sync::Arc<std::sync::Mutex<FirstSeen>>);

/// Per process: (rig time, socket inode) of each socket when first seen.
type FirstSeen = std::collections::BTreeMap<String, Vec<(f64, u64)>>;

impl SocketLog {
    /// Starts sampling `procs` (name, pid) from rig time `t` on, for `secs`.
    fn start(procs: Vec<(String, u32)>, t: f64, secs: f64) -> SocketLog {
        let log = SocketLog::default();
        let l = log.clone();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let mut seen: std::collections::BTreeMap<String, std::collections::BTreeSet<u64>> = Default::default();
            while t0.elapsed().as_secs_f64() < secs {
                let now = t + t0.elapsed().as_secs_f64();
                for (name, pid) in &procs {
                    let s = seen.entry(name.clone()).or_default();
                    for i in socket_inodes(*pid) {
                        if s.insert(i) {
                            l.0.lock().unwrap().entry(name.clone()).or_default().push((now, i));
                        }
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
        });
        log
    }
    /// Sockets of `name` first seen in `[a, b)`.
    fn new_between(&self, name: &str, a: f64, b: f64) -> usize {
        self.0.lock().unwrap().get(name).map_or(0, |v| v.iter().filter(|(t, _)| *t >= a && *t < b).count())
    }
}

/// Rig time now, from inside a hook (the hook runs at `due`).
fn hook_clock(rig: &StackRig) -> f64 {
    rig.trace().last().map(|s| s.t).unwrap_or(0.0)
}

/// What a flooding connection saw.
#[derive(Debug, Default)]
struct Flood {
    /// Requests queued before the send buffer was full.
    queued: usize,
    /// The send buffer was full (`EAGAIN`) while the HAL was stopped.
    full: bool,
    /// The HAL closed the connection (seconds after the flood's start).
    closed_after: Option<f64>,
}

/// One connection to the HAL that sends `health` requests (deadline
/// `deadline` from the send) without reading a reply, until its send buffer
/// is full; then it waits, sending one more request each second, for the
/// HAL to close it (its replies find our receive buffer full), for at most
/// `watch`.
fn flood_hal(path: std::path::PathBuf, deadline: std::time::Duration, watch: std::time::Duration) -> Flood {
    use chibio_cq::services::hal as w;
    use chibio_cq::sock::{self, SendError};
    use chibio_cq::wire::{MsgKind, RequestHeader, encode_request};
    use std::os::fd::AsFd;
    let mut f = Flood::default();
    let opts = chibio_cq::ClientOptions::new(w::SERVICE, "lockups/flood", chibio_cq::service::BUILD_VERSION);
    let Ok(fd) = sock::connect(&path, std::time::Duration::from_secs(1), opts.send_buffer) else { return f };
    if sock::send(fd.as_fd(), &opts.hello_message()).is_err() {
        return f;
    }
    let body = chibio_cq::encode(&w::health::Request { from: None }).expect("encodes");
    let t0 = std::time::Instant::now();
    let mut id = 0u64;
    let mut next_probe = t0;
    while t0.elapsed() < watch {
        if f.full && std::time::Instant::now() < next_probe {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        id += 1;
        let h = RequestHeader {
            kind: MsgKind::Request,
            flags: 0,
            command: w::health::ID,
            sender: std::process::id(),
            request_id: id,
            deadline: chibio_cq::MonoNs::after(deadline).as_nanos(),
        };
        match sock::send(fd.as_fd(), &encode_request(&h, &body)) {
            Ok(()) if !f.full => f.queued += 1,
            Ok(()) => {}
            Err(SendError::Busy) => f.full = true,
            Err(SendError::PeerGone) => {
                f.closed_after = Some(t0.elapsed().as_secs_f64());
                break;
            }
            Err(_) => break,
        }
        if f.full {
            next_probe = std::time::Instant::now() + std::time::Duration::from_secs(1);
        }
    }
    f
}

/// The HAL stopped for 5 s while foreign connections fill its request
/// buffers (they send without reading). After SIGCONT the HAL works through
/// the backlog: expired requests are dropped, a reply that finds a full
/// buffer closes that connection (proposal 4.5); the HAL is not restarted
/// (V11 strict), answers again at once and the reactor recovers as after
/// any 5 s stop.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn hal_stop_5s_with_full_buffers() {
    let floods: std::sync::Arc<std::sync::Mutex<Vec<(&'static str, Flood)>>> = Default::default();
    let answered: std::sync::Arc<std::sync::Mutex<Option<f64>>> = Default::default();
    let (fl, an) = (floods.clone(), answered.clone());
    let mut run = go_hooked(Case::new("hal-stop-5s-full-buffers", Process::Hal, 100.0, Some(5.0)), move |rig| {
        rig.at_activation("chemostat", secs(100.3), "flood the stopped HAL", move |rig| {
            let path = chibio_cq::services::hal::socket_path(rig.socket_dir());
            let hal = chibio_cq::services::hal::HalClient::new(&path, "lockups/after").with_deadline(std::time::Duration::from_secs(1));
            let mut threads = Vec::new();
            // Expired by the SIGCONT (dropped), and still due (answered into a full buffer).
            for (kind, d) in [("expired", 2.0), ("expired", 2.0), ("due", 60.0), ("due", 60.0)] {
                let (fl, path) = (fl.clone(), path.clone());
                threads.push(std::thread::spawn(move || {
                    let f = flood_hal(path, std::time::Duration::from_secs_f64(d), std::time::Duration::from_secs(40));
                    fl.lock().unwrap().push((kind, f));
                }));
            }
            std::thread::spawn(move || {
                // The SIGCONT is about 4.7 s after this hook.
                let t0 = std::time::Instant::now();
                std::thread::sleep(std::time::Duration::from_secs_f64(4.8));
                while t0.elapsed() < std::time::Duration::from_secs(60) {
                    if chibio_api::hal::Controller::health(&hal, None).is_ok() {
                        *an.lock().unwrap() = Some(t0.elapsed().as_secs_f64() - 4.7);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            });
        });
    });
    hal_checks(&mut run, 5.0);
    let floods = floods.lock().unwrap();
    eprintln!("floods: {floods:?}; a new connection answered {:?} s after SIGCONT", answered.lock().unwrap());
    if floods.len() != 4 || floods.iter().any(|(_, f)| !f.full) {
        run.problem(format!("the flooders did not fill their buffers while the HAL was stopped: {floods:?}"));
    }
    for (kind, f) in floods.iter() {
        if *kind == "due" && f.closed_after.is_none() {
            run.problem(format!("the HAL did not close a connection whose replies found a full buffer: {f:?}"));
        }
    }
    match *answered.lock().unwrap() {
        Some(a) if a <= 5.0 => {}
        other => run.problem(format!("the HAL answered a fresh connection {other:?} s after SIGCONT (expected <= 5 s)")),
    }
    run.finish();
}

/// The reactor stopped for 20 s in its measurement handler: the HAL's
/// replies to its calls wait in its connections, its leases run out (the
/// measurement fails: "it took too long", the script's own check). On
/// SIGCONT the late replies are discarded, the connections stay: no storm
/// of reconnects. A call connection holds one call, so the HAL's replies to
/// a stopped reactor never fill a buffer (`EAGAIN` on a reply is in
/// `hal_stop_5s_with_full_buffers`). Counted: the sockets the HAL and the
/// reactor open in the minute after SIGCONT against the minute before the
/// stop.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn reactor_stop_20s_while_the_hal_replies_no_reconnect_storm() {
    let log: std::sync::Arc<std::sync::Mutex<Option<SocketLog>>> = Default::default();
    let l2 = log.clone();
    let mut run = go_hooked(Case::new("reactor-stop-20s-hal-replies", Process::Reactor(0), 65.3, Some(20.0)).allow_script_error("took too long"), move |rig| {
        rig.at_activation("chemostat", secs(0.0), "count sockets", move |rig| {
            let procs = [Process::Hal, Process::Reactor(0)].into_iter().filter_map(|p| rig.pid(p).map(|pid| (stack_invariants_name(p), pid))).collect();
            *l2.lock().unwrap() = Some(SocketLog::start(procs, hook_clock(rig), 250.0));
        });
    });
    let (stop, cont) = (run.stop_t(), run.cont_t());
    let log = log.lock().unwrap().clone().expect("socket log started");
    for name in ["hal", "reactor0"] {
        let before = log.new_between(name, stop - 60.0, stop);
        let after = log.new_between(name, cont, cont + 60.0);
        eprintln!("{name}: {before} new sockets in the minute before the stop, {after} in the minute after SIGCONT");
        // A reactor has about 10 HAL connections; all of them once again is
        // not a storm, dozens are.
        if after > before + 12 {
            run.problem(format!("{name}: {after} new sockets in the minute after SIGCONT ({before} before the stop): a reconnect storm"));
        }
    }
    if pid_changed(&run.rig, "reactor0") {
        run.problem("the reactor process was replaced during a 20 s stop".into());
    }
    run.finish();
}

fn stack_invariants_name(p: Process) -> String {
    chibio_testkit::stack_invariants::process_name(p)
}

/// A long manual measurement (OD, 16 readings, every bus operation 300 ms
/// slower) is running on the reactor's `measure` lane when the experiment's
/// `stop` arrives on the `lifecycle` lane: the stop doesn't wait for the
/// measurement (proposal 4.5, "Lanes"), the outputs are off long before the
/// measurement ends (after its current bus operation),
/// the measurement ends within its deadline, the laser is off afterwards and
/// the reactor process is not replaced.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn stop_during_a_long_manual_measure() {
    use chibio_api::control::{MeasureRequest, ReactorControl};
    #[derive(Debug, Default)]
    struct Times {
        measure: Option<(f64, String)>,
        stop: Option<(f64, f64, String)>,
    }
    let times: std::sync::Arc<std::sync::Mutex<Times>> = Default::default();
    let tm = times.clone();
    let sc = base("stop-during-long-manual-measure")
        .at(secs(99.0), inject(Fault::Slow { delay: std::time::Duration::from_millis(300) }, for_(secs(60.0))))
        .allow(log_errors("cancelled"))
        .run_for(secs(180.0));
    let _quiet = quiet_host();
    let mut rig = StackRig::start(StackOptions::for_scenario(&sc)).expect("stack");
    rig.at_activation("chemostat", secs(100.0), "long manual measure, then stop", move |rig| {
        let path = chibio_cq::services::reactor::ext_socket_path(rig.socket_dir(), rig.device(0));
        let mc = chibio_cq::services::reactor::ReactorClient::new(&path, "lockups/measure").with_deadline(std::time::Duration::from_secs(60));
        let sc_ = chibio_cq::services::reactor::ReactorClient::new(&path, "lockups/stop").with_deadline(std::time::Duration::from_secs(20));
        let t = hook_clock(rig);
        let tm2 = tm.clone();
        std::thread::spawn(move || {
            let t0 = std::time::Instant::now();
            let r = mc.measure(MeasureRequest::Od { n: 16 });
            tm2.lock().unwrap().measure = Some((t0.elapsed().as_secs_f64(), format!("{r:?}")));
        });
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let t0 = std::time::Instant::now();
            let r = sc_.lifecycle_state().and_then(|l| match (l.experiment, l.generation) {
                (Some(e), Some(g)) => sc_.stop(&e, g),
                _ => Err(chibio_api::control::ControlError::InvalidState { message: "not joined".into() }),
            });
            tm.lock().unwrap().stop = Some((t + 3.0 + t0.elapsed().as_secs_f64(), t0.elapsed().as_secs_f64(), format!("{r:?}")));
        });
    });
    let result = sc.run(&mut rig);
    let t = times.lock().unwrap();
    eprintln!("{t:?}");
    let mut problems = Vec::new();
    match &t.stop {
        Some((at, took, r)) if r.starts_with("Ok") => {
            let (at, took) = (*at, *took);
            if took > 5.0 {
                problems.push(format!("the stop took {took:.1} s behind a running manual measurement"));
            }
            let stir: Vec<(f64, f64)> =
                rig.trace().iter().filter(|s| s.t >= at - 2.0 && s.t <= at + 30.0).filter_map(|s| s.reactors[0].stir.map(|x| (s.t - at, x))).collect();
            eprintln!("stirrer around the stop (s after it, level): {stir:.2?}");
            // Every bus operation is 300 ms slower: the switch-off waits for
            // the measurement's current operation (a spectrum read with its
            // illumination, several seconds), not for the whole measurement.
            let off = rig.trace().iter().find(|s| s.t >= at && s.reactors[0].stir == Some(0.0)).map(|s| s.t);
            let measure_end = t.measure.as_ref().map(|m| at - 3.0 - took + m.0);
            match (off, measure_end) {
                (Some(o), Some(m)) if o - at <= 10.0 && o < m => {}
                _ => problems.push(format!("the stirrer was not off before the measurement ended: off at {off:?}, the measurement ended at {measure_end:?} (stop at {at:.1})")),
            }
            if let Some(on) = outputs_on(&rig, 0, at + 10.0) {
                problems.push(format!("outputs on 10 s after the stop: {on}"));
            }
        }
        other => problems.push(format!("the stop failed: {other:?}")),
    }
    match &t.measure {
        Some((took, _)) if *took <= 61.0 => {}
        other => problems.push(format!("the manual measurement did not end within its deadline: {other:?}")),
    }
    match rig.snapshot(0) {
        Ok(s) if s.output(chibio_api::ids::Output::Laser650).is_none_or(|o| o.level == 0.0) => {}
        other => problems.push(format!("the laser is not off at the end: {other:?}")),
    }
    if pid_changed(&rig, "reactor0") {
        problems.push("the reactor process was replaced".into());
    }
    verdict(&result, &problems);
}

/// Busy loops at a lower priority, twice as many as cores, while `f`
/// runs (the host has no RT without root: what is tested is that a starved
/// non-RT child is not killed in a loop).
fn with_busy_loops<T>(f: impl FnOnce() -> T) -> T {
    let _alone = HOST_LOAD.write().unwrap_or_else(|e| e.into_inner());
    let n = 2 * std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    let mut spinners = Vec::new();
    for _ in 0..n {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", "while :; do :; done"]);
        // SAFETY: setpriority(2) between fork and exec.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, || {
                let own = libc::getpriority(libc::PRIO_PROCESS, 0);
                libc::setpriority(libc::PRIO_PROCESS, 0, (own + 5).min(19));
                Ok(())
            });
        }
        spinners.push(cmd.spawn().expect("spawning a busy loop"));
    }
    let r = f();
    for mut s in spinners {
        let _ = s.kill();
        let _ = s.wait();
    }
    r
}

/// The distinct pids `name` had in the trace.
fn pids_of(rig: &StackRig, name: &str) -> Vec<u32> {
    let mut v: Vec<u32> = Vec::new();
    for s in rig.trace() {
        if let Some((_, p)) = s.pids.iter().find(|(n, _)| n == name) {
            if v.last() != Some(p) {
                v.push(*p);
            }
        }
    }
    v
}

/// A non-RT child starved under load: three stops of 20 s with 2 s of CPU
/// between them, below the liveness timeout (60 s) each: it answers in the
/// gaps and is never killed; control goes on.
fn starved_not_killed(name: &'static str, p: Process) {
    let mut sc = base(name).reactors(2);
    let mut t = 100.0;
    for _ in 0..3 {
        sc = sc.at(secs(t), signal(p, Sig::Stop)).at(secs(t + 20.0), signal(p, Sig::Cont));
        t += 22.0;
    }
    let sc = sc.run_for(secs(t + 120.0));
    let (result, rig) = with_busy_loops(|| sc.run_on_stack());
    let mut problems = Vec::new();
    let pn = stack_invariants_name(p);
    let pids = pids_of(&rig, &pn);
    eprintln!("{name}: {pn} pids {pids:?}");
    if pids.len() != 1 {
        problems.push(format!("{pn} was replaced while starved below the liveness timeout: pids {pids:?}"));
    }
    // Control went on: the settling phases (ground truth; the records'
    // times are the datalogger's, late while it is stopped) keep the grid.
    let t0 = rig.activated_at("chemostat").unwrap();
    for r in 0..2 {
        let ts: Vec<f64> = settle_starts(&rig, r).into_iter().filter(|x| *x >= t0 + 5.0).collect();
        if ts.len() < 4 {
            problems.push(format!("reactor {r}: only {} settling phases: {ts:.1?}", ts.len()));
        }
        for w in ts.windows(2) {
            if (w[1] - w[0] - PERIOD).abs() > 3.0 {
                problems.push(format!("reactor {r}: settling phases {:.1} s apart at t={:.0}", w[1] - w[0], w[1]));
            }
        }
    }
    verdict(&result, &problems);
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn manager_starved_under_load_is_not_killed() {
    starved_not_killed("manager-starved", Process::Manager);
}

#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn datalogger_starved_under_load_is_not_killed() {
    starved_not_killed("datalogger-starved", Process::Datalogger);
}

/// The manager stopped for 90 s under load: the supervisor replaces it once
/// (liveness timeout 60 s), and the new one stays (not killed in a loop
/// while the host is busy); the reactors run on and are joined afterwards.
#[test]
#[ignore = "T2: real-time stack scenario (minutes); run with --ignored"]
fn manager_stop_90s_under_load_replaced_once() {
    let c = Case::new("manager-stop-90s-load", Process::Manager, 100.0, Some(90.0)).reactors(2).waive(&[Inv::V11]);
    let mut run = with_busy_loops(|| {
        eprintln!("=== {} ===", c.name);
        let sc = c.scenario();
        let mut rig = StackRig::start(StackOptions::for_scenario(&sc)).expect("stack");
        let result = sc.run(&mut rig);
        let t0 = rig.activated_at("chemostat").expect("chemostat activated");
        Run { result, rig, t0, c, problems: Vec::new() }
    });
    let pids = pids_of(&run.rig, "manager");
    eprintln!("manager pids {pids:?}");
    if pids.len() != 2 {
        run.problem(format!("the manager stopped for 90 s was not replaced exactly once: pids {pids:?}"));
    }
    let (from, end) = (run.t0 + 5.0, run.rig.trace().last().map(|s| s.t).unwrap_or(0.0));
    control_unaffected(&mut run, from, end);
    run.finish();
}
