// std/chemostat.rhai: moves the liquid: stirs it, and once per cycle pumps.
//
// 5 s after the stirrer started (again), when it stirs steadily, the script emits the
// condition `chemostat.stirring`: other scripts may measure the stirred culture (they
// hold it). Every cycle (`cycle` minutes) the stirrer stops, once nobody holds
// `stirring` any more. Once the culture has settled, other scripts may measure (they
// hold `chemostat.settled`). Then waste is pumped out, the
// stirrer starts again, and medium is pumped in. When the pumps start, the script
// emits the event `chemostat.pumping` (every cycle, also when it pumps nothing),
// for scripts that run further pumps at the same time (`pump3_manual`, `pump4_manual`).
// With `stir_idle` above 0 the stirrer does not stop but slows to that level
// (too slow for a vortex), so the bar never has to start from rest.
//
// While `stir_override` is 0 or more and somebody holds `stirring` (e.g. the
// stirring monitor freeing a stuck bar), the stirrer runs at that level instead
// of `stir_level`; without a holder the override is ignored, so a value left
// behind cannot outlast the hold.
//
// The pump rates may be set by the user or by another script. If the waste pump
// would not keep up with the medium pump, its rate is raised.
//
// With `pump1_smoothing` above 1 the medium pump doses the mean of the last that many
// requested rates (`pump1_rate`), so a change of the rate ramps in over that many
// cycles. What it doses this cycle is `pump1_dosed`. What the ramp will still pump of the requests
// so far is `pump1_pending`: the turbidostat counts it as pumped.
//
// `pump1_plan` is for whoever sets `pump1_rate` (the turbidostat) to say which rates it
// expects to request in the cycles after this one (ml/min, comma-separated; empty: the
// request stays as it is). The writer may revise it every cycle, but should keep
// revisions rare and small: others act on it. It is purely informational: the chemostat
// neither reads nor writes it. The thermostat runs `pump1_rate` and the plan through the ramp to heat
// ahead of the coming doses.

describe(#{ title: "Chemostat", standard: true,
            description: "Stirs, and exchanges medium at the given pump rates." });
own(["stir", "pump1", "pump2"]);
declare_variable("stir_level", #{ direction: "input", defaultvalue: 0.9, min: 0.0, max: 1.0, label: "Stirring level", group: "Stirring", step: 0.1, precision: 2 });
declare_variable("stir_idle", #{ direction: "input", defaultvalue: 0.0, min: 0.0, max: 1.0, label: "Idle stirring level", group: "Stirring", step: 0.01, precision: 2,
                       description: "the level the stirrer runs at while the culture settles and is pumped, instead of stopping (0: it stops, as in legacy)" });
declare_variable("pump1_rate", #{ defaultvalue: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Medium pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
declare_variable("pump2_rate", #{ defaultvalue: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Waste pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
// 1, as in legacy. A longer ramp lets the thermostat heat ahead of a change of rate
// (docs/thermostat-v2/report.tex, section 5.3), but it also delays what the OD loop asks
// for, and the production turbidostat counts the medium it still owes in nominal ml: with
// `flow` set too high and a ramp, it believes it has dosed more than it has and a
// dilution can fail to finish at all. So the ramp is opt-in, and the scripts that plan
// their dosing set it themselves.
declare_variable("pump1_smoothing", #{ direction: "input", defaultvalue: 1, min: 1, max: 10, label: "Medium ramp", group: "Pumps", unit: "cycles",
                             description: "the medium pump doses the mean of the requested rates of this many cycles (1: as requested)" });
declare_variable("pump1_dosed", #{ defaultvalue: 0.0, unit: "ml/min", record: true, label: "Medium dosed", group: "Pumps", plot: "Pumps", precision: 2 });
declare_variable("pump1_plan", #{ defaultvalue: "", direction: "bidirectional", label: "Medium plan", group: "Pumps",
                        description: "the medium pump rates expected to be requested in the cycles after this one (ml/min, comma-separated; empty: the rate stays). A forecast, revised as rarely as possible. Informational: the chemostat does not use it" });
declare_variable("pump1_pending", #{ defaultvalue: 0.0, unit: "ml", label: "Medium still to pump", group: "Pumps", precision: 2,
                           description: "what the ramp will still pump of the rates requested so far (nominal)" });
declare_variable("flow", #{ direction: "bidirectional", defaultvalue: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow rate when pumping", group: "Pumps", description: "of each pump" });   // 4: as in legacy
// The range the flow is believed to lie in. The chemostat itself never reads these: they
// live here so that whoever measures the flow sets all three in one place. A script that
// estimates the flow (the Kalman turbidostat) is held to them.
declare_variable("flow_min", #{ direction: "input", defaultvalue: 0.4, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow, lowest", group: "Pumps", step: 0.05, precision: 2,
                       description: "a pump of this device is not believed to deliver less than this; whoever estimates the flow is held to it" });
declare_variable("flow_max", #{ direction: "input", defaultvalue: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow, highest", group: "Pumps", step: 0.05, precision: 2,
                       description: "nor more than this" });
// The vial's spare headroom: the most medium a cycle may bring in. The chemostat does not
// read this either -- what it enforces is that the waste run can carry the medium away,
// which is a different thing -- but it belongs beside the flow, because what a volume in
// millilitres costs in pump seconds is the flow, and whoever sets one sets the other.
// Whatever regulates the OD is held to it (the turbidostat).
declare_variable("dose_limit", #{ direction: "input", defaultvalue: 5.0, min: 0.0, max: 5.0, unit: "ml", label: "Dose limit", group: "Pumps", step: 0.1, precision: 2,
                       description: "the most medium a cycle may bring in; at most 5 ml (legacy: 4.8), against overflows when the OD is wrong" });
declare_variable("stir_override", #{ direction: "bidirectional", defaultvalue: -1.0, min: -1.0, max: 1.0, label: "Stirring override", group: "Stirring", advanced: true,
                           description: "0 or more: the stirrer runs at this level now instead of the stirring level (for freeing a stuck bar); -1: off" });
declare_variable("cycle", #{ direction: "input", defaultvalue: 1, min: 1, max: 60, unit: "min", label: "Cycle time", group: "Cycle", description: "how often to measure and pump" });
declare_condition("stirring");           // stirred steadily: measure now (the stirrer does not stop while held)
declare_condition("settled");            // still: measure now
declare_event("pumped_out");             // the waste pump is done (its `done` event)
declare_event("pumping");                // the pumps start (every cycle)

const CLEAR = 4.2;                       // s; as in legacy (0.07 of its 60 s cycle)
const LEAD = 15.0;                       // s; the longest a cycle takes to reach its pumping
const SHORT = 2.0;                       // s; below this a pump run is imprecise enough to want legacy's factor of 4
const FLUSH = 15.0;                      // s; as in legacy (0.25)
const MAX_RUN = 300.0;                   // s; the HAL refuses longer runs of a pump
const STEADY = 5.0;                      // s after a start: the spin-up (at most 3 s) is over

state.minutes = 1000;                    // since the last cycle started
state.cycles = 0;
state.stirring = false;                  // the stirrer is meant to run
state.stop = false;                      // the cycle wants to stop the stirrer, but `stirring` is held
state.steady = false;                    // `stirring` is still to be emitted (STEADY after the start)
state.idle = 1000;                       // cycles since medium was last pumped
state.drained = 0.0;                     // when the waste pump is done
state.requests = [];                     // the last requested medium rates, newest last

// What is left of the previous minute (after a pause) is dropped.
on(every(60.0), "handle_tick", #{ clear_events: true });
on(released("stirring"), "handle_stirred");
on(updated("chemostat.stir_override"), "handle_override");
on(released("settled"), "handle_measured");
on(event("chemostat.pumped_out"), "handle_pumped_out");

fn handle_tick(info) {
    state.minutes += 1;
    if state.steady {
        // The stirrer has just started: the tick dropped the pending one-shot.
        // `stirring` comes STEADY from now, and if the cycle ends now, the
        // stirrer stops once that measurement is done.
        steady_later();
        if state.minutes >= chemostat.cycle { state.minutes = 0; state.stop = true; }
        return;
    }
    if state.stop && !is_held("stirring") {
        // The release came, but this tick dropped it from the queue.
        state.stop = false;
        stop();
        return;
    }
    if state.stop || is_held("settled") { return; }   // somebody is still measuring: skip this minute
    if state.minutes < chemostat.cycle {
        if now() >= state.drained { stir(); }   // in case `pumped_out` was dropped
        return;
    }
    state.minutes = 0;
    if is_held("stirring") { state.stop = true; } else { stop(); }
}

// Nobody measures the stirred culture any more: stop now if the cycle wants to.
fn handle_stirred(info) {
    if state.stop { state.stop = false; stop(); return; }
    if state.stirring && chemostat.stir_override >= 0.0 { hw.stir.level = chemostat.stir_level; }   // an override left set ends with the hold
}

// The override takes effect at once, but only while the stirrer is meant to run
// (and somebody holds `stirring`).
fn handle_override(info, value) {
    if state.stirring { hw.stir.level = stir_level_actual(); }
}

// The level the stirrer should run at now: the override while somebody holds
// `stirring`, else `stir_level`.
fn stir_level_actual() {
    if chemostat.stir_override >= 0.0 && is_held("stirring") { chemostat.stir_override } else { chemostat.stir_level }
}

fn stop() {
    state.stirring = false;
    state.steady = false;
    hw.stir.level = chemostat.stir_idle;   // 0 unless an idle level is set
    on(after(5.0), "handle_settled");
}
fn handle_settled(info) { emit("settled"); }

// Both pumps start together, and the stirrer once the waste pump is done. As in legacy,
// the waste pump also runs in the 10 cycles after the last medium, and every fifth
// cycle for longer, to keep its tubes clear.
fn handle_measured(info) {
    // The medium ramp: a request is pumped in n shares, one per cycle, from the cycle it
    // was made in (an FIR moving average). Requests missing at the start count as 0.
    let n = max(chemostat.pump1_smoothing, 1);
    state.requests.push(chemostat.pump1_rate);
    while state.requests.len() > n { state.requests.remove(0); }
    let len = state.requests.len();
    let medium = 0.0;
    let pending = 0.0;
    for i in 0..len {
        let age = len - 1 - i;           // 0: this cycle's request
        medium += state.requests[i];
        pending += state.requests[i] * (n - 1 - age);   // the shares still to come
    }
    medium /= n;
    let dosed = medium;
    let still = pending / n * chemostat.cycle;
    let least = rate_for(waste_time(run_time(medium)));
    let slack = 0.06 * chemostat.flow / chemostat.cycle;
    if medium > 0.0 && chemostat.pump2_rate < least - slack {
        // A rate set too low for the requested medium is worth a warning; one that only
        // falls short of the ramp's tail (the request has already dropped) is not.
        let requested = chemostat.pump1_rate;
        if requested > 0.0 && chemostat.pump2_rate < rate_for(waste_time(run_time(requested))) - slack {
            log_warn(`the waste pump rate ${chemostat.pump2_rate} is too low for the medium pump rate ${requested}: raised to ${least}`);
        }
        chemostat.pump2_rate = least;
    }

    state.cycles += 1;
    state.idle = if medium > 0.0 { 0 } else { state.idle + 1 };
    let waste = run_time(chemostat.pump2_rate);
    if state.idle <= 10 {
        waste = max(waste, if state.cycles % 5 == 1 { FLUSH } else { run_time(least) });
    }

    // The medium may never run longer than the waste run allows: the waste pump
    // carries away what the medium pump brings in, and the vial overflows if it
    // falls behind. `waste` is already capped, so the cap is enforced here, on
    // the medium, rather than on each run on its own.
    let medium_t = run_time(medium);
    if medium_t > 0.0 && waste_time(medium_t) > waste + 0.06 {
        let allowed = medium_allowed(waste);
        log_warn(`the medium run of ${medium_t} s needs a waste run of ${waste_time(medium_t)} s, which does not fit in a cycle: the medium is cut to ${allowed} s`);
        medium_t = allowed;
        dosed = rate_for(medium_t);
    }
    // Only now, so that what is published is what the pump will really run.
    chemostat.pump1_dosed = dosed;
    chemostat.pump1_pending = still;

    state.drained = now() + waste;
    emit("pumping");
    if waste > 0.0 { pump_run("pump2", waste, #{ done: "pumped_out" }); } else { stir(); }
    if medium_t > 0.0 { pump_run("pump1", medium_t); }
}

// How long (s) a pump runs per cycle to pump `rate` ml/min: at most all the time.
fn run_time(rate) { min(rate * chemostat.cycle / chemostat.flow, cap()); }

// The rate (ml/min) a run of `t` s stands for: the inverse of `run_time`.
fn rate_for(t) { t * chemostat.flow / chemostat.cycle }

// The longest any single pump run may be (s). The pumps start a few seconds into the
// cycle (the culture is settled and measured first), and the waste run has to be over
// before the next one begins, so the cycle is not all available.
fn cap() { min(60.0 * chemostat.cycle - LEAD, MAX_RUN) }

// How long the waste pump must run (s) for a medium run of `t` s. Legacy's factor
// is 4, which matters for the short runs it used: starting and stopping a
// peristaltic pump is what is imprecise, so a 1 s run may be off by a large
// fraction. Beyond `SHORT` the relative error is small and a factor of 2 is
// margin enough, which is what keeps long runs (a slow pump, a large dose) inside
// the cycle at all. CLEAR is legacy's extra clearing run.
fn waste_time(t) { 2.0 * t + 2.0 * min(t, SHORT) + CLEAR }

// The longest medium run (s) whose waste run still fits in `waste` s.
fn medium_allowed(waste) {
    let t = (waste - CLEAR) / 4.0;
    if t > SHORT { t = (waste - CLEAR - 2.0 * SHORT) / 2.0; }
    max(t, 0.0)
}

fn handle_pumped_out(info) { stir(); }

fn stir() {
    let start = !state.stirring && chemostat.stir_level > 0.0;
    state.stirring = chemostat.stir_level > 0.0;
    hw.stir.level = stir_level_actual();
    if start { steady_later(); }         // `stirring` once it stirs steadily
}

fn steady_later() {
    state.steady = true;
    on(after(STEADY), "handle_steady");
}

fn handle_steady(info) {
    if !state.steady { return; }         // a duplicate, or the stirrer stopped
    state.steady = false;
    if state.stirring { emit("stirring"); }
}

