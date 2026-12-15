//! V11 and V12 of docs/FAULT-TEST-PLAN.md §6.2: the invariants that need
//! processes (`Observation::process`, filled by `StackRig`). Both do nothing
//! on rigs without processes.
//!
//! * **V11** no process restarts, zombies or RSS growth: a process whose pid
//!   changes without the scenario having sent it SIGKILL / SIGTERM (or
//!   restarted its reactor) is a violation; so is a zombie that lasts more
//!   than 5 s and an RSS growth above 5 MB between the first observation
//!   after t = 20 s (rig time, before any fault) and the end. Scenarios in
//!   which the supervisor is *expected* to restart something (a long
//!   SIGSTOP) waive V11 and assert the pids themselves.
//! * **V12** watchdog: the kicks of a healthy HAL advance at about 5/s;
//!   with `healthy == false` they stop. Intervals in which `StackRig` could
//!   not read the HAL (stopped, killed, just resumed) report `None` and
//!   restart the comparison.

use std::collections::{BTreeMap, BTreeSet};

use crate::invariants::{Ctx, Inv, Invariant, Violation};
use crate::scenario::{Action, Process, Restart, Sig};

fn viol(inv: Inv, t: f64, message: String) -> Violation {
    Violation { inv, reactor: None, t, message }
}

/// The name `StackRig` gives a process in `ProcessObs`.
pub fn process_name(p: Process) -> String {
    match p {
        Process::Hal => "hal".into(),
        Process::Reactor(i) => format!("reactor{i}"),
        Process::Supervisor => "supervisor".into(),
        Process::Web => "web".into(),
        Process::Datastore => "datastore".into(),
    }
}

fn is_zombie(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| s.rsplit_once(')').map(|(_, r)| r.trim_start().starts_with('Z')))
        .unwrap_or(false)
}

#[derive(Default)]
pub struct V11 {
    pids: BTreeMap<String, u32>,
    /// Processes the scenario killed (their pid may change once).
    expected: BTreeSet<String>,
    zombie_since: BTreeMap<u32, f64>,
    zombie_reported: BTreeSet<u32>,
    rss_base: BTreeMap<String, u64>,
    rss_last: BTreeMap<String, u64>,
    reported_change: BTreeSet<(String, u32)>,
}

impl Invariant for V11 {
    fn id(&self) -> Inv {
        Inv::V11
    }

    fn on_action(&mut self, _t: f64, action: &Action, _last: Option<&crate::observe::Observation>) {
        match action {
            Action::Signal { process, sig: Sig::Kill | Sig::Term } => {
                self.expected.insert(process_name(*process));
            }
            Action::RestartReactor { reactor, how: Restart::Clean | Restart::Crash } => {
                self.expected.insert(process_name(Process::Reactor(*reactor)));
            }
            _ => {}
        }
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let Some(p) = &cx.obs.process else { return };
        let t = cx.obs.t;
        for (name, pid) in &p.pids {
            match self.pids.get(name).copied() {
                None => {
                    self.pids.insert(name.clone(), *pid);
                }
                Some(old) if old != *pid => {
                    if !self.expected.remove(name) && self.reported_change.insert((name.clone(), *pid)) {
                        out.push(viol(Inv::V11, t, format!("{name}: pid {old} -> {pid} without a kill by the scenario (a restart)")));
                    }
                    self.pids.insert(name.clone(), *pid);
                    // Start over with the memory baseline of the new process.
                    self.rss_base.remove(name);
                    self.rss_last.remove(name);
                }
                _ => {}
            }
            if is_zombie(*pid) {
                let since = *self.zombie_since.entry(*pid).or_insert(t);
                if t - since > 5.0 && self.zombie_reported.insert(*pid) {
                    out.push(viol(Inv::V11, t, format!("{name} (pid {pid}) is a zombie since t={since:.0}")));
                }
            } else {
                self.zombie_since.remove(pid);
            }
        }
        for (name, kb) in &p.rss_kb {
            self.rss_last.insert(name.clone(), *kb);
            if cx.faults.first_inject.is_none() && t >= 20.0 {
                self.rss_base.entry(name.clone()).or_insert(*kb);
            }
        }
    }

    fn finish(&mut self, _cx: &Ctx<'_>, out: &mut Vec<Violation>, not_evaluated: &mut Vec<String>) {
        for (name, last) in &self.rss_last {
            match self.rss_base.get(name) {
                Some(base) if *last > base + 5 * 1024 => {
                    out.push(viol(Inv::V11, _cx.obs.t, format!("{name}: RSS grew {base} kB -> {last} kB (> 5 MB)")));
                }
                Some(_) => {}
                None => not_evaluated.push(format!("V11: no RSS baseline for {name} (restarted, or the scenario was too short)")),
            }
        }
    }
}

#[derive(Default)]
pub struct V12 {
    prev: Option<(f64, u64, bool)>,
    /// The previous window was too slow as well.
    slow: bool,
    reported_rate: bool,
    reported_stop: bool,
}

impl Invariant for V12 {
    fn id(&self) -> Inv {
        Inv::V12
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let Some(p) = &cx.obs.process else { return };
        let (Some(kicks), Some(healthy)) = (p.watchdog_kicks, p.hal_healthy) else {
            self.prev = None;
            return;
        };
        let t = cx.obs.t;
        if let Some((t0, k0, h0)) = self.prev {
            let dt = t - t0;
            if kicks < k0 {
                // A new HAL process: start over.
                self.prev = Some((t, kicks, healthy));
                return;
            }
            let dk = (kicks - k0) as f64;
            if dt >= 2.0 {
                if h0 && healthy {
                    let rate = dk / dt;
                    // One slow window is a short stop that fell between two observations
                    // (both healthy): only two in a row are a violation.
                    let slow = rate < 3.0;
                    let bad = rate > 5.6 || (slow && self.slow);
                    self.slow = slow;
                    if bad && !self.reported_rate {
                        self.reported_rate = true;
                        out.push(viol(Inv::V12, t, format!("watchdog kicks {k0} -> {kicks} in {dt:.1} s ({rate:.2}/s) while healthy (nominal 5/s)")));
                    }
                } else if h0 != healthy {
                    self.slow = false;
                } else if !h0 && !healthy && dk > 1.0 && !self.reported_stop {
                    self.reported_stop = true;
                    out.push(viol(Inv::V12, t, format!("watchdog kicks advanced by {dk} in {dt:.1} s while the HAL was unhealthy")));
                }
            }
        }
        if self.prev.is_none_or(|(t0, _, _)| t - t0 >= 2.0) {
            self.prev = Some((t, kicks, healthy));
        }
    }
}
