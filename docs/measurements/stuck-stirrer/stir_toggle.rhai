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
//
// With `spectra` on, each measurement also reads all 11 spectrometer bands
// (2 shots of 255 steps, ~1.9 s) in the dark, under each LED of board v1
// (A–G, at 0.1) and under the laser (at 0.5), one after the other as legacy's
// biofilm and CharacteriseDevice2 code does (app.py; LED gain index 10, i.e.
// legacy "x10", laser gain 1). That adds about 17 s to each measurement.

describe(#{ title: "Stir toggle (experiment)",
            description: "Stirrer on and off in turn; the OD while stirring and once settled." });
own(["stir"]);
declare_variable("level",    #{ direction: "input", defaultvalue: 0.5, min: 0.0, max: 1.0, label: "Stirring level" });
declare_variable("sweep",    #{ direction: "input", defaultvalue: false, label: "Sweep the levels" });
declare_variable("readings", #{ direction: "input", defaultvalue: 4, min: 1, max: 16, label: "OD readings per measurement" });
declare_variable("spectra",  #{ direction: "input", defaultvalue: false, label: "Full spectra under each light" });
declare_variable("led_gain", #{ direction: "input", defaultvalue: 10, min: 0, max: 10, label: "Spectrometer gain index under the LEDs and dark" });
declare_variable("cycles",   #{ direction: "input", defaultvalue: 15, min: 1, max: 1000, label: "Cycles, then stop" });
declare_variable("cycle",    #{ defaultvalue: 0, persist: false, label: "Cycle" });
declare_variable("phase",    #{ defaultvalue: "", persist: false, label: "Phase" });
declare_variable("raw_on",   #{ defaultvalue: 0.0, persist: false, label: "Raw OD, stirring", plot: "Raw", precision: 0 });
declare_variable("raw_off",  #{ defaultvalue: 0.0, persist: false, label: "Raw OD, settled", plot: "Raw", precision: 0 });

const STIR_S = 10.0;
const SETTLE_S = 5.0;                    // as in legacy
const STALL_S = 60.0;                    // a cycle without progress for this long starts afresh
const LIGHTS = ["LEDA", "LEDB", "LEDC", "LEDD", "LEDE", "LEDF", "LEDG"];
const BANDS = ["nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "CLEAR", "NIR", "DARK"];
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
    measure(request(), "handle_od");
}

fn handle_settled(info, cycle) {
    if cycle != state.cycle || state.phase != "settle" { return; }
    state.progress = now();
    state.phase = "off";
    state.started = now();
    stir_toggle.phase = "measuring, settled";
    measure(request(), "handle_od");
}

fn request() {
    let req = #{ od: stir_toggle.readings };
    if stir_toggle.spectra {
        let sp = #{ dark: #{ bands: BANDS, gain: stir_toggle.led_gain, steps: 255 } };
        for led in LIGHTS {
            let light = #{};
            light[led] = 0.1;                   // legacy default level of the LEDs
            sp[led.to_lower()] = #{ bands: BANDS, gain: stir_toggle.led_gain, steps: 255, light: light };
        }
        sp.laser = #{ bands: BANDS, gain: 1, steps: 255, light: #{ LASER650: 0.5 } };
        req.spectra = sp;
    }
    req
}

fn handle_od(info, result) {
    let phase = state.phase;
    if phase != "on" && phase != "off" { return; }
    state.progress = now();
    if info.error != () { log_error(`measurement: ${info.error}`); }
    if result.od != () {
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
        if stir_toggle.spectra && result.spectra != () {
            let sp = #{ cycle: state.cycle, on: phase == "on", level: state.level };
            for name in result.spectra.keys() {
                let counts = result.spectra[name];
                if counts == () { continue; }
                for b in BANDS { sp[`${name}_${b.to_lower()}`] = counts[b]; }
            }
            record(sp);
        }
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
