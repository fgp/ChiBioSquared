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
// Nominal means "against `chemostat.flow`", which is a setting and may be wrong. Nothing
// here assumes it is right: kappa is the factor between it and the pump's real flow, and
// the implied real flow (`turbidostat.flow` = kappa * chemostat.flow) is published for
// whoever is willing to act on it, held inside the plausible range `chemostat.flow_min`
// to `flow_max` however far the filter wanders; `chemostat.dose_limit` is read as real ml through
// the same bounded kappa. Note what this cannot do: at steady state a dilution and a
// growth rate that cancel are indistinguishable, so kappa and mu are degenerate there
// and only the prior holds kappa in place. A dilution phase (the zigzag's) is what
// separates them, which is why it is the zigzag that acts on the estimate.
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
declare_variable("flow", #{ defaultvalue: 0.0, unit: "ml/s", record: true, label: "Pump flow (estimated)", group: "Pumps", precision: 3,
                        description: "the medium pump's real flow implied by the estimate: kappa times chemostat.flow" });
declare_variable("flow_learning", #{ defaultvalue: false, record: true, label: "Flow identifiable", group: "Regulation",
                        description: "whether this cycle's dilution says anything about the pump's real flow: it does only where the dilution rate changes" });
declare_variable("flow_var", #{ defaultvalue: 0.0, record: true, label: "Pump flow, variance", group: "Pumps", precision: 4,
                        description: "the filter's variance of kappa, as a fraction of the estimate squared: how far it is to be trusted" });
declare_variable("od_estimate", #{ defaultvalue: 0.0, unit: "OD", record: true, label: "OD (estimated)", group: "Regulation", plot: "OD", precision: 3 });

// The filter. x = [l, mu, kappa]; P is kept as a 3x3 array of rows.
const SIG_OD = 0.023;         // OD reading noise (OD units at the target; relative below).
                              // The device's one-step sd, docs/measurements/flowrate.tex.
const Q_MU = 0.0004;          // random walk of mu per cycle ((1/h)^2)
// How far this cycle's dilution rate must differ from the recent one before the reading
// says anything about kappa, as a fraction of the recent rate.
const VV_FRAC = 0.3;
const Q_KAPPA_REL = 0.02;     // random walk of kappa per cycle, as a fraction of it: a
                              // walk of fixed size would be a different thing at
                              // kappa = 0.26 than at kappa = 1
const KAPPA_MIN = 0.02;       // the filter's own guard; the plausible range is the zigzag's
const KAPPA_MAX = 20.0;
const Q_L = 1.0e-6;           // slack on l (model error)
const MU_MAX = 6.0;


persist.x = [];               // [l, mu, kappa], empty until the first reading
persist.flow_used = 0.0;      // the chemostat.flow kappa is measured against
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
state.vv_rate = 0.0;          // the recent dilution rate (of the vial, per minute)

fn handle_regulate(info) {
    release("chemostat.settled");
    let value = state.od;
    if value <= 0.0 { return; }
    let t = now();
    let dt = if state.last_time < 0.0 { chemostat.cycle * 60.0 } else { t - state.last_time };
    rebase_kappa();
    let v = state.dosed_v;
    state.dosed_v = 0.0;
    state.last_time = t;

    if persist.x.len() == 0 {
        start_filter(value);
    } else {
        // Is kappa identifiable from this reading? What a cycle observes of (mu, kappa)
        // is the one direction (dt, -v/V): a second, independent direction only comes
        // from a cycle whose dilution rate differs from the last ones. Hold the dilution
        // rate steady -- which is what a reactor at its target does -- and a growth rate
        // and a dilution that cancel look identical for ever. So kappa is learnt where
        // the dilution rate changes, which in practice is a zigzag's dilution leg, and
        // held fixed everywhere else.
        let vv = v / turbidostat.volume;
        let rate = if dt > 0.0 { vv * 60.0 / dt } else { 0.0 };
        let learning = (rate - state.vv_rate).abs() > VV_FRAC * max(state.vv_rate, 1.0e-4);
        state.vv_rate = 0.7 * state.vv_rate + 0.3 * rate;
        turbidostat.flow_learning = learning;
        predict(dt, v, learning);
        update(value, learning);
    }
    publish();

    // The rate that holds the OD, and the correction that brings it to the target.
    let x = persist.x;
    let hold_rate = x[1] * turbidostat.volume / (60.0 * x[2]);
    let err = x[0] - turbidostat.target.ln();        // > 0: above the target
    let corr = err * turbidostat.volume / (x[2] * turbidostat.horizon * chemostat.cycle);
    // What a cycle normally doses is settled elsewhere: by the set-point it is asked to
    // track, which the planning zigzag walks down at the rate it wants the dilution to
    // take. `chemostat.dose_limit` is the vial's spare headroom, and it binds only when something
    // asks for more than that at once. It is real ml, so the nominal request it allows is
    // that over kappa, with kappa held inside the pump's plausible flow range however far
    // the filter has wandered: a small kappa would otherwise raise the cap without bound.
    let k = clamp(x[2], chemostat.flow_min / persist.flow_used, chemostat.flow_max / persist.flow_used);
    let cap = chemostat.dose_limit / (k * chemostat.cycle);
    let rate = clamp(hold_rate + corr, 0.0, cap);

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
                  0.0, cap);
        if i < n { plan.push(r); }
    }
    state.plan = plan;

    chemostat.pump1_rate = rate;
    // The waste rule, in the chemostat's own terms: four times a short medium run,
    // twice a long one, plus the clearing run.
    let tm = rate * chemostat.cycle / chemostat.flow;
    chemostat.pump2_rate = if rate > 0.0 { (2.0 * tm + 2.0 * min(tm, 2.0) + 4.2) * chemostat.flow / chemostat.cycle } else { 0.0 };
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
    if persist.flow_used <= 0.0 { persist.flow_used = chemostat.flow; }
    persist.x = [value.ln(), 1.0, 1.0];
    persist.p = [[0.04, 0.0, 0.0], [0.0, 4.0, 0.0], [0.0, 0.0, 1.0]];
}

// l -> l + mu dt/3600 - kappa v / V; mu and kappa unchanged.
fn predict(dt, v, learning) {
    let x = persist.x;
    let vv = v / turbidostat.volume;
    x[0] += x[1] * dt / 3600.0 - x[2] * vv;
    persist.x = x;
    // F = [[1, dt/3600, -v/V], [0,1,0], [0,0,1]]
    let a = dt / 3600.0;
    let p = persist.p;
    let f = [[1.0, a, -vv], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    persist.p = add_q(mul(mul(f, p), transpose(f)), dt / (60.0 * chemostat.cycle), learning);
}

// A reading of the OD: h(x) = exp(l), measured with a noise of SIG_OD at the target and
// proportional above it (the OD curve's error grows with the reading).
fn update(value, learning) {
    let x = persist.x;
    let p = persist.p;
    let od_hat = x[0].exp();
    let sig = SIG_OD * max(1.0, value / max(turbidostat.target, 0.01));
    let r = sig * sig;
    // H = [od_hat, 0, 0]
    let s = p[0][0] * od_hat * od_hat + r;
    // Kappa is only moved by a reading that can see it. Held fixed otherwise, the
    // residual goes to the OD and the growth rate, which the reading does see.
    let k = [p[0][0] * od_hat / s, p[1][0] * od_hat / s, if learning { p[2][0] * od_hat / s } else { 0.0 }];
    let nu = value - od_hat;
    x[0] += k[0] * nu;
    x[1] = clamp(x[1] + k[1] * nu, 0.0, MU_MAX);
    x[2] = clamp(x[2] + k[2] * nu, KAPPA_MIN, KAPPA_MAX);
    persist.x = x;
    // P = (I - K H) P (I - K H)' + K R K'. The short form P -= K H P is only right for the
    // gain the filter would have chosen itself; here the kappa row of the gain is forced to
    // zero while kappa is held, and then the short form leaves P asymmetric, and leaves the
    // covariance between kappa and the OD untouched -- which predict keeps adding to, so it
    // grows without bound and the first reading that can see kappa moves it on a gain built
    // from an inflated cross term. This form is valid for any gain: with the optimal gain it
    // is the short form to the last bit, and with the kappa row held it keeps P symmetric
    // and shrinks that cross term by R/S each reading.
    let a = [];
    for i in 0..3 {
        let row = [];
        for j in 0..3 {
            row.push(if j == 0 { (if i == 0 { 1.0 } else { 0.0 }) - k[i] * od_hat }
                     else if i == j { 1.0 } else { 0.0 });
        }
        a.push(row);
    }
    let np = mul(mul(a, p), transpose(a));
    for i in 0..3 {
        for j in 0..3 { np[i][j] += k[i] * r * k[j]; }
    }
    // Symmetry is exact on paper; keep it so in arithmetic too.
    for i in 0..3 {
        for j in (i + 1)..3 {
            let m = 0.5 * (np[i][j] + np[j][i]);
            np[i][j] = m;
            np[j][i] = m;
        }
    }
    persist.p = np;
}

fn publish() {
    turbidostat.od_estimate = persist.x[0].exp();
    turbidostat.growth_rate = persist.x[1];
    turbidostat.flow_factor = persist.x[2];
    // Published already inside the plausible range: whoever acts on it should not have
    // to know how a pump can behave, and the filter is the only thing here that
    // estimates the flow at all.
    turbidostat.flow = clamp(persist.x[2] * persist.flow_used, chemostat.flow_min, chemostat.flow_max);
    turbidostat.flow_var = persist.p[2][2] / (persist.x[2] * persist.x[2]);
}

// kappa is a factor on whatever chemostat.flow was in force. If that setting changes
// (the zigzag acts on the estimate), rescale kappa so the real flow it implies stays
// where the filter had it, and rescale its variance with it.
fn rebase_kappa() {
    let f = chemostat.flow;
    if persist.flow_used <= 0.0 { persist.flow_used = f; return; }
    if f == persist.flow_used { return; }
    let r = persist.flow_used / f;
    // A dose already commanded was timed against the old setting: in nominal ml of the
    // new one it is that much larger.
    state.dosed_v /= r;
    if persist.x.len() > 0 {
        persist.x[2] *= r;
        persist.p[2][2] *= r * r;
        persist.p[0][2] *= r;
        persist.p[2][0] *= r;
        persist.p[1][2] *= r;
        persist.p[2][1] *= r;
    }
    persist.flow_used = f;
}

fn add_q(p, cycles, learning) {
    p[0][0] += Q_L * cycles;
    p[1][1] += Q_MU * cycles;
    // Only while kappa is being learnt. A random walk on a state the readings cannot see
    // is a licence to wander: the growth rate would drift to cancel it and both would run
    // away, each explaining the other.
    if learning {
        let q = Q_KAPPA_REL * persist.x[2];
        p[2][2] += q * q * cycles;
    }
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
