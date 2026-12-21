// kf_zigzag.rhai (proposal, docs/thermostat-v2/report.tex section 6): the zigzag, but it
// says in advance when it will switch instead of only reacting when the OD crosses the
// band.
//
// Legacy announces nothing: it sets the turbidostat's target high while growing and low
// while diluting, so the turbidostat learns of a dilution phase only once the OD has
// crossed, and the thermostat learns of the first dose only when it is pumped.
//
// This version publishes `turbidostat.od_plan`: the OD targets it will ask for in the
// coming cycles. The Kalman turbidostat plans its doses against them and publishes those
// in `chemostat.pump1_plan`, so the thermostat heats before the first dose of a dilution
// phase rather than after it.
//
// The phases themselves are legacy's, switched by the OD crossing the band: a prediction
// that fired early would cut a growth phase short, and the growth phase is the whole
// point of the zigzag. The prediction is used only to say what comes next, so a
// prediction that is a cycle out costs a slightly wrong plan and nothing else.

describe(#{ title: "Zigzag (planning)", standard: false,
            description: "Lets the OD rise and fall around the target to measure the growth rate, and says in advance when it will switch." });
needs(["od", "turbidostat"]);
own(["turbidostat.target", "turbidostat.od_plan"]);

declare_variable("target", #{ direction: "input", defaultvalue: 0.5, min: 0.01, max: 5.0, unit: "OD", label: "OD target", group: "Zigzag", step: 0.05, precision: 3 });
declare_variable("width",  #{ direction: "input", defaultvalue: 0.04, min: 0.0, max: 1.0, unit: "OD", label: "Width", group: "Zigzag", step: 0.01, precision: 3,
                        description: "how far the OD goes above and below the target" });
declare_variable("plan_cycles", #{ direction: "input", defaultvalue: 6, min: 0, max: 20, label: "Planned cycles", group: "Zigzag",
                        description: "how many cycles of coming OD targets to publish in turbidostat.od_plan" });
declare_variable("growth_rate", #{ defaultvalue: 2.0, unit: "1/h", record: true, label: "Growth rate", group: "Growth", plot: "Growth rate", precision: 3 });

// A target this far above the band stops the turbidostat dosing (as in legacy).
const ABOVE = 0.15;

state.growing = true;
state.readings = 0;
state.switched = 0;                      // the reading at which `growing` last changed
state.last_od = 0.0;
state.last_time = -1.0;
state.left = -1;                         // cycles until the switch is predicted (< 0: unknown)

on(event("turbidostat.od_updated"), "handle_od");

fn handle_od(info, value) {
    let last = if state.last_time >= 0.0 { state.last_od } else { value };
    let dt = now() - state.last_time;
    state.readings += 1;
    state.last_od = value;
    state.last_time = now();

    let low = max(zigzag.target - zigzag.width, 0.01);
    let high = zigzag.target + zigzag.width;

    // The growth rate, from the growth phase only (there the pump does not enter), and
    // not right after a change: the medium pumped last may still be mixing in.
    if state.growing && state.readings > 6 && state.readings - state.switched > 5 && value > 0.0 && last > 0.0 && dt > 0.0 {
        let growth = (value / last).ln() * 3600.0 / dt;
        zigzag.growth_rate = 0.95 * zigzag.growth_rate + 0.05 * growth;
    }

    // Grow or dilute: the OD crossing the band, as in legacy.
    if state.growing && value > high && last > high {
        state.growing = false;
        state.switched = state.readings;
    } else if !state.growing && value < low && last < zigzag.target {
        state.growing = true;
        state.switched = state.readings;
    }

    // When will this phase end? The turbidostat's estimates say how fast the OD moves,
    // so the answer is a number of cycles, and it is known before it happens.
    state.left = cycles_left(value, low, high);

    // This cycle's target, and the ones the coming cycles will see.
    turbidostat.target = phase_target(state.growing, high, low);
    let plan = "";
    let growing = state.growing;
    let left = state.left;
    for k in 1..(zigzag.plan_cycles + 1) {
        if left == 0 { growing = !growing; left = -1; } else if left > 0 { left -= 1; }
        if k > 1 { plan += ","; }
        plan += `${(phase_target(growing, high, low) * 1000.0).round() / 1000.0}`;
    }
    turbidostat.od_plan = plan;
}

// How many cycles until the OD reaches the end of the band it is heading for: growing at
// the estimated growth rate, diluting at the dose limit (the turbidostat knows its pump).
fn cycles_left(value, low, high) {
    if value <= 0.0 { return -1; }
    let mu = max(turbidostat.growth_rate, 0.0) / 60.0;           // per minute
    let cycle = max(chemostat.cycle, 0.01);
    if state.growing {
        if mu <= 1.0e-6 { return -1; }
        return clamp(((high / value).ln() / (mu * cycle)).round().to_int(), 0, 1000);
    }
    let rate = turbidostat.dose_limit / cycle;                   // nominal ml/min
    let drop = max(turbidostat.flow_factor, 0.01) * rate / max(turbidostat.volume, 0.01) - mu;
    if drop <= 1.0e-6 { return -1; }
    clamp(((value / low).ln() / (drop * cycle)).round().to_int(), 0, 1000)
}

// While growing, a target above every OD: no pumping. While diluting, the bottom of the
// band, which the turbidostat reaches by itself (it knows its pump).
fn phase_target(growing, high, low) {
    if growing { high + ABOVE } else { low }
}
