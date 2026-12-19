// stirring.rhai: mixes, and pauses once a minute.
//
// While the stirrer is off, other scripts may hold it off (docs/controlscripts.md,
// "Conditions"): first `stirring.settled`, to measure, then `stirring.drain`,
// to remove waste.

describe(#{ title: "Stirring", description: "Mixes the culture, with a pause every minute for measuring and draining." });
own(["stir"]);
declare_variable("level", #{ direction: "input", defaultvalue: 0.5, min: 0.0, max: 1.0, label: "Stirring level", step: 0.1, precision: 2 });
declare_condition("settled");                  // still: measure now
declare_condition("drain");                    // measured: remove waste now

on(every(60.0), "handle_tick");
on(released("settled"), "handle_measured");
on(released("drain"),   "handle_drained");

fn handle_tick(info)     { hw.stir.level = 0.0; on(after(5.0), "handle_settled"); }
fn handle_settled(info)  { emit("settled"); }
fn handle_measured(info) { emit("drain"); }
fn handle_drained(info)  { hw.stir.level = stirring.level; }
