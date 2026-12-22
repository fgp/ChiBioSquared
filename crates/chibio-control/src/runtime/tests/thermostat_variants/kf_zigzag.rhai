// kf_zigzag.rhai (proposal, docs/thermostat-v2/report.tex): the zigzag, announcing its
// coming OD set-points instead of only moving the current one.
//
// The OD set-point gets the same interface as the medium rate: the value now
// (`turbidostat.target`) and the values planned for the cycles after this one
// (`turbidostat.od_plan`). The turbidostat regulates against that plan when it works out
// the rates it will ask for, those go into `chemostat.pump1_plan`, and the thermostat
// reads the dose rate one heater lag ahead out of that. So a dilution phase announced
// here reaches the heater before its first dose, through two controllers that each only
// pass on what they plan to do.
//
// The zigzag keeps no model of the culture at all. The turbidostat publishes where its
// own plan takes the OD (`turbidostat.od_forecast`); the zigzag looks for the cycle at
// which that forecast crosses the top of the band, and marks the switch there in the
// set-points it plans. Where a dilution phase ends needs no marking: the plan says `low`
// to the end of the horizon, and the turbidostat's planned rates fall away by themselves
// as its forecast reaches the set-point, so the thermostat sees the train end without
// anybody predicting it. The switch back to growth then happens when the OD arrives, and
// being late with it costs nothing -- the doses have already stopped.
//
// What is worth announcing is the other switch, where a dilution phase begins: that is
// where the train starts, and that is what the thermostat needs warning of. Announcing is
// only worth something if it is kept, so the announcement also carries a prediction of
// the OD, which makes "the culture is not where we said" measurable. The plan is dropped
// only when the forecast was catastrophically wrong: the reading must miss its prediction
// both by more than `surprise_od` in OD and by more than `surprise` times the scale of
// the script's own recent errors. Either test alone would fire too readily -- a tight
// culture shrinks the scale until a harmless miss looks significant, and a fixed absolute
// bound alone would fire on a noisy sensor. The comparison is the raw reading against the
// turbidostat's filtered forecast, so the scale it learns already includes the sensor's
// own noise. Reaching the threshold a cycle early, or not quite reaching it, changes
// nothing.

describe(#{ title: "Zigzag (planning)", standard: false,
            description: "Lets the OD rise and fall around the target to measure the growth rate, and says in advance when it will switch." });
needs(["od", "turbidostat", "chemostat"]);
own(["turbidostat.target", "turbidostat.od_plan", "chemostat.flow"]);

declare_variable("target", #{ direction: "input", defaultvalue: 0.5, min: 0.01, max: 5.0, unit: "OD", label: "OD target", group: "Zigzag", step: 0.05, precision: 3 });
declare_variable("width",  #{ direction: "input", defaultvalue: 0.04, min: 0.0, max: 1.0, unit: "OD", label: "Width", group: "Zigzag", step: 0.01, precision: 3,
                        description: "how far the OD goes above and below the target" });
declare_variable("surprise", #{ direction: "input", defaultvalue: 4.0, min: 1.0, max: 20.0, label: "Surprise", group: "Zigzag", precision: 1,
                        description: "how many times its usual prediction error a reading must miss by before an announced switch is dropped" });
declare_variable("surprise_od", #{ direction: "input", defaultvalue: 0.05, min: 0.0, max: 2.0, unit: "OD", label: "Surprise (OD)", group: "Zigzag", step: 0.01, precision: 3,
                        description: "and by how much OD it must miss: both tests must fire" });
declare_variable("plan_cycles", #{ direction: "input", defaultvalue: 6, min: 0, max: 20, label: "Planned cycles", group: "Zigzag",
                        description: "how many cycles of coming OD set-points to publish in turbidostat.od_plan" });
declare_variable("dilution_share", #{ direction: "input", defaultvalue: 0.35, min: 0.05, max: 0.9, label: "Dilution share", group: "Zigzag", step: 0.05, precision: 2,
                        description: "the fraction of a zigzag period the dilution is to take. It sets the dose, so it is the handle on the thermal step: diluting over a third of the period asks for three times the growth rate in medium" });
declare_variable("dose_min", #{ direction: "input", defaultvalue: 0.2, min: 0.05, max: 2.0, unit: "ml", label: "Smallest dose", group: "Zigzag", step: 0.05, precision: 2,
                        description: "the descent is never made so gentle that a cycle's dose falls below this: a pump run much under 0.2 s cannot be placed accurately" });
declare_variable("learn_flow", #{ direction: "input", defaultvalue: true, label: "Learn the pump flow", group: "Pumps",
                        description: "adopt the turbidostat's estimate of the medium pump's flow into chemostat.flow, within the bounds" });
declare_variable("growth_rate", #{ defaultvalue: 2.0, unit: "1/h", record: true, label: "Growth rate", group: "Growth", plot: "Growth rate", precision: 3 });
declare_variable("switches", #{ defaultvalue: 0, record: true, label: "Switches", group: "Zigzag",
                        description: "how often it has changed between growing and diluting" });
declare_variable("retractions", #{ defaultvalue: 0, record: true, label: "Retractions", group: "Zigzag",
                        description: "how often a reading was surprising enough to drop the announced switch" });

// How far the adopted flow may move in one step, as a fraction of what is in force: the
// estimate after one dilution phase is informative, not exact, so it is approached.
const FLOW_STEP = 0.25;
// The filter's variance of kappa (relative to kappa^2) above which its estimate says
// nothing yet: a flat prior is 1.0, and a dilution phase brings it far below this.
const FLOW_VAR_MAX = 0.02;

// A set-point this far above the band stops the turbidostat dosing (as in legacy).
const ABOVE = 0.15;
// The smallest prediction error worth believing in (ln OD): the OD reading's own noise.
// Without it a quiet stretch would shrink the scale until anything looked surprising.
const RESID_MIN = 0.05;
// However well the plan is going, the culture does not leave this band (in widths): a
// guard for the hardware, set far enough out that a working plan never reaches it.
const RUNAWAY = 2.0;

state.growing = true;
state.readings = 0;
state.switched = 0;                      // the reading at which `growing` last changed
state.last_od = 0.0;
state.last_time = -1.0;
state.left = -1;                         // cycles until the announced dilution (< 0: none)
state.dil_ln = 0.0;                      // the dilution set-point, in ln OD, as it descends
state.pred_ln = 0.0;                     // ln OD this reading was predicted to be
state.have_pred = false;
state.resid = RESID_MIN;                 // how far readings usually land from the prediction

on(event("turbidostat.od_updated"), "handle_od");

// Where the turbidostat's plan takes the OD. It was worked out last cycle, after this
// script ran (regulation waits for `od_updated` to be released), so entry 0 is the
// prediction for the reading in hand and entry j the one j cycles after it.
fn forecast() {
    let text = turbidostat.od_forecast;      // a copy: a method call on the variable writes it back
    let v = [];
    if text != "" {
        try {
            for t in text.split(",") {
                let od = parse_float(t);
                if od > 0.0 { v.push(od); }
            }
        } catch (e) {
            v = [];
        }
    }
    v
}

fn handle_od(info, value) {
    if value <= 0.0 { return; }
    let last = if state.last_time >= 0.0 { state.last_od } else { value };
    let dt = now() - state.last_time;
    state.readings += 1;
    state.last_od = value;
    state.last_time = now();

    let low = max(zigzag.target - zigzag.width, 0.01);
    let high = zigzag.target + zigzag.width;
    let fc = forecast();

    // The growth rate, from the growth phase only (there the pump does not enter), and
    // not right after a switch: the medium pumped last may still be mixing in.
    if state.growing && state.readings > 6 && state.readings - state.switched > 5 && last > 0.0 && dt > 0.0 {
        let growth = (value / last).ln() * 3600.0 / dt;
        zigzag.growth_rate = 0.95 * zigzag.growth_rate + 0.05 * growth;
    }

    // Is the culture where the announcement said it would be? Only the growth phase
    // predicts, so only it can be surprised.
    let surprising = false;
    if state.have_pred && state.readings > 3 {
        let err = (value.ln() - state.pred_ln).abs();
        surprising = (value - state.pred_ln.exp()).abs() > zigzag.surprise_od
                  && err > zigzag.surprise * max(state.resid, RESID_MIN);
        state.resid = 0.9 * state.resid + 0.1 * err;
    }
    state.have_pred = false;

    if state.growing {
        // Dilute at the announced cycle, whether or not the OD has quite arrived ...
        let switching = state.left == 0;
        let runaway = value > high + RUNAWAY * zigzag.width;
        // ... unless the reading cannot be explained, or the culture has run away.
        if !switching && (surprising || runaway) {
            zigzag.retractions += 1;
            if value >= high { switching = true; } else { state.left = -1; }
        }
        if switching {
            state.growing = false;
            // The descent starts where the culture is, not at the top of the band.
            state.dil_ln = max(value, high).ln();
            state.switched = state.readings;
            state.left = -1;
            zigzag.switches += 1;
        } else if state.left > 0 {
            state.left -= 1;
        }
    } else if value <= low {
        // A dilution phase has just ended, which is the only stretch in which the pump's
        // flow is identifiable at all: at steady state a dilution and a growth rate that
        // cancel look the same, so the estimate there only drifts on its prior. So this
        // is where the estimate is worth acting on, once per phase, and nowhere else.
        adopt_flow();
        // Back to growing once the culture has arrived. Nothing is announced: the doses
        // have already stopped, so finding out a cycle late costs nothing.
        state.growing = true;
        state.dil_ln = high.ln();
        state.switched = state.readings;
        state.left = -1;
        zigzag.switches += 1;
    }

    // When will the growth phase end? The cycle at which the turbidostat's forecast
    // crosses the top of the band. A dilution phase gets no announcement at all.
    if state.growing && state.left < 0 { state.left = cycles_to_high(fc, high); }

    // The set-point now, and the ones the coming cycles will see: while the growth phase
    // has cycles left, the set-point that stops dosing; from the announced switch on,
    // `low` to the end of the horizon.
    let step = descent_per_cycle();
    if !state.growing {
        state.dil_ln = max(state.dil_ln - step, low.ln());
    }
    turbidostat.target = if state.growing { high + ABOVE } else { max(state.dil_ln.exp(), low) };
    let plan = "";
    let left = state.left;
    let ln_t = state.dil_ln;
    for k in 1..(zigzag.plan_cycles + 1) {
        let growing = state.growing && left != 0;
        if left > 0 { left -= 1; }
        if !growing { ln_t = max(ln_t - step, low.ln()); }
        let tgt = if growing { high + ABOVE } else { max(ln_t.exp(), low) };
        if k > 1 { plan += ","; }
        plan += `${(tgt * 1000.0).round() / 1000.0}`;
    }
    turbidostat.od_plan = plan;

    // What the next reading should be: the turbidostat works that out once this script
    // has written the set-points above, and the next reading compares itself with it.
    // That comparison is what licenses holding to an announced switch.
    if fc.len() > 1 {
        state.pred_ln = fc[1].ln();
        state.have_pred = true;
    }
}

// The cycle at which the forecast crosses the top of the band, counted from the reading
// in hand. -1 if the forecast does not reach it: then nothing is announced yet, and the
// phase ends reactively, as in legacy.
fn cycles_to_high(fc, high) {
    for j in 0..fc.len() {
        if fc[j] >= high { return j; }
    }
    -1
}

// Takes the turbidostat's estimate of the pump's real flow into chemostat.flow, which is
// what every script converts a rate into a pump run with. Three things hold it down: the
// plausible range, which belongs to the turbidostat since that is what estimates the
// flow, and which it applies before publishing; the filter's own variance, which says
// whether this phase measured anything; and a step limit here, so one odd phase cannot
// move the setting far. Nothing else in the loop trusts the configured value.
// How far the dilution set-point descends in one cycle, in ln OD.
//
// Over a period the OD rises by ln(high/low) while growing and falls by as much while
// diluting, so with a growth rate mu the growing leg takes ln(high/low)/mu. For the
// diluting leg to be a share s of the whole it must remove ln(high/low) in s/(1-s) of
// that time while the culture still grows, which needs a dilution rate of exactly mu/s:
// the band and the volume cancel, and only the growth rate and the share are left. The
// OD then falls at mu/s - mu, which is what this returns, per cycle.
//
// Walking the set-point down at that rate is what sets the dose, so there is no dose
// limit anywhere in this loop: the turbidostat asks for what tracking the set-point
// needs, and the chemostat's own cap, which keeps a cycle's medium within what its waste
// run can carry away, is the only hard bound. The floor is on the dose a cycle would
// ask for, since a pump cannot place a run much under 0.2 s.
fn descent_per_cycle() {
    let mu = max(zigzag.growth_rate, 0.0);
    let cycles_per_h = 60.0 / chemostat.cycle;
    let step = mu * (1.0 / zigzag.dilution_share - 1.0) / cycles_per_h;
    // What a cycle of that descent asks the pump for, in real ml: the whole fall,
    // growth included, is mu/s over the hour.
    let ml = turbidostat.volume * (mu / zigzag.dilution_share) / cycles_per_h;
    if ml < zigzag.dose_min && ml > 0.0 {
        return step * zigzag.dose_min / ml;
    }
    step
}

fn adopt_flow() {
    if !zigzag.learn_flow { return; }
    let f = turbidostat.flow;
    if f <= 0.0 || turbidostat.flow_var > FLOW_VAR_MAX { return; }
    let now = chemostat.flow;
    let want = f;                       // the turbidostat publishes it already bounded
    let step = FLOW_STEP * now;
    let next = clamp(want, now - step, now + step);
    if (next - now).abs() > 0.001 * now {
        log(`the medium pump's flow looks like ${(f * 1000.0).round() / 1000.0} ml/s, not ${now}: chemostat.flow moved to ${(next * 1000.0).round() / 1000.0}`);
        chemostat.flow = next;
    }
}
