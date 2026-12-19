// turbidostat.rhai: dilutes back to the target.
//
// Each OD reading buys at most one dose of medium: no reading, no medium.

describe(#{ title: "Turbidostat", description: "Keeps the OD at the target by adding medium and removing waste." });
needs(["stirring", "od"]);
own(["pump1", "pump2"]);
declare_variable("target", #{ direction: "input", defaultvalue: 0.5, min: 0.01, max: 10.0, unit: "OD", label: "OD target", step: 0.05, precision: 3 });
declare_variable("volume", #{ direction: "input", defaultvalue: 20.0, min: 1.0, max: 50.0, unit: "ml", label: "Culture volume" });
declare_variable("flow",   #{ direction: "input", defaultvalue: 4.0, min: 0.01, max: 10.0, unit: "ml/s", label: "Flow of pump 1" });   // 4: as in legacy
declare_variable("dose",   #{ defaultvalue: 0.0, unit: "s", record: true, label: "Last dose of medium", precision: 2 });
declare_event("drained");                // the waste pump is done

const MAX_DOSE_S = 1.2;                  // legacy: rate 0.02, over 60 s

on(event("od.measured"),    "handle_od");
on(event("stirring.drain"),      "handle_drain");
on(event("turbidostat.drained"), "handle_drained");

state.dose = 0.0;                        // seconds of pump 1 for this pause

fn handle_od(info, value) {
    if value > turbidostat.target {
        let ml = turbidostat.volume * (value / turbidostat.target).ln();
        state.dose = min(ml / turbidostat.flow, MAX_DOSE_S);
    }
}

fn handle_drain(info) {                  // make room first
    if state.dose == 0.0 { return; }
    let secs = 4.0 * state.dose + 4.2;   // more than one dose
    hold("stirring.drain", secs + 2.0);
    pump_run("pump2", secs, #{ done: "drained", args: [state.dose] });
    state.dose = 0.0;
}

fn handle_drained(info, dose) {          // then add medium
    release("stirring.drain");
    pump_run("pump1", dose);
    turbidostat.dose = dose;
}
