//! Runs a [`Scenario`] against a [`Rig`]: set-up and preamble, then the
//! timeline in steps of at most `check_interval`, observing and checking the
//! invariants and expectations at every step. A failure never stops the run
//! (the report lists everything); only a harness error (an API call that
//! must work fails, time stalls) ends it early with `Outcome::Error`.
//!
//! Internally all times are rig time (seconds since the rig started); the
//! report shifts them so that t = 0 is the end of the preamble.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use chibio_api::safety::SafetyConfig;

use crate::invariants::{Ctx, FaultLog, FaultLogEntry, Inv, Invariant, Violation, standard_set};
use crate::observe::{CondCtx, ObsLog, ObsRecord, Observation};
use crate::report::{ExpectationFailure, Outcome, ScenarioResult, ViolationEntry};
use crate::rig::{Applied, Rig, RigError};
use crate::scenario::{Action, Check, Cond, Scenario, Step};

fn eval(c: &Cond, obs: &Observation, log: &[ObsRecord], logs: &[ObsLog], since: f64) -> bool {
    let cx = |reactor: usize| CondCtx { obs, log, logs, since, reactor };
    match c {
        Cond::Leaf { reactor, test, .. } => test(&cx(*reactor)),
        Cond::Event { reactor, name } => cx(*reactor).event_in_window(*reactor, name),
        Cond::Not(c) => !eval(c, obs, log, logs, since),
        Cond::All(v) => v.iter().all(|c| eval(c, obs, log, logs, since)),
        Cond::Any(v) => v.iter().any(|c| eval(c, obs, log, logs, since)),
    }
}

enum Pend {
    Within { start: f64, deadline: f64, cond: Cond, done: bool, failed: bool },
    Window { from: f64, to: Option<f64>, cond: Cond, always: bool, last: f64, failed: bool },
}

enum Item {
    Act(Action),
    Within(Duration, Cond),
    Window { to: Option<f64>, cond: Cond, always: bool },
}

struct Runner<'a> {
    sc: &'a Scenario,
    rig: &'a mut dyn Rig,
    safety: SafetyConfig,
    invs: Vec<Box<dyn Invariant>>,
    log: Vec<ObsRecord>,
    /// All log lines so far.
    logs: Vec<ObsLog>,
    faults: FaultLog,
    violations: Vec<(Violation, u32)>,
    index: BTreeMap<(Inv, Option<usize>, String), usize>,
    exp_fail: Vec<ExpectationFailure>,
    pending: Vec<Pend>,
    skipped: Vec<String>,
    not_evaluated: Vec<String>,
    last_obs: Option<Observation>,
    stats: BTreeMap<String, u64>,
    /// Scheduled items, sorted by time (rig seconds).
    timeline: Vec<(f64, Item)>,
}

/// Runs the scenario; always returns a result.
pub fn run(sc: &Scenario, rig: &mut dyn Rig) -> ScenarioResult {
    let wall = Instant::now();
    let safety = rig.safety();
    let invs: Vec<_> = standard_set().into_iter().filter(|i| !sc.waived.contains(&i.id())).collect();
    let mut r = Runner {
        sc,
        rig,
        safety,
        invs,
        log: Vec::new(),
        logs: Vec::new(),
        faults: FaultLog::default(),
        violations: Vec::new(),
        index: BTreeMap::new(),
        exp_fail: Vec::new(),
        pending: Vec::new(),
        skipped: Vec::new(),
        not_evaluated: Vec::new(),
        last_obs: None,
        stats: BTreeMap::new(),
        timeline: Vec::new(),
    };
    let mut off = 0.0;
    let outcome = r.run_all(&mut off);
    r.finish(outcome.err(), off, wall.elapsed().as_secs_f64())
}

impl Runner<'_> {
    fn secs(&self) -> f64 {
        self.rig.now().as_secs_f64()
    }

    fn run_all(&mut self, off: &mut f64) -> Result<(), RigError> {
        let n = self.rig.reactors();
        // 1. Presets on every reactor.
        for a in self.sc.presets.clone() {
            for r in 0..n {
                self.apply(&a.clone().on(r))?;
            }
        }
        // 2. Preamble: thermostat + OD calibration.
        if self.sc.calibrate {
            self.rig.preamble(true);
            for r in 0..n {
                self.apply(&crate::scenario::set("od.window", 3i64).on(r))?;
                self.apply(&crate::scenario::set("od.max_drift", 0.005).on(r))?;
                for s in ["thermostat", "chemostat", "od"] {
                    self.apply(&crate::scenario::activate(s).on(r))?;
                }
                self.apply(&crate::scenario::set("od.calibrate", true).on(r))?;
            }
            let t_start = self.secs();
            loop {
                self.step(self.sc.check_interval)?;
                let obs = self.last_obs.as_ref().expect("observed");
                let done = obs.reactors.iter().all(|r| r.vars.get("od.calibrated") == Some(&chibio_api::vars::Value::Bool(true)));
                if done {
                    break;
                }
                if self.secs() - t_start > 3600.0 {
                    return Err(RigError::Failed("the OD calibration did not finish within 60 min of virtual time".into()));
                }
            }
            // So that the scenario's chemostat starts its minutes at t = 0.
            for r in 0..n {
                for s in ["od", "chemostat"] {
                    self.apply(&crate::scenario::deactivate(s).on(r))?;
                }
            }
            self.rig.preamble(false);
        }
        // t = 0.
        *off = self.secs();
        let t0 = *off;
        for r in 0..n {
            if let Some(od) = self.sc.initial_od {
                self.apply(&Action::SimOd { reactor: r, od })?;
            }
            for s in self.sc.active.clone() {
                self.apply(&crate::scenario::activate(&s).on(r))?;
            }
        }
        // 3. The timeline.
        for (t, step) in &self.sc.steps {
            let at = t0 + t.as_secs_f64();
            let item = match step {
                Step::Act(a) => Item::Act(a.clone()),
                Step::Chk(Check::Within(d, c)) => Item::Within(*d, c.clone()),
                Step::Chk(c) => Item::Window { to: None, cond: window_cond(c), always: matches!(c, Check::Always(_)) },
            };
            self.schedule(at, item);
        }
        for (from, to, c) in &self.sc.windows {
            let at = t0 + from.as_secs_f64();
            let item = Item::Window { to: to.map(|d| t0 + d.as_secs_f64()), cond: window_cond(c), always: matches!(c, Check::Always(_)) };
            self.schedule(at, item);
        }
        let end = t0 + self.sc.duration.as_secs_f64();
        loop {
            self.dispatch_due()?;
            let now = self.secs();
            if now >= end - 1e-9 {
                break;
            }
            let next_item = self.timeline.first().map(|(t, _)| *t).unwrap_or(f64::INFINITY);
            let next = (now + self.sc.check_interval.as_secs_f64()).min(next_item).min(end);
            self.step(Duration::from_secs_f64((next - now).max(0.0)))?;
        }
        self.dispatch_due()?;
        Ok(())
    }

    fn schedule(&mut self, at: f64, item: Item) {
        let pos = self.timeline.partition_point(|(t, _)| *t <= at);
        self.timeline.insert(pos, (at, item));
    }

    /// Applies everything due now, then observes once more so the checks see
    /// the state right after the actions.
    fn dispatch_due(&mut self) -> Result<(), RigError> {
        let mut any = false;
        while self.timeline.first().is_some_and(|(t, _)| *t <= self.secs() + 1e-9) {
            let (at, item) = self.timeline.remove(0);
            any = true;
            match item {
                Item::Act(a) => self.apply(&a)?,
                Item::Within(d, cond) => {
                    let start = at;
                    self.pending.push(Pend::Within { start, deadline: start + d.as_secs_f64(), cond, done: false, failed: false })
                }
                Item::Window { to, cond, always } => {
                    self.pending.push(Pend::Window { from: at, to, cond, always, last: at - 1e-9, failed: false })
                }
            }
        }
        if any {
            self.observe_and_check()?;
        }
        Ok(())
    }

    fn apply(&mut self, a: &Action) -> Result<(), RigError> {
        let t = self.secs();
        for inv in &mut self.invs {
            inv.on_action(t, a, self.last_obs.as_ref());
        }
        match a {
            Action::Inject { reactor, fault, duration } => {
                self.faults.entries.push(FaultLogEntry { t, reactor: Some(*reactor), what: fault.label(), kind: "inject" });
                self.faults.first_inject.get_or_insert(t);
                match fault.scope() {
                    crate::fault::Scope::Bus => self.faults.bus_fault = true,
                    crate::fault::Scope::Reactor => {
                        self.faults.touched.insert(*reactor);
                    }
                }
                if fault.is_instant() {
                    self.faults.instants.push((t, Some(*reactor)));
                    self.faults.last_clear = Some(t);
                } else {
                    self.faults.open += 1;
                    if let Some(d) = duration {
                        let clear = Action::Clear { reactor: *reactor, fault: fault.clone() };
                        self.schedule(t + d.as_secs_f64(), Item::Act(clear));
                    }
                }
            }
            Action::Clear { reactor, fault } => {
                self.faults.entries.push(FaultLogEntry { t, reactor: Some(*reactor), what: fault.label(), kind: "clear" });
                self.faults.open = self.faults.open.saturating_sub(1);
                self.faults.last_clear = Some(t);
            }
            Action::Deactivate { reactor, .. } | Action::AllOff { reactor } | Action::End { reactor } | Action::RestartReactor { reactor, .. } => {
                self.faults.touched.insert(*reactor);
            }
            Action::Signal { process, .. } => {
                if let Some(r) = a.reactor() {
                    self.faults.touched.insert(r);
                } else {
                    // The HAL, supervisor or web process: everything may be affected.
                    let _ = process;
                    self.faults.bus_fault = true;
                }
                self.faults.first_inject.get_or_insert(t);
            }
            _ => {}
        }
        if let Applied::Skipped(why) = self.rig.apply(a)? {
            self.skipped.push(format!("t={t:.1}: {why}"));
        }
        Ok(())
    }

    /// Lets time pass, then observes and checks.
    fn step(&mut self, d: Duration) -> Result<(), RigError> {
        if !d.is_zero() {
            self.rig.advance(d)?;
        }
        self.observe_and_check()
    }

    fn observe_and_check(&mut self) -> Result<(), RigError> {
        let mut obs = self.rig.observe()?;
        obs.new_records.sort_by(|a, b| a.t.total_cmp(&b.t));
        self.log.extend(obs.new_records.iter().cloned());
        self.logs.extend(obs.new_logs.iter().cloned());
        *self.stats.entry("observations".into()).or_default() += 1;
        *self.stats.entry("records".into()).or_default() += obs.new_records.len() as u64;
        *self.stats.entry("spectrum_shots".into()).or_default() += obs.shots.len() as u64;
        let mut out = Vec::new();
        let cx = Ctx {
            obs: &obs,
            safety: &self.safety,
            cfg: &self.sc.check,
            faults: &self.faults,
            allows: &self.sc.allows,
            bounds: &self.sc.bounds,
            log: &self.log,
        };
        for inv in &mut self.invs {
            inv.check(&cx, &mut out);
        }
        for v in out {
            self.record(v);
        }
        self.check_expectations(&obs);
        self.last_obs = Some(obs);
        Ok(())
    }

    fn record(&mut self, v: Violation) {
        let key = (v.inv, v.reactor, v.message.clone());
        if let Some(i) = self.index.get(&key) {
            self.violations[*i].1 += 1;
        } else if self.violations.len() < 200 {
            self.index.insert(key, self.violations.len());
            self.violations.push((v, 1));
        }
    }

    fn check_expectations(&mut self, obs: &Observation) {
        let t = obs.t;
        let mut fails = Vec::new();
        for p in &mut self.pending {
            match p {
                Pend::Within { start, deadline, cond, done, failed } => {
                    if *done || *failed || t < *start - 1e-9 {
                        continue;
                    }
                    if eval(cond, obs, &self.log, &self.logs, *start - 1e-9) {
                        *done = true;
                    } else if t >= *deadline - 1e-9 {
                        *failed = true;
                        fails.push(ExpectationFailure {
                            kind: "expect_within",
                            condition: cond.label(),
                            t,
                            message: format!("not satisfied within {:.0} s of t={:.1}", *deadline - *start, *start),
                        });
                    }
                }
                Pend::Window { from, to, cond, always, last, failed } => {
                    if *failed || t < *from - 1e-9 || to.is_some_and(|e| t > e + 1e-9) {
                        continue;
                    }
                    let holds = eval(cond, obs, &self.log, &self.logs, *last);
                    *last = t;
                    if *always != holds {
                        *failed = true;
                        fails.push(ExpectationFailure {
                            kind: if *always { "always" } else { "never" },
                            condition: cond.label(),
                            t,
                            message: if *always { "did not hold".into() } else { "held".into() },
                        });
                    }
                }
            }
        }
        self.exp_fail.extend(fails);
    }

    fn finish(mut self, error: Option<RigError>, off: f64, wall_s: f64) -> ScenarioResult {
        // Judge what can only be judged at the end.
        if let Some(obs) = self.last_obs.take() {
            let mut out = Vec::new();
            let mut ne = Vec::new();
            let cx = Ctx {
                obs: &obs,
                safety: &self.safety,
                cfg: &self.sc.check,
                faults: &self.faults,
                allows: &self.sc.allows,
                bounds: &self.sc.bounds,
                log: &self.log,
            };
            if error.is_none() {
                for inv in &mut self.invs {
                    inv.finish(&cx, &mut out, &mut ne);
                }
            }
            for v in out {
                self.record(v);
            }
            self.not_evaluated.extend(ne);
            // Within-expectations that never got their deadline (the scenario ended first).
            if error.is_none() {
                for p in &self.pending {
                    if let Pend::Within { start, deadline, cond, done: false, failed: false } = p {
                        self.exp_fail.push(ExpectationFailure {
                            kind: "expect_within",
                            condition: cond.label(),
                            t: obs.t,
                            message: format!("the scenario ended before the deadline t={:.1} (set at t={:.1})", *deadline - off, *start - off),
                        });
                    }
                }
            }
        }
        let mut violations: Vec<ViolationEntry> = self
            .violations
            .iter()
            .map(|(v, n)| ViolationEntry { invariant: v.inv, reactor: v.reactor, first_t: v.t - off, count: *n, message: v.message.clone() })
            .collect();
        violations.sort_by(|a, b| a.first_t.total_cmp(&b.first_t));
        let mut expectation_failures = std::mem::take(&mut self.exp_fail);
        for e in &mut expectation_failures {
            e.t -= off;
        }
        let first = violations
            .first()
            .map(|v| (format!("{:?}", v.invariant), v.first_t))
            .into_iter()
            .chain(expectation_failures.first().map(|e| (format!("{}: {}", e.kind, e.condition), e.t)))
            .min_by(|a, b| a.1.total_cmp(&b.1));
        let result = if error.is_some() {
            Outcome::Error
        } else if violations.is_empty() && expectation_failures.is_empty() {
            Outcome::Pass
        } else {
            Outcome::Fail
        };
        let fault_log = self
            .faults
            .entries
            .iter()
            .map(|e| FaultLogEntry { t: e.t - off, reactor: e.reactor, what: e.what.clone(), kind: e.kind })
            .collect();
        let tail = self.log.len().saturating_sub(50);
        let last_records = self.log[tail..]
            .iter()
            .map(|o| {
                let mut v = serde_json::to_value(&o.record).unwrap_or(serde_json::Value::Null);
                if let Some(m) = v.as_object_mut() {
                    m.insert("reactor".into(), o.reactor.into());
                    m.insert("t_scenario".into(), (o.t - off).into());
                }
                v
            })
            .collect();
        ScenarioResult {
            name: self.sc.name.clone(),
            tier: self.rig.tier().to_string(),
            seed: self.rig.seed(),
            result,
            first_failure: first.as_ref().map(|f| f.0.clone()),
            failure_t: first.map(|f| f.1),
            violations,
            expectation_failures,
            not_evaluated: self.not_evaluated,
            skipped_actions: self.skipped,
            virtual_s: self.rig.now().as_secs_f64() - off,
            wall_s,
            stats: self.stats,
            fault_log,
            last_records,
            process_logs: self.rig.process_logs(),
            error: error.map(|e| e.to_string()),
        }
    }
}

fn window_cond(c: &Check) -> Cond {
    match c {
        Check::Never(c) | Check::Always(c) | Check::Within(_, c) => c.clone(),
    }
}
