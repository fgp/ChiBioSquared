// std/pump4_manual.rhai: runs pump 4 for a fixed time per cycle, in the phase of the
// chemostat's pumping that `timing` names (the chemostat's `medium_timing` does the
// same for pump 1):
//   settled_before_wastepump:   before the waste pump; it holds `chemostat.settled_before_wastepump` while it
//                   runs, so the waste pump starts only once it is done,
//   settled_while_wastepump:     together with the waste pump (`chemostat.settled_while_wastepump`),
//   stirring_after_wastepump: once the culture is stirred again after the waste pump
//                   (`chemostat.stirring_after_wastepump`).
//
// Like legacy's manual Pump4 setting, which ran the pump for a share of every
// cycle. 0 s: the pump stays off. A time longer than the cycle keeps the pump
// running (each cycle starts it anew); the HAL limits one run to 300 s.

describe(#{ title: "Pump 4 (manual)",
            description: "Runs pump 4 for a set time in every chemostat cycle, while the chemostat pumps." });
needs(["chemostat"]);
own(["pump4"]);
declare_variable("on_time", #{ direction: "input", defaultvalue: 0.0, min: 0.0, max: 300.0, unit: "s", record: true,
                     label: "On time per cycle", group: "Pump 4", precision: 1 });
declare_variable("timing", #{ direction: "input", defaultvalue: "settled_while_wastepump", choices: ["settled_before_wastepump", "settled_while_wastepump", "stirring_after_wastepump"],
                    label: "Runs", group: "Pump 4",
                    description: "settled_before_wastepump: before the waste pump; settled_while_wastepump: together with it; stirring_after_wastepump: once the culture is stirred again after the waste pump" });
declare_event("pumped");                 // the run before the waste pump is done

on(event("chemostat.settled_before_wastepump"), "handle_settled_before_wastepump");
on(event("chemostat.settled_while_wastepump"), "handle_settled_while_wastepump");
on(event("chemostat.stirring_after_wastepump"), "handle_stirring_after_wastepump");
on(event("pump4_manual.pumped"), "handle_pumped");

fn handle_settled_before_wastepump(info) {
    if pump4_manual.timing == "settled_before_wastepump" && pump4_manual.on_time > 0.0 {
        hold("chemostat.settled_before_wastepump", pump4_manual.on_time + 1.0);   // the waste pump waits
        pump_run("pump4", pump4_manual.on_time, #{ done: "pumped" });
    }
}
fn handle_pumped(info) { release("chemostat.settled_before_wastepump"); }
fn handle_settled_while_wastepump(info) { run_in("settled_while_wastepump"); }
fn handle_stirring_after_wastepump(info) { run_in("stirring_after_wastepump"); }

fn run_in(phase) {
    if pump4_manual.timing == phase && pump4_manual.on_time > 0.0 { pump_run("pump4", pump4_manual.on_time); }
}
