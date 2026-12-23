// std/thermostat.rhai -- heater control: a Kalman filter on a model of the vial,
// heater and medium, and a model-based control law (docs/thermostat-v2/report.tex).
//
// Every 30 s (legacy `Thermostat.cycleTime`) the script reads the temperatures; the
// filter folds the IR reading into its estimate and the control law sets the duty.
// Every medium dose of the chemostat (`chemostat.pumping`) updates the estimate and
// the duty at once. It also reports `thermostat.thermalized`.
//
// Model (time in s, duty u in [0, 1]):
//     dT/dt = A (eta h - d) - LAM (T - T_REF)        vial temperature
//     dh/dt = (u - h) / tau_h,  tau_h = exp(s)        heater lag
//     at a dose of v pump seconds: T -> T - g v      cooling by the medium
// The state x = [T, h, d, g, eta, s]: d is the heat loss at T_REF in duty units, g
// the cooling per second the medium pump runs (the medium temperature and what the
// pump delivers are unknown: g absorbs both), eta the heater's efficiency relative to the
// nominal A = K / tau (device fit: K 62-75 K per unit duty, tau 2100-2340 s), s the
// log of the heater's lag (the vial rests on the heater by its weight: the lag
// differs between reactors and changes when the vial is re-inserted; prior 40 s,
// 10-90 s within 2 sigma). d, g, eta and s are random walks; the filter is an
// extended Kalman filter (eta h and the lag are nonlinear).
//
// Control law: the duty that holds the target, u_ss = (d + LAM (target - T_REF) / A
// + g q / (60 A)) / eta (q: the medium pump seconds per minute), plus a correction that
// brings the predicted temperature T_pred = T + A eta tau_h (h - u_ss) (where T
// settles if the duty became u_ss now) to the target with the time constant
// 1 / (A K_FB) (about 60 s). While dosing, the aim includes where the last dose
// leaves the temperature in its cycle, so that the cycle's mean, not its peak, is at
// the target. q is taken one learnt heater lag ahead: when the chemostat ramps the
// medium rate in (`chemostat.pump1_smoothing`), the heat then arrives with the doses
// (the inverse of the heater's lag on the chemostat's ramp).
//
// Deviations from legacy (app.py:839-915 on `legacy`; the legacy PI controller lives
// on in std/legacy_control.rhai):
//   * The control law above replaces legacy's PI controller and its feed-forward
//     ("MPC", from the external thermometer, which reads the electronics' enclosure).
//   * The legacy on/off switch (`Thermostat.ON`) is the script's activation. A
//     stopped script's heater goes to 0.
//   * Targets up to 65 deg C (legacy: 50).
//   * IR sensor faults: an unusable reading (no answer, or a glitch the HAL replaced
//     by the previous value), or a reading that fails or does not arrive in a
//     period, is a blind run: the duty starts at the estimated steady duty and is
//     lowered by 0.02 per run (legacy kept regulating on the stale value). The HAL
//     keeps its over-temperature cut-off and the heater TTL.
//   * `thermalized`, judged on an IIR-smoothed IR temperature.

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
const BLIND_DECAY = 0.02;    // duty decrease per run without a usable reading
const THERMALIZED_TOL = 0.5;      // deg C
const THERMALIZED_READINGS = 3;   // readings in a row within the tolerance
const THERMALIZED_GAP_S = 300.0;  // reset after this long without a usable reading, s
const THERMALIZED_TAU_S = 120.0;  // time constant of the IR filter, s (0: no filter)

// The model (see the header).
const A = 70.0 / 2200.0;     // heating rate at full duty, K/s
const LAM = 1.0 / 2200.0;    // loss rate, 1/s
const TAU_H0 = 40.0;         // heater lag, prior, s
const S_SD = 0.6;            // prior sigma of its log
const TAU_MIN = 5.0;         // its bounds, s
const TAU_MAX = 200.0;
const T_REF = 37.0;          // where d is the loss, deg C
const K_FB = 0.5;            // feedback gain on the predicted temperature, 1/K
// The filter: IR noise variance, process noise per s, initial variances.
const R_IR = 0.0144;                          // (0.12 K)^2
// g is the cooling per second the medium pump runs, so its prior and its walk are in
// those units: a pump second of a 4 ml/s pump is 4 ml, which is why g's two entries are
// 16 times what they would be per millilitre. The prior sd of 4 K per pump second is
// wide (the device's is about 0.4), and the walk lets it follow a pump that drifts.
const Q = [1.0e-5, 1.0e-6, 1.0e-7, 1.6e-4, 1.0e-8, 1.0e-6];   // T, h, d, g, eta, s
const P_INIT = [0.0144, 0.01, 0.04, 16.0, 0.04, 0.36];
const CLIP = 3.0;            // a single innovation is limited to 3 sigma (IR spikes)
const STALE_S = 300.0;       // after a gap this long (or a new activation), T and h start afresh
const DOSE_TIMEOUT = 1.5;    // the medium rate counts for 1.5 chemostat cycles

on(every(PERIOD), "handle_tick");
on(event("chemostat.pumping"), "handle_pumping");

persist.x = [];              // the estimate [T, h, d, g, eta, s] ([]: none yet)
persist.p = [];              // its covariance, 6 x 6
persist.t = -1.0;            // experiment time of the estimate
persist.u = 0.0;             // the duty applied since then
state.reading = false;       // a reading has been started and has not arrived yet
state.last_good_t = -1.0;    // experiment time of the last usable reading (< 0: none)
state.faults = 0;            // consecutive runs without a usable reading
state.blind = -1.0;          // the duty while flying blind (< 0: not blind)
state.stale = true;          // T and h are to start afresh at the next reading
state.prev_out = false;      // the last innovation was beyond CLIP sigma
state.prev_nu = 0.0;         // and its value
state.dose_t = -1.0e9;       // the last `chemostat.pumping`: when,
state.dose_v = 0.0;          //   how long the medium pump ran (s),
state.plan_v = [];           //   those of the next cycles' doses, as far as known,
state.reqs = [];             //   the requested rates (chemostat.pump1_rate), newest last,
state.dose_cycle = 1.0;      //   the chemostat cycle (min)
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

// The chemostat starts its pumps: the medium dose of this cycle, in pump seconds. How
// much a pump second cools the culture is `g`, which the filter learns: nothing here
// needs to know what the pump delivers.
fn handle_pumping(info) {
    let cycle = chemostat.cycle;
    let most = min(min(60.0 * cycle, 300.0), chemostat.dose_limit);
    state.dose_t = now();
    state.dose_v = chemostat.pump1_dosed;   // already capped by the chemostat
    // The next cycles' doses: the requests so far and those planned (chemostat.pump1_plan;
    // after it, or without one, the request stays), through the chemostat's ramp.
    state.reqs.push(chemostat.pump1_rate);
    while state.reqs.len() > 16 { state.reqs.remove(0); }
    let planned = [];
    let plan = chemostat.pump1_plan;     // a copy: a method call on the variable writes it back
    if plan != "" {
        try {
            for x in plan.split(",") { planned.push(max(parse_float(x), 0.0)); }
        } catch (e) {
            planned = [];                // not a list of numbers: as if there were none
        }
    }
    let n = max(chemostat.pump1_smoothing, 1);
    let len = state.reqs.len();
    let last = if planned.len() > 0 { planned[planned.len() - 1] } else { chemostat.pump1_rate };
    state.plan_v = [];
    for j in 1..(max(n, 2) + planned.len()) {
        let v = 0.0;
        for m in 0..n {
            let i = j - m;               // the request i cycles from now (0: this one)
            v += if i > 0 {
                if i <= planned.len() { planned[i - 1] } else { last }
            } else {
                state.reqs[max(len - 1 + i, 0)]   // before the first one seen: as that one
            };
        }
        state.plan_v.push(min(v / n, most));
    }
    state.dose_cycle = cycle;
    if persist.x.len() == 0 || state.stale || state.blind >= 0.0 { return; }
    predict(now());
    if state.stale { return; }
    if state.dose_v > 0.0 {
        // T -> T - g v
        let x = persist.x;
        x[0] -= x[3] * state.dose_v;
        persist.x = x;
        let f = identity();
        f[0][3] = -state.dose_v;
        persist.p = mat_mul(mat_mul(f, persist.p), transpose(f));
    }
    hw.heater.duty = law(thermostat.target);
    persist.u = hw.heater.duty;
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

    let target = thermostat.target;
    if persist.x.len() > 0 { predict(now()); }

    // Blind run: no reading, or the HAL's glitch filter replaced it by the previous
    // value (legacy app.py:852 and MeasureTemp kept regulating on that stale value).
    // The duty starts at the estimated steady duty and decays by 0.02 per run.
    if ir == () || glitch {
        state.faults += 1;
        let was = state.blind;
        if state.blind < 0.0 {
            state.blind = if persist.x.len() > 0 { clamp(steady_duty(target), 0.0, 1.0) } else { 0.0 };
        }
        state.blind = max(state.blind - BLIND_DECAY, 0.0);
        // Logged on the first blind run and when the duty reaches 0, not on every run.
        if state.faults == 1 {
            log_warn(`thermostat: no usable IR reading (${ir}), flying blind (duty decays to 0)`);
        } else if was > 0.0 && state.blind <= 0.0 {
            log_warn("thermostat: still no usable IR reading, heater duty has decayed to 0");
        }
        hw.heater.duty = state.blind;
        persist.u = state.blind;
        return;
    }
    state.faults = 0;
    state.blind = -1.0;
    state.last_good_t = now();

    // Measurement update.
    if persist.x.len() == 0 || state.stale {
        start_estimate(ir);
    } else {
        update(ir);
    }
    hw.heater.duty = law(target);
    persist.u = hw.heater.duty;

    // Smoothed temperature: a first-order IIR filter (one float, no buffer)
    // against single noisy IR readings (about +-1 deg C): ir_smooth moves by
    // a = 1 - exp(-dt / tau) of the difference.
    if have_last {
        let a = 1.0;
        if THERMALIZED_TAU_S > 0.0 { a = 1.0 - (-age / THERMALIZED_TAU_S).exp(); }
        state.ir_smooth += a * (ir - state.ir_smooth);
    } else {
        state.ir_smooth = ir;
    }

    // thermalized: the smoothed temperature was within the tolerance of the
    // target for a few readings in a row. It then stays true until the target
    // changes, also if the temperature wanders off (`od` waits for it to calibrate).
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

// ---------------------------------------------------------------------------
// The filter
// ---------------------------------------------------------------------------

// A fresh estimate at the reading `ir`. What was learnt about the reactor (d, g, eta,
// s and their covariance) is kept; the heater is taken as at its current duty.
fn start_estimate(ir) {
    let p = diag(P_INIT);
    persist.u = hw.heater.duty;
    let x = [ir, persist.u, 0.15, 0.0, 1.0, TAU_H0.ln()];
    if persist.x.len() == 6 {
        for i in 2..6 {
            x[i] = persist.x[i];
            for j in 2..6 { p[i][j] = persist.p[i][j]; }
        }
    }
    persist.x = x;
    persist.p = p;
    persist.t = now();
    state.stale = false;
}

// Time update from persist.t to `t` with the duty persist.u held (exact for the lag;
// the vial's own time constant is far longer than a period).
fn predict(t) {
    let dt = t - persist.t;
    if dt <= 0.0 || state.stale { return; }
    if dt > STALE_S {
        // A long gap (a restart): no prediction across it.
        state.stale = true;
        return;
    }
    let x = persist.x;
    let u = persist.u;
    let tau = x[5].exp();
    let e = (-dt / tau).exp();
    let c = tau / dt * (1.0 - e);       // mean of the lag's step response over dt
    let hm = u + (x[1] - u) * c;        // the heater's mean level over dt
    // The Jacobian (d c / d s = c - e, d e / d s = e dt / tau).
    let f = identity();
    f[0][0] = 1.0 - LAM * dt;
    f[0][1] = A * dt * x[4] * c;
    f[0][2] = -A * dt;
    f[0][4] = A * dt * hm;
    f[0][5] = A * dt * x[4] * (x[1] - u) * (c - e);
    f[1][1] = e;
    f[1][5] = (x[1] - u) * e * dt / tau;
    x[0] = x[0] * (1.0 - LAM * dt) + A * dt * (x[4] * hm - x[2]) + LAM * dt * T_REF;
    x[1] = u + (x[1] - u) * e;
    let p = mat_mul(mat_mul(f, persist.p), transpose(f));
    for i in 0..6 { p[i][i] += Q[i] * dt; }
    persist.x = x;
    persist.p = p;
    persist.t = t;
}

// Measurement update with the IR reading `ir`. One innovation beyond CLIP sigma is
// clipped (IR spikes); two in a row on the same side are taken as they are.
fn update(ir) {
    let x = persist.x;
    let p = persist.p;
    let s = p[0][0] + R_IR;
    let nu = ir - x[0];
    let lim = CLIP * s.sqrt();
    let out = nu.abs() > lim;
    let used = nu;
    if out && !(state.prev_out && (nu > 0.0) == (state.prev_nu > 0.0)) {
        used = clamp(nu, -lim, lim);
    }
    state.prev_out = out;
    state.prev_nu = nu;
    let k = [];
    for i in 0..6 { k.push(p[i][0] / s); }
    for i in 0..6 { x[i] += k[i] * used; }
    let row = p[0];
    for i in 0..6 {
        for j in 0..6 { p[i][j] -= k[i] * row[j]; }
    }
    x[3] = max(x[3], 0.0);              // the medium does not warm the culture
    x[4] = clamp(x[4], 0.5, 2.0);
    x[5] = clamp(x[5], TAU_MIN.ln(), TAU_MAX.ln());
    persist.x = x;
    persist.p = p;
}
// ---------------------------------------------------------------------------
// The control law
// ---------------------------------------------------------------------------

// The medium rate (pump seconds per minute) one heater lag ahead: the heat sent now arrives then.
// The doses of the next cycles are known from the requests so far, the plan of whoever
// sets them, and the chemostat's ramp (`handle_pumping`); between the doses the rate is
// interpolated, after them it stays at the last one.
//
// `seq[j]` is the dose of the cycle starting at `dose_t + j * cycle`, so the lead counts
// from the last dose, not from this tick: the thermostat ticks twice a chemostat cycle,
// and the chemostat pumps when the culture has settled and been measured, not on a tick.
// Counting from the tick would make the lead short by the time since the dose -- half a
// cycle on average, most of the heater's lag.
fn medium_rate() {
    if now() - state.dose_t > DOSE_TIMEOUT * 60.0 * state.dose_cycle { return 0.0; }
    let ahead = (now() - state.dose_t + persist.x[5].exp()) / (60.0 * state.dose_cycle);
    let seq = [state.dose_v] + state.plan_v;
    let i = min(ahead.floor().to_int(), seq.len() - 1);
    let w = if i + 1 < seq.len() { seq[i] + (ahead - i) * (seq[i + 1] - seq[i]) } else { seq[i] };
    max(w, 0.0) / state.dose_cycle
}

// The duty that holds `target` at the current medium rate.
fn steady_duty(target) {
    let x = persist.x;
    (x[2] + LAM * (target - T_REF) / A + x[3] * medium_rate() / (60.0 * A)) / x[4]
}

fn law(target) {
    let x = persist.x;
    let q = medium_rate();
    let us = steady_duty(target);
    // Where the temperature settles if the duty became `us` now ...
    let tp = x[0] + A * x[4] * x[5].exp() * (x[1] - us);
    // ... and, while dosing, the mean of the cycle: the feed-forward makes up the last
    // dose by the next one.
    if q > 0.0 {
        let phase = min((now() - state.dose_t) / (60.0 * state.dose_cycle), 1.0);
        tp += x[3] * state.dose_v * (0.5 - phase);
    }
    clamp(us + K_FB / x[4] * (target - tp), 0.0, 1.0)
}

// ---------------------------------------------------------------------------
// 6 x 6 matrices (arrays of rows)
// ---------------------------------------------------------------------------

fn identity() {
    diag([1.0, 1.0, 1.0, 1.0, 1.0, 1.0])
}

fn diag(d) {
    let m = [];
    for i in 0..6 {
        let row = [0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
        row[i] = d[i];
        m.push(row);
    }
    m
}

fn transpose(a) {
    let m = [];
    for i in 0..6 {
        let row = [];
        for j in 0..6 { row.push(a[j][i]); }
        m.push(row);
    }
    m
}

fn mat_mul(a, b) {
    let m = [];
    for i in 0..6 {
        let row = [];
        for j in 0..6 {
            let s = 0.0;
            for k in 0..6 { s += a[i][k] * b[k][j]; }
            row.push(s);
        }
        m.push(row);
    }
    m
}
