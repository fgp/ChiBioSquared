// Sweeps pulse trains over a stuck stir bar (docs/measurements/stuck-stirrer/):
// `n` half-periods (on = off), log-uniform from `from_s` to `to_s`, each train
// `each_s` long, at level 1.0, normal PWM frequency. Every `check_every`
// trains (and after the last one) it checks whether the bar turns: stirring
// at `check_level` for CHECK_S, 4 OD readings; the bar turns if their mean
// dropped by more than `drop` against the baseline taken at the start with the
// stirrer off. Stops at the first success (stirrer off). Records every train
// and check.

describe(#{ title: "Pulse sweep (test)", description: "Sweeps pulse-train frequencies over a stuck stir bar." });
own(["stir"]);
declare_variable("from_s", #{ direction: "input", defaultvalue: 0.02, min: 0.01, max: 1.0, label: "Shortest half-period", unit: "s", group: "Sweep" });
declare_variable("to_s", #{ direction: "input", defaultvalue: 1.0, min: 0.01, max: 2.0, label: "Longest half-period", unit: "s", group: "Sweep" });
declare_variable("n", #{ direction: "input", defaultvalue: 1000, min: 2, max: 10000, label: "Number of frequencies", group: "Sweep" });
declare_variable("each_s", #{ direction: "input", defaultvalue: 2.0, min: 0.5, max: 20.0, label: "Length of each train", unit: "s", group: "Sweep" });
declare_variable("check_every", #{ direction: "input", defaultvalue: 25, min: 1, max: 1000, label: "Trains between checks", group: "Sweep" });
declare_variable("check_level", #{ direction: "input", defaultvalue: 0.9, min: 0.1, max: 1.0, label: "Level of the check", group: "Sweep" });
declare_variable("drop", #{ direction: "input", defaultvalue: 0.2, min: 0.01, max: 1.0, label: "Least relative drop of the OD reading", group: "Sweep" });
declare_variable("index", #{ defaultvalue: 0, persist: false, label: "Train", group: "Sweep" });
declare_variable("half_s", #{ defaultvalue: 0.0, persist: false, label: "Half-period", unit: "s", group: "Sweep" });
declare_variable("freed", #{ defaultvalue: false, label: "Freed", group: "Sweep" });

const SETTLE_S = 5.0;
const CHECK_S = 6.0;                     // spin-up (3 s) and some steady stirring

state.base = 0.0;
state.i = 0;
state.on = false;
state.t_end = 0.0;
state.h = 0.0;
state.since = 0;                          // trains since the last check

on(after(0.0), "handle_start");

fn handle_start(info) {
    hw.stir.level = 0.0;
    sweep.freed = false;
    on(after(SETTLE_S), "handle_baseline_measure");
}

fn handle_baseline_measure(info) { measure(#{ od: 4 }, "handle_baseline"); }

fn handle_baseline(info, result) {
    if result.od == () { log_error(`baseline: ${info.error}`); deactivate(); return; }
    state.base = mean(result.od);
    record(#{ step: "baseline", mean: state.base, sd: sd(result.od) });
    check();                              // maybe it turns already
}

fn half_period(i) {
    let n = sweep.n;
    sweep.from_s * (sweep.to_s / sweep.from_s) ** (i.to_float() / (n - 1).to_float())
}

fn train() {
    state.h = half_period(state.i);
    sweep.index = state.i;
    sweep.half_s = state.h;
    record(#{ step: "train", i: state.i, h: state.h });
    state.t_end = now() + sweep.each_s;
    state.on = true;
    hw.stir.level = 1.0;
    on(after(state.h), "handle_toggle");
}

fn handle_toggle(info) {
    if now() >= state.t_end - 0.001 {
        hw.stir.level = 0.0;
        state.i += 1;
        state.since += 1;
        if state.i >= sweep.n || state.since >= sweep.check_every { check(); } else { train(); }
        return;
    }
    state.on = !state.on;
    hw.stir.level = if state.on { 1.0 } else { 0.0 };
    on(after(min(state.h, state.t_end - now())), "handle_toggle");
}

fn check() {
    state.since = 0;
    hw.stir.level = sweep.check_level;
    on(after(CHECK_S), "handle_check_measure");
}

fn handle_check_measure(info) { measure(#{ od: 4 }, "handle_check"); }

fn handle_check(info, result) {
    hw.stir.level = 0.0;
    if result.od == () { log_error(`check: ${info.error}`); deactivate(); return; }
    let m = mean(result.od);
    let turns = m < (1.0 - sweep.drop) * state.base;
    record(#{ step: "check", i: state.i, mean: m, sd: sd(result.od), turns: turns });
    if turns {
        log_warn(`stir bar turns after train ${state.i} (half-period ${state.h} s)`);
        sweep.freed = true;
        deactivate();
        return;
    }
    if state.i >= sweep.n {
        log_warn("stir bar still stuck after the whole sweep");
        deactivate();
        return;
    }
    on(after(1.0), "handle_next");
}

fn handle_next(info) { train(); }

fn mean(xs) { let s = 0.0; for x in xs { s += x; } s / xs.len().to_float() }
fn sd(xs) {
    let m = mean(xs);
    let s = 0.0;
    for x in xs { s += (x - m) * (x - m); }
    if xs.len() > 1 { (s / (xs.len() - 1).to_float()).sqrt() } else { 0.0 }
}
