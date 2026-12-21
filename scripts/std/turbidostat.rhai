// std/turbidostat.rhai: sets the chemostat's pump rates from the OD.

describe(#{ title: "Turbidostat", standard: true,
            description: "Keeps the OD at the target by setting the chemostat's pump rates." });
needs(["chemostat", "od"]);
// pump1_plan: the rates it expects to request after this cycle. This turbidostat does not
// plan ahead and leaves it empty (the rate stays); owning it keeps others from writing
// it, and switching the turbidostat off clears it.
own(["chemostat.pump1_rate", "chemostat.pump2_rate", "chemostat.pump1_plan"]);
declare_variable("target", #{ direction: "bidirectional", defaultvalue: 0.5, min: 0.01, max: 10.0, unit: "OD", record: true, label: "OD target", plot: "OD", overview: true, group: "Regulation", step: 0.05, precision: 3 });
declare_variable("volume", #{ direction: "input", defaultvalue: 20.0, min: 1.0, max: 50.0, unit: "ml", label: "Culture volume", group: "Regulation" });
// At most 5 ml (legacy: 4.8): against overflows when the OD is wrong.
declare_variable("dose_limit", #{ direction: "input", defaultvalue: 5.0, min: 0.0, max: 5.0, unit: "ml", label: "Dose limit", group: "Regulation", step: 0.1, precision: 2,
                        description: "the most medium pumped per cycle" });

state.last_od = 0.0;
state.last_time = -1.0;                  // none yet
state.integral1 = 0.0;
state.integral2 = 0.0;
state.od = 0.0;                          // the reading being regulated

// A new OD goes out as the condition od_updated, and is regulated once that is
// released: scripts that adjust the target for this reading (the zigzag) do so
// first, as in legacy, where RegulateOD calls Zigzag before it regulates.
// updated("od.value") alone would not do: the handlers of different scripts run
// in parallel, so the new target might come before or after we read it. Only a
// condition, not a plain event, tells us when every subscriber has handled it.
declare_condition("od_updated");

on(event("chemostat.settled"), "handle_settled");
on(updated("od.value"),   "handle_od");
on(released("od_updated"), "handle_regulate");

fn handle_settled(info) {
    chemostat.pump1_rate = 0.0;          // no OD, no medium
    chemostat.pump2_rate = 0.0;
    if od.calibrated { hold("chemostat.settled", 10.0); }   // pump only once the rates are set
}

fn handle_od(info, value) {
    if is_held("od_updated") {           // the last reading is not regulated yet: skip this one
        release("chemostat.settled");
        return;
    }
    state.od = value;
    emit("od_updated", value);
}

fn handle_regulate(info) {
    release("chemostat.settled");
    let value = state.od;
    let full = 60.0 * chemostat.flow;    // ml/min when a pump runs all the time
    let rate = 0.0;
    let dt = now() - state.last_time;
    if state.last_time >= 0.0 && dt > 0.0 {
        // The OD once the medium the chemostat's ramp still owes is in (nominal volumes,
        // as everywhere here).
        let ahead = value * (-chemostat.pump1_pending / turbidostat.volume).exp();
        rate = clamp(regulate(value, ahead, value - state.last_od, dt) * full, 0.0, turbidostat.dose_limit / chemostat.cycle);
    }
    state.last_od = value;
    state.last_time = now();
    chemostat.pump1_rate = rate;
    chemostat.pump2_rate = if rate > 0.0 { 4.0 * rate + 4.2 * chemostat.flow / chemostat.cycle } else { 0.0 };   // 4 x + 4.2 s: as in legacy
}

// The share of the time that pump 1 should run for this OD, which has changed
// by `change` since the last time, `dt` seconds ago: legacy's PI controller
// (RegulateOD). The proportional term and the fast integral work on `ahead`, the OD
// the medium still pending from earlier requests will leave (the chemostat ramps
// changes in), the slow one on the OD itself (`ahead` is only as good as the
// nominal flow). Without a ramp `ahead` is the OD. As there, only the proportional term uses dt; the integrals count
// runs. What counts as a jump in legacy does so up to OD 0.5 and with a cycle of a
// minute; it grows with the OD and the cycle, as the growth does.
fn regulate(value, ahead, change, dt) {
    let error = ahead - turbidostat.target;
    let error_now = value - turbidostat.target;
    let jump = change / (chemostat.cycle * max(1.0, state.last_od / 0.5));

    // Proportional: dilutes to the target within the time between two runs.
    let rate = 0.0;
    if ahead > 0.0 { rate = (ahead / turbidostat.target).ln() * turbidostat.volume / (chemostat.flow * dt); }

    // Integral 1, fast: while above the target, e.g. when pump 1 delivers too little.
    if error < 0.01 {
        state.integral1 = 0.0;
    } else if jump.abs() < 0.05 && error > 0.025 {
        state.integral1 += 0.1 * error;
    }
    // Integral 2, slow, and a smaller gain near the target.
    if error_now.abs() > 0.1 && jump.abs() < 0.05 {
        state.integral2 = 0.0;
    } else if jump.abs() < 0.1 {
        state.integral2 += 0.01 * error_now;
        rate *= 0.7;
    }

    if jump > 0.04 { return 0.0; }     // a jump: noise
    rate + state.integral1 + state.integral2
}
