// std/pump3_manual.rhai: runs pump 3 for a fixed time per cycle, starting
// together with the chemostat's pumps (its event `chemostat.pumping`).
//
// Like legacy's manual Pump3 setting, which ran the pump for a share of every
// cycle. 0 s: the pump stays off. A time longer than the cycle keeps the pump
// running (each cycle starts it anew); the HAL limits one run to 300 s.

describe(#{ title: "Pump 3 (manual)",
            description: "Runs pump 3 for a set time in every chemostat cycle, while the chemostat pumps." });
needs(["chemostat"]);
own(["pump3"]);
declare_variable("on_time", #{ direction: "input", defaultvalue: 0.0, min: 0.0, max: 300.0, unit: "s", record: true,
                     label: "On time per cycle", group: "Pump 3", precision: 1 });

on(event("chemostat.pumping"), "handle_pumping");

fn handle_pumping(info) {
    if pump3_manual.on_time > 0.0 { pump_run("pump3", pump3_manual.on_time); }
}
