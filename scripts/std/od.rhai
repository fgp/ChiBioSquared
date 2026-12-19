// std/od.rhai: measures the OD.
//
// It measures every cycle, and publishes the raw readings (`raw`, `spread`) also
// before it is calibrated; the OD (`value`) needs the calibration.
// It must be calibrated first: with a known OD in the vial, usually the medium
// before the inoculation, enter that OD and press Calibrate. Once the temperature
// is right, it collects raw readings until they have settled; while it is not, it
// waits, and keeps those it has. Switching the script off cancels a calibration;
// the last one then stays.

describe(#{ title: "OD", standard: true,
            description: "Measures the OD whenever the culture has settled. Calibrate it first." });
needs(["chemostat", "thermostat"]);
declare_variable("true_od",   #{ direction: "input", defaultvalue: 0.0, record: true, min: 0.0, max: 10.0, unit: "OD", label: "True OD in the vial", group: "Calibration", precision: 3,
                       description: "used by the calibration only" });
declare_variable("calibrate",  #{ type: "event", label: "Calibrate", group: "Calibration",
                        description: "takes 20 minutes or more; set the true OD first" });
declare_variable("max_error", #{ direction: "input", defaultvalue: 0.01, min: 0.0001, max: 1.0, unit: "OD", label: "Maximal error", group: "Calibration", precision: 4, advanced: true,
                       description: "the standard error of the mean of the readings must not exceed this" });
declare_variable("max_drift", #{ direction: "input", defaultvalue: 0.001, min: 0.00001, max: 1.0, unit: "OD/min", label: "Maximal drift/min", group: "Calibration", precision: 5, advanced: true,
                       description: "the readings must not drift faster than this, up or down" });
declare_variable("window",    #{ direction: "input", defaultvalue: 20, min: 3, max: 200, label: "Readings taken for calibration", group: "Calibration", advanced: true });
declare_variable("value",      #{ defaultvalue: 0.0, unit: "OD", record: true, label: "OD", group: "OD", plot: "OD", overview: true, precision: 3 });
declare_variable("raw",        #{ defaultvalue: 0.0, record: true, label: "Raw reading", group: "OD", precision: 0,
                        description: "the mean of the last measurement's raw readings" });
declare_variable("calibrated", #{ defaultvalue: false, label: "Calibrated", group: "Calibration" });
declare_variable("zero",       #{ defaultvalue: 0.0, record: true, label: "Zero (raw reading at OD 0)", group: "Calibration", precision: 0 });
declare_variable("spread",     #{ defaultvalue: 0.0, persist: false, label: "Spread of the raw readings", group: "OD", advanced: true, precision: 0,
                       description: "the standard deviation of the last measurement's raw readings" });
declare_variable("status",     #{ defaultvalue: "", persist: false, label: "OD status", group: "OD", overview: true });
declare_variable("readings",   #{ defaultvalue: 0, persist: false, label: "Readings", group: "Calibration" });
declare_variable("error",      #{ defaultvalue: 0.0, persist: false, unit: "OD", label: "Error", group: "Calibration", precision: 4 });
declare_variable("drift",      #{ defaultvalue: 0.0, persist: false, unit: "OD/min", label: "Drift/min", group: "Calibration", precision: 5 });
declare_variable("drifting",   #{ defaultvalue: false, persist: false, label: "Drifting", group: "Calibration",
                        description: "the drift differs significantly from zero (p < 0.01)" });

// The OD curve: OD = CAL_B r + CAL_A r^2, r = log10(zero / raw).
const CAL_A = 0.226;                    // legacy LASERa
const CAL_B = 1.833;                    // legacy LASERb
const DRIFT_P = 0.01;                   // significance level for `drifting`
const FAILED = "measurement failed";
const ZERO_MAX = 100000.0;              // as in legacy
const PI = 3.141592653589793;
const LN10 = 2.302585092994046;

on(event("od.calibrate"), "handle_calibrate");
on(event("chemostat.settled"), "handle_settled");
on(expired("chemostat.settled"), "handle_too_slow");

state.measuring = false;
state.calibrating = false;
state.raws = [];                         // the last raw readings of the calibration
state.times = [];

fn handle_calibrate(info) {
    state.calibrating = true;
    state.raws = [];
    state.times = [];
    od.calibrated = false;
    od.readings = 0;
    od.drifting = false;
    od.status = "calibration: starting";
}

fn handle_settled(info) {
    if !state.calibrating {
        od.calibrated = od.zero > 0.0;
    } else if !thermostat.thermalized {
        od.status = "calibration: waiting for the temperature (is the thermostat on?)";
        return;
    }
    state.measuring = true;
    hold("chemostat.settled", 10.0);
    measure(#{ od: 4 }, "handle_readings");
}

// The chemostat has stopped waiting, and stirs.
fn handle_too_slow(info) {
    state.measuring = false;
    failed("it took too long");
}

fn handle_readings(info, result) {
    if !state.measuring { return; }      // too slow
    state.measuring = false;
    release("chemostat.settled");
    if result.od == () { failed(info.error); return; }
    od.raw = mean(result.od);
    od.spread = sd(result.od);
    if state.calibrating {
        calibrate(result.od);
    } else if od.calibrated {
        od.status = "measuring";
        od.value = od_of(result.od, od.zero);
    } else {
        od.status = "not calibrated: set the true OD and press Calibrate";
    }
}

fn failed(why) {
    if od.status != FAILED { log_error(`OD measurement failed: ${why}`); }   // only the first time
    od.status = FAILED;
}

// One more reading for the calibration, which ends once they have settled.
fn calibrate(readings) {
    state.raws.push(mean(readings));
    state.times.push(now());
    while state.raws.len() > od.window { state.raws.remove(0); state.times.remove(0); }
    od.readings = state.raws.len();
    if state.raws.len() < od.window {
        od.status = `calibration: ${state.raws.len()} of ${od.window} readings`;
        return;
    }
    let raw = mean(state.raws);
    if raw <= 1.0 {
        od.status = "calibration: no light reaches the sensor";
        return;
    }

    // The error of the mean, and the drift, as ODs.
    let zero = zero_of(raw, od.true_od);
    let values = [];
    for x in state.raws { values.push(od_of([x], zero)); }
    let fit = fit_line(state.times, values);
    od.error = fit.error;
    od.drift = fit.drift;
    od.drifting = fit.p < DRIFT_P;
    if fit.error > od.max_error {
        od.status = "calibration: the readings are too noisy";
    } else if od.drifting || fit.drift.abs() > od.max_drift {
        od.status = "calibration: the readings are still drifting";
    } else if zero > ZERO_MAX {
        od.status = "calibration: too much light; check the medium and its OD";
    } else {
        od.zero = zero;
        od.calibrated = true;
        state.calibrating = false;
        od.status = "calibrated";
    }
}

// The legacy OD formula, the mean over the raw readings.
fn od_of(readings, zero) {
    let sum = 0.0;
    for raw in readings {
        if raw > 0.001 {
            let r = (zero / raw).ln() / LN10;
            sum += CAL_B * r + CAL_A * r * r;
        }
    }
    sum / readings.len()
}

// Its inverse: the zero for which `raw` reads as the OD `value`.
fn zero_of(raw, value) {
    let h = CAL_B / (2.0 * CAL_A);
    raw * 10.0 ** ((value / CAL_A + h * h).sqrt() - h)
}

// The sample standard deviation of `xs` (0 for fewer than 2).
fn sd(xs) {
    let n = xs.len();
    if n < 2 { return 0.0; }
    let m = mean(xs);
    let ss = 0.0;
    for x in xs { ss += (x - m) * (x - m); }
    (ss / (n - 1)).sqrt()
}

fn mean(xs) {
    let sum = 0.0;
    for x in xs { sum += x; }
    sum / xs.len()
}

// The standard error of the mean of `xs`, their drift per minute over the times
// `ts` (the slope of the fitted line), and the drift's p-value.
fn fit_line(ts, xs) {
    let n = xs.len();
    let x0 = mean(xs);
    let t0 = mean(ts);
    let sxx = 0.0;
    let stt = 0.0;
    let stx = 0.0;
    for k in 0..n {
        let x = xs[k] - x0;
        let t = ts[k] - t0;
        sxx += x * x;
        stt += t * t;
        stx += t * x;
    }
    let r = 0.0;
    if sxx > 0.0 { r = stx / (stt * sxx).sqrt(); }
    #{ error: (sxx / (n - 1) / n).sqrt(), drift: 60.0 * stx / stt, p: p_value(r, n - 2) }
}

// The two-sided p-value of the correlation `r` with `df` degrees of freedom: that of
// Student's t test of the slope, by the finite series for an integer `df`.
fn p_value(r, df) {
    let s = min(r.abs(), 1.0);
    let c = (1.0 - s * s).sqrt();
    let j = df % 2;
    let term = if j == 0 { 1.0 } else { c };
    let sum = 0.0;
    while j <= df - 2 {
        sum += term;
        j += 2;
        term *= c * c * (j - 1) / j;
    }
    if df % 2 == 0 { 1.0 - s * sum } else { 1.0 - (s.asin() + s * sum) * 2.0 / PI }
}
