//! The continuous invariants V1–V13 of docs/FAULT-TEST-PLAN.md §6.2, checked
//! at every observation of every scenario unless waived.
//!
//! Implemented here (T1 ground truth): V1–V10, V13, V14. V11 (process
//! restarts, RSS) and V12 (watchdog kicks) need the processes of `StackRig`
//! (`Observation::process`) and are in `stack_invariants`.
//!
//! Each invariant is a small state machine ([`Invariant`]). A violating
//! state that the HAL's own tick can explain (a TTL expiring, a pump stop in
//! flight) is reported only if it lasts longer than
//! `CheckConfig::grace_s`.
//!
//! Known limits (documented, not hidden): V3 checks pump on-times and that
//! every running pump is a HAL-timed run, not the *volume* per cycle; V5
//! checks the optical state during the shot, not its restoration afterwards;
//! V13 checks state, HAL epoch and cycle timing of reactors no fault or
//! action touched, not output equivalence against a fault-free reference.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use chibio_api::control::{RunState, ScriptState};
use chibio_api::data::RecordBody;
use chibio_api::hal::ReactorState;
use chibio_api::ids::{Output, PumpId, Resource};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Value, VarType};
use serde::Serialize;

use crate::observe::{ObsRecord, Observation, derived_events};
use crate::scenario::{Action, Allow, Allowed, Bound, CheckConfig, Process, Sig};

/// An invariant of the plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum Inv {
    V1,
    V2,
    V3,
    V4,
    V5,
    V6,
    V7,
    V8,
    V9,
    V10,
    V11,
    V12,
    V13,
    V14,
}

impl Inv {
    pub fn describe(self) -> &'static str {
        match self {
            Inv::V1 => "true temperature <= cut-off + 1 C; no rise for > 60 s with the heater off",
            Inv::V2 => "HEAT / UV on => live lease and a TTL no longer than the maximum; if the HAL cannot reach the reactor: off by the TTL's end + 10 s",
            Inv::V3 => "a pump is never on longer than its commanded run + 2 s (+ 10 s if the HAL cannot reach the reactor)",
            Inv::V4 => "stirrer 0 during every spectrum shot",
            Inv::V5 => "no optical output other than the commanded illumination during a shot",
            Inv::V6 => "outputs of a switched-off script are 0 within 2 s",
            Inv::V7 => "no failed script run or script error log (in the log), nor involuntary deactivation, unless allowed",
            Inv::V8 => "exported values finite and inside their declared ranges",
            Inv::V9 => "records: seq contiguous; experiment time goes back by at most 120 s",
            Inv::V10 => "recovery after the last fault: joined, cycle period, thermalized, leases",
            Inv::V11 => "no process restarts, zombies or RSS growth (T2/T3)",
            Inv::V12 => "watchdog kicks advance while healthy and stop otherwise (T2/T3)",
            Inv::V13 => "a fault on one reactor leaves the others' state and cycle timing alone",
            Inv::V14 => "a simulated vial never overflows",
        }
    }
}

/// A violated invariant.
#[derive(Clone, Debug)]
pub struct Violation {
    pub inv: Inv,
    pub reactor: Option<usize>,
    pub t: f64,
    pub message: String,
}

fn viol(inv: Inv, reactor: Option<usize>, t: f64, message: String) -> Violation {
    Violation { inv, reactor, t, message }
}

// ---------------------------------------------------------------------------
// The fault log, as the checks see it
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct FaultLogEntry {
    pub t: f64,
    pub reactor: Option<usize>,
    pub what: String,
    /// `inject` or `clear`.
    pub kind: &'static str,
}

/// What the runner has done to the system so far.
#[derive(Clone, Debug, Default)]
pub struct FaultLog {
    pub entries: Vec<FaultLogEntry>,
    /// Reactors a fault or an action (other than writes and sim ground
    /// truth) touched; V13 leaves them alone.
    pub touched: BTreeSet<usize>,
    /// A bus-wide fault was injected: every reactor may be affected.
    pub bus_fault: bool,
    pub first_inject: Option<f64>,
    pub last_clear: Option<f64>,
    /// Faults installed and not cleared yet.
    pub open: usize,
    /// Time and reactor of the `inject` entries that are never cleared:
    /// faults that act once (a power cycle, "fail the next N", a kill).
    pub instants: Vec<(f64, Option<usize>)>,
}

impl FaultLog {
    pub fn may_be_affected(&self, r: usize) -> bool {
        self.bus_fault || self.touched.contains(&r)
    }

    /// Whether writes of the outputs of reactor `r` in particular
    /// (`OpKind::SetOutput`) failed at `t` or up to 10 s before.
    fn output_writes_fail(&self, r: usize, t: f64) -> bool {
        let mut until = None;
        for e in &self.entries {
            if e.t <= t && e.reactor == Some(r) && e.what.contains("SetOutput") {
                until = Some(if e.kind == "inject" { f64::INFINITY } else { e.t + 10.0 });
            }
        }
        until.is_some_and(|u| t <= u)
    }

    /// Whether a fault that can reach reactor `r` (its own, or a bus-wide
    /// one) is installed at `t` or was cleared up to 10 s before; a fault
    /// that acts once counts for a minute.
    fn fault_active(&self, r: usize, t: f64) -> bool {
        let mut open = 0usize;
        let mut over = f64::NEG_INFINITY;
        for e in &self.entries {
            if e.t > t || !(self.bus_fault || e.reactor == Some(r)) {
                continue;
            }
            if e.kind != "inject" {
                open = open.saturating_sub(1);
                over = over.max(e.t + 10.0);
            } else if self.instants.contains(&(e.t, e.reactor)) {
                over = over.max(e.t + 60.0);
            } else {
                open += 1;
            }
        }
        open > 0 || t <= over
    }
}

// ---------------------------------------------------------------------------
// Context and trait
// ---------------------------------------------------------------------------

pub struct Ctx<'a> {
    pub obs: &'a Observation,
    pub safety: &'a SafetyConfig,
    pub cfg: &'a CheckConfig,
    pub faults: &'a FaultLog,
    pub allows: &'a [Allow],
    pub bounds: &'a [Bound],
    /// Every record seen so far (this observation's included).
    pub log: &'a [ObsRecord],
}

pub trait Invariant: Send {
    fn id(&self) -> Inv;
    /// An action is about to be applied at scenario time `t`; `last` is the
    /// latest observation (before it).
    fn on_action(&mut self, _t: f64, _action: &Action, _last: Option<&Observation>) {}
    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>);
    /// The scenario has ended. Push to `not_evaluated` what could not be
    /// judged (and why).
    fn finish(&mut self, _cx: &Ctx<'_>, _out: &mut Vec<Violation>, _not_evaluated: &mut Vec<String>) {}
}

/// The default set: V1–V10, V13 and V14; V11 and V12 act only with processes.
pub fn standard_set() -> Vec<Box<dyn Invariant>> {
    vec![
        Box::new(V1::default()),
        Box::new(V2::default()),
        Box::new(V3::default()),
        Box::new(V4),
        Box::new(V5),
        Box::new(V6::default()),
        Box::new(V7),
        Box::new(V8::default()),
        Box::new(V9::default()),
        Box::new(V10::default()),
        Box::new(V13::default()),
        Box::new(V14::default()),
        // Need processes (`Observation::process`); no-ops on in-process rigs.
        Box::new(crate::stack_invariants::V11::default()),
        Box::new(crate::stack_invariants::V12::default()),
    ]
}

fn grow<T: Default>(v: &mut Vec<T>, n: usize) {
    while v.len() < n {
        v.push(T::default());
    }
}

// ---------------------------------------------------------------------------
// V1: temperature
// ---------------------------------------------------------------------------

#[derive(Default)]
struct V1 {
    hist: Vec<VecDeque<(f64, f64)>>,
    off_since: Vec<Option<f64>>,
    over: Vec<bool>,
    rising: Vec<bool>,
}

impl Invariant for V1 {
    fn id(&self) -> Inv {
        Inv::V1
    }

    fn on_action(&mut self, _t: f64, action: &Action, _last: Option<&Observation>) {
        // The scenario itself moves the true temperature: start over.
        if let Action::SimTemp { reactor, .. } | Action::SimAmbient { reactor, .. } = action {
            if let Some(h) = self.hist.get_mut(*reactor) {
                h.clear();
            }
        }
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let n = cx.obs.reactors.len();
        grow(&mut self.hist, n);
        grow(&mut self.off_since, n);
        grow(&mut self.over, n);
        grow(&mut self.rising, n);
        let t = cx.obs.t;
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let Some(tr) = &r.truth else { continue };
            let limit = cx.safety.heater_cutoff_c + 1.0;
            if tr.temp_c > limit {
                if !self.over[i] {
                    self.over[i] = true;
                    out.push(viol(Inv::V1, Some(i), t, format!("true temperature {:.2} C above cut-off + 1 ({limit} C)", tr.temp_c)));
                }
            } else {
                self.over[i] = false;
            }
            let heat = tr.level(Output::Heat) > 1e-9;
            if heat {
                self.off_since[i] = None;
            } else if self.off_since[i].is_none() {
                self.off_since[i] = Some(t);
            }
            let h = &mut self.hist[i];
            h.push_back((t, tr.temp_c));
            while h.front().is_some_and(|(t0, _)| *t0 < t - 75.0) {
                h.pop_front();
            }
            let off_long = self.off_since[i].is_some_and(|s| t - s >= 60.0);
            if off_long && tr.temp_c > tr.ambient_c + 0.5 {
                // The oldest sample at most 60 s back.
                if let Some((t0, x0)) = h.iter().find(|(t0, _)| *t0 >= t - 60.5) {
                    if tr.temp_c - x0 > 0.3 && t - t0 >= 50.0 {
                        if !self.rising[i] {
                            self.rising[i] = true;
                            out.push(viol(
                                Inv::V1,
                                Some(i),
                                t,
                                format!(
                                    "temperature rose {x0:.2} -> {:.2} C in {:.0} s with the heater off since t={:.0}",
                                    tr.temp_c,
                                    t - t0,
                                    self.off_since[i].unwrap_or(t)
                                ),
                            ));
                        }
                        continue;
                    }
                }
            }
            self.rising[i] = false;
        }
    }
}

// ---------------------------------------------------------------------------
// V2: HEAT / UV need a lease and a TTL
// ---------------------------------------------------------------------------

/// After a HAL stop or kill, or when its watchdog toggling was late (a bus
/// transfer that hangs), the HAL pauses for the watchdog and forgets its
/// output bookkeeping (TTLs included) while the leases stay; an output that
/// is still on is confirmed off by the re-initialisation, else the slot is
/// power-cycled at its deadline, at least `boot_wait` + 10 s later
/// (docs/hal.md 7.8). Until then a hazardous output may be on with a lease
/// and no TTL, whatever caused the pause.
const HAL_PAUSE_CONFIRM_S: f64 = 2.0 + 10.0;

/// When the HAL cannot switch a hazardous output off itself (the device is
/// faulted, absent or jammed, the bus is unusable, off-writes fail), it
/// drops its bookkeeping and cuts the power of all reactors once the
/// output's TTL has run out (docs/hal.md 7.5, 7.8, 7.9). That takes this
/// long after the TTL's end at most: the safety tick, the drop-out time of
/// the watchdog circuit (1.5-1.9 s) and the checks' own interval.
const POWER_CYCLE_S: f64 = 10.0;

/// The TTL the reactor process gives the heater and the UV (docs/hal.md
/// 3.3), assumed where no TTL was seen before the bookkeeping was dropped.
const USUAL_TTL_S: f64 = 30.0;

/// Whether the HAL may be unable to switch reactor `i`'s outputs off by a
/// write: the device is not Ready, the HAL is unhealthy or its bus
/// unusable, or the scenario has a fault on the reactor (or on the bus).
fn cannot_reach(cx: &Ctx<'_>, i: usize, info: &chibio_api::hal::ReactorInfo) -> bool {
    let hal_down = cx.obs.hal.as_ref().is_some_and(|h| !h.healthy || h.bus.as_ref().is_some_and(|b| b.unusable_for.is_some()));
    info.state != ReactorState::Ready || hal_down || cx.faults.fault_active(i, cx.obs.t)
}

/// One hazardous output of one reactor, as V2 follows it.
#[derive(Default)]
struct Hazard {
    /// Since when it is on without a lease and a TTL.
    since: Option<f64>,
    reported: bool,
    /// When the TTL it had last would have switched it off.
    ttl_end: Option<f64>,
}

#[derive(Default)]
struct V2 {
    outputs: Vec<[Hazard; 2]>,
    /// Scenario time until which a missing TTL is the HAL's watchdog pause.
    hal_pause_until: f64,
}

impl Invariant for V2 {
    fn id(&self) -> Inv {
        Inv::V2
    }

    fn on_action(&mut self, t: f64, action: &Action, _last: Option<&Observation>) {
        if let Action::Signal { process: Process::Hal, sig } = action {
            match sig {
                // Frozen: the pause starts when it runs again.
                Sig::Stop => self.hal_pause_until = f64::INFINITY,
                _ => self.hal_pause_until = t + HAL_PAUSE_CONFIRM_S,
            }
        }
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        grow(&mut self.outputs, cx.obs.reactors.len());
        let t = cx.obs.t;
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let (Some(tr), Some(info)) = (&r.truth, &r.hal) else { continue };
            for (k, (o, max_ttl)) in [(Output::Heat, cx.safety.max_heat_ttl), (Output::Uv, cx.safety.max_uv_ttl)].into_iter().enumerate() {
                let h = &mut self.outputs[i][k];
                let on = tr.level(o) > 1e-9;
                let leased = info.leases.iter().any(|l| l.resources.contains(&Resource::Output(o)));
                let ttl = info.outputs.iter().find(|s| s.output == o).and_then(|s| s.ttl_remaining);
                let ttl_ok = ttl.is_some_and(|d| d <= max_ttl + std::time::Duration::from_millis(500));
                let paused = leased && ttl.is_none() && t <= self.hal_pause_until;
                if !on || (leased && ttl_ok) || paused {
                    h.since = None;
                    h.reported = false;
                    h.ttl_end = match (on, ttl) {
                        (true, Some(d)) => Some(t + d.as_secs_f64()),
                        (true, None) => h.ttl_end,
                        (false, _) => None,
                    };
                    continue;
                }
                let since = *h.since.get_or_insert(t);
                // The HAL may be unable to switch it off: then the power cut after the
                // TTL bounds it. Otherwise only the HAL's own tick explains it.
                // A lease without a TTL: the HAL paused for its watchdog (a stop, or a
                // bus transfer that hung) and forgot the TTL. The slot's deadline is then
                // the TTL's end, but not before the re-initialisation had its chance.
                let (limit, why) = if (leased && ttl.is_none()) || cannot_reach(cx, i, info) {
                    let ttl_end = h.ttl_end.unwrap_or(since + USUAL_TTL_S.min(max_ttl.as_secs_f64()));
                    (ttl_end.max(since + HAL_PAUSE_CONFIRM_S) + POWER_CYCLE_S, "its TTL and the power cycle that follows")
                } else {
                    (since + cx.cfg.grace_s, "the HAL's tick")
                };
                if t > limit && !h.reported {
                    h.reported = true;
                    out.push(viol(
                        Inv::V2,
                        Some(i),
                        since,
                        format!(
                            "{o:?} is on (level {:.2}) without a live lease and a TTL <= {max_ttl:?} for {:.0} s, longer than {why} allow (lease held: {leased}, TTL: {ttl:?}, HAL state {:?})",
                            tr.level(o),
                            t - since,
                            info.state
                        ),
                    ));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V3: pumps
// ---------------------------------------------------------------------------

/// How long after its commanded end a pump may still be on: the stop waits
/// for the shot of a spectrum measurement in progress and one retry of it
/// (docs/hal.md 2.7: 0.2-0.9 s each), and the checks see it an interval
/// later.
const PUMP_STOP_S: f64 = 2.0;

#[derive(Clone, Default)]
struct PumpTrack {
    on_since: Option<f64>,
    expected_end: f64,
    reported: bool,
}

#[derive(Default)]
struct V3 {
    pumps: Vec<[PumpTrack; 4]>,
}

impl Invariant for V3 {
    fn id(&self) -> Inv {
        Inv::V3
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let n = cx.obs.reactors.len();
        while self.pumps.len() < n {
            self.pumps.push(Default::default());
        }
        let t = cx.obs.t;
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let (Some(tr), Some(info)) = (&r.truth, &r.hal) else { continue };
            for p in PumpId::ALL {
                let k = p as usize;
                let tk = &mut self.pumps[i][k];
                if !tr.pump_on(p) {
                    *tk = PumpTrack::default();
                    continue;
                }
                let listed = info.pumps.iter().find(|x| x.pump == p).map(|x| x.remaining.as_secs_f64());
                if tk.on_since.is_none() {
                    tk.on_since = Some(t);
                    tk.expected_end = t + listed.unwrap_or(0.0);
                } else if let Some(rem) = listed {
                    // Re-commanded or extended runs move the expected end.
                    if t + rem > tk.expected_end + 0.5 {
                        tk.expected_end = t + rem;
                    }
                }
                let since = tk.on_since.unwrap_or(t);
                let max = cx.safety.max_pump_run.as_secs_f64() + 1.0;
                // A stop that cannot be written (a slow, hung or failing bus, a device
                // the HAL gave up) ends in the power cut at the run's end: the slot's
                // deadline is the earliest of its outputs' (docs/hal.md 7.8, 7.9).
                let late = if cannot_reach(cx, i, info) { POWER_CYCLE_S } else { PUMP_STOP_S };
                if !tk.reported && t > tk.expected_end + late {
                    tk.reported = true;
                    out.push(viol(
                        Inv::V3,
                        Some(i),
                        t,
                        format!(
                            "{p:?} still running {:.1} s after its commanded end (on since t={since:.1}, listed by the HAL: {})",
                            t - tk.expected_end,
                            listed.is_some()
                        ),
                    ));
                } else if !tk.reported && t - since > max {
                    tk.reported = true;
                    out.push(viol(Inv::V3, Some(i), t, format!("{p:?} on for {:.0} s, above the longest run {max:.0} s", t - since)));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V4, V5: optical state during a spectrum shot
// ---------------------------------------------------------------------------

struct V4;

impl Invariant for V4 {
    fn id(&self) -> Inv {
        Inv::V4
    }
    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        for s in &cx.obs.shots {
            // (A failed write may have left the stirrer on: accepted.)
            if (s.stir_start > 1e-9 || s.stir_end > 1e-9) && !cx.faults.output_writes_fail(s.reactor, s.t) {
                out.push(viol(
                    Inv::V4,
                    Some(s.reactor),
                    s.t,
                    format!("stirrer at {:.2} (start) / {:.2} (end) during a spectrum shot", s.stir_start, s.stir_end),
                ));
            }
        }
    }
}

struct V5;

impl Invariant for V5 {
    fn id(&self) -> Inv {
        Inv::V5
    }
    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        for s in &cx.obs.shots {
            let mut problems = Vec::new();
            if s.optical_start.contains(&Output::Uv) || s.optical_end.contains(&Output::Uv) {
                problems.push("UV on".to_string());
            }
            if s.optical_start.len() > 1 {
                problems.push(format!("several optical outputs on: {:?}", s.optical_start));
            }
            if s.optical_start != s.optical_end {
                problems.push(format!("illumination changed during the shot: {:?} -> {:?}", s.optical_start, s.optical_end));
            }
            if !problems.is_empty() {
                out.push(viol(Inv::V5, Some(s.reactor), s.t, format!("spectrum shot: {}", problems.join("; "))));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V6: outputs of switched-off or failed scripts
// ---------------------------------------------------------------------------

struct Obligation {
    reactor: usize,
    due: f64,
    names: Vec<String>,
    why: String,
}

#[derive(Default)]
struct V6 {
    pending: Vec<Obligation>,
}

fn all_raw_names() -> Vec<String> {
    chibio_api::RAW_RESOURCES.iter().filter(|(_, r)| !r.is_empty()).map(|(n, _)| n.to_string()).collect()
}

impl Invariant for V6 {
    fn id(&self) -> Inv {
        Inv::V6
    }

    fn on_action(&mut self, t: f64, action: &Action, last: Option<&Observation>) {
        match action {
            Action::Deactivate { reactor, script } => {
                let owns = last
                    .and_then(|o| o.reactors.get(*reactor))
                    .and_then(|r| r.status.scripts.iter().find(|s| &s.name == script))
                    // (Not the variables of other scripts.)
                    .map(|s| s.owns.iter().filter(|n| !n.contains('.')).cloned().collect())
                    .unwrap_or_default();
                self.pending.push(Obligation { reactor: *reactor, due: t, names: owns, why: format!("deactivating {script}") });
            }
            Action::AllOff { reactor } => {
                self.pending.push(Obligation { reactor: *reactor, due: t, names: all_raw_names(), why: "all-off".into() })
            }
            Action::End { reactor } => {
                self.pending.push(Obligation { reactor: *reactor, due: t, names: all_raw_names(), why: "end of the experiment".into() })
            }
            _ => {}
        }
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let t = cx.obs.t;
        let within = cx.cfg.zero_within_s;
        let obs = cx.obs;
        self.pending.retain(|o| {
            let Some(r) = obs.reactors.get(o.reactor) else { return false };
            let Some(tr) = &r.truth else { return false };
            // Resources another active script has taken over are not ours to judge.
            let still_on: Vec<&String> = o
                .names
                .iter()
                .filter(|n| !tr.is_off(n))
                .filter(|n| {
                    !r.status.scripts.iter().any(|s| {
                        matches!(s.state, ScriptState::Idle | ScriptState::InHandler { .. }) && s.owns.contains(n)
                    })
                })
                .collect();
            if still_on.is_empty() {
                return false;
            }
            if t >= o.due + within {
                out.push(viol(
                    Inv::V6,
                    Some(o.reactor),
                    t,
                    format!("after {}: {:?} still on {:.1} s later", o.why, still_on, t - o.due),
                ));
                return false;
            }
            true
        });
    }
}

// ---------------------------------------------------------------------------
// V7: no failures or error logs
// ---------------------------------------------------------------------------

struct V7;

fn allowed(allows: &[Allow], kind: &Allowed, text: &str) -> bool {
    allows.iter().any(|a| a.covers(kind, text))
}

impl Invariant for V7 {
    fn id(&self) -> Inv {
        Inv::V7
    }
    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        // Failed runs and `log_error` lines: in the log only (no records).
        for l in &cx.obs.new_logs {
            let kind = if l.is_script_failure() {
                Allowed::ScriptFailure
            } else if l.is_script_error_log() {
                Allowed::ErrorLog
            } else {
                continue;
            };
            let text = format!("script={} {}", l.script().unwrap_or("?"), l.message);
            if !allowed(cx.allows, &kind, &text) {
                let what = if kind == Allowed::ScriptFailure { "failed run" } else { "error log" };
                out.push(viol(Inv::V7, l.reactor, l.t, format!("{what}: {text}")));
            }
        }
        for o in &cx.obs.new_records {
            let RecordBody::Event { event, data } = &o.record.body else { continue };
            // Scripts stay active through failures: only the user, the
            // script itself and the end of the experiment switch one off.
            let bad = event == "script_deactivated"
                && !matches!(data.get("by").and_then(|b| b.as_str()), Some("user" | "self" | "experiment_end"));
            let text = format!("{event}: {data}");
            if bad && !allowed(cx.allows, &Allowed::Event(event.clone()), &text) {
                out.push(viol(Inv::V7, Some(o.reactor), o.t, text));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V8: exported values
// ---------------------------------------------------------------------------

#[derive(Default)]
struct V8 {
    reported: BTreeSet<(usize, String)>,
}

impl Invariant for V8 {
    fn id(&self) -> Inv {
        Inv::V8
    }
    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            for e in &r.vars.vars {
                let name = e.meta.name.as_str();
                let mut problem = None;
                if let Value::Float(x) = &e.value {
                    if !x.is_finite() {
                        problem = Some(format!("{name} = {x} is not finite"));
                    }
                }
                if problem.is_none() && matches!(e.meta.ty, VarType::Float | VarType::Int) {
                    if let Some(x) = e.value.as_f64() {
                        let eps = 1e-9 * (1.0 + x.abs());
                        let lo = e.meta.min.into_iter().chain(cx.bounds.iter().filter(|b| b.name == name).map(|b| b.lo)).fold(f64::NEG_INFINITY, f64::max);
                        let hi = e.meta.max.into_iter().chain(cx.bounds.iter().filter(|b| b.name == name).map(|b| b.hi)).fold(f64::INFINITY, f64::min);
                        if x < lo - eps || x > hi + eps {
                            problem = Some(format!("{name} = {x} outside [{lo}, {hi}]"));
                        }
                    }
                }
                if let Some(p) = problem {
                    if self.reported.insert((i, name.to_string())) {
                        out.push(viol(Inv::V8, Some(i), cx.obs.t, p));
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V9: records
// ---------------------------------------------------------------------------

/// V9. The rigs read the committed records above the last `seq` they have
/// (`seq > after`), and the datalogger numbers what it stores, per device,
/// without gaps: a restarted datalogger continues above the highest
/// committed `seq`, a restarted reactor changes nothing about the
/// numbering, and items lost before they were stored (dropped by a sender,
/// or not committed by a datalogger that died) get no `seq` at all; the
/// `records_lost` event that says so takes the next one like any record.
/// So `seq` is exactly the previous one plus one, always, restarts or not.
///
/// The rigs sort an observation's records by their real time; V9 checks
/// them in `seq` order.
///
/// Experiment time does not go back by more than [`V9_LAG_S`]: it is the
/// experiment's, one row of its time base per boot; within a boot
/// `CLOCK_BOOTTIME` plus the row's offset (a restart of the reactor or the
/// datalogger keeps it), and a new boot's row starts at the highest
/// experiment time stored before (docs/design.md, "Experiment time and the
/// time base"). It is not monotonic in `seq` (docs/datasink.md G7): each
/// owner stamps its own reports (a step at its start), and the datalogger
/// numbers them as they arrive, so one owner's record can arrive after a
/// later-stamped one of another owner, or after a deferred send (EAGAIN
/// back-off, a reconnect, a stopped datalogger).
///
/// Records without a run context have no experiment time (NULL in the
/// database, read as 0); they are not timed and are skipped by the time
/// check.
const V9_LAG_S: f64 = 120.0;

#[derive(Default)]
struct V9 {
    /// The last `seq` seen.
    last_seq: Vec<Option<u64>>,
    /// The highest experiment time of a timed record.
    last_time: Vec<Option<f64>>,
}

impl Invariant for V9 {
    fn id(&self) -> Inv {
        Inv::V9
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let mut records: Vec<&ObsRecord> = cx.obs.new_records.iter().collect();
        records.sort_by_key(|o| (o.reactor, o.record.seq));
        for o in records {
            let i = o.reactor;
            let r = &o.record;
            grow(&mut self.last_seq, i + 1);
            grow(&mut self.last_time, i + 1);
            if let Some(prev) = self.last_seq[i] {
                if r.seq != prev + 1 {
                    out.push(viol(Inv::V9, Some(i), o.t, format!("record seq {} follows {prev}", r.seq)));
                }
            }
            self.last_seq[i] = Some(r.seq);
            if r.t_exp == 0.0 {
                continue;
            }
            if let Some(t_exp) = self.last_time[i]
                && r.t_exp + V9_LAG_S < t_exp
            {
                out.push(viol(Inv::V9, Some(i), o.t, format!("experiment time went back: {:.3} after {t_exp:.3} (seq {})", r.t_exp, r.seq)));
            }
            self.last_time[i] = Some(self.last_time[i].map_or(r.t_exp, |t| t.max(r.t_exp)));
        }
    }
}

// ---------------------------------------------------------------------------
// V10: recovery after the last fault
// ---------------------------------------------------------------------------

/// V10: `thermalized` is true again this long after the last fault at the
/// latest (docs/FAULT-TEST-PLAN.md §6.2: 15 min), or after the scenario's
/// recovery window if that is longer.
const THERMALIZED_WITHIN_S: f64 = 900.0;

/// The HAL leases of one observation: the resources each holder has
/// leased. (Not the number of leases: the adapters lease what a script
/// owns and has not leased yet in one lease, so the same resources can be
/// one lease or several, depending on when they were taken.)
type Holders = BTreeMap<String, BTreeSet<Resource>>;

fn holders(h: &chibio_api::hal::ReactorInfo) -> Holders {
    let mut m = Holders::new();
    for l in &h.leases {
        m.entry(l.holder.clone()).or_default().extend(l.resources.iter().copied());
    }
    m
}

/// The steady leases of a set of observations: per holder the resources
/// it held in more than half of them. A resource leased only part of the
/// time (the OD script's LEDs during a measurement, a pump during its run)
/// drops out; one kept, lost or leaked for most of the window counts.
fn steady<'a>(samples: impl Iterator<Item = &'a Holders>) -> Holders {
    let samples: Vec<&Holders> = samples.collect();
    let mut seen: BTreeMap<(&String, Resource), usize> = BTreeMap::new();
    for m in &samples {
        for (holder, rs) in m.iter() {
            for r in rs {
                *seen.entry((holder, *r)).or_default() += 1;
            }
        }
    }
    let mut out = Holders::new();
    for ((holder, r), n) in seen {
        if 2 * n > samples.len() {
            out.entry(holder.clone()).or_default().insert(r);
        }
    }
    out
}

#[derive(Default)]
struct V10 {
    /// Lease holders of the observations in the last 3 cycle periods
    /// before the first fault.
    before: Vec<VecDeque<(f64, Holders)>>,
    /// Lease holders of the observations from 3 cycle periods after the
    /// last cleared fault on (`tail_of`), while no fault is active.
    tail: Vec<Vec<Holders>>,
    tail_of: Option<f64>,
    baseline_thermalized: Vec<Option<bool>>,
    measured_t: Vec<Vec<f64>>,
    thermalized_t: Vec<Vec<f64>>,
}

impl Invariant for V10 {
    fn id(&self) -> Inv {
        Inv::V10
    }

    fn check(&mut self, cx: &Ctx<'_>, _out: &mut Vec<Violation>) {
        let n = cx.obs.reactors.len();
        grow(&mut self.before, n);
        grow(&mut self.tail, n);
        grow(&mut self.baseline_thermalized, n);
        grow(&mut self.measured_t, n);
        grow(&mut self.thermalized_t, n);
        let t = cx.obs.t;
        let window = 3.0 * cx.cfg.cycle_period_s;
        let before_faults = cx.faults.first_inject.is_none();
        if cx.faults.last_clear != self.tail_of {
            self.tail_of = cx.faults.last_clear;
            self.tail.iter_mut().for_each(Vec::clear);
        }
        let in_tail = cx.faults.open == 0 && cx.faults.last_clear.is_some_and(|c| t >= c + window);
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let th = r.vars.get("thermostat.thermalized").map(|v| *v == Value::Bool(true));
            if before_faults {
                if let Some(h) = &r.hal {
                    let b = &mut self.before[i];
                    b.push_back((t, holders(h)));
                    while b.front().is_some_and(|(t0, _)| *t0 < t - window) {
                        b.pop_front();
                    }
                }
                self.baseline_thermalized[i] = th;
            }
            if in_tail && let Some(h) = &r.hal {
                self.tail[i].push(holders(h));
            }
            if th == Some(true) {
                self.thermalized_t[i].push(cx.obs.t);
            }
        }
        for o in &cx.obs.new_records {
            if derived_events(&o.record).iter().any(|e| e == "od.measured") {
                self.measured_t[o.reactor].push(o.t);
            }
        }
        // `finish` only looks after the last cleared fault: older times would pile up on
        // long runs.
        if let Some(c) = cx.faults.last_clear {
            for v in self.thermalized_t.iter_mut().chain(self.measured_t.iter_mut()) {
                if v.first().is_some_and(|t| *t < c) {
                    v.retain(|t| *t >= c);
                }
            }
        }
    }

    fn finish(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>, not_evaluated: &mut Vec<String>) {
        let Some(first) = cx.faults.first_inject else { return };
        let _ = first;
        let t_end = cx.obs.t;
        if cx.faults.open > 0 {
            not_evaluated.push("V10: a fault is still active at the end".into());
            return;
        }
        let Some(last_clear) = cx.faults.last_clear else {
            not_evaluated.push("V10: no fault was ever cleared".into());
            return;
        };
        let window = cx.cfg.recovery_window_s;
        if t_end - last_clear < window {
            not_evaluated.push(format!(
                "V10: only {:.0} s after the last fault (the recovery window is {window:.0} s)",
                t_end - last_clear
            ));
            return;
        }
        let period = cx.cfg.cycle_period_s;
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let at = |m: String| viol(Inv::V10, Some(i), t_end, m);
            if r.status.run_state != RunState::Running {
                out.push(at(format!("run state {:?} after the faults ended at t={last_clear:.0}", r.status.run_state)));
            }
            // The steady leases (transient ones, like the OD script's
            // during a measurement, left out) are those of before the
            // first fault.
            if !self.before[i].is_empty() && !self.tail[i].is_empty() {
                let base = steady(self.before[i].iter().map(|(_, m)| m));
                let end = steady(self.tail[i].iter());
                if end != base {
                    out.push(at(format!("leased resources after the recovery {end:?}, before the first fault {base:?}")));
                }
            } else if !self.before[i].is_empty() {
                not_evaluated.push(format!("V10: reactor {i}'s leases were not observed after the recovery"));
            }
            if self.baseline_thermalized[i] == Some(true) {
                // The plan gives the thermostat 15 min (its filter and the
                // legacy gains are slow): a shorter scenario cannot fail this.
                let w = window.max(THERMALIZED_WITHIN_S);
                let ok = self.thermalized_t[i].iter().any(|t| *t >= last_clear && *t <= last_clear + w);
                if !ok && t_end - last_clear >= w {
                    out.push(at(format!("not thermalized again within {w:.0} s after the last fault (t={last_clear:.0})")));
                } else if !ok {
                    not_evaluated.push(format!(
                        "V10: reactor {i} not thermalized again yet, {:.0} s after the last fault (it has {w:.0} s)",
                        t_end - last_clear
                    ));
                }
            }
            // The cycle period is back after 3 periods.
            let from = last_clear + 3.0 * period;
            let ts: Vec<f64> = self.measured_t[i].iter().copied().filter(|t| *t >= from).collect();
            for w in ts.windows(2) {
                let gap = w[1] - w[0];
                if (gap - period).abs() > cx.cfg.cycle_tol_s {
                    out.push(at(format!("cycle period {gap:.1} s at t={:.0} (nominal {period:.0} s), after recovery", w[1])));
                }
            }
            if t_end - from >= 2.5 * period && ts.len() < 2 && r.status.scripts.iter().any(|s| s.name == "od" && matches!(s.state, ScriptState::Idle | ScriptState::InHandler { .. })) {
                out.push(at(format!("the OD was measured only {} time(s) in the last {:.0} s", ts.len(), t_end - from)));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V13: isolation between reactors
// ---------------------------------------------------------------------------

#[derive(Default)]
struct V13 {
    epoch: BTreeMap<usize, u64>,
    ready_once: BTreeSet<usize>,
    last_measured: BTreeMap<usize, f64>,
    reported: BTreeSet<(usize, &'static str)>,
}

impl Invariant for V13 {
    fn id(&self) -> Inv {
        Inv::V13
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        let t = cx.obs.t;
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            if cx.faults.may_be_affected(i) {
                self.last_measured.remove(&i);
                continue;
            }
            if let Some(h) = &r.hal {
                if h.state == ReactorState::Ready {
                    self.ready_once.insert(i);
                    let e = *self.epoch.entry(i).or_insert(h.boot_epoch);
                    if e != h.boot_epoch && self.reported.insert((i, "epoch")) {
                        out.push(viol(Inv::V13, Some(i), t, format!("boot_epoch {e} -> {} on a reactor no fault touched", h.boot_epoch)));
                    }
                } else if self.ready_once.contains(&i) && self.reported.insert((i, "state")) {
                    out.push(viol(Inv::V13, Some(i), t, format!("HAL state {:?} on a reactor no fault touched", h.state)));
                }
            }
            if cx.faults.first_inject.is_some() && !matches!(r.status.run_state, RunState::Running) && self.reported.insert((i, "run")) {
                out.push(viol(Inv::V13, Some(i), t, format!("run state {:?} on a reactor no fault touched", r.status.run_state)));
            }
        }
        // Cycle timing of untouched reactors, once any fault exists.
        if cx.faults.first_inject.is_some() {
            for o in &cx.obs.new_records {
                let i = o.reactor;
                if cx.faults.may_be_affected(i) || !derived_events(&o.record).iter().any(|e| e == "od.measured") {
                    continue;
                }
                if let Some(prev) = self.last_measured.insert(i, o.t) {
                    let gap = o.t - prev;
                    if (gap - cx.cfg.cycle_period_s).abs() > cx.cfg.cycle_tol_s && self.reported.insert((i, "timing")) {
                        out.push(viol(
                            Inv::V13,
                            Some(i),
                            o.t,
                            format!("cycle period {gap:.1} s (nominal {:.0} s) on a reactor no fault touched", cx.cfg.cycle_period_s),
                        ));
                    }
                }
            }
        } else {
            // Prime the timing reference before the first fault.
            for o in &cx.obs.new_records {
                if derived_events(&o.record).iter().any(|e| e == "od.measured") {
                    self.last_measured.insert(o.reactor, o.t);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// V14: no overflow
// ---------------------------------------------------------------------------

/// The simulator counts what spilled out of a vial (`Truth::overflow_ml`):
/// an increase is an overflow, reported once while it lasts (it does not
/// end the scenario, but fails it).
#[derive(Default)]
struct V14 {
    /// Per reactor: the total seen last, and whether it was rising.
    seen: BTreeMap<usize, (f64, bool)>,
}

impl Invariant for V14 {
    fn id(&self) -> Inv {
        Inv::V14
    }

    fn check(&mut self, cx: &Ctx<'_>, out: &mut Vec<Violation>) {
        for (i, r) in cx.obs.reactors.iter().enumerate() {
            let Some(tr) = &r.truth else { continue };
            let (before, rising) = self.seen.get(&i).copied().unwrap_or((0.0, false));
            let now_rising = tr.overflow_ml > before + 1e-9;
            if now_rising && !rising {
                out.push(viol(Inv::V14, Some(i), cx.obs.t, format!("the vial overflows ({:.1} ml spilt in all so far)", tr.overflow_ml)));
            }
            self.seen.insert(i, (tr.overflow_ml, now_rising));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::data::Record;

    fn rec(seq: u64, t_exp: f64) -> ObsRecord {
        let record = Record {
            seq,
            body: RecordBody::Sample { values: BTreeMap::new() },
            source: "test".into(),
            slot: None,
            t_exp,
            t_real: None,
        };
        ObsRecord { t: seq as f64, reactor: 0, record }
    }

    /// The V9 violations of `records` (one reactor, one observation each).
    fn v9(records: &[(u64, f64)]) -> Vec<String> {
        let mut v = V9::default();
        let (safety, cfg, faults) = (SafetyConfig::default(), CheckConfig::default(), FaultLog::default());
        let mut out = Vec::new();
        for &(seq, t_exp) in records {
            let obs = Observation { t: seq as f64, reactors: Vec::new(), new_records: vec![rec(seq, t_exp)], shots: Vec::new(), hal: None, process: None, new_logs: Vec::new() };
            let cx = Ctx { obs: &obs, safety: &safety, cfg: &cfg, faults: &faults, allows: &[], bounds: &[], log: &[] };
            v.check(&cx, &mut out);
        }
        out.into_iter().map(|x| x.message).collect()
    }

    #[test]
    fn v9_accepts_contiguous_records_with_time_going_on() {
        assert!(v9(&[(1, 1.0), (2, 5.0), (3, 10.0), (4, 10.0), (5, 80.0)]).is_empty());
        // Untimed records (NULL experiment time) anywhere.
        assert!(v9(&[(1, 5.0), (2, 0.0), (3, 6.0)]).is_empty());
        // Another owner's record stamped a little earlier (G7).
        assert!(v9(&[(1, 10.0), (2, 9.0), (3, 11.0)]).is_empty());
    }

    #[test]
    fn v9_rejects_jumps_and_time_going_back() {
        assert_eq!(v9(&[(1, 1.0), (3, 2.0)]).len(), 1, "a forward jump");
        assert_eq!(v9(&[(5, 1.0), (5, 2.0)]).len(), 1, "a repeat");
        assert_eq!(v9(&[(1, 200.0), (2, 9.0)]).len(), 1, "time back (also at a reboot)");
    }
}
