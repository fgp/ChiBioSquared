// TEST COPY of std/chemostat.rhai (docs/measurements/stuck-stirrer/monitor/): with
// `fake_stuck` the stirrer stays off while the script behaves as if it stirred (it
// still emits `stirring`), as a stuck bar looks to the optics. With `stir_s` > 0 a
// cycle stops the stirrer `stir_s` after each start (after a pulse train) instead
// of once a minute (more starts). `stir_idle` applies only to every second stop.
// No pumping in tests.
//
// std/chemostat.rhai: moves the liquid: stirs it, and once per cycle pumps.
//
// 5 s after the stirrer started (again), when it stirs steadily, the script emits the
// condition `chemostat.stirring`: other scripts may measure the stirred culture (they
// hold it). Every cycle (`cycle` minutes) the stirrer stops, once nobody holds
// `stirring` any more. Once the culture has settled, other scripts may measure (they
// hold `chemostat.settled`). Then waste is pumped out, the
// stirrer starts again, and medium is pumped in.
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
declare_variable("stir_level", #{ direction: "input", defaultvalue: 0.5, min: 0.0, max: 1.0, label: "Stirring level", group: "Stirring", step: 0.1, precision: 2 });
declare_variable("pump1_rate", #{ defaultvalue: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Medium pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
declare_variable("pump2_rate", #{ defaultvalue: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Waste pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
declare_variable("flow", #{ direction: "input", defaultvalue: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow rate when pumping", group: "Pumps", description: "of each pump" });   // 4: as in legacy
declare_variable("stir_idle", #{ direction: "input", defaultvalue: 0.0, min: 0.0, max: 1.0, label: "Idle stirring level", group: "Stirring", step: 0.01, precision: 2, advanced: true,
                       description: "the level the stirrer runs at while the culture settles and is pumped, instead of stopping (0: it stops, as in legacy)" });
declare_variable("stir_override", #{ direction: "bidirectional", defaultvalue: -1.0, min: -1.0, max: 1.0, label: "Stirring override", group: "Stirring", advanced: true,
                           description: "0 or more: the stirrer runs at this level now instead of the stirring level (for freeing a stuck bar); -1: off" });
declare_variable("stir_s", #{ direction: "input", defaultvalue: 0.0, min: 0.0, max: 60.0, unit: "s", label: "Stir for", group: "Test", description: "test only: > 0 stops the stirrer this long after each start instead of once a minute" });
declare_variable("fake_stuck", #{ direction: "input", defaultvalue: false, label: "Fake a stuck bar", group: "Test" });
declare_variable("cycle", #{ direction: "input", defaultvalue: 1, min: 1, max: 60, unit: "min", label: "Cycle time", group: "Cycle", description: "how often to measure and pump" });
declare_condition("stirring");           // stirred steadily: measure now (the stirrer does not stop while held)
declare_condition("settled");            // still: measure now
declare_event("pumped_out");             // the waste pump is done (its `done` event)

const CLEAR = 4.2;                       // s; as in legacy (0.07 of its 60 s cycle)
const FLUSH = 15.0;                      // s; as in legacy (0.25)
const MAX_RUN = 300.0;                   // s; the HAL refuses longer runs of a pump
const STEADY = 5.0;                      // s after a start: the spin-up (at most 3 s) is over

state.minutes = 1000;                    // since the last cycle started
state.cycles = 0;
state.stirring = false;                  // the stirrer is meant to run
state.stops = 0;                         // test: stops so far (every second one idles)
state.stop = false;                      // the cycle wants to stop the stirrer, but `stirring` is held
state.steady = false;                    // `stirring` is still to be emitted (STEADY after the start)
state.idle = 1000;                       // cycles since medium was last pumped
state.drained = 0.0;                     // when the waste pump is done

// What is left of the previous minute (after a pause) is dropped.
on(every(60.0), "handle_tick");          // test copy: no clear_events, it would drop the fast cycle's one-shots
on(released("stirring"), "handle_stirred");
on(updated("chemostat.stir_override"), "handle_override");
on(released("settled"), "handle_measured");
on(event("chemostat.pumped_out"), "handle_pumped_out");

// Test only: the fast cycle's stop, `stir_s` after the start.
state.due = 0.0;                         // when the fast cycle stops (1e12: not due)
state.first = false;                     // the stirrer has just started (the fast stop is not set yet)
fn handle_fast(info) {
    if state.due > 1e11 { return; }       // a duplicate
    // Early (timers can run a little before `due`, run 23): wait for the rest.
    if now() < state.due - 0.01 { on(after(state.due - now()), "handle_fast"); return; }
    state.due = 1e12;
    if is_held("stirring") { state.stop = true; } else { stop(); }
}

fn handle_tick(info) {
    if chemostat.stir_s > 0.0 {
        if state.due == 0.0 { stir(); }  // the first start
        return;
    }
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
    if state.stirring { hw.stir.level = level(chemostat.stir_level); }   // the override ends with the hold
}

// The override takes effect at once, but only while the stirrer is meant to run
// (and somebody holds `stirring`).
fn handle_override(info, value) {
    if state.stirring { hw.stir.level = level(stir_level_actual()); }
}

// The level the stirrer should run at now: the override while somebody holds
// `stirring`, else `stir_level`.
fn stir_level_actual() {
    if chemostat.stir_override >= 0.0 && is_held("stirring") { chemostat.stir_override } else { chemostat.stir_level }
}

fn stop() {
    state.stirring = false;
    state.steady = false;
    // Test only: `stir_idle` applies to every second stop, so that the same run shows
    // stuck bars after full stops and whether idling avoids them.
    state.stops += 1;
    hw.stir.level = if state.stops % 2 == 0 { level(chemostat.stir_idle) } else { 0.0 };
    on(after(5.0), "handle_settled");
}
fn handle_settled(info) { emit("settled"); }

// Both pumps start together, and the stirrer once the waste pump is done. As in legacy,
// the waste pump also runs in the 10 cycles after the last medium, and every fifth
// cycle for longer, to keep its tubes clear.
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

    state.drained = now() + waste;
    if waste > 0.0 { pump_run("pump2", waste, #{ done: "pumped_out" }); } else { stir(); }
    if medium > 0.0 { pump_run("pump1", run_time(medium)); }
}

// How long (s) a pump runs per cycle to pump `rate` ml/min: at most all the time.
fn run_time(rate) { min(rate * chemostat.cycle / chemostat.flow, min(60.0 * chemostat.cycle, MAX_RUN)) }

fn handle_pumped_out(info) { stir(); }

fn stir() {
    if !state.stirring && chemostat.stir_level > 0.0 {
        state.stirring = true;
        if test_start() {}
        hw.stir.level = level(stir_level_actual());
        steady_later();
        return;
    }
    state.stirring = chemostat.stir_level > 0.0;
    hw.stir.level = level(stir_level_actual());
}

fn steady_later() {
    if state.first && chemostat.stir_s > 0.0 { state.due = now() + chemostat.stir_s; on(after(chemostat.stir_s), "handle_fast"); }
    state.first = false;
    state.steady = true;
    on(after(STEADY), "handle_steady");
}

fn handle_steady(info) {
    if !state.steady { return; }         // a duplicate, or the stirrer stopped
    state.steady = false;
    if state.stirring { emit("stirring"); }
}


// Test: with `fake_stuck` the stirrer stays off.
fn level(x) { if chemostat.fake_stuck { 0.0 } else { x } }

// Test: a new stirring phase (the fast stop counts from its first `stirring`).
fn test_start() { state.first = true; true }
