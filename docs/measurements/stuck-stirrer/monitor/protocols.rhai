// Freeing protocols from the fan's circuit (docs/measurements/stuck-stirrer/README.md,
// "Fan and driver"): the stirrer is a 2-wire fan with its own commutation IC and
// lock protection, chopped by the PWM. Tries, in order, with a check after each
// (6 s at 0.9 after the legacy spin-up, 4 OD readings; the bar turns if their mean
// drops below (1 - drop) × the reading with the stirrer off):
//   inch 0.05 / 0.03 / 0.08: single pulses at 1.0 of that length, 0.7 s off, for
//     INCH_S (the rotor turns a little and stops: a slow, stepwise field the bar
//     can follow);
//   soft (only with `only` = "soft"): proposed as 1.0 for 0.15 s, then `d_min`;
//     the HAL's spin-up makes it 1.5 s at 1.0 first (a level written during the
//     spin-up only replaces its target), so it is not the slow restart proposed;
//   lock: off 15 s, then 10 × (1.0 for 0.4 s, off 5 s) (full starts that stay
//     below the fan IC's lock detection and let it reset).
// Stops at the first success (stirrer off); records every step.

describe(#{ title: "Freeing protocols (test)", description: "Tries freeing protocols on a stuck stir bar." });
own(["stir"]);
declare_variable("d_min", #{ direction: "input", defaultvalue: 0.3, min: 0.05, max: 1.0, label: "Lowest level that keeps the fan turning", group: "Protocols" });
declare_variable("drop", #{ direction: "input", defaultvalue: 0.2, min: 0.01, max: 1.0, label: "Least relative drop of the OD reading", group: "Protocols" });
declare_variable("only", #{ direction: "input", defaultvalue: "", label: "Run only this protocol (empty: all)", group: "Protocols" });
declare_variable("step", #{ defaultvalue: "", persist: false, label: "Step", group: "Protocols" });
declare_variable("freed", #{ defaultvalue: false, label: "Freed", group: "Protocols" });

const SETTLE_S = 5.0;
const CHECK_S = 6.0;
const INCH_S = 30.0;

state.base = 0.0;
state.todo = [];
state.name = "";
state.segs = [];                          // [level, seconds] still to run

on(after(0.0), "handle_start");

fn handle_start(info) {
    hw.stir.level = 0.0;
    protocols.freed = false;
    let all = ["inch 0.05", "inch 0.03", "inch 0.08", "lock"];
    state.todo = if protocols.only == "" { all } else { [protocols.only] };
    on(after(SETTLE_S), "handle_baseline_measure");
}

fn handle_baseline_measure(info) { measure(#{ od: 4 }, "handle_baseline"); }

fn handle_baseline(info, result) {
    if result.od == () { log_error(`baseline: ${info.error}`); deactivate(); return; }
    state.base = mean(result.od);
    record(#{ step: "baseline", mean: state.base, sd: sd(result.od) });
    check("nothing");
}

fn segments(name) {
    let s = [];
    if name.starts_with("inch") {
        let on_s = parse_float(name.sub_string(5));
        let n = (INCH_S / (on_s + 0.7)).to_int();
        for i in 0..n { s.push([1.0, on_s]); s.push([0.0, 0.7]); }
    } else if name == "soft" {
        s.push([1.0, 0.15]);
        s.push([protocols.d_min, 10.0]);
        let l = protocols.d_min;
        while l < 0.9 { l = min(0.9, l + 0.02); s.push([l, 0.5]); }
        s.push([0.0, 0.0]);
    } else if name == "lock" {
        s.push([0.0, 15.0]);
        for i in 0..10 { s.push([1.0, 0.4]); s.push([0.0, 5.0]); }
    }
    s
}

fn handle_next(info) {
    if state.todo.len() == 0 {
        log_warn("stir bar still stuck after every protocol");
        protocols.step = "all failed";
        deactivate();
        return;
    }
    state.name = state.todo.remove(0);
    protocols.step = state.name;
    record(#{ step: "protocol", after: state.name });
    state.segs = segments(state.name);
    run_seg();
}

fn run_seg() {
    if state.segs.len() == 0 { hw.stir.level = 0.0; on(after(2.0), "handle_check_start"); return; }
    let s = state.segs.remove(0);
    hw.stir.level = s[0];
    on(after(s[1]), "handle_seg");
}

fn handle_seg(info) { run_seg(); }

fn handle_check_start(info) { check(state.name); }

fn check(name) {
    state.name = name;
    protocols.step = `check after ${name}`;
    hw.stir.level = 0.9;                  // from 0: the HAL's legacy spin-up
    on(after(CHECK_S), "handle_check_measure");
}

fn handle_check_measure(info) { measure(#{ od: 4 }, "handle_check"); }

fn handle_check(info, result) {
    hw.stir.level = 0.0;
    if result.od == () { log_error(`check: ${info.error}`); deactivate(); return; }
    let m = mean(result.od);
    let turns = m < (1.0 - protocols.drop) * state.base;
    record(#{ step: "check", after: state.name, mean: m, sd: sd(result.od), turns: turns });
    if turns {
        log_warn(`stir bar turns after: ${state.name}`);
        protocols.freed = true;
        protocols.step = `freed by ${state.name}`;
        deactivate();
        return;
    }
    on(after(SETTLE_S), "handle_next");
}

fn mean(xs) { let s = 0.0; for x in xs { s += x; } s / xs.len().to_float() }
fn sd(xs) {
    let m = mean(xs);
    let s = 0.0;
    for x in xs { s += (x - m) * (x - m); }
    if xs.len() > 1 { (s / (xs.len() - 1).to_float()).sqrt() } else { 0.0 }
}
