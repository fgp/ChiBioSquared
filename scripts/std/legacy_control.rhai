// std/legacy_control.rhai -- the legacy control software in one script: thermostat,
// experiment cycle, turbidostat, chemostat, zigzag and light, replicating `app.py`
// (branch `legacy`; cited as "app.py:NNN") as exactly as scripts allow.
//
// Activating the script is the legacy "Experiment start"; deactivating it is
// "Experiment stop". It is an ALTERNATIVE to `thermostat`, `chemostat`, `od` and
// `turbidostat` (same resources: they cannot be active together) and needs no other script. The legacy
// switches are inputs: thermostat_on, od_on, chemostat_on (works only with od_on, as in
// legacy), zigzag_on, light_on.
//
// What triggers what, as in legacy. Legacy runs threads that sleep and then start
// themselves again. A handler cannot sleep, and its writes take effect only when it
// returns, so every `time.sleep` ends a handler, which names its successor with
// `on(after(..), "handle_..")` (`go_on`).
//
//   started -> handle_start               (ExperimentStartStop, app.py:2107): at the
//                                         switch-on, and at once when the reactor
//                                         process starts again after a restart
//     -> handle_thermostat  (at once)     Thermostat, app.py:839: reads the temperature
//          -> handle_temperatures         when it has been read: control step
//          -> handle_thermostat           30 s later
//     -> start_cycle        (at once)     runExperiment, app.py:2152: stirrer off
//          -> handle_settled              after 5 s: measures
//          -> handle_measured             when measured: RegulateOD, which
//                                         restarts both pumps; light on; emits `measured`
//                                         (legacy starts the custom program here)
//          -> handle_pumped_out           after pump 2's on-time + 0.5 s: stirrer on
//          -> handle_cycle_due            60 s after the cycle's start, or when the
//                                         stirrer has spun up if that is later:
//                                         light off, start_cycle
//   a control of the UI is operated -> handle_switch, handle_stir_level, handle_light_level:
//                                         act at once (SetOutput, SetLightActuation, ..)
//   every 30 s -> handle_tick             not legacy: restarts a chain that lost a link (a
//                                         failed run)
//
// Legacy's `threadCount`: each one-shot carries the number of its chain as an argument, so
// that a superseded one is recognised.
//
// Pumps (`PumpModulation`, app.py:766): |target| x 63 s on, repeated every 63 s, and
// RESTARTED by every regulation step (app.py:2051-2052), so normally one run per 60 s
// cycle, right after the regulation step (`set_pumps`, `start_pump`).
//
// Comments in the code:
//   // legacy: "..."    a comment of app.py, copied (spelling included)
//   // QUIRK: ...       odd, but as in legacy
//   // DEVIATION: ...   not as in legacy, and why
//
// Legacy quirks kept (beyond the control laws):
//   * The growth term uses the time between the PREVIOUS two cycle starts: the current
//     cycle is appended to `time.record` only after the regulation (app.py:1986, 2234).
//   * Pump 2's target is not clamped (4 x p1 + 0.07 can exceed 1): the pump then runs
//     continuously, and the cycle waits target x 63 s, without stirring (app.py:2225).
//   * A late cycle starts the next one right after the stirrer's spin-up.
//   * The thermostat's feed-forward uses the external temperature of the last cycle, and
//     is 0 before the first (app.py:859).
//   * Thermostat switched off and on again within 30 s: the old chain's last step switches
//     the heater off until the new chain's next step (app.py:912-915).
//   * The records of a cycle (for the growth term and `pastpumping`) are made after the
//     pump-out: pumps switched off by then count as no pumping (app.py:2234-2246).
//   * A failed OD measurement counts as a raw reading of 1 (OD about 14), a failed FP
//     measurement as base 1 and emission 0 (app.py:1090-1095).
//   * The zigzag growth rate assumes 60 cycles per hour (app.py:2093).
//   * Experiment counters and integrals survive switching off and on.
//   * OD zero 65000 until calibrated. Calibrate: with the medium of known OD in the vial,
//     wait for a cycle, then write that OD to `calibrate_od` (CalibrateOD, app.py:1543).
//
// Deviations that remain, and why:
//   * Changing the stirring level while stirring does not stop and spin up the stirrer: in
//     legacy a side effect of restarting any output (SetOutputTarget, app.py:623-625).
//   * Thermostat switched off during its temperature reading: the heater stays off (legacy:
//     on until the next step, by a race).
//   * "Experiment stop" does not switch OD regulation off, and the pump directions are kept:
//     a script cannot write its inputs.
//   * No usable IR reading: heater off (legacy: 10 retries, then it ended the program, which
//     powers every reactor off).
//   * Legacy crashes do not: volume >= 1, od_target >= 0, `od_zero` = 0 reads as OD 0,
//     fewer than 10 `pastpumping` records sum what exists.
//   * Pumps 1 and 2, the LEDs and the laser are owned: no manual use while active.
//     Manual control of pumps 3 and 4 and the UV works.
//   * Custom programs are not included (no script has them).

describe(#{ title: "Legacy control",
            description: "The legacy Chi.Bio software: thermostat, measurement cycle, turbidostat / chemostat, zigzag, light. Use instead of the other scripts." });
own(["heater", "stir", "pump1", "pump2", "laser",
     "led_a", "led_b", "led_c", "led_d", "led_e", "led_f", "led_g", "led_h", "led_i", "led_v"]);

const OD_CAL_A = 0.226;       // OD0.LASERa
const OD_CAL_B = 1.833;       // OD0.LASERb
const CYCLE_S = 60.0;         // Experiment.cycleTime
// legacy: "We make this marginally longer than the experiment cycle time to avoid too much
// chaos when you come back around to pumping again."
const PUMP_PERIOD_S = 63.0;   // cycleTime * 1.05 (app.py:789)
const MAX_PUMP_RUN_S = 300.0; // the HAL's limit for one run (then the next one starts)
const SETTLE_S = 5.0;         // app.py:2172
const THERMOSTAT_S = 30.0;    // Thermostat.cycleTime
// DEVIATION: legacy has nothing like it; its threads lose no steps.
const LOST_S = 120.0;         // a step this late is lost: the tick restarts the chain

on(lifecycle("started"), "handle_start");
// DEVIATION: not in legacy, see `handle_tick`.
on(every(30.0), "handle_tick");
for name in ["thermostat_on", "od_on", "zigzag_on", "light_on", "calibrate_od"] {
    on(updated("legacy_control." + name), "handle_switch");
}
on(updated("legacy_control.stir_level"), "handle_stir_level");
on(updated("legacy_control.light_level"), "handle_light_level");
declare_event("started");                // the cycle has started
declare_event("measured");               // the OD (and fluorescence) of this cycle is measured
declare_event("pumped_out");             // the waste pump is done

// ---- settings and set-points (the controls of the legacy UI) ----

// DEVIATION: legacy's "Experiment start" switches the thermostat on; here this input decides.
declare_variable("thermostat_on", #{ direction: "input", defaultvalue: true, label: "Thermostat", group: "Temperature" });
// DEVIATION: up to 65 deg C; legacy 50.
declare_variable("thermostat_target", #{ unit: "°C", min: 0.0, max: 65.0, defaultvalue: 37.0, direction: "bidirectional", record: true,
                               role: "temperature_setpoint", label: "Target temperature", group: "Temperature", plot: "Temperature", overview: true,
                               step: 0.5, precision: 1 });

// DEVIATION: legacy's "Experiment stop" also switches this off; a script cannot write its inputs.
declare_variable("od_on", #{ direction: "input", defaultvalue: false, label: "OD regulation", group: "Regulation",
                   description: "turbidostat, or chemostat if that is on too; off: pumps off" });
declare_variable("od_target", #{ record: true, unit: "OD", min: 0.0, max: 10.0, defaultvalue: 0.5, direction: "bidirectional", label: "OD target", plot: "OD", overview: true,
                       group: "Regulation", step: 0.05, precision: 3 });
// DEVIATION: at least 1 ml; legacy accepted 0 and crashed (division by zero).
declare_variable("volume", #{ direction: "input", unit: "ml", min: 1.0, max: 50.0, defaultvalue: 20.0, label: "Culture volume", group: "Regulation", step: 1.0 });
declare_variable("chemostat_on", #{ direction: "input", defaultvalue: false, label: "Chemostat", group: "Regulation",
                          description: "pump 1 at a fixed rate; needs OD regulation on" });
declare_variable("chemostat_p1", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.0, label: "Chemostat pump 1 rate", group: "Regulation",
                          step: 0.01, precision: 3 });
// DEVIATION: legacy's "Experiment start" resets both to 1; a script cannot write its inputs.
declare_variable("pump1_direction", #{ direction: "input", defaultvalue: 1, choices: [1, -1], label: "Pump 1 direction", group: "Regulation", advanced: true });
declare_variable("pump2_direction", #{ direction: "input", defaultvalue: 1, choices: [1, -1], label: "Pump 2 direction", group: "Regulation", advanced: true });

declare_variable("zigzag_on", #{ direction: "input", defaultvalue: false, label: "Zigzag", group: "Zigzag",
                       description: "dither the OD and estimate the growth rate" });
declare_variable("zigzag_width", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.04, label: "Zigzag width", group: "Zigzag", step: 0.01, precision: 3 });

// legacy: "Stirring is initiated at a high speed for a couple of seconds to prevent the stir
// motor from stalling (e.g. if it is started at an initial power of 0.3)". The HAL does this.
declare_variable("stir_level", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.5, label: "Stirring level", group: "Stirring", step: 0.1, precision: 2 });

declare_variable("od_zero", #{ record: true, min: 0.0, max: 100000.0, defaultvalue: 65000.0, direction: "bidirectional", label: "OD zero (raw)", group: "OD calibration",
                     precision: 0, description: "raw reading at OD 0" });
declare_variable("calibrate_od", #{ unit: "OD", min: -1.0, max: 100.0, defaultvalue: -1.0, direction: "bidirectional", persist: false,
                          label: "Calibrate: OD now in the vial", group: "OD calibration", precision: 3,
                          description: "write the OD of the vial's content: od_zero is set from the last reading (then back to -1)" });

declare_variable("light_on", #{ record: true, direction: "input", defaultvalue: false, label: "Light", group: "Light",
                      description: "on from the measurement to the end of the cycle" });
declare_variable("light_led", #{ direction: "input", defaultvalue: "LEDD", label: "LED", group: "Light",
                       choices: ["LEDA", "LEDB", "LEDC", "LEDD", "LEDE", "LEDF", "LEDG", "LEDH", "LEDI", "LEDV", "LASER650"] });
declare_variable("light_level", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.1, label: "Intensity", group: "Light", step: 0.05, precision: 2 });

declare_variable("fp1_on", #{ direction: "input", defaultvalue: false, label: "FP 1", group: "FP 1" });
declare_variable("fp1_led", #{ direction: "input", defaultvalue: "LEDB", label: "Excitation", group: "FP 1", choices: ["LEDA", "LEDB", "LEDC", "LEDD", "LEDE", "LEDF", "LEDG", "LEDH", "LEDI", "LASER650"] });
declare_variable("fp1_level", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.1, label: "Excitation intensity", group: "FP 1", advanced: true,
                       description: "legacy: the LED's own level, 0.1 (laser: 0.5)" });
declare_variable("fp1_base_band", #{ direction: "input", defaultvalue: "CLEAR", label: "Base band", group: "FP 1", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp1_emit1_band", #{ direction: "input", defaultvalue: "nm510", label: "Emission band 1", group: "FP 1", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp1_emit2_band", #{ direction: "input", defaultvalue: "nm550", label: "Emission band 2", group: "FP 1", choices: ["OFF", "CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp1_gain", #{ direction: "input", min: 0, max: 10, defaultvalue: 10, label: "Gain", group: "FP 1" });

declare_variable("fp2_on", #{ direction: "input", defaultvalue: false, label: "FP 2", group: "FP 2" });
declare_variable("fp2_led", #{ direction: "input", defaultvalue: "LEDD", label: "Excitation", group: "FP 2", choices: ["LEDA", "LEDB", "LEDC", "LEDD", "LEDE", "LEDF", "LEDG", "LEDH", "LEDI", "LASER650"] });
declare_variable("fp2_level", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.1, label: "Excitation intensity", group: "FP 2", advanced: true,
                       description: "legacy: the LED's own level, 0.1 (laser: 0.5)" });
declare_variable("fp2_base_band", #{ direction: "input", defaultvalue: "CLEAR", label: "Base band", group: "FP 2", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp2_emit1_band", #{ direction: "input", defaultvalue: "nm583", label: "Emission band 1", group: "FP 2", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp2_emit2_band", #{ direction: "input", defaultvalue: "nm620", label: "Emission band 2", group: "FP 2", choices: ["OFF", "CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp2_gain", #{ direction: "input", min: 0, max: 10, defaultvalue: 10, label: "Gain", group: "FP 2" });

declare_variable("fp3_on", #{ direction: "input", defaultvalue: false, label: "FP 3", group: "FP 3" });
declare_variable("fp3_led", #{ direction: "input", defaultvalue: "LEDE", label: "Excitation", group: "FP 3", choices: ["LEDA", "LEDB", "LEDC", "LEDD", "LEDE", "LEDF", "LEDG", "LEDH", "LEDI", "LASER650"] });
declare_variable("fp3_level", #{ direction: "input", min: 0.0, max: 1.0, defaultvalue: 0.1, label: "Excitation intensity", group: "FP 3", advanced: true,
                       description: "legacy: the LED's own level, 0.1 (laser: 0.5)" });
declare_variable("fp3_base_band", #{ direction: "input", defaultvalue: "CLEAR", label: "Base band", group: "FP 3", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp3_emit1_band", #{ direction: "input", defaultvalue: "nm620", label: "Emission band 1", group: "FP 3", choices: ["CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp3_emit2_band", #{ direction: "input", defaultvalue: "nm670", label: "Emission band 2", group: "FP 3", choices: ["OFF", "CLEAR", "nm410", "nm440", "nm470", "nm510", "nm550", "nm583", "nm620", "nm670", "NIR"] });
declare_variable("fp3_gain", #{ direction: "input", min: 0, max: 10, defaultvalue: 10, label: "Gain", group: "FP 3" });

// ---- results ----
// DEVIATION: the history of a cycle comes from the variables marked `record: true` (the results,
// the OD target, the OD zero and the light), not from legacy's CSV row (csvData, app.py:1809).

declare_variable("od", #{ defaultvalue: 0.0, record: true, unit: "OD", label: "OD", group: "Measurements", plot: "OD", overview: true, precision: 3 });
declare_variable("od_raw", #{ defaultvalue: 65000.0, label: "OD raw reading", group: "Measurements", precision: 0 });
declare_variable("growth_rate", #{ defaultvalue: 2.0, record: true, unit: "1/h", label: "Growth rate", plot: "Growth rate", group: "Measurements", precision: 3,
                         description: "zigzag estimate" });
declare_variable("pump1_rate", #{ defaultvalue: 0.0, record: true, persist: false, label: "Pump 1 rate", plot: "Pumps", group: "Measurements", precision: 4 });
declare_variable("pump2_rate", #{ defaultvalue: 0.0, record: true, persist: false, label: "Pump 2 rate", plot: "Pumps", group: "Measurements", precision: 4 });
declare_variable("cycles", #{ defaultvalue: 0, record: true, label: "Cycles", group: "Measurements" });
declare_variable("fp1_base", #{ defaultvalue: 0.0, record: true, label: "FP 1 base", group: "FP 1", precision: 1 });
declare_variable("fp1_emit1", #{ defaultvalue: 0.0, record: true, label: "FP 1 emission 1", group: "FP 1", plot: "Fluorescence", precision: 4 });
declare_variable("fp1_emit2", #{ defaultvalue: 0.0, record: true, label: "FP 1 emission 2", group: "FP 1", plot: "Fluorescence", precision: 4 });
declare_variable("fp2_base", #{ defaultvalue: 0.0, record: true, label: "FP 2 base", group: "FP 2", precision: 1 });
declare_variable("fp2_emit1", #{ defaultvalue: 0.0, record: true, label: "FP 2 emission 1", group: "FP 2", plot: "Fluorescence", precision: 4 });
declare_variable("fp2_emit2", #{ defaultvalue: 0.0, record: true, label: "FP 2 emission 2", group: "FP 2", plot: "Fluorescence", precision: 4 });
declare_variable("fp3_base", #{ defaultvalue: 0.0, record: true, label: "FP 3 base", group: "FP 3", precision: 1 });
declare_variable("fp3_emit1", #{ defaultvalue: 0.0, record: true, label: "FP 3 emission 1", group: "FP 3", plot: "Fluorescence", precision: 4 });
declare_variable("fp3_emit2", #{ defaultvalue: 0.0, record: true, label: "FP 3 emission 2", group: "FP 3", plot: "Fluorescence", precision: 4 });

// ---- private memory: `persist` is what legacy kept in sysData across a stop and start ----

persist.thermostat_integral = 0.0;   // Thermostat.Integral
persist.thermostat_last = -1.0;      // Thermostat.last
persist.external = 0.0;              // ThermometerExternal.current
persist.cycles = 0;                  // Experiment.cycles: completed measurements
// DEVIATION: only the records that the control needs. Legacy also thins out the older part of its
// records (`downsample`, app.py:1886), but keeps the last 10, so control does not notice.
persist.od_record = [];              // OD.record: the last entry
persist.time_record = [];            // time.record: the last two cycle starts
persist.pump1_record = [];           // Pump1.record: the last 10 entries
persist.od_integral = 0.0;           // OD.Integral
persist.od_integral2 = 0.0;          // OD.Integral2
persist.zigzag_target = 0.0;         // Zigzag.target
persist.zigzag_switch = 0;           // Zigzag.SwitchPoint
persist.zigzag_was_on = false;       // the switch when last looked at

state.chain = 0;              // number of the cycle's chain of handlers
state.due = 0.0;               // when its next step is due
state.measuring = false;       // the cycle waits for its measurement
state.stirring = false;        // the cycle has the stirrer on
state.pump1 = 0.0;             // the pumps' targets (not clamped), 0 when switched off
state.pump2 = 0.0;
state.pump_thread = 0;         // the same as `chain`, for the repeated runs of the pumps
state.thermostat_thread = 0;   // the same for the thermostat's chain
state.thermostat_due = 0.0;
state.cycle = 0;               // number of the cycle in progress
state.cycle_start = 0.0;
state.od_was_on = false;       // the switches when last looked at
state.thermostat_was_on = false;
state.thermostat_reading = false;    // a reading has been started and has not arrived yet
state.light = "";              // the light that is on now

// ---------------------------------------------------------------------------
// Thermostat
// ---------------------------------------------------------------------------

// legacy: "Function that implements thermostat temperature control using MPC algorithm."
// The end of legacy `Thermostat`, app.py:908-915: go on, or, if switched off or
// superseded, switch the heater off.
fn handle_thermostat(info, chain) {
    if legacy_control.thermostat_on && chain == state.thermostat_thread {
        run_thermostat();
    } else {
        hw.heater.duty = 0.0;     // QUIRK: also when only superseded, while the new chain heats
    }
}

// The head of legacy `Thermostat` (app.py:845-852): switched off: heater off, the chain
// ends; else read the temperature.
fn run_thermostat() {
    state.thermostat_thread += 1;
    if legacy_control.thermostat_on {
        // DEVIATION: the last reading was lost (a restart): heater off. Not possible in legacy.
        if state.thermostat_reading { hw.heater.duty = 0.0; }
        state.thermostat_reading = true;
        state.thermostat_due = now() + THERMOSTAT_S;
        // legacy: "Measures temperature - note that this may be happening DURING stirring."
        // DEVIATION: reads all thermometers, legacy only the IR one; the others' values are not used.
        measure(#{ temperatures: true }, "handle_temperatures");
    } else {
        hw.heater.duty = 0.0;
        state.thermostat_reading = false;
    }
    state.thermostat_was_on = legacy_control.thermostat_on;
}

// Control step, and again in 30 s (app.py:906-915).
fn handle_temperatures(info, result) {
    // DEVIATION: switched off during the reading: ends here. Legacy goes on and heats for one
    // more step (a race).
    if !state.thermostat_reading { return; }
    state.thermostat_reading = false;
    let current = ();
    if info.error == () {
        current = result.temperatures.ir;
    } else {
        log_warn(`reading the temperatures failed: ${info.error}`);
    }
    thermostat_step(current);
    state.thermostat_due = now() + THERMOSTAT_S;
    on(after(THERMOSTAT_S), "handle_thermostat", state.thermostat_thread);
}

// One control step: app.py:855-904. `current`: the IR temperature.
fn thermostat_step(current) {
    if current == () {
        // DEVIATION: no IR reading: heater off. Legacy ends the whole program after 10 retries,
        // which powers every reactor off.
        hw.heater.duty = 0.0;
        return;
    }
    let target = legacy_control.thermostat_target;

    // legacy: "MPC Controller Component"
    // Feed-forward for the cooling by incoming medium. app.py:858-865; state.pump1 is
    // Pump1.target * Pump1.ON * OD.ON (0 while the regulation is off).
    // QUIRK: the external temperature is that of the last cycle, 0 before the first.
    let mpc = 0.0;
    if persist.external > 0.0 {
        mpc = 2.5 * (current - persist.external) * state.pump1;
    }

    // legacy: "PI Controller Component"
    // app.py:868-886.
    let e = target - current;
    let i = persist.thermostat_integral;
    let p = 0.0;
    if e.abs() < 2.0 {
        i += 0.0005 * THERMOSTAT_S * e;
        p = 0.25 * e;
    } else {
        p = 0.5 * e;
    }
    if (target - persist.thermostat_last).abs() > 2.0 {
        i = 0.0;    // legacy: "This resets integrator if we make a big jump in set point."
    } else {
        i = clamp(i, 0.0, 1.0);
    }
    persist.thermostat_integral = i;
    persist.thermostat_last = target;

    hw.heater.duty = clamp(p + i + mpc, 0.0, 1.0);   // app.py:887-904
}

// ---------------------------------------------------------------------------
// The switches of the legacy UI
// ---------------------------------------------------------------------------

fn handle_switch(info) {
    apply_switches();
}

// What legacy does when a switch is operated (SetOutput, SetLightActuation, CalibrateOD).
fn apply_switches() {
    // Thermostat switched: a control step at once, or heater off, app.py:692.
    if legacy_control.thermostat_on != state.thermostat_was_on { run_thermostat(); }
    // legacy: "We turn pumps off when we switch OD state"
    // app.py:705.
    if legacy_control.od_on != state.od_was_on {
        set_pumps(0.0, 0.0);
        state.od_was_on = legacy_control.od_on;
    }
    // Zigzag switched, app.py:708. QUIRK: on or off.
    if legacy_control.zigzag_on != persist.zigzag_was_on {
        persist.zigzag_target = 5.0;
        persist.zigzag_switch = max(persist.cycles, state.cycle);
        persist.zigzag_was_on = legacy_control.zigzag_on;
    }
    // legacy: "In case the current LED is on we need to make sure it turns off"
    // app.py:1327
    if !legacy_control.light_on { light_off(); }
    // legacy: "Used to calculate calibration value for OD measurements."
    // app.py:1555-1572. DEVIATION: uses the raw reading of the last cycle; legacy that shown in
    // the UI (the last one, also by hand). Legacy takes a negative OD as 0; here it means "none".
    if legacy_control.calibrate_od >= 0.0 {
        let h = OD_CAL_B / (2.0 * OD_CAL_A);
        // legacy: "THis is performing the inverse function of the quadratic OD calibration."
        let r = (legacy_control.calibrate_od / OD_CAL_A + h * h).sqrt() - h;
        legacy_control.od_zero = clamp((10.0 ** r) * legacy_control.od_raw, 0.0, 100000.0);
        legacy_control.calibrate_od = -1.0;
    }
}

// Stirring level changed while stirring (SetOutputTarget).
// DEVIATION: legacy switches the stirrer off and on again, with the spin-up, but only as a side
// effect ("Checking to see if our item is already running, in which case we turn it off and on
// again to restart at new rate."). A spinning bar needs no spin-up.
fn handle_stir_level(info) {
    if state.stirring { hw.stir.level = legacy_control.stir_level; }
}

// Intensity of the light changed while it is on (SetOutputTarget).
fn handle_light_level(info) {
    if state.light != "" { set_light(state.light, legacy_control.light_level); }
}

// DEVIATION: not in legacy. Restarts a chain that lost a link: a handler run that failed. (A
// restart of the reactor process restarts both chains at once: `handle_start`.)
fn handle_tick(info) {
    if legacy_control.thermostat_on && now() > state.thermostat_due + THERMOSTAT_S { run_thermostat(); }
    if now() > state.due + LOST_S { start_cycle(); }
}

// legacy, PumpModulation: "Responsible for turning pumps on/off with an appropriate duty cycle.
// They are turned on for a fraction of each ~1minute cycle to achieve low pump rates."
// Both pumps run at once. legacy: "Decided to remove
// the below section [pump 1 waits for pump 2] in order to prevent media buildup in the device if
// you are pumping in very rapidly. This check means that media is removed, then added. Removing
// this code means these happen simultaneously."
fn set_pumps(p1, p2) {
    state.pump1 = p1;
    state.pump2 = p2;
    legacy_control.pump1_rate = p1;
    legacy_control.pump2_rate = p2;
    state.pump_thread += 1;
    start_pump("pump1", p1);
    start_pump("pump2", p2);
}

// Runs the pump once, replacing its last run, and again after the period.
// QUIRK: a target above 1 makes the run longer than the period: the pump runs continuously.
fn start_pump(pump, target) {
    let secs = min(PUMP_PERIOD_S * target.abs(), MAX_PUMP_RUN_S);
    pump_run(pump, secs, #{ dir: if target < 0.0 { -1 } else { 1 } });   // 0 s: stops it
    if secs > 0.0 { on(after(max(secs, PUMP_PERIOD_S)), "handle_pump", state.pump_thread, pump, target); }
}

fn handle_pump(info, chain, pump, target) {
    if chain == state.pump_thread { start_pump(pump, target); }
}

// legacy, LightActuation: "Another optogenetic function, turning LEDs on/off during experiment as
// appropriate." DEVIATION: a change of `light_led` acts at the next measurement; in legacy the
// LED is chosen when the light is switched on.
fn light_on() {
    state.light = legacy_control.light_led;
    set_light(state.light, legacy_control.light_level);
}

fn light_off() {
    if state.light != "" { set_light(state.light, 0.0); }
    state.light = "";
}

fn set_light(led, level) {
    switch led {
        "LEDA" => { hw.led_a.level = level },
        "LEDB" => { hw.led_b.level = level },
        "LEDC" => { hw.led_c.level = level },
        "LEDD" => { hw.led_d.level = level },
        "LEDE" => { hw.led_e.level = level },
        "LEDF" => { hw.led_f.level = level },
        "LEDG" => { hw.led_g.level = level },
        "LEDH" => { hw.led_h.level = level },
        "LEDI" => { hw.led_i.level = level },
        "LEDV" => { hw.led_v.level = level },
        "LASER650" => { hw.laser.level = level }
    }
}

// ---------------------------------------------------------------------------
// The experiment cycle: legacy `runExperiment`, app.py:2152-2307
// ---------------------------------------------------------------------------

// Experiment start: thermostat and cycle, app.py:2132-2135. Also after a restart of the
// reactor process (its pending steps are lost): both chains start again at once.
// Legacy starts by switching everything off (`turnEverythingOff`); the runtime does that at the
// activation. DEVIATION: in legacy that also starts a second thermostat chain, which may do one
// extra control step at once (a race).
fn handle_start(info) {
    run_thermostat();
    apply_switches();
    start_cycle();
}

// Continue the cycle in `handler`, `delay` seconds from now.
fn go_on(delay, handler) {
    state.due = now() + delay;
    on(after(delay), handler, state.chain);
}

// legacy, runExperiment: "Primary function for running an automated experiment."
// app.py:2167-2172 (and the end of the previous cycle: light off, app.py:2293).
fn start_cycle() {
    light_off();               // legacy: "Turn light actuation off if it is running."
    hw.stir.level = 0.0;       // legacy: "Turning stirring off"
    state.stirring = false;
    state.measuring = false;
    state.chain += 1;
    state.cycle = persist.cycles + 1;
    state.cycle_start = now();
    emit("started");
    go_on(SETTLE_S, "handle_settled");    // legacy: "Wait for liquid to settle."
}

fn handle_settled(info, chain) {
    if chain != state.chain { return; }
    // legacy: "We now meausre OD 4 times and take the average to reduce noise when in auto mode!",
    // "Measuring all temperatures", "And now fluorescent protein concentrations."
    // app.py:2181-2193. The same order and the same 0.25 s between the OD readings; DEVIATION:
    // legacy also waits 0.25 s after the last one.
    let fp = #{};
    for k in 1..4 {
        if legacy_control["fp" + k + "_on"] { fp["fp" + k] = fp_request(k); }
    }
    measure(#{ od: 4, temperatures: true, fp: fp }, "handle_measured");
    state.measuring = true;
    state.due = now();
}

fn handle_measured(info, result) {
    if !state.measuring { return; }
    state.measuring = false;
    let n = state.cycle;
    if info.error != () { log_warn(`measurement failed: ${info.error}`); }
    let readings = result.od;
    // QUIRK: a failed reading counts as 1 count. legacy: "AS7341 measurement failed twice [..],
    // setting unity values". DEVIATION: if one of the 4 fails, all 4 count as failed.
    if readings == () { readings = [1.0, 1.0, 1.0, 1.0]; }
    let od_now = mean_od(readings);
    let t = result.temperatures;
    if t != () && t.external != () { persist.external = t.external; }

    legacy_control.od = od_now;
    legacy_control.od_raw = readings[3];
    for k in 1..4 {
        let fp = "fp" + k;
        if fp in result.fp { export_fp(fp, result.fp[fp]); }
    }
    // DEVIATION: not in legacy, where switches act immediately.
    apply_switches();     // a switch operated just now, whose event is still waiting

    // legacy: "Function that calculates new target pump rates, and sets pumps to desired rates."
    // app.py:2214. With the regulation off the pumps stay off.
    if legacy_control.od_on {
        let pumps = regulate(n, od_now);
        set_pumps(pumps.p1, pumps.p2);
    }
    if legacy_control.light_on { light_on(); }    // LightActuation, app.py:2217

    persist.cycles = n;
    legacy_control.cycles = n;
    // Legacy starts the custom program here. DEVIATION: none is included; scripts can use this event.
    emit("measured");
    // legacy: "The amount of time Pump2 is going to be on for following RegulateOD above.", "Pause
    // here is to prevent output pumping happening at the same time as stirring." app.py:2225-2226.
    // QUIRK: `state.pump2` is not clamped, so this may exceed the pump period of 63 s.
    go_on(PUMP_PERIOD_S * state.pump2.abs() + 0.5, "handle_pumped_out");
}

fn handle_pumped_out(info, chain) {
    if chain != state.chain { return; }
    let level = legacy_control.stir_level;
    hw.stir.level = level;     // legacy: "Start stirring again."
    state.stirring = true;
    emit("pumped_out");

    // legacy: "Below stores all the results for plotting later"
    // app.py:2234-2262.
    persist.od_record = [legacy_control.od];
    // QUIRK: only now, after the regulation, which hence sees the previous two cycle starts.
    persist.time_record.push(state.cycle_start);
    if persist.time_record.len() > 2 { persist.time_record.remove(0); }
    persist.pump1_record.push(state.pump1);
    if persist.pump1_record.len() > 10 { persist.pump1_record.remove(0); }

    // legacy: "Now we run this function again if the automated experiment is still going."
    // QUIRK: no wait for mixing if the cycle took longer than 60 s.
    // Legacy waits for the spin-up sequence (SetOutput, app.py:671-685), then until the
    // cycle time is over (app.py:2284-2292).
    let spin_up = 0.0;
    if level > 0.0 { spin_up = 1.5; }
    if level > 0.4 { spin_up += 0.75; }
    if level > 0.8 { spin_up += 0.75; }
    go_on(max(spin_up, state.cycle_start + CYCLE_S - now()), "handle_cycle_due");
}

fn handle_cycle_due(info, chain) {
    if chain == state.chain { start_cycle(); }
}

// legacy, MeasureOD: "Measures laser transmission and calculates calibrated OD from this."
// The mean of the ODs of the single readings: MeasureOD, app.py:1649-1659.
fn mean_od(readings) {
    let sum = 0.0;
    for raw in readings {
        // legacy: "avoid devision by 0". DEVIATION: an `od_zero` of 0 gives OD 0, too (legacy crashed).
        if raw.abs() > 0.001 && legacy_control.od_zero > 0.0 {
            let r = (legacy_control.od_zero / raw).ln() / 2.302585092994046;   // log10
            sum += r * OD_CAL_B + r * r * OD_CAL_A;
        }
    }
    sum / readings.len()
}

// legacy, MeasureFP: "Responsible for measuring each of the active Fluorescent proteins."
// The request for one fluorescence measurement: MeasureFP, app.py:1705-1724.
fn fp_request(k) {
    let fp = "fp" + k;
    let bands = [legacy_control[fp + "_base_band"], legacy_control[fp + "_emit1_band"]];
    let emit2 = legacy_control[fp + "_emit2_band"];
    if emit2 != "OFF" { bands.push(emit2); }
    #{ led: legacy_control[fp + "_led"], bands: bands, gain: legacy_control[fp + "_gain"],
       level: legacy_control[fp + "_level"] }
}

// Exports the result of the measurement "fp1", ...: the counts of the base and emission bands,
// app.py:1715-1721.
fn export_fp(fp, counts) {
    // QUIRK: a failed measurement counts as base 1 and emission 0, as for the OD.
    if counts == () { counts = [1.0, 0.0, 0.0]; }
    let base = counts[0];
    let emit1 = counts[1];
    let emit2 = if counts.len() > 2 { counts[2] } else { 0.0 };   // "OFF"
    // legacy: "This might happen if you try to measure in CLEAR whilst also having CLEAR as baseband! "
    if base > 0.0 {
        emit1 /= base;
        emit2 /= base;
    }
    legacy_control[fp + "_base"] = base;
    legacy_control[fp + "_emit1"] = emit1;
    legacy_control[fp + "_emit2"] = emit2;
}

// ---------------------------------------------------------------------------
// Regulation
// ---------------------------------------------------------------------------

// legacy: "Function responsible for turbidostat functionality (OD control)"
// Pump targets for cycle `n`: RegulateOD, app.py:1949-2060. The result is not clamped.
fn regulate(n, od_now) {
    let target = legacy_control.od_target;
    if legacy_control.zigzag_on { target = zigzag(n, od_now); }
    // legacy: "There could be an error on the log operationif ODTarget is 0!"
    if target <= 0.0 { target = 0.000001; }

    let p1 = 0.0;
    let times = persist.time_record;
    // legacy: "In first few cycles we do precisely no pumping."
    if n >= 3 && times.len() >= 2 {
        let od_past = persist.od_record[0];
        // legacy: "Amount of time betwix measurements in minutes"
        // QUIRK: the time between the previous two cycle starts (see the header).
        let minutes = (times[1] - times[0]) / 60.0;
        let growth = 0.0;
        if od_now > 0.0 && minutes != 0.0 { growth = (target / od_now).ln() / minutes; }
        // legacy: "Gain parameter to convert from pump rate to rate of OD reduction."
        let percent_per_min = 4.0 * 60.0 / legacy_control.volume;
        p1 = -1.0 * growth / percent_per_min;

        let err = od_now - target;
        let d = od_now - od_past;
        // legacy: "Next Section is Integral Control", "Integrator 1 - resoponsible for short-term
        // integration to overcome troubles if an input pump makes a poor seal."
        // app.py:1999-2005.
        if err < 0.01 {
            persist.od_integral = 0.0;
        } else if d.abs() < 0.05 && err > 0.025 {
            // legacy: "preventing massive accidental jumps causing trouble with this integral term."
            persist.od_integral += 0.1 * err;
        }
        // legacy: "Integrator 2"
        // app.py:2006-2012.
        if err.abs() > 0.1 && d.abs() < 0.05 {
            persist.od_integral2 = 0.0;
        } else if d.abs() < 0.1 {
            persist.od_integral2 += 0.01 * err;
            // legacy: "This is essentially enforcing a smaller Proportional gain when we are near to
            // OD setpoint."
            p1 *= 0.7;
        }
        p1 += persist.od_integral + persist.od_integral2;
        // legacy: "This is to counteract noisy jumps in OD measurements from causing mayhem in the
        // regulation algorithm."
        if d > 0.04 { p1 = 0.0; }
    }
    // legacy: "Make sure values are in appropriate range. We want to limit the maximum size of pump1
    // to prevent it from overflowing."
    p1 = clamp(p1, 0.0, 0.02);
    // QUIRK: the chemostat's rate is not limited.
    if legacy_control.chemostat_on { p1 = legacy_control.chemostat_p1; }

    let dir2 = legacy_control.pump2_direction;
    let p2 = (p1 * 4.0 + 0.07) * dir2;
    p1 *= legacy_control.pump1_direction;
    // legacy: "Every so often we do a big output pump to make sure tubes are clear."
    if n % 5 == 1 { p2 = 0.25 * dir2; }

    // legacy: "This section is to check if we have added any liquid recently, if not, then we dont
    // run pump 2 since it won't be needed."
    // QUIRK: legacy sums record[-10..-2]
    // (not the newest entry), app.py:2039-2047.
    if n > 15 {
        let sum = p1.abs();
        let h = persist.pump1_record;
        // DEVIATION: with fewer than 10 records legacy crashed.
        for k in 0..(h.len() - 1) { sum += h[k].abs(); }
        if sum == 0.0 { p1 = 0.0; p2 = 0.0; }
    }
    #{ p1: p1, p2: p2 }
}

// legacy: "This function dithers OD in a "zigzag" pattern, and estimates growthrate. This function is
// only called when ZigZag mode is active."
// DEVIATION: returns the target; legacy overwrites OD.target and restores it after the regulation.
// The OD target in zigzag mode, and the growth-rate estimate: Zigzag, app.py:2064-2097.
fn zigzag(n, od_now) {
    let centre = legacy_control.od_target;
    let zig = legacy_control.zigzag_width;
    let last = od_now;
    // legacy: "This will happen if you activate Zigzag in first control iteration!"
    if persist.od_record.len() > 0 { last = persist.od_record[0]; }

    if od_now < centre - zig && last < centre {
        if persist.zigzag_target != 5.0 { persist.zigzag_switch = n; }
        persist.zigzag_target = 5.0;          // legacy: "an excessively high OD value."
    } else if od_now > centre + zig && last > centre + zig {
        persist.zigzag_target = centre - zig * 1.5;       // dilute
        persist.zigzag_switch = n;
    }

    // legacy: "The reason we wait a few minutes after starting growth is that new media may still be
    // introduced, it takes a while for the growth to get going."
    if n > 6 && n - persist.zigzag_switch > 5 && od_now > 0.0 && last > 0.0 && persist.zigzag_target == 5.0 {
        // legacy: "Converting to units of 1/hour". QUIRK: assumes 60 cycles per hour.
        let g = (od_now.ln() - last.ln()) * 60.0;
        // legacy: "We are essentially implementing an online growth rate estimator with learning
        // rate 0.05"
        legacy_control.growth_rate = legacy_control.growth_rate * 0.95 + g * 0.05;
    }
    persist.zigzag_target
}
