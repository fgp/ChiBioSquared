// std/pump4_manual.rhai: runs pump 4 for a fixed time per cycle, in the phase of the
// chemostat's pumping that `timing` names (the chemostat's `medium_timing` does the
// same for pump 1):
//   settled_before_wastepump:   before the waste pump; it holds `chemostat.settled_before_wastepump` while it
//                   runs, so the waste pump starts only once it is done,
//   settled_while_wastepump:     together with the waste pump (`chemostat.settled_while_wastepump`),
//   stirring_after_wastepump: once the culture is stirred again after the waste pump
//                   (`chemostat.stirring_after_wastepump`),
//   stirring_after_wastepump_splitdose: from then on, split into sub-doses of at least
//                   `dose_min` s over the stirring phase, as the chemostat does for
//                   pump 1 (not in legacy).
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
declare_variable("timing", #{ direction: "input", defaultvalue: "settled_while_wastepump", choices: ["settled_before_wastepump", "settled_while_wastepump", "stirring_after_wastepump", "stirring_after_wastepump_splitdose"],
                    label: "Runs", group: "Pump 4",
                    description: "settled_before_wastepump: before the waste pump; settled_while_wastepump: together with it; stirring_after_wastepump: once the culture is stirred again after the waste pump; stirring_after_wastepump_splitdose: from then on, split into sub-doses over the stirring phase" });
declare_variable("dose_min", #{ direction: "input", defaultvalue: 0.33, min: 0.01, max: 300.0, unit: "s", label: "Shortest sub-dose", group: "Pump 4", precision: 2,
                      description: "with stirring_after_wastepump_splitdose: the shortest run that the time per cycle is split into" });
declare_event("pumped");                 // the run before the waste pump is done

const SPLIT_GAP = 3.0;                   // s: the least time from the end of a sub-dose to the next
const SPLIT_SAFETY = 5.0;                // s: the last sub-dose is planned to end this long before the next stop

state.split = #{ id: 0, k: 0, n: 0 };    // the split dose (see split_plan)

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

// `end`: when the stirring phase ends (the chemostat's next stop).
fn handle_stirring_after_wastepump(info, end) {
    run_in("stirring_after_wastepump");
    if pump4_manual.timing != "stirring_after_wastepump_splitdose" || pump4_manual.on_time <= 0.0 { return; }
    let dose = pump4_manual.on_time;
    let p = split_plan(dose, pump4_manual.dose_min, now(), end);
    if p.n <= 1 { pump_run("pump4", dose); return; }
    p.id = state.split.id + 1;
    p.k = 0;
    state.split = p;
    split_step(p.id, 0);
}

fn run_in(phase) {
    if pump4_manual.timing == phase && pump4_manual.on_time > 0.0 { pump_run("pump4", pump4_manual.on_time); }
}

// The split of a dose of `dose` s that starts at `start`, before the stirring phase
// ends at `end`: `n` sub-doses of `d` s (the last: the rest, so that they add up to
// the dose), each starting `every` s after the one before, ending by `end` -
// SPLIT_SAFETY, with at least SPLIT_GAP between them, none shorter than `least`.
// `n` <= 1: the dose is not split (it does not fit, or is too small). As in the chemostat.
fn split_plan(dose, least, start, end) {
    let w = end - SPLIT_SAFETY - start;
    let fit = if w >= dose { ((w - dose) / SPLIT_GAP).floor().to_int() + 1 } else { 0 };
    let n = min(fit, (dose / least).floor().to_int());
    if n <= 1 { return #{ n: n }; }
    let d = (dose / n * 1000.0).round() / 1000.0;
    #{ n: n, d: d, last: dose - (n - 1) * d, start: start, every: d + (w - dose) / (n - 1), end: end }
}

fn handle_split(info, id, k) { split_step(id, k); }

// Sub-dose `k` of split `id`, when it is due. One that would end after the stirring
// phase is skipped, with the rest of the dose.
fn split_step(id, k) {
    let p = state.split;
    if id != p.id || k != p.k || k >= p.n { return; }   // a duplicate, or a split that is over
    let d = if k == p.n - 1 { p.last } else { p.d };
    if now() + d > p.end + 0.001 {
        let rest = p.d * (p.n - 1 - k) + p.last;
        log_warn(`pump4: ${p.n - k} of ${p.n} sub-doses (${(rest * 1000.0).round() / 1000.0} s) skipped: they would end after the stirring phase`);
        p.k = p.n;
        state.split = p;
        return;
    }
    pump_run("pump4", d);
    p.k = k + 1;
    // As planned, but SPLIT_GAP after this one's end at the earliest (late after a pause).
    p.next = max(p.start + p.k * p.every, now() + d + SPLIT_GAP);
    state.split = p;
    if p.k < p.n { on(after(max(p.next - now(), 0.0)), "handle_split", p.id, p.k); }
}
