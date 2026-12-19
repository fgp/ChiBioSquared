// fluorescence.rhai: measures the fluorescence.

describe(#{ title: "Fluorescence", description: "Measures the fluorescence whenever the culture has settled." });
needs(["stirring"]);
declare_variable("base",     #{ defaultvalue: 0.0, record: true, label: "Base" });
declare_variable("emission", #{ defaultvalue: 0.0, record: true, label: "Emission" });
on(event("stirring.settled"), "handle_settled");

fn handle_settled(info) {
    hold("stirring.settled", 10.0);
    measure(#{ fp: #{ gfp: #{ led: "LEDB", bands: ["CLEAR", "nm510"], gain: 10 } } }, "handle_fp");
}

fn handle_fp(info, result) {
    release("stirring.settled");
    fluorescence.base     = result.fp.gfp[0];
    fluorescence.emission = result.fp.gfp[1] / result.fp.gfp[0];
}
