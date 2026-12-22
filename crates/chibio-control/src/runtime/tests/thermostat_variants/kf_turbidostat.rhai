// kf_turbidostat.rhai (proposal, docs/thermostat-v2/report.tex section 6): a turbidostat
// that estimates the culture instead of reacting to it, and publishes the dilutions it
// plans, so that the thermostat can heat before the medium arrives.
//
// The state, per cycle of the chemostat:
//
//     l = ln OD,  mu = growth rate (1/h),  kappa = ml really delivered per nominal ml
//
//     l  -> l + mu dt / 3600 - kappa v / V      v: the nominal volume dosed (ml)
//     mu -> mu,  kappa -> kappa                 both random walks
//
// A reading of the OD updates all three (an extended Kalman filter): the growth between
// two doses identifies mu, the drop at a dose identifies kappa. Legacy's PI controller
// never learns either; it only reacts, so every dose is a step the thermostat cannot
// see coming.
//
// The plan. With the culture known, the rate that holds the OD is r* = mu V / (60 kappa)
// nominal ml/min. The controller asks for r* plus what it takes to bring the OD back to
// the target over `horizon` cycles, and publishes the rates it expects to ask for in the
// next `plan_cycles` cycles (`chemostat.pump1_plan`). Those are forecasts: a new reading
// revises them, but only by as much as the reading moved the estimate.
//
// The chemostat's medium ramp (`pump1_smoothing`) spreads each request over N cycles,
// which the plan accounts for without knowing: it plans the requests, and the chemostat's
// ramp and the thermostat's inverse filter do the rest.

describe(#{ title: "Turbidostat (Kalman)", standard: false,
            description: "Keeps the OD at the target, estimating growth and the pump's real flow, and plans its dilutions ahead." });
needs(["chemostat", "od"]);
own(["chemostat.pump1_rate", "chemostat.pump2_rate", "chemostat.pump1_plan"]);

declare_variable("target", #{ direction: "bidirectional", defaultvalue: 0.5, min: 0.01, max: 10.0, unit: "OD", record: true, label: "OD target", plot: "OD", overview: true, group: "Regulation", step: 0.05, precision: 3 });
declare_variable("volume", #{ direction: "input", defaultvalue: 20.0, min: 1.0, max: 50.0, unit: "ml", label: "Culture volume", group: "Regulation" });
declare_variable("dose_limit", #{ direction: "input", defaultvalue: 5.0, min: 0.0, max: 5.0, unit: "ml", label: "Dose limit", group: "Regulation", step: 0.1, precision: 2,
                        description: "the most medium pumped per cycle" });
declare_variable("horizon", #{ direction: "input", defaultvalue: 3.0, min: 1.0, max: 20.0, unit: "cycles", label: "Correction horizon", group: "Regulation", precision: 1,
                        description: "an OD off the target is brought back over this many cycles" });
declare_variable("plan_cycles", #{ direction: "input", defaultvalue: 3, min: 0, max: 10, label: "Planned cycles", group: "Regulation",
                        description: "how many cycles of coming rates to publish in chemostat.pump1_plan (0: none)" });
// Written by whoever sets the target ahead of time (the planning zigzag): the OD targets
// of the coming cycles. The planner doses against them, so a dilution phase announced
// before it starts reaches chemostat.pump1_plan, and from there the thermostat.
// Where its own plan takes the culture: the OD predicted for each of the coming cycles
// (comma-separated). Whoever sets the set-points reads it to see when the OD will reach a
// threshold, instead of keeping a model of the culture of its own.
declare_variable("od_forecast", #{ defaultvalue: "", record: true, label: "OD forecast", group: "Regulation",
                        description: "the OD predicted for the coming cycles under the current plan (comma-separated)" });
declare_variable("forecast_cycles", #{ direction: "input", defaultvalue: 12, min: 0, max: 60, label: "Forecast cycles", group: "Regulation",
                        description: "how many cycles of predicted OD to publish in od_forecast (the rate plan itself is plan_cycles long)" });
declare_variable("od_plan", #{ direction: "bidirectional", defaultvalue: "", label: "OD target plan", group: "Regulation",
                        description: "the OD targets expected in the cycles after this one (comma-separated; empty: the target stays)" });
declare_variable("growth_rate", #{ defaultvalue: 0.0, unit: "1/h", record: true, label: "Growth rate (estimated)", group: "Regulation", plot: "Growth", precision: 3 });
declare_variable("flow_factor", #{ defaultvalue: 1.0, record: true, label: "Pump factor (estimated)", group: "Regulation", precision: 3,
                        description: "the medium really delivered per nominal ml" });
declare_variable("od_estimate", #{ defaultvalue: 0.0, unit: "OD", record: true, label: "OD (estimated)", group: "Regulation", plot: "OD", precision: 3 });

// The filter. x = [l, mu, kappa]; P is kept as a 3x3 array of rows.
const SIG_OD = 0.01;          // OD reading noise (OD units at the target; relative below)
const Q_MU = 0.0004;          // random walk of mu per cycle ((1/h)^2)
const Q_KAPPA = 0.0004;       // random walk of kappa per cycle
const Q_L = 1.0e-6;           // slack on l (model error)
const MU_MAX = 6.0;
const KAPPA_MIN = 0.05;
const KAPPA_MAX = 4.0;

persist.x = [];               // [l, mu, kappa], empty until the first reading
persist.p = [];
state.last_time = -1.0;
state.dosed_v = 0.0;          // the nominal volume dosed since the last reading
state.plan = [];              // the rates planned for the coming cycles (ml/min)

on(event("chemostat.settled"), "handle_settled");
on(updated("od.value"), "handle_od");
on(released("od_updated"), "handle_regulate");
on(event("chemostat.pumping"), "handle_pumping");

// As in std/turbidostat.rhai: a new reading goes out as a condition, so that scripts
// which adjust the target for it (the zigzag) run first.
declare_condition("od_updated");

fn handle_settled(info) {
    chemostat.pump1_rate = 0.0;
    chemostat.pump2_rate = 0.0;
    if od.calibrated { hold("chemostat.settled", 10.0); }
}

// What the chemostat really doses this cycle (its ramp spreads the requests).
fn handle_pumping(info) {
    state.dosed_v += chemostat.pump1_dosed * chemostat.cycle;
}

fn handle_od(info, value) {
    if is_held("od_updated") {
        release("chemostat.settled");
        return;
    }
    state.od = value;
    emit("od_updated", value);
}

state.od = 0.0;

fn handle_regulate(info) {
    release("chemostat.settled");
    let value = state.od;
    if value <= 0.0 { return; }
    let t = now();
    let dt = if state.last_time < 0.0 { chemostat.cycle * 60.0 } else { t - state.last_time };
    let v = state.dosed_v;
    state.dosed_v = 0.0;
    state.last_time = t;

    if persist.x.len() == 0 {
        start_filter(value);
    } else {
        predict(dt, v);
        update(value);
    }
    publish();

    // The rate that holds the OD, and the correction that brings it to the target.
    let x = persist.x;
    let hold_rate = x[1] * turbidostat.volume / (60.0 * x[2]);
    let err = x[0] - turbidostat.target.ln();        // > 0: above the target
    let corr = err * turbidostat.volume / (x[2] * turbidostat.horizon * chemostat.cycle);
    let rate = clamp(hold_rate + corr, 0.0, turbidostat.dose_limit / chemostat.cycle);

    // The plan: the same law applied to the estimate rolled forward, with the rate just
    // asked for taking effect (the chemostat's ramp is not modelled here; it only
    // smooths what we ask for).
    // The targets of the coming cycles, if somebody announced them.
    let targets = [];
    let announced = turbidostat.od_plan;     // a copy: a method call on the variable writes it back
    if announced != "" {
        try {
            for t in announced.split(",") {
                let v = parse_float(t);
                if v > 0.0 { targets.push(v); }
            }
        } catch (e) {
            targets = [];                    // not a list of numbers: as if there were none
        }
    }
    let plan = [];
    let ods = [];
    let l = x[0];
    let n = turbidostat.plan_cycles;
    // The forecast runs further than the rate plan: whoever sets the set-points needs to
    // see a threshold coming, which can be many cycles off.
    let far = max(n, turbidostat.forecast_cycles);
    let r = rate;
    for i in 0..far {
        l += x[1] * chemostat.cycle / 60.0 - x[2] * r * chemostat.cycle / turbidostat.volume;
        ods.push(l.exp());
        let tgt = if i < targets.len() { targets[i] } else if targets.len() > 0 { targets[targets.len() - 1] } else { turbidostat.target };
        let e = l - tgt.ln();
        r = clamp(x[1] * turbidostat.volume / (60.0 * x[2]) + e * turbidostat.volume / (x[2] * turbidostat.horizon * chemostat.cycle),
                  0.0, turbidostat.dose_limit / chemostat.cycle);
        if i < n { plan.push(r); }
    }
    state.plan = plan;

    chemostat.pump1_rate = rate;
    chemostat.pump2_rate = if rate > 0.0 { 4.0 * rate + 4.2 * chemostat.flow / chemostat.cycle } else { 0.0 };
    let text = "";
    for i in 0..plan.len() {
        if i > 0 { text += ","; }
        text += `${(plan[i] * 1000.0).round() / 1000.0}`;
    }
    chemostat.pump1_plan = text;
    let fc = "";
    for i in 0..ods.len() {
        if i > 0 { fc += ","; }
        fc += `${(ods[i] * 10000.0).round() / 10000.0}`;
    }
    turbidostat.od_forecast = fc;
}

fn start_filter(value) {
    persist.x = [value.ln(), 1.0, 1.0];
    persist.p = [[0.04, 0.0, 0.0], [0.0, 4.0, 0.0], [0.0, 0.0, 1.0]];
}

// l -> l + mu dt/3600 - kappa v / V; mu and kappa unchanged.
fn predict(dt, v) {
    let x = persist.x;
    let vv = v / turbidostat.volume;
    x[0] += x[1] * dt / 3600.0 - x[2] * vv;
    persist.x = x;
    // F = [[1, dt/3600, -v/V], [0,1,0], [0,0,1]]
    let a = dt / 3600.0;
    let p = persist.p;
    let f = [[1.0, a, -vv], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    persist.p = add_q(mul(mul(f, p), transpose(f)), dt / (60.0 * chemostat.cycle));
}

// A reading of the OD: h(x) = exp(l), measured with a noise of SIG_OD at the target and
// proportional above it (the OD curve's error grows with the reading).
fn update(value) {
    let x = persist.x;
    let p = persist.p;
    let od_hat = x[0].exp();
    let sig = SIG_OD * max(1.0, value / max(turbidostat.target, 0.01));
    let r = sig * sig;
    // H = [od_hat, 0, 0]
    let s = p[0][0] * od_hat * od_hat + r;
    let k = [p[0][0] * od_hat / s, p[1][0] * od_hat / s, p[2][0] * od_hat / s];
    let nu = value - od_hat;
    x[0] += k[0] * nu;
    x[1] = clamp(x[1] + k[1] * nu, 0.0, MU_MAX);
    x[2] = clamp(x[2] + k[2] * nu, KAPPA_MIN, KAPPA_MAX);
    persist.x = x;
    // P -= K H P
    let np = [];
    for i in 0..3 {
        let row = [];
        for j in 0..3 { row.push(p[i][j] - k[i] * od_hat * p[0][j]); }
        np.push(row);
    }
    persist.p = np;
}

fn publish() {
    turbidostat.od_estimate = persist.x[0].exp();
    turbidostat.growth_rate = persist.x[1];
    turbidostat.flow_factor = persist.x[2];
}

fn add_q(p, cycles) {
    p[0][0] += Q_L * cycles;
    p[1][1] += Q_MU * cycles;
    p[2][2] += Q_KAPPA * cycles;
    p
}

fn mul(a, b) {
    let out = [];
    for i in 0..3 {
        let row = [];
        for j in 0..3 {
            let v = 0.0;
            for k in 0..3 { v += a[i][k] * b[k][j]; }
            row.push(v);
        }
        out.push(row);
    }
    out
}

fn transpose(a) {
    let out = [];
    for i in 0..3 {
        let row = [];
        for j in 0..3 { row.push(a[j][i]); }
        out.push(row);
    }
    out
}
