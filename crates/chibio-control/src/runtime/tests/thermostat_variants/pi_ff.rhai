// Baseline for the thermostat comparison (docs/thermostat-v2/report.tex): the legacy PI
// controller plus a learned feed-forward on the medium rate: duty = P + I + G q, q the
// nominal medium rate of the chemostat (ml/min). While medium is dosed, the integral's
// increment goes to G (G += increment / q) instead of I. Otherwise the legacy PI (port of legacy `Thermostat()`,
// app.py:839-915 on `legacy`; cited in the block comments as "app.py:NNN").
//
// A PI controller, run every 30 s while the script is active; it also
// reports `thermostat.thermalized` (the temperature has reached the current target).
//
// Intended deviations from legacy:
//   * The legacy on/off switch (`Thermostat.ON`) is the script's activation;
//     there is no `enabled` controller variable. A stopped script's heater goes to 0
//     (replaces the thread supersede / stop-during-sleep logic).
//   * Targets up to 65 deg C (legacy: 50).
//   * No feed-forward for the cooling by incoming media: the external
//     temperature that it uses is not reliable.
//   * `measure` (all temperatures) is used instead of `MeasureTemp(M, 'IR')`: `handle_tick`
//     starts the reading, `handle_temperatures` does the control step.
//   * IR sensor faults: legacy kept regulating on the last (stale) value and
//     took the whole system down after 10 failed bus transfers; here an
//     unusable reading (no answer, or a glitch the HAL replaced by the
//     previous value), or a reading that fails or does not arrive, makes the
//     controller fly blind with a decaying integral, and the HAL's device-fault rules handle a dead bus. The
//     HAL keeps its over-temperature cut-off and the heater TTL.
//   * New: `thermalized`, judged on an IIR-smoothed IR temperature.
//   * The control period is a constant (30 s, the legacy `cycleTime`); the
//     duty is written to `hw.heater.duty` only (the HAL derives the heater's
//     on/off flag).
//   * The legacy gains are slow: from a cold start (25 C) the simulator's
//     vial is within 0.5 C of a 35 C target after about 20 min.
//
// The legacy vectors tests/fixtures/vectors/thermostat.json are replayed
// through the handler (crates/chibio-control/src/runtime/tests/std_scripts.rs).

describe(#{ title: "Thermostat", standard: true,
            description: "Keeps the culture at the target temperature (heater)." });
own(["heater"]);

declare_variable("target", #{ unit: "°C", min: 0.0, max: 65.0, defaultvalue: 37.0,
                    direction: "bidirectional", record: true, role: "temperature_setpoint",
                    label: "Target temperature", group: "Temperature", plot: "Temperature", overview: true, step: 0.5, precision: 1,
                    description: "Culture temperature set-point" });
declare_variable("thermalized", #{ defaultvalue: false, persist: false, label: "At target", group: "Status",
                         description: "the temperature has reached the target" });

const PERIOD = 30.0;         // control period = legacy `Thermostat.cycleTime` (s)
const BLIND_DECAY = 0.02;    // integral decrease per run without a usable reading
const THERMALIZED_TOL = 0.5;      // deg C
const THERMALIZED_READINGS = 3;   // readings in a row within the tolerance
const THERMALIZED_GAP_S = 300.0;  // reset after this long without a usable reading, s
const THERMALIZED_TAU_S = 120.0;  // time constant of the IR filter, s (0: no filter)
on(every(PERIOD), "handle_tick");
on(event("chemostat.pumping"), "handle_pumping");
const Q_MIN = 0.05;          // ml/min: below, the increment goes to I


persist.integral = 0.0;
persist.last_target = -1.0;
persist.gain = 0.0;          // G, duty per nominal ml/min
state.p = 0.0;               // the last P term
state.dose_t = -1.0e9;
state.dose_q = 0.0;
state.dose_cycle = 1.0;

fn handle_pumping(info) {
    let cycle = chemostat.cycle;
    let run = min(chemostat.pump1_dosed * cycle / chemostat.flow, min(60.0 * cycle, 300.0));
    state.dose_t = now();
    state.dose_cycle = cycle;
    state.dose_q = run * chemostat.flow / cycle;
    if state.faults == 0 && state.last_good_t >= 0.0 {
        hw.heater.duty = clamp(state.p + persist.integral + persist.gain * state.dose_q, 0.0, 1.0);
    }
}

fn medium_rate() {
    if now() - state.dose_t > 1.5 * 60.0 * state.dose_cycle { 0.0 } else { state.dose_q }
}
state.reading = false;       // a reading has been started and has not arrived yet
state.last_good_t = -1.0;    // experiment time of the last usable reading (< 0: none)
state.faults = 0;            // consecutive runs without a usable reading
state.ir_smooth = 0.0;       // the filtered IR temperature (valid once last_good_t >= 0)
state.in_tolerance = 0;      // consecutive readings with ir_smooth within the tolerance of the target
state.thermalized_target = -1.0; // the target that the temperature has reached (< 0: none)

// Read the IR thermometer. Legacy: `MeasureTemp(M, 'IR')`, app.py:852.
fn handle_tick(info) {
    // The previous reading has not arrived in a whole period: a blind run, so
    // that the duty decays instead of staying where it was.
    if state.reading { control((), false); }
    state.reading = true;
    measure(#{ temperatures: true }, "handle_temperatures");
}

fn handle_temperatures(info, result) {
    state.reading = false;
    let t = result.temperatures;
    if t == () {
        // All sensors failed, e.g. a bus error: a blind run, like a missing IR value.
        if state.faults == 0 {
            log_warn(`thermostat: reading the temperatures failed (${info.error})`);
        }
        control((), false);
    } else {
        control(t.ir, t.ir_glitch);
    }
}

// One control step with the IR reading `ir` (() if there is none). `glitch`: the HAL's
// filter has replaced it.
fn control(ir, glitch) {
    let have_last = state.last_good_t >= 0.0;
    let age = now() - state.last_good_t;  // since the last usable reading

    // Not thermalized any more: the target has changed, or the temperature is unknown for
    // too long (a few missed readings, a pause or a restart do not matter). If the
    // temperature fits the new target too, this run sets it again (see below).
    if age > THERMALIZED_GAP_S { state.in_tolerance = 0; }
    if thermostat.target != state.thermalized_target || age > THERMALIZED_GAP_S {
        thermostat.thermalized = false;
        state.thermalized_target = -1.0;
    }

    // Blind run: no reading, or the HAL's glitch filter replaced it by the
    // previous value (legacy app.py:852 and MeasureTemp kept regulating on
    // that stale value; new in the rewrite). No usable reading: the duty is the integral alone,
    // lowered by 0.02 per run (0 within 50 runs).
    if ir == () || glitch {
        // Fly blind: the duty is the integral alone, decaying; no P.
        state.faults += 1;
        let was = persist.integral;
        let duty = 0.0;
        if have_last {
            persist.integral = max(was - BLIND_DECAY, 0.0);
            duty = clamp(persist.integral + persist.gain * medium_rate(), 0.0, 1.0);
        }
        // Logged on the first blind run and when the duty reaches 0, not on every run.
        if state.faults == 1 {
            log_warn(`thermostat: no usable IR reading (${ir}), flying blind (duty decays to 0)`);
        } else if was > 0.0 && duty <= 0.0 {
            log_warn("thermostat: still no usable IR reading, heater duty has decayed to 0");
        }
        hw.heater.duty = duty;
        return;
    }
    state.faults = 0;
    state.last_good_t = now();

    let target = thermostat.target;

    // PI step with the +-2 deg C band: I gain 0.0005 per s, P gain 0.25
    // inside the band and 0.5 outside. Legacy, app.py:869-876.
    let e = target - ir;
    let integral = persist.integral;
    let p = 0.0;
    let q = medium_rate();
    if e.abs() < 2.0 {
        let inc = 0.0005 * PERIOD * e;
        if q > Q_MIN { persist.gain = max(persist.gain + inc / q, 0.0); } else { integral += inc; }
        p = 0.25 * e;
    } else {
        p = 0.5 * e;
    }

    // Integral reset on a set-point jump > 2 deg C, else clamp to [0, 1].
    // Legacy, app.py:878-883 (last_target starts at -1: reset on the first run).
    if (target - persist.last_target).abs() > 2.0 {
        integral = 0.0;
    } else if integral < 0.0 {
        integral = 0.0;
    } else if integral > 1.0 {
        integral = 1.0;
    }
    persist.integral = integral;
    persist.last_target = target;

    // Duty = P + I clamped to [0, 1]. Legacy, app.py:887-903 (the
    // heater's on/off flag follows from duty > 0 in the HAL).
    state.p = p;
    hw.heater.duty = clamp(p + integral + persist.gain * q, 0.0, 1.0);

    // Smoothed temperature: a first-order IIR filter (one float, no buffer)
    // against single noisy IR readings (about +-1 deg C): ir_smooth moves by
    // a = 1 - exp(-dt / tau) of the difference. New in the rewrite.
    if have_last {
        let a = 1.0;
        if THERMALIZED_TAU_S > 0.0 { a = 1.0 - (-age / THERMALIZED_TAU_S).exp(); }
        state.ir_smooth += a * (ir - state.ir_smooth);
    } else {
        state.ir_smooth = ir;
    }

    // thermalized: the smoothed temperature was within the tolerance of the
    // target for a few readings in a row. It then stays true until the target
    // changes, also if the temperature wanders off. New in the rewrite (`od` waits for
    // it to calibrate).
    if (state.ir_smooth - target).abs() > THERMALIZED_TOL {
        state.in_tolerance = 0;
    } else if state.in_tolerance < THERMALIZED_READINGS {
        state.in_tolerance += 1;
    }
    if state.in_tolerance >= THERMALIZED_READINGS {
        thermostat.thermalized = true;
        state.thermalized_target = target;
    }
}
