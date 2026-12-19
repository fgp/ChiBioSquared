// std/zigzag.rhai: estimates the growth rate, by moving the turbidostat's OD target.
//
// The culture grows until its OD is above the band `target` +- `width`, then the
// turbidostat dilutes it until the OD is below the band, and so on. While the
// culture grows, its growth rate is estimated. Port of legacy `Zigzag`
// (app.py:2064-2097); the deviations are in docs/controlscripts.md.

describe(#{ title: "Zigzag", standard: true,
            description: "Lets the OD rise and fall around the target, to estimate the growth rate. It sets the turbidostat's OD target while it is on." });
needs(["od", "turbidostat"]);
own(["turbidostat.target"]);
declare_variable("target", #{ direction: "input", defaultvalue: 0.5, min: 0.01, max: 5.0, unit: "OD", label: "OD target", group: "Zigzag", step: 0.05, precision: 3 });
declare_variable("width",  #{ direction: "input", defaultvalue: 0.04, min: 0.0, max: 1.0, unit: "OD", label: "Width", group: "Zigzag", step: 0.01, precision: 3, description: "how far the OD goes above and below the target" });
declare_variable("growth_rate", #{ defaultvalue: 2.0, unit: "1/h", record: true, label: "Growth rate", group: "Growth", plot: "Growth rate", precision: 3 });   // 2: as in legacy

state.growing = true;                    // else diluting
state.readings = 0;
state.switched = 0;                      // the reading at which `growing` last changed
state.last_od = 0.0;
state.last_time = -1.0;                  // none yet

// Through the turbidostat, so that the new target is for this reading (see there).
on(event("turbidostat.od_updated"), "handle_od");

fn handle_od(info, value) {
    let last = if state.last_time >= 0.0 { state.last_od } else { value };
    let dt = now() - state.last_time;
    state.readings += 1;
    state.last_od = value;
    state.last_time = now();

    // Grow or dilute?
    let low = zigzag.target - zigzag.width;
    let high = zigzag.target + zigzag.width;
    if value < low && last < zigzag.target {
        if !state.growing { state.switched = state.readings; }
        state.growing = true;
    } else if value > high && last > high {
        state.switched = state.readings;
        state.growing = false;
    }

    // The growth rate, but not right after a change: the medium that was pumped last may still be mixing in.
    if state.growing && state.readings > 6 && state.readings - state.switched > 5 && value > 0.0 && last > 0.0 && dt > 0.0 {
        let growth = (value / last).ln() * 3600.0 / dt;                           // per hour
        zigzag.growth_rate = 0.95 * zigzag.growth_rate + 0.05 * growth;
    }

    // While growing, a target above all ODs: no pumping. The turbidostat stops its slow
    // integral when the OD is more than 0.1 off.
    if state.growing {
        turbidostat.target = zigzag.target + zigzag.width + 0.15;
    } else {
        turbidostat.target = max(zigzag.target - 1.5 * zigzag.width, 0.01);
    }
}
