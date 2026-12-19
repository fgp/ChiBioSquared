// std/fluorescence.rhai: measures the fluorescence.

describe(#{ title: "Fluorescence", standard: true, description: "Measures the fluorescence whenever the culture has settled." });
needs(["chemostat"]);
declare_variable("base",     #{ defaultvalue: 0.0, record: true, label: "Base", group: "Fluorescence" });
declare_variable("emission", #{ defaultvalue: 0.0, record: true, label: "Emission / base", plot: "Fluorescence", group: "Fluorescence" });
on(event("chemostat.settled"), "handle_settled");

fn handle_settled(info) {
    hold("chemostat.settled", 10.0);
    measure(#{ fp: #{ gfp: #{ led: "LEDB", bands: ["CLEAR", "nm510"], gain: 10 } } }, "handle_fp");
}

fn handle_fp(info, result) {
    release("chemostat.settled");
    if result.fp.gfp == () { log_error(`fluorescence measurement failed: ${info.error}`); return; }
    let counts = result.fp.gfp;          // of CLEAR and nm510
    fluorescence.base     = counts[0];
    fluorescence.emission = if counts[0] > 0.0 { counts[1] / counts[0] } else { counts[1] };   // as in legacy
}
