// stir_toggle.rhai: an experiment, not a standard script. Compares the OD of
// stirred and of settled liquid (stuck-stirrer detection, docs/measurements/
// stuck-stirrer/README.md).
//
// One cycle, each step started only when the previous one is done:
//   1. stirrer on (from standstill the HAL runs the legacy spin-up: 1.0 for
//      1.5 s, then 0.5 and 0.7 for 0.75 s each depending on the level);
//   2. after STIR_S, measure the OD while it stirs;
//   3. when that measurement is done, stirrer off;
//   4. after SETTLE_S (legacy's 5 s), measure the OD of the settled liquid;
//   5. when that is done, the next cycle.
// So the stirrer never changes during a measurement. One OD reading takes about
// 1.13 s on the device, 4 readings about 4.5 s: a cycle takes about 24 s.
//
// With `sweep` on, cycle k stirs at LEVELS[(k - 1) % LEVELS.len()] instead of
// `level`: the levels are interleaved, so a slow drift hits them all alike.
// All within legacy's range (0 to 1.0, after its spin-up). After `cycles`
// cycles the stirrer stays off and the script switches itself off.

describe(#{ title: "Stir toggle (experiment)",
            description: "Stirrer on and off in turn; the OD while stirring and once settled." });
own(["stir"]);
export("level",    #{ direction: "input", default: 0.5, min: 0.0, max: 1.0, label: "Stirring level" });
export("sweep",    #{ direction: "input", default: false, label: "Sweep the levels" });
export("readings", #{ direction: "input", default: 4, min: 1, max: 16, label: "OD readings per measurement" });
export("cycles",   #{ direction: "input", default: 15, min: 1, max: 1000, label: "Cycles, then stop" });
export("cycle",    #{ default: 0, persist: false, label: "Cycle" });
export("phase",    #{ default: "", persist: false, label: "Phase" });
export("raw_on",   #{ default: 0.0, persist: false, label: "Raw OD, stirring", plot: "Raw", precision: 0 });
export("raw_off",  #{ default: 0.0, persist: false, label: "Raw OD, settled", plot: "Raw", precision: 0 });

const STIR_S = 10.0;
const SETTLE_S = 5.0;                    // as in legacy
const STALL_S = 60.0;                    // a cycle without progress for this long starts afresh
const LEVELS = [0.05, 0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8, 0.9, 1.0];

state.cycle = 0;
state.phase = "";
state.level = 0.0;
state.started = 0.0;                     // when the current measurement started
state.progress = -1000.0;                // when the sequence last moved on

// The sequence runs from step to step; this timer only starts it, and restarts
// it if a step was lost (section 3.5 of controlscripts.md).
on(every(10.0), "handle_watch");

fn handle_watch(info) {
    if now() - state.progress > STALL_S { start_cycle(); }
}

fn start_cycle() {
    state.progress = now();
    if state.cycle >= stir_toggle.cycles {
        hw.stir.level = 0.0;
        stir_toggle.phase = "done";
        deactivate();
        return;
    }
    state.cycle += 1;
    let level = if stir_toggle.sweep { LEVELS[(state.cycle - 1) % LEVELS.len()] } else { stir_toggle.level };
    state.level = level;
    state.phase = "spin";
    stir_toggle.cycle = state.cycle;
    stir_toggle.phase = "stirring";
    hw.stir.level = level;               // from standstill: the legacy spin-up
    on(after(STIR_S), "handle_stirred", state.cycle);
}

fn handle_stirred(info, cycle) {
    if cycle != state.cycle || state.phase != "spin" { return; }
    state.progress = now();
    state.phase = "on";
    state.started = now();
    stir_toggle.phase = "measuring, stirring";
    measure(#{ od: stir_toggle.readings }, "handle_od");
}

fn handle_settled(info, cycle) {
    if cycle != state.cycle || state.phase != "settle" { return; }
    state.progress = now();
    state.phase = "off";
    state.started = now();
    stir_toggle.phase = "measuring, settled";
    measure(#{ od: stir_toggle.readings }, "handle_od");
}

fn handle_od(info, result) {
    let phase = state.phase;
    if phase != "on" && phase != "off" { return; }
    state.progress = now();
    if result.od == () {
        log_error(`OD failed: ${info.error}`);
    } else {
        let xs = result.od;
        let n = xs.len();
        let sum = 0.0;
        for x in xs { sum += x; }
        let m = sum / n;
        let ss = 0.0;
        for x in xs { ss += (x - m) * (x - m); }
        let sd = if n > 1 { (ss / (n - 1)).sqrt() } else { 0.0 };
        let row = #{ cycle: state.cycle, on: phase == "on", level: state.level, mean: m, sd: sd,
                     started: state.started, took: now() - state.started, stir: hw.stir.level };
        for k in 0..n { row[`r${k}`] = xs[k]; }
        record(row);
        if phase == "on" { stir_toggle.raw_on = m; } else { stir_toggle.raw_off = m; }
    }
    if phase == "on" {
        state.phase = "settle";
        stir_toggle.phase = "settling";
        hw.stir.level = 0.0;
        on(after(SETTLE_S), "handle_settled", state.cycle);
    } else {
        state.phase = "";
        start_cycle();
    }
}
