// Tries to free a stuck stir bar (docs/measurements/stuck-stirrer/), all at the
// normal PWM frequency, levels in [0, 1]. Version 2: steady drives never freed
// M4 (restart at 0.9: 0 of 4; 4 s spin-ups: 0 of 4), every pulse train tried
// first did (3 of 3). So it now looks for the shortest train that works:
//   1. short trains (SHORT_S) of pulses at 1.0, 2 s, 0.5 s, 0.1 s, 0.05 s on and
//      off, and irregular (on and off 0.05 to 1 s, pseudo-random), in a random
//      order (which frees the bar when it is tried first);
//   2. if none did, the same as long trains (TRAIN_S), again in a random order.
// After each attempt it checks whether the bar turns: stirring at `check_level`
// for CHECK_S, 4 OD readings; the bar turns if their mean dropped by more than
// `drop` against the baseline taken with the stirrer off at the start, or their
// spread rose above `spread_factor` times the baseline's. It stops at the first
// success (stirrer off) or after the last attempt, and records every step.

describe(#{ title: "Unstick (test)", description: "Tries to free a stuck stir bar." });
own(["stir"]);
declare_variable("check_level", #{ direction: "input", defaultvalue: 0.9, min: 0.1, max: 1.0, label: "Level of the check", group: "Unstick" });
declare_variable("drop", #{ direction: "input", defaultvalue: 0.2, min: 0.01, max: 1.0, label: "Least relative drop of the OD reading", group: "Unstick" });
declare_variable("spread_factor", #{ direction: "input", defaultvalue: 5.0, min: 1.0, max: 100.0, label: "Least spread factor", group: "Unstick" });
declare_variable("attempt", #{ defaultvalue: "", persist: false, label: "Attempt", group: "Unstick" });
declare_variable("freed", #{ defaultvalue: false, label: "Freed", group: "Unstick" });

const SETTLE_S = 5.0;
const CHECK_S = 8.0;                     // spin-up (3 s) and some steady stirring
const TRAIN_S = 20.0;                    // length of a long pulse train
const SHORT_S = 4.0;                     // length of a short pulse train

state.base = #{};                        // mean and sd with the stirrer off
state.attempts = [];                     // what is left to try
state.segs = [];                         // [level, seconds] of the attempt in progress
state.name = "";
state.seed = 12345;

on(after(0.0), "handle_start");

fn handle_start(info) {
    hw.stir.level = 0.0;
    unstick.freed = false;
    state.seed = (now() * 1000.0).to_int() % 2147483648;
    state.attempts = shuffle(plan(SHORT_S, "short")) + shuffle(plan(TRAIN_S, "long"));
    let order = [];
    for a in state.attempts { order.push(a.name); }
    record(#{ step: "order", after: order.reduce(|acc, n| if acc == "" { n } else { acc + ", " + n }, "") });
    unstick.attempt = "baseline";
    on(after(SETTLE_S), "handle_baseline_measure");
}

fn handle_baseline_measure(info) { measure(#{ od: 4 }, "handle_baseline"); }

fn handle_baseline(info, result) {
    if result.od == () { log_error(`baseline: ${info.error}`); deactivate(); return; }
    state.base = #{ mean: mean(result.od), sd: sd(result.od) };
    record(#{ step: "baseline", mean: state.base.mean, sd: state.base.sd });
    check("none");                       // maybe it turns already
}

// The check: stir at check_level, measure, judge.
fn check(name) {
    state.name = name;
    unstick.attempt = `check after ${name}`;
    hw.stir.level = unstick.check_level;
    on(after(CHECK_S), "handle_check_measure");
}

fn handle_check_measure(info) { measure(#{ od: 4 }, "handle_check"); }

fn handle_check(info, result) {
    if result.od == () { log_error(`check: ${info.error}`); hw.stir.level = 0.0; deactivate(); return; }
    let m = mean(result.od);
    let s = sd(result.od);
    let turns = m < (1.0 - unstick.drop) * state.base.mean || s > unstick.spread_factor * max(state.base.sd, 20.0);
    record(#{ step: "check", after: state.name, mean: m, sd: s, turns: turns });
    if turns {
        log_warn(`stir bar turns after: ${state.name}`);
        unstick.freed = true;
        unstick.attempt = `freed by ${state.name}`;
        hw.stir.level = 0.0;
        deactivate();
        return;
    }
    hw.stir.level = 0.0;
    on(after(SETTLE_S), "handle_next");
}

fn handle_next(info) {
    if state.attempts.len() == 0 {
        log_warn("stir bar still stuck after every attempt");
        unstick.attempt = "all failed";
        deactivate();
        return;
    }
    let a = state.attempts.remove(0);
    state.name = a.name;
    state.segs = segments(a);
    unstick.attempt = a.name;
    record(#{ step: "attempt", after: a.name });
    run_segment();
}

fn handle_segment(info) { run_segment(); }

fn run_segment() {
    if state.segs.len() == 0 { hw.stir.level = 0.0; on(after(1.0), "handle_attempt_done"); return; }
    let s = state.segs.remove(0);
    hw.stir.level = s[0];
    on(after(s[1]), "handle_segment");
}

fn handle_attempt_done(info) { check(state.name); }

// The attempts: trains `len` seconds long.
fn plan(len, label) {
    let p = [];
    for t in [2.0, 0.5, 0.1, 0.05] { p.push(#{ name: `${label} pulses ${t} s`, kind: "train", t: t, len: len }); }
    p.push(#{ name: `${label} irregular`, kind: "random", len: len });
    p
}

// `xs` in a random order (Fisher-Yates).
fn shuffle(xs) {
    let a = xs;
    let i = a.len() - 1;
    while i > 0 {
        let j = (rnd() * (i + 1)).to_int();
        if j > i { j = i; }
        let t = a[i]; a[i] = a[j]; a[j] = t;
        i -= 1;
    }
    a
}

// The segments [level, seconds] of attempt `a`.
fn segments(a) {
    let segs = [];
    if a.kind == "spinup" {
        segs.push([1.0, 4.0]);           // the HAL spins up from 0 (1.0, 0.5, 0.7, then 1.0)
        segs.push([0.0, 3.0]);
    } else if a.kind == "train" {
        let n = max(1, (a.len / (2.0 * a.t)).to_int());
        for k in 0..n { segs.push([1.0, a.t]); segs.push([0.0, a.t]); }
    } else {
        let total = 0.0;
        while total < a.len {
            let on_s = 0.05 + 0.95 * rnd();
            let off_s = 0.05 + 0.95 * rnd();
            segs.push([1.0, on_s]);
            segs.push([0.0, off_s]);
            total += on_s + off_s;
        }
    }
    segs
}

// A pseudo-random number in [0, 1) (an LCG; reproducible).
fn rnd() {
    state.seed = (state.seed * 1103515245 + 12345) % 2147483648;
    state.seed.to_float() / 2147483648.0
}

fn mean(xs) { let s = 0.0; for x in xs { s += x; } s / xs.len() }

fn sd(xs) {
    let m = mean(xs);
    let ss = 0.0;
    for x in xs { ss += (x - m) * (x - m); }
    (ss / (xs.len() - 1)).sqrt()
}
