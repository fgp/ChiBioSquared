// kf_turbidostat.rhai (proposal, docs/thermostat-v2/report.tex section 6): a turbidostat
// that estimates the culture instead of reacting to it, and publishes the dilutions it
// plans, so that the thermostat can heat before the medium arrives.
//
// The state, per cycle of the chemostat:
//
//     l = ln OD,  mu = growth rate (1/h),  beta = dilution per second of the pump
//
//     l  -> l + mu dt / 3600 - beta v           v: how long the medium pump ran (s)
//     mu -> mu,  beta -> beta                   both random walks
//
// Nothing here is in millilitres, and nothing reads `chemostat.flow`. The pump is known
// only by what a second of it does to the culture, which is what `beta` is and what the
// readings can actually see. For the user, `turbidostat.flow` reports beta times the
// culture volume in ml/s, which is a flow and comparable with a measurement; nothing in
// the loop acts on that number. Nor does the dose limit need it: the limit is pump
// seconds, so it binds whatever beta is doing.
//
// Note what this cannot do: at steady state a dilution and a growth rate that cancel are
// indistinguishable, so beta and mu are degenerate there. Rather than let them drift
// apart on noise, beta is learnt only where the commanded run exceeds C_MIN times the run
// that would hold the OD -- which only a zigzag's dilution leg does -- and held fixed
// otherwise, where the residual goes to mu and the OD, which the readings do see. Note the
// gate's limits, measured in docs/thermostat-v2: it still selects cycles after a high
// reading, so beta comes out biased high in proportion to how often it opens; and the
// default dose limit allows c at most about 1.9, so with a correct beta the gate is
// marginal. What this filter identifies is mu; beta it only bounds.
//
// A reading of the OD updates the state (an extended Kalman filter): the growth between
// two doses identifies mu, the drop at a dose identifies beta. Legacy's PI controller
// never learns either; it only reacts, so every dose is a step the thermostat cannot
// see coming.
//
// The plan. With the culture known, the run that holds the OD is r* = mu cycle / (60
// beta) seconds. The controller asks for r* plus what it takes to bring the OD back to
// the target over `horizon` cycles, and publishes the runs it expects to ask for in the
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
declare_variable("dilution_rate", #{ defaultvalue: 0.0, unit: "1/s", record: true, label: "Dilution per pump second", group: "Regulation", precision: 4,
                        description: "beta: the log OD removed by one second of the medium pump. This is what the filter learns" });
declare_variable("flow", #{ defaultvalue: 0.0, unit: "ml/s", record: true, label: "Pump flow (estimated)", group: "Pumps", precision: 3,
                        description: "what beta says the medium pump delivers, for comparison with a measurement: beta times the culture volume. Nothing acts on it" });
declare_variable("flow_learning", #{ defaultvalue: false, record: true, label: "Flow identifiable", group: "Regulation",
                        description: "whether this cycle says anything about the pump: it does only where the run exceeds twice the run that would hold the OD" });
declare_variable("flow_var", #{ defaultvalue: 0.0, record: true, label: "Pump flow, variance", group: "Pumps", precision: 4,
                        description: "the filter's variance of beta, as a fraction of the estimate squared: how far it is to be trusted" });
declare_variable("od_estimate", #{ defaultvalue: 0.0, unit: "OD", record: true, label: "OD (estimated)", group: "Regulation", plot: "OD", precision: 3 });

// The filter. x = [l, mu, beta]; P is kept as a 3x3 array of rows.
const SIG_OD = 0.023;         // OD reading noise (OD units at the target; relative below).
                              // The device's one-step sd, docs/measurements/flowrate.tex.
const Q_MU = 0.0004;          // random walk of mu per cycle ((1/h)^2)
// How long after the set-point last moved the reactor still counts as zigzagging. One
// period is well under this; a reactor held at a set-point leaves it behind at once.
// How far above the run that merely holds the OD a cycle must dose before its reading
// is allowed to move beta. Beta inherits the growth rate's relative error divided by
// this (see the gate), so 2 halves it; larger is more accurate and learns less often.
const C_MIN = 2.0;
// The most one reading may move beta, as a fraction of it.
const BETA_STEP = 0.05;
const Q_KAPPA_REL = 0.02;     // random walk of beta per cycle, as a fraction of it: a
                              // walk of fixed size would be a different thing at a slow
                              // pump than at a fast one
const Q_L = 1.0e-6;           // slack on l (model error)
const MU_MAX = 6.0;


persist.x = [];               // [l, mu, beta], empty until the first reading
persist.p = [];
state.last_time = -1.0;
state.dosed_v = 0.0;          // how long the medium pump ran since the last reading (s)
state.plan = [];              // the runs planned for the coming cycles (s)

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

// How long the medium pump really runs this cycle (the chemostat's ramp spreads the
// requests, and its dose limit may cut them).
fn handle_pumping(info) {
    state.dosed_v += chemostat.pump1_dosed;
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
        // Which of (mu, beta) does a reading say anything about? Over a stretch where
        // both are constant the OD falls per cycle by mu*dt/3600 - beta*v, and that is
        // all a reading sees of the pair. Solving for beta and perturbing mu gives
        //
        //     d(beta) = d(mu) * (dt/3600) / v
        //
        // so write r for the run that exactly holds the OD -- mu*dt/(3600*beta), the same
        // `hold_rate` the control law uses below -- and c for v/r. Then
        //
        //     d(beta)/beta = (d(mu)/mu) / c
        //
        // Beta inherits the growth rate's relative error, divided by how hard the cycle
        // dosed relative to merely holding. A leg of constant dilution therefore measures
        // beta perfectly well, as long as it dilutes hard: what it cannot do is measure
        // it from nothing, and holding the OD is exactly c = 1, where beta inherits all
        // of mu's error and learns nothing of its own. That is plain turbidostat
        // operation, by the definition of holding.
        //
        // The gate tests c, and must form it from the filter's own beta. The alternative
        // is to read the dosing's share off the OD's fall, which needs no belief about the
        // pump -- but gating on a noisy number selects the noise: the cycles that happen
        // to read low are the ones let through, and beta takes the credit for them.
        // Judging a window of cycles rather than one blunts that and does not cure it,
        // because a loop that doses the same run every cycle never separates the pair at
        // all, however far the OD falls -- a faster culture and a stronger pump fit it
        // equally well, and the two then ratchet up together. Both were measured; both
        // ran away where this does not.
        //
        // Forming c from beta costs one thing, recorded with the limitations: a beta
        // believed too low asks for a run longer than the dose limit allows, so it never
        // concludes that it dosed hard, and stays low. The estimate can be brought down
        // but not up past the limit, which is why the bounds it is seeded from matter.
        //
        // So beta is learnt only while c exceeds C_MIN, and mu whenever beta is not. The
        // state that is held gets no process noise and a zero in its row of the Kalman
        // gain. A random walk on a state the readings barely see is a licence to wander:
        // the other state drifts to cancel it, and both run away, each explaining the
        // other. The gate is on the dosing, not on the mode: v = 0 fails it outright,
        // holding the OD is exactly c = 1 and fails it, and a band too narrow to drive c
        // above the threshold simply never learns beta -- it stays where it was seeded.
        let xp = persist.x;
        let hold = if xp[2] > 0.0 { xp[1] * dt / (3600.0 * xp[2]) } else { 0.0 };
        let learn_beta = v > 0.0 && v > C_MIN * max(hold, 0.0);
        turbidostat.flow_learning = learn_beta;
        predict(dt, v, learn_beta);
        update(value, learn_beta);
    }
    publish();

    // The run that holds the OD, and the correction that brings it to the target.
    let x = persist.x;
    let hold_rate = x[1] * chemostat.cycle / (60.0 * x[2]);
    let err = x[0] - turbidostat.target.ln();        // > 0: above the target
    let corr = err / (x[2] * turbidostat.horizon);
    // What a cycle normally doses is settled elsewhere: by the set-point it is asked to
    // track, which the planning zigzag walks down at the rate it wants the dilution to
    // take. `chemostat.dose_limit` binds only when something asks for more than that at
    // once. It is pump seconds and so is the request, so no estimate stands between the
    // two: the cap is the same whatever the filter believes about the pump. The
    // chemostat enforces it as well; it is applied here so that the published plan says
    // what will really be pumped.
    let cap = chemostat.dose_limit;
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
        l += x[1] * chemostat.cycle / 60.0 - x[2] * r;
        ods.push(l.exp());
        let tgt = if i < targets.len() { targets[i] } else if targets.len() > 0 { targets[targets.len() - 1] } else { turbidostat.target };
        let e = l - tgt.ln();
        r = clamp(x[1] * chemostat.cycle / (60.0 * x[2]) + e / (x[2] * turbidostat.horizon), 0.0, cap);
        if i < n { plan.push(r); }
    }
    state.plan = plan;

    chemostat.pump1_rate = rate;
    // The waste rule, in the chemostat's own terms: four times a short medium run,
    // twice a long one, plus the clearing run.
    chemostat.pump2_rate = if rate > 0.0 { 2.0 * rate + 2.0 * min(rate, 2.0) + 4.2 } else { 0.0 };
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

// beta starts in the middle of the range the user says the pump lies in, on a log scale
// because it is a scale: with the defaults (0.4 to 4 ml/s) that is 1.26 ml/s. Its prior
// sd is a factor of about 2.5, which spans the range. There is no flow setting to start
// from, and there should not be: a single number the user believes is what this filter
// exists to replace.
fn start_filter(value) {
    let b = (chemostat.flow_min * chemostat.flow_max).sqrt() / turbidostat.volume;
    persist.x = [value.ln(), 1.0, b];
    persist.p = [[0.04, 0.0, 0.0], [0.0, 4.0, 0.0], [0.0, 0.0, b * b]];
}

// l -> l + mu dt/3600 - beta v; mu and beta unchanged.
fn predict(dt, v, learn_beta) {
    let x = persist.x;
    let vv = v;
    x[0] += x[1] * dt / 3600.0 - x[2] * vv;
    persist.x = x;
    // F = [[1, dt/3600, -v], [0,1,0], [0,0,1]]
    let a = dt / 3600.0;
    let p = persist.p;
    let f = [[1.0, a, -vv], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    persist.p = add_q(mul(mul(f, p), transpose(f)), dt / (60.0 * chemostat.cycle), learn_beta);
}

// A reading of the OD: h(x) = exp(l), measured with a noise of SIG_OD at the target and
// proportional above it (the OD curve's error grows with the reading).
fn update(value, learn_beta) {
    let x = persist.x;
    let p = persist.p;
    let od_hat = x[0].exp();
    let sig = SIG_OD * max(1.0, value / max(turbidostat.target, 0.01));
    let r = sig * sig;
    // H = [od_hat, 0, 0]
    let s = p[0][0] * od_hat * od_hat + r;
    // beta is only moved by a reading that can see it. Held fixed otherwise, the
    // residual goes to the OD and the growth rate, which the reading does see.
    let k = [p[0][0] * od_hat / s,
             if learn_beta { 0.0 } else { p[1][0] * od_hat / s },
             if learn_beta { p[2][0] * od_hat / s } else { 0.0 }];
    let nu = value - od_hat;
    x[0] += k[0] * nu;
    x[1] = clamp(x[1] + k[1] * nu, 0.0, MU_MAX);
    // No single reading is decisive about beta. While it is held its variance does not
    // shrink, so the first reading after a long hold meets a gain built on hours-old
    // ignorance and can throw beta across its whole range on one noisy point. The gate
    // says which readings carry information; this says no one of them carries all of it.
    let step = clamp(k[2] * nu, -BETA_STEP * x[2], BETA_STEP * x[2]);
    x[2] = clamp(x[2] + step, chemostat.flow_min / turbidostat.volume, chemostat.flow_max / turbidostat.volume);
    persist.x = x;
    // P = (I - K H) P (I - K H)' + K R K'. The short form P -= K H P is only right for the
    // gain the filter would have chosen itself; here the beta row of the gain is forced to
    // zero while beta is held, and then the short form leaves P asymmetric, and leaves the
    // covariance between beta and the OD untouched -- which predict keeps adding to, so it
    // grows without bound and the first reading that can see beta moves it on a gain built
    // from an inflated cross term. This form is valid for any gain: with the optimal gain it
    // is the short form to the last bit, and with the beta row held it keeps P symmetric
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
    turbidostat.dilution_rate = persist.x[2];
    // What beta says the pump delivers, for the user to hold against a measurement.
    // Nothing in the loop reads it.
    turbidostat.flow = persist.x[2] * turbidostat.volume;
    turbidostat.flow_var = persist.p[2][2] / (persist.x[2] * persist.x[2]);
}

fn add_q(p, cycles, learn_beta) {
    p[0][0] += Q_L * cycles;
    // Each walks only where it is being learnt (see the gate above).
    if learn_beta {
        let q = Q_KAPPA_REL * persist.x[2];
        p[2][2] += q * q * cycles;
    } else {
        p[1][1] += Q_MU * cycles;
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
