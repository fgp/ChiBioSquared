// stir_toggle.rhai: an experiment, not a standard script. Toggles the stirrer
// (ON_S on, OFF_S off) and measures the OD in the middle of each phase, so that
// the raw readings with the stirrer on and off can be compared (stuck-stirrer
// detection, docs/todos.md).
//
// Every start from standstill goes through the HAL's legacy spin-up (1.0 for
// 1.5 s, 0.5 for 0.75 s, then `level`). One OD reading takes about 1.2 s (the
// legacy integration wait of 0.92 s plus 0.25 s), so the default 4 readings
// started DELAY_S into a 10 s phase end at about 8 s. After `cycles` cycles the
// stirrer stays off and the script switches itself off.

describe(#{ title: "Stir toggle (experiment)",
            description: "Stirrer on and off in turn; the OD in the middle of each phase." });
own(["stir"]);
export("level",    #{ direction: "input", default: 0.5, min: 0.0, max: 0.5, label: "Stirring level" });
export("readings", #{ direction: "input", default: 4, min: 1, max: 16, label: "OD readings per phase" });
export("cycles",   #{ direction: "input", default: 15, min: 1, max: 360, label: "Cycles, then stop" });
export("cycle",    #{ default: 0, persist: false, label: "Cycle" });
export("phase",    #{ default: "", persist: false, label: "Phase" });
export("raw_on",   #{ default: 0.0, persist: false, label: "Raw OD, stirring", plot: "Raw", precision: 0 });
export("raw_off",  #{ default: 0.0, persist: false, label: "Raw OD, still", plot: "Raw", precision: 0 });

const ON_S = 10.0;
const OFF_S = 10.0;
const DELAY_S = 3.0;                     // into each phase: after the spin-up (2.25 s)

state.cycle = 0;
state.started = 0.0;
state.phase = "";

on(every(20.0), "handle_tick", #{ clear_events: true });   // ON_S + OFF_S

fn handle_tick(info) {
    if state.cycle >= stir_toggle.cycles {
        hw.stir.level = 0.0;
        stir_toggle.phase = "done";
        deactivate();
        return;
    }
    state.cycle += 1;
    stir_toggle.cycle = state.cycle;
    stir_toggle.phase = "on";
    hw.stir.level = stir_toggle.level;   // from standstill: the legacy spin-up
    on(after(DELAY_S), "handle_measure", state.cycle, "on");
    on(after(ON_S), "handle_stop", state.cycle);
}

fn handle_stop(info, cycle) {
    if cycle != state.cycle { return; }
    hw.stir.level = 0.0;
    stir_toggle.phase = "off";
    on(after(DELAY_S), "handle_measure", cycle, "off");
}

fn handle_measure(info, cycle, phase) {
    if cycle != state.cycle { return; }
    state.started = now();
    state.phase = phase;
    measure(#{ od: stir_toggle.readings }, "handle_od");
}

fn handle_od(info, result) {
    if result.od == () { log_error(`OD failed: ${info.error}`); return; }
    let xs = result.od;
    let n = xs.len();
    let sum = 0.0;
    for x in xs { sum += x; }
    let m = sum / n;
    let ss = 0.0;
    for x in xs { ss += (x - m) * (x - m); }
    let sd = if n > 1 { (ss / (n - 1)).sqrt() } else { 0.0 };
    let row = #{ cycle: state.cycle, on: state.phase == "on", mean: m, sd: sd,
                 started: state.started, took: now() - state.started,
                 stir: hw.stir.level };
    for k in 0..n { row[`r${k}`] = xs[k]; }
    record(row);
    if state.phase == "on" { stir_toggle.raw_on = m; } else { stir_toggle.raw_off = m; }
}
