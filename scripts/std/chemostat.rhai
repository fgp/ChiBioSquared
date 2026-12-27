// std/chemostat.rhai: moves the liquid: stirs it, and once per cycle pumps.
//
// 5 s after the stirrer started (again), when it stirs steadily, the script emits the
// condition `chemostat.stirring`: other scripts may measure the stirred culture (they
// hold it). Every cycle (`cycle` minutes) the stirrer stops, once nobody holds
// `stirring` any more. Once the culture has settled, other scripts may measure (they
// hold `chemostat.settled`). Then the culture is pumped, in three phases:
//   1. before the waste pump: the script emits the condition
//      `chemostat.settled_before_wastepump`; the waste pump waits until nobody
//      holds it any more and pump 1 is done,
//   2. with the waste pump: the event `chemostat.settled_while_wastepump` as
//      pump 2 starts; when it is done the stirrer starts again,
//   3. after the stirring restarted: the event `chemostat.stirring_after_wastepump`
//      once the stirrer stirs steadily (with `chemostat.stirring`), at once
//      without stirring. Its argument is the time of the tick that ends the
//      stirring phase (the next cycle's stop).
// All three come every cycle, also when nothing is pumped. `medium_timing` says in
// which phase pump 1 (medium) runs: by default with the waste pump, as in legacy.
// With `stirring_after_wastepump_splitdose` the dose of phase 3 is split into
// sub-doses of at least `dose_min` s, spread over the stirring phase, at least
// SPLIT_GAP apart, the last done SPLIT_SAFETY before the next stop (not in legacy).
// Scripts that run further pumps (`pump3_manual`, `pump4_manual`) start them at the
// event of their phase; in phase 1 they hold the condition while their pump runs.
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
declare_variable("medium_timing", #{ direction: "input", defaultvalue: "settled_while_wastepump", choices: ["settled_before_wastepump", "settled_while_wastepump", "stirring_after_wastepump", "stirring_after_wastepump_splitdose"],
                           label: "Medium pump runs", group: "Pumps",
                           description: "settled_before_wastepump: before the waste pump; settled_while_wastepump: together with it (as in legacy); stirring_after_wastepump: once the culture is stirred again after the waste pump; stirring_after_wastepump_splitdose: from then on, split into sub-doses over the stirring phase" });
declare_variable("dose_min", #{ direction: "input", defaultvalue: 0.33, min: 0.01, max: 300.0, unit: "s", label: "Shortest sub-dose", group: "Pumps", precision: 2,
                      description: "with stirring_after_wastepump_splitdose: the shortest run of pump 1 that a dose is split into" });
declare_variable("flow", #{ direction: "input", defaultvalue: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow rate when pumping", group: "Pumps", description: "of each pump" });   // 4: as in legacy
declare_variable("stir_override", #{ direction: "bidirectional", defaultvalue: -1.0, min: -1.0, max: 1.0, label: "Stirring override", group: "Stirring", advanced: true,
                           description: "0 or more: the stirrer runs at this level now instead of the stirring level (for freeing a stuck bar); -1: off" });
declare_variable("cycle", #{ direction: "input", defaultvalue: 1, min: 1, max: 60, unit: "min", label: "Cycle time", group: "Cycle", description: "how often to measure and pump" });
declare_condition("stirring");           // stirred steadily: measure now (the stirrer does not stop while held)
declare_condition("settled");            // still: measure now
declare_condition("settled_before_wastepump"); // phase 1: pump now; the waste pump waits for the release
declare_event("settled_while_wastepump");   // phase 2: the waste pump starts (every cycle)
declare_event("stirring_after_wastepump"); // phase 3: stirred steadily again after the waste pump (every cycle)
declare_event("pumped_out");             // the waste pump is done (its `done` event)
declare_event("medium_in");              // pump 1 is done, in phase 1 (its `done` event)

const CLEAR = 4.2;                       // s; as in legacy (0.07 of its 60 s cycle)
const FLUSH = 15.0;                      // s; as in legacy (0.25)
const MAX_RUN = 300.0;                   // s; the HAL refuses longer runs of a pump
const STEADY = 5.0;                      // s after a start: the spin-up (at most 3 s) is over
const SPLIT_GAP = 3.0;                   // s: the least time from the end of a sub-dose to the next
const SPLIT_SAFETY = 5.0;                // s: the last sub-dose is planned to end this long before the next stop

state.minutes = 1000;                    // since the last cycle started
state.cycles = 0;
state.stirring = false;                  // the stirrer is meant to run
state.stop = false;                      // the cycle wants to stop the stirrer, but `stirring` is held
state.steady = false;                    // `stirring` is still to be emitted (STEADY after the start)
state.idle = 1000;                       // cycles since medium was last pumped
state.drained = 0.0;                     // when the waste pump is done
state.phase = "";                        // "before": phase 1 runs, the waste pump is still to come
state.waste = 0.0;                       // s: the waste pump's run in this cycle
state.medium = 0.0;                      // s: pump 1's run in this cycle
state.timing = "settled_while_wastepump";             // `medium_timing` for this cycle
state.medium_in = false;                 // pump 1's run in phase 1 is over
state.medium_end = 0.0;                  // when pump 1's run in phase 1 ends
state.after = false;                     // phase 3 is still to come in this cycle
state.cycle_start = 0.0;                 // the tick that began this cycle (stopped the stirrer)
state.stirring_end = 0.0;                // when this cycle's stirring phase ends: the next cycle's tick
state.split = #{ id: 0, k: 0, n: 0 };    // pump 1's split dose in phase 3 (see split_plan)

// What is left of the previous minute (after a pause) is dropped.
on(every(60.0), "handle_tick", #{ clear_events: true });
on(released("stirring"), "handle_stirred");
on(updated("chemostat.stir_override"), "handle_override");
on(released("settled"), "handle_measured");
on(event("chemostat.pumped_out"), "handle_pumped_out");
on(released("settled_before_wastepump"), "handle_settled_before_wastepump");
on(event("chemostat.medium_in"), "handle_medium_in");

fn handle_tick(info) {
    state.minutes += 1;
    // This tick dropped the one-shot of pump 1's next sub-dose: arm it again.
    if state.split.k < state.split.n { split_later(); }
    if state.steady {
        // The stirrer has just started: the tick dropped the pending one-shot.
        // `stirring` comes STEADY from now, and if the cycle ends now, the
        // stirrer stops once that measurement is done.
        steady_later();
        if state.minutes >= chemostat.cycle { state.minutes = 0; state.cycle_start = info.time; state.stop = true; }
        return;
    }
    if state.stop && !is_held("stirring") {
        // The release came, but this tick dropped it from the queue.
        state.stop = false;
        stop();
        return;
    }
    if state.phase == "before" {
        // Phase 1 is not over (or its release or pump 1's end was dropped): the cycle
        // waits for the waste pump, so that the medium is always followed by it.
        try_waste();
        if state.phase == "before" {
            // This tick dropped pump 1's `done` if it is still running: wait for its end.
            if !state.medium_in && now() < state.medium_end { on(after(state.medium_end - now()), "handle_medium_in"); }
            return;
        }
    }
    if state.stop || is_held("settled") { return; }   // somebody is still measuring: skip this minute
    if state.minutes < chemostat.cycle {
        // This tick dropped `pumped_out`: stir now if the waste pump is done, else at its end.
        if now() >= state.drained { stir(); }
        else if !state.stirring { on(after(state.drained - now()), "handle_pumped_out"); }
        return;
    }
    state.minutes = 0;
    state.cycle_start = info.time;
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
    if state.after { phase_3(); }   // the stirrer did not get going: phase 3 now
    state.stirring = false;
    state.steady = false;
    hw.stir.level = chemostat.stir_idle;   // 0 unless an idle level is set
    on(after(5.0), "handle_settled");
}
fn handle_settled(info) { emit("settled"); }

// The pumps of this cycle: phase 1 starts. As in legacy, the waste pump also runs in
// the 10 cycles after the last medium, and every fifth cycle for longer, to keep its
// tubes clear.
fn handle_measured(info) {
    let medium = chemostat.pump1_rate;
    let least = 4.0 * medium + CLEAR * chemostat.flow / chemostat.cycle;   // as in legacy
    if medium > 0.0 && chemostat.pump2_rate < least - 0.06 * chemostat.flow / chemostat.cycle {
        log_warn(`the waste pump rate ${chemostat.pump2_rate} is too low for the medium pump rate ${medium}: raised to ${least}`);
        chemostat.pump2_rate = least;
    }

    state.cycles += 1;
    state.idle = if medium > 0.0 { 0 } else { state.idle + 1 };
    let waste = run_time(chemostat.pump2_rate);
    if state.idle <= 10 {
        waste = max(waste, if state.cycles % 5 == 1 { FLUSH } else { run_time(least) });
    }

    state.waste = waste;
    state.medium = if medium > 0.0 { run_time(medium) } else { 0.0 };
    state.timing = chemostat.medium_timing;
    state.stirring_end = state.cycle_start + 60.0 * chemostat.cycle;
    state.phase = "before";
    state.drained = now() + 1.0e9;       // not before the waste pump has started
    state.medium_in = false;
    state.medium_end = now();
    if state.timing == "settled_before_wastepump" && state.medium > 0.0 {
        state.medium_end = now() + state.medium;
        pump_run("pump1", state.medium, #{ done: "medium_in" });
    }
    emit("settled_before_wastepump");
}

fn handle_settled_before_wastepump(info) { try_waste(); }
fn handle_medium_in(info) { state.medium_in = true; try_waste(); }

// Phase 2 once nobody holds `settled_before_wastepump` and pump 1 is done. With the medium at the
// same time the waste pump starts first: if it cannot be started, neither is pump 1.
fn try_waste() {
    if state.phase != "before" || is_held("settled_before_wastepump") { return; }
    if !state.medium_in && now() < state.medium_end { return; }
    state.phase = "";
    state.drained = now() + state.waste;
    state.after = true;
    emit("settled_while_wastepump");
    if state.waste > 0.0 { pump_run("pump2", state.waste, #{ done: "pumped_out" }); }
    if state.timing == "settled_while_wastepump" && state.medium > 0.0 { pump_run("pump1", state.medium); }
    if state.waste <= 0.0 { stir(); }
}

// Phase 3: the culture is stirred again (or will not be). The argument: when the
// stirring phase ends, at the tick that begins the next cycle (already past if the
// stirrer stopped before it got going).
fn phase_3() {
    state.after = false;
    let end = state.stirring_end;
    emit("stirring_after_wastepump", end);
    if state.medium <= 0.0 { return; }
    if state.timing == "stirring_after_wastepump" { pump_run("pump1", state.medium); }
    if state.timing == "stirring_after_wastepump_splitdose" {
        let p = split_plan(state.medium, chemostat.dose_min, now(), end);
        if p.n <= 1 { pump_run("pump1", state.medium); return; }
        p.id = state.split.id + 1;
        p.k = 0;
        state.split = p;
        split_step(p.id, 0);
    }
}

// The split of a dose of `dose` s that starts at `start`, before the stirring phase
// ends at `end`: `n` sub-doses of `d` s (the last: the rest, so that they add up to
// the dose), each starting `every` s after the one before, ending by `end` -
// SPLIT_SAFETY, with at least SPLIT_GAP between them, none shorter than `least`.
// `n` <= 1: the dose is not split (it does not fit, or is too small).
fn split_plan(dose, least, start, end) {
    let w = end - SPLIT_SAFETY - start;
    let fit = if w >= dose { ((w - dose) / SPLIT_GAP).floor().to_int() + 1 } else { 0 };
    let n = min(fit, (dose / least).floor().to_int());
    if n <= 1 { return #{ n: n }; }
    let d = (dose / n * 1000.0).round() / 1000.0;
    #{ n: n, d: d, last: dose - (n - 1) * d, start: start, every: d + (w - dose) / (n - 1), end: end }
}

fn handle_split(info, id, k) { split_step(id, k); }

// Sub-dose `k` of split `id`, when it is due. One that would end after the stirring
// phase is skipped, with the rest of the dose.
fn split_step(id, k) {
    let p = state.split;
    if id != p.id || k != p.k || k >= p.n { return; }   // a duplicate, or a split that is over
    let d = if k == p.n - 1 { p.last } else { p.d };
    if now() + d > p.end + 0.001 {
        let rest = p.d * (p.n - 1 - k) + p.last;
        log_warn(`pump1: ${p.n - k} of ${p.n} sub-doses (${(rest * 1000.0).round() / 1000.0} s) skipped: they would end after the stirring phase`);
        p.k = p.n;
        state.split = p;
        return;
    }
    pump_run("pump1", d);
    p.k = k + 1;
    // As planned, but SPLIT_GAP after this one's end at the earliest (late after a pause).
    p.next = max(p.start + p.k * p.every, now() + d + SPLIT_GAP);
    state.split = p;
    if p.k < p.n { split_later(); }
}

// The one-shot of the next sub-dose.
fn split_later() {
    let p = state.split;
    on(after(max(p.next - now(), 0.0)), "handle_split", p.id, p.k);
}

// How long (s) a pump runs per cycle to pump `rate` ml/min: at most all the time.
fn run_time(rate) { min(rate * chemostat.cycle / chemostat.flow, min(60.0 * chemostat.cycle, MAX_RUN)) }

fn handle_pumped_out(info) { stir(); }

fn stir() {
    let start = !state.stirring && chemostat.stir_level > 0.0;
    state.stirring = chemostat.stir_level > 0.0;
    hw.stir.level = stir_level_actual();
    if start { steady_later(); }         // `stirring` once it stirs steadily
    if state.after && !state.steady { phase_3(); }   // no spin-up to wait for
}

fn steady_later() {
    state.steady = true;
    on(after(STEADY), "handle_steady");
}

fn handle_steady(info) {
    if !state.steady { return; }         // a duplicate, or the stirrer stopped
    state.steady = false;
    if state.stirring { emit("stirring"); }
    if state.after { phase_3(); }
}

