// TEST COPY of std/chemostat.rhai (docs/measurements/stuck-stirrer/monitor/): with
// `fake_stuck` the stirrer stays off while the script behaves as if it stirred (it
// still emits `stirring`), as a stuck bar looks to the optics. With `stir_s` > 0 a
// cycle stops the stirrer `stir_s` after each start (after a pulse train) instead
// of once a minute (more starts). No pumping in tests.
//
// std/chemostat.rhai: moves the liquid: stirs it, and once per cycle pumps.
//
// 5 s after the stirrer started (again), when it stirs steadily, the script emits the
// condition `chemostat.stirring`: other scripts may measure the stirred culture (they
// hold it). Every cycle (`cycle` minutes) the stirrer stops, once nobody holds
// `stirring` any more. Once the culture has settled, other scripts may measure (they
// hold `chemostat.settled`). Then waste is pumped out, the
// stirrer starts again, and medium is pumped in.
//
// With `shake` > 0 (set by the user or by another script, e.g. the stirring monitor),
// the next start of the stirrer begins with a train of pulses at 1.0 lasting about
// `shake` seconds, to free a stuck stir bar; each pulse is on, then off, for a time
// drawn log-uniformly between 0.05 s and `shake` / 5. `shake` then goes back to 0.
//
// The pump rates may be set by the user or by another script. If the waste pump
// would not keep up with the medium pump, its rate is raised.

describe(#{ title: "Chemostat", standard: true,
            description: "Stirs, and exchanges medium at the given pump rates." });
own(["stir", "pump1", "pump2"]);
export("stir_level", #{ direction: "input", default: 0.5, min: 0.0, max: 1.0, label: "Stirring level", group: "Stirring", step: 0.1, precision: 2 });
export("pump1_rate", #{ default: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Medium pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
export("pump2_rate", #{ default: 0.0, min: 0.0, unit: "ml/min", direction: "bidirectional", record: true,
                        label: "Waste pump rate", group: "Pumps", plot: "Pumps", precision: 2 });
export("flow", #{ direction: "input", default: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow rate when pumping", group: "Pumps", description: "of each pump" });   // 4: as in legacy
export("shake", #{ direction: "bidirectional", default: 0.0, min: 0.0, max: 60.0, unit: "s", label: "Shake", group: "Stirring", precision: 1,
                   description: "a pulse train of about this many seconds when the stirrer next starts (frees a stuck stir bar); back to 0 once done" });
export("stir_s", #{ direction: "input", default: 0.0, min: 0.0, max: 60.0, unit: "s", label: "Stir for", group: "Test", description: "test only: > 0 stops the stirrer this long after each start instead of once a minute" });
export("fake_stuck", #{ direction: "input", default: false, label: "Fake a stuck bar", group: "Test" });
export("cycle", #{ direction: "input", default: 1, min: 1, max: 60, unit: "min", label: "Cycle time", group: "Cycle", description: "how often to measure and pump" });
declare_condition("stirring");           // stirred steadily: measure now (the stirrer does not stop while held)
declare_condition("settled");            // still: measure now
declare_event("pumped_out");             // the waste pump is done (its `done` event)

const CLEAR = 4.2;                       // s; as in legacy (0.07 of its 60 s cycle)
const FLUSH = 15.0;                      // s; as in legacy (0.25)
const MAX_RUN = 300.0;                   // s; the HAL refuses longer runs of a pump
const STEADY = 5.0;                      // s after a start: the spin-up (at most 3 s) is over
const SHAKE_ON_MIN = 0.05;               // s: the shortest pulse
const SHAKE_MAX = 60.0;                  // s: the longest train

state.minutes = 1000;                    // since the last cycle started
state.cycles = 0;
state.stirring = false;                  // the stirrer is meant to run
state.stop = false;                      // the cycle wants to stop the stirrer, but `stirring` is held
state.steady = false;                    // `stirring` is still to be emitted (STEADY after the start)
state.shaking = false;                   // a pulse train runs
state.pulses = 0;                        // pulses left
state.on_s = 0.0;                        // on (and off) time of a pulse
state.seed = 0;                          // of the pseudo-random pulse length
state.idle = 1000;                       // cycles since medium was last pumped
state.drained = 0.0;                     // when the waste pump is done

// What is left of the previous minute (after a pause) is dropped.
on(every(60.0), "handle_tick");          // test copy: no clear_events, it would drop the fast cycle's one-shots
on(released("stirring"), "handle_stirred");
on(released("settled"), "handle_measured");
on(event("chemostat.pumped_out"), "handle_pumped_out");

// Test only: the fast cycle's stop, `stir_s` after the start.
state.due = 0.0;                         // when the fast cycle stops (1e12: not due)
fn handle_fast(info) {
    if now() < state.due - 0.01 { return; }  // early or a duplicate
    state.due = 1e12;
    if is_held("stirring") { state.stop = true; } else { stop(); }
}

fn handle_tick(info) {
    if chemostat.stir_s > 0.0 {
        if state.due == 0.0 { stir(); }  // the first start
        return;
    }
    state.minutes += 1;
    if state.shaking || state.steady {
        // The stirrer has just started: the tick dropped the pending one-shots.
        // A pulse train is cut short; `stirring` comes STEADY from now, and if the
        // cycle ends now, the stirrer stops once that measurement is done.
        if state.shaking {
            state.shaking = false;
            hw.stir.level = level(chemostat.stir_level);
            record(#{ shake_cut: state.pulses });
        }
        steady_later();
        if state.minutes >= chemostat.cycle { state.minutes = 0; state.stop = true; }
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
    if state.stop { state.stop = false; stop(); }
}

fn stop() {
    state.stirring = false;
    state.steady = false;
    state.shaking = false;
    hw.stir.level = 0.0;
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
    if state.shaking { return; }
    if !state.stirring && chemostat.stir_level > 0.0 {
        state.stirring = true;
        if chemostat.shake > 0.0 { shake(); return; }
        hw.stir.level = level(chemostat.stir_level);
        steady_later();
        return;
    }
    state.stirring = chemostat.stir_level > 0.0;
    hw.stir.level = level(chemostat.stir_level);
}

fn steady_later() {
    if chemostat.stir_s > 0.0 { state.due = now() + chemostat.stir_s; on(after(chemostat.stir_s), "handle_fast"); }
    state.steady = true;
    on(after(STEADY), "handle_steady");
}

fn handle_steady(info) {
    if !state.steady { return; }         // a duplicate, or the stirrer stopped
    state.steady = false;
    if state.stirring { emit("stirring"); }
}

// A train of pulses at 1.0 (each starts from 0, so the HAL's spin-up begins
// at 1.0 too), then the normal level.
fn shake() {
    let s = min(chemostat.shake, SHAKE_MAX);
    chemostat.shake = 0.0;
    if state.seed == 0 { state.seed = (now() * 1000.0).to_int() % 2147483648; }
    let hi = max(SHAKE_ON_MIN, s / 5.0);
    let d = SHAKE_ON_MIN * (hi / SHAKE_ON_MIN) ** rnd();
    let n = max(1, (s / (2.0 * d) + 0.5).to_int());
    record(#{ shake_s: s, shake_on: d, shake_pulses: n });
    state.shaking = true;
    state.pulses = n;
    state.on_s = d;
    hw.stir.level = level(1.0);
    on(after(d), "handle_pulse", false);
}

fn handle_pulse(info, up) {
    if !state.shaking { return; }
    if up {
        hw.stir.level = level(1.0);
        on(after(state.on_s), "handle_pulse", false);
        return;
    }
    hw.stir.level = 0.0;
    state.pulses -= 1;
    if state.pulses > 0 { on(after(state.on_s), "handle_pulse", true); return; }
    state.shaking = false;
    hw.stir.level = level(chemostat.stir_level);
    steady_later();
}

// A pseudo-random number in [0, 1) (an LCG).
fn rnd() {
    state.seed = (state.seed * 1103515245 + 12345) % 2147483648;
    state.seed.to_float() / 2147483648.0
}

// Test: with `fake_stuck` the stirrer stays off.
fn level(x) { if chemostat.fake_stuck { 0.0 } else { x } }
