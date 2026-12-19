// od.rhai: measures the OD.

describe(#{ title: "OD", description: "Measures the OD whenever the culture has settled." });
needs(["stirring"]);
declare_variable("zero", #{ direction: "input", defaultvalue: 20000.0, min: 1.0, label: "Zero (raw reading of the blank)" });
declare_variable("value", #{ defaultvalue: 0.0, unit: "OD", record: true, label: "OD", precision: 3 });
declare_event("measured");               // a new OD (od.value)
// The OD curve: OD = CAL_B r + CAL_A r^2, r = log10(zero / raw).
const CAL_A = 0.226;                    // legacy LASERa
const CAL_B = 1.833;                    // legacy LASERb
on(event("stirring.settled"), "handle_settled");

// The legacy OD formula, per reading.
fn od_of(readings) {
    let sum = 0.0;
    for raw in readings {
        let r = (od.zero / raw).ln() / 2.302585092994046;
        sum += CAL_B * r + CAL_A * r * r;
    }
    sum / readings.len()
}

fn handle_settled(info) {
    hold("stirring.settled", 10.0);
    measure(#{ od: 4 }, "handle_od");
}

fn handle_od(info, result) {
    release("stirring.settled");
    od.value = od_of(result.od);
    emit("measured", od.value);
}
