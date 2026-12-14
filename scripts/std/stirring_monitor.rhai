// std/stirring_monitor.rhai: watches for a stuck stir bar.
//
// A stuck bar does not move at all, so while it should stir the culture is as
// still as after the stirrer stopped. The monitor therefore compares single
// readings taken while the chemostat stirs with the settled culture:
//
// * Settled (the chemostat holds still and emits `chemostat.settled`): one dark
//   reading and one of LED C (500 nm, CLEAR band), and the 4 OD readings that
//   `od` takes then (`od.raw`, `od.spread`). They are the reference for the next
//   stirring phase, and they tell how much still readings scatter.
// * Stirring (the chemostat stirs steadily and emits `chemostat.stirring`; the
//   monitor holds it, so the stirrer does not stop meanwhile): single readings,
//   OD and LED C in turn. After each, the evidence stuck : turning of all of the
//   phase's readings so far (`lam`: they share one error of the phase, and each
//   has its own scatter); measuring stops once MIN_READS are taken and they show
//   the stirred culture clearly (-STOP), else after MAX_READS. A turning bar
//   costs MIN_READS readings, a stuck one MAX_READS.
//
// The evidence of a cycle feeds a two-state forward filter, turning or stuck.
// The model of the stirred readings is learned per reactor and stirring level;
// in the first WARM cycles after an activation without a model, a change of the
// stirring level, or a press of Relearn, the bar is assumed to turn. The model
// and its design are in docs/stirring_monitor.md.

describe(#{ title: "Stirring monitor",
            description: "Learns how the stirred culture differs from the settled one, and from that whether the stir bar is stuck." });
needs(["chemostat", "od"]);
own(["chemostat.stir_override"]);        // pulse trains while it holds `chemostat.stirring`
export("stirring_stuck", #{ default: 0.0, min: 0.0, max: 1.0, record: true, label: "Stirring stuck", group: "Stirring monitor",
                            plot: "Stirring", overview: true, precision: 2,
                            description: "how much the monitor believes that the stir bar is stuck (0 to 1)" });
export("detectable", #{ default: 0.0, record: true, label: "Detectability", group: "Stirring monitor", advanced: true, precision: 2,
                        description: "how much a stuck reading tells (nats); below about 0.3 the monitor is nearly blind" });
export("armed", #{ default: 0.0, min: 0.0, max: 1.0, record: true, label: "Monitor armed", group: "Stirring monitor",
                   overview: true, precision: 2,
                   description: "the chance that a bar stuck from now on is noticed within 3 cycles (0: learning, or blind at this level)" });
export("status", #{ default: "", persist: false, label: "Monitor status", group: "Stirring monitor" });
export("relearn", #{ type: "event", label: "Relearn", group: "Stirring monitor",
                     description: "forget what was learned; the bar must turn for the next 20 cycles" });

// LED C: no light below 460 nm (shorter wavelengths may be mutagenic).
const LED = "LEDC";
const LED_LEVEL = 0.1;                   // legacy default level of the LEDs
const LED_GAIN = 9;                      // 256x: in water about 3000 counts settled, room for the vortex's rise
const GAP_S = 0.5;                       // between readings: room for other scripts' measurements
const MIN_READS = 4;                     // per stirring phase (2 OD, 2 LED): the model learns from these
const MAX_READS = 8;                     // at most, per stirring phase (a stuck bar gets all)
const HOLD_S = 30.0;                     // the longest we hold `chemostat.stirring`
const VORTEX_S = 4.0;                    // after a pulse train: until the vortex is back (HAL spin-up to 0.9 about 3 s)

on(event("chemostat.stirring"), "handle_stirring");
on(expired("chemostat.stirring"), "handle_expired");
on(event("chemostat.settled"), "handle_settled");
on(updated("od.spread"), "handle_od");
on(event("stirring_monitor.relearn"), "handle_relearn");

// The learner. Kinds of reading: o (OD, the laser), c (LED C's scatter).
const KINDS = ["o", "c"];
const WARM = 20;                         // cycles that only learn: the bar is assumed to turn
const TAU = 50;                          // cycles: forgetting of the settled statistics
const EPS = 0.00001;                     // P(turning -> stuck) per cycle; sets the false-alarm rate
const DELTA = 0.01;                      // P(stuck -> turning) per cycle
const CLIP = 4.7;                        // nats: cap of a cycle's evidence: 3 still cycles in a row
                                         //   lift the belief from about EPS to 0.93, 2 to 0.11
const STOP = 4.0;                        // nats: a phase's readings stop (and a stuck-mode round
                                         //   ends stuck mode) once they show the vortex this clearly
const WINS = 3.0;                        // learning winsorises at 3 SD
const FLOOR0 = #{ o: 0.003, c: 0.005 };  // the least SD of a still reading (log); c covers the
                                         // offset of about +0.002 seen between two LED shots
// Wiggling: as soon as the bar may be stuck, the next stirring phase begins with
// pulse trains (through `chemostat.stir_override`) of about `wiggle` seconds; the effort grows
// with the belief. A turning bar keeps the belief near 1e-7.
const P_SHAKE = 0.0005;                  // wiggle from this belief on (one still-looking cycle)
const SHAKE_MIN = 1.0;                   // s: the first attempt
const SHAKE_STEP = 4.0;                  // s: warm-up wiggle steps (1, 5, 9 s)
const SHAKE_MAX = 9.0;                   // s (at most 3 trains of 3 s)
// Stuck mode: above P_STUCK each stirring phase is spent freeing the bar, for up
// to FREE_S: rounds of a sweep and FREE_READS readings, until a round shows the
// vortex. The sweep: pulse trains at 1.0, on = off, each SWEEP_EACH_S long, with
// SWEEP_N half-periods log-uniform from SWEEP_FROM to SWEEP_TO and over again;
// SWEEP_STEPS of them per round, then the check (back to the stirring
// level for VORTEX_S, readings until the evidence is clear either way). The
// sweep goes on across rounds and stirring phases where it stopped. (A sweep
// freed a bar that random trains had not in 2 h: README, run 17.)
const P_STUCK = 0.9;
const FREE_READS = 4;
const FREE_S = 40.0;                     // s of a stirring phase spent freeing
// Wiggle trains: at most TRAIN s each, pulse time (on, then off) log-uniform
// between ON_MIN and ON_MAX (stuck mode sweeps instead, above). Longer pulses
// freed M4 less often (runs 11-21: 18/18 below 0.1 s, 20/34 at 0.1-0.5 s).
const TRAIN = 3.0;
const ON_MIN = 0.05;
const ON_MAX = 0.1;                      // user: as the sweep
const SWEEP_FROM = 0.02;                 // s: shortest half-period
const SWEEP_TO = 0.1;                    // s: longest (user; most releases followed pulses of 0.05-0.1 s)
const SWEEP_N = 180;                     // half-periods per pass (0.9 % apart): 3 min of pulses
const SWEEP_EACH_S = 1.0;                // s per half-period
const SWEEP_STEPS = 30;                  // per round: 30 s of pulses between checks (user)
const VISIBLE = 5.0;                     // warm-up: a cycle counts only if a reading is this many
                                         //   still SDs from the settled one (the bar may be stuck)

persist.model = #{};                     // empty: nothing learned yet

state.phase = "";                        // "stirring", "settled" or ""
state.gen = 0;                           // counts stirring phases (stale one-shots are ignored)
state.busy = false;                      // a stirring reading is in progress
state.sent = 0;                          // stirring readings asked for, and answered: a reading
state.recv = 0;                          //   from an earlier phase (chemostat restarted) is dropped
state.next = "o";                        // the kind of the next reading
state.reads = [];                        // this phase's readings: [kind, d]
state.tries = 0;                         // readings asked for this phase
state.t0 = 0.0;                          // when `stirring` came
state.sum = 0.0;                         // their evidence (lam)
state.n = #{ o: 0, c: 0 };               // per kind: count, sum and sum of squares of d
state.s = #{ o: 0.0, c: 0.0 };
state.q = #{ o: 0.0, c: 0.0 };
state.done = false;                      // enough readings this phase
state.settled = #{};                     // this cycle's settled readings
state.wiggle = 0.0;                      // s of pulse trains at the next stirring phase
state.trains = [];                       // pulse trains still to come: [on_s, pulses]
state.on_s = 0.0;
state.sweep_i = 0;                       // the next step of the stuck-mode sweep
state.pulses = 0;
state.seed = 0;

// ---- stirring -----------------------------------------------------------------

fn handle_stirring(info) {
    state.gen += 1;
    state.t0 = now();
    state.phase = "stirring";
    reset_reads();
    state.done = persist.model.len() == 0 || !("ref" in persist.model) || persist.model.ref.len() < 2;   // no reference yet
    state.next = "o";
    state.busy = false;
    if state.done { state.phase = ""; return; }
    let m = persist.model;
    hold("chemostat.stirring", if m.stuck { FREE_S + SWEEP_EACH_S * SWEEP_STEPS.to_float() + HOLD_S } else { HOLD_S + state.wiggle + VORTEX_S });
    if m.stuck {
        free_round();
    } else if state.wiggle > 0.0 {
        let s = state.wiggle;
        state.wiggle = 0.0;
        let trains = [];
        let left = s;
        while left > 0.01 {
            let t = train(min(TRAIN, left));
            trains.push(t);
            left -= max(min(TRAIN, left), 2.0 * t[0] * t[1]);
        }
        pulse_trains("wiggle", s, trains);
    } else {
        read();
    }
}

fn reset_reads() {
    state.reads = [];
    state.tries = 0;
    state.sum = 0.0;
    state.n = #{ o: 0, c: 0 };
    state.s = #{ o: 0.0, c: 0.0 };
    state.q = #{ o: 0.0, c: 0.0 };
}

// ---- pulse trains (through chemostat.stir_override, while we hold `stirring`)

fn free_round() {
    reset_reads();
    state.next = if rnd() < 0.5 { "o" } else { "c" };
    state.done = false;
    let trains = [];
    for i in 0..SWEEP_STEPS {
        let h = SWEEP_FROM * (SWEEP_TO / SWEEP_FROM) ** (state.sweep_i.to_float() / (SWEEP_N - 1).to_float());
        trains.push([h, max(1, (SWEEP_EACH_S / (2.0 * h) + 0.5).to_int())]);
        state.sweep_i = (state.sweep_i + 1) % SWEEP_N;
    }
    pulse_trains("free", SWEEP_EACH_S * SWEEP_STEPS.to_float(), trains);
}

// A train of at most `len` s, pulse time log-uniform in [ON_MIN, ON_MAX]:
// [on_s, pulses] (the pulses rounded down, user).
fn train(len) {
    let d = ON_MIN * (ON_MAX / ON_MIN) ** rnd();
    [d, max(1, (len / (2.0 * d)).to_int())]
}

fn pulse_trains(why, s, trains) {
    let ons = trains.map(|t| `${(t[0] * 1000.0).round() / 1000.0}`);
    record(#{ pulses: why, pulses_s: s, pulses_on: ons.reduce(|acc, x| if acc == "" { x } else { acc + " " + x }, "") });
    state.trains = trains;
    next_train();
}

fn next_train() {
    let t = state.trains.remove(0);
    state.on_s = t[0];
    state.pulses = t[1];
    chemostat.stir_override = 1.0;
    on(after(state.on_s), "handle_pulse", state.gen, false);
}

fn handle_pulse(info, gen, up) {
    if gen != state.gen || state.phase != "stirring" { return; }
    if up {
        chemostat.stir_override = 1.0;
        on(after(state.on_s), "handle_pulse", gen, false);
        return;
    }
    chemostat.stir_override = 0.0;
    state.pulses -= 1;
    if state.pulses > 0 { on(after(state.on_s), "handle_pulse", gen, true); return; }
    if state.trains.len() > 0 { next_train(); return; }
    chemostat.stir_override = -1.0;      // back to the stirring level; the vortex forms again
    on(after(VORTEX_S), "handle_read", gen);
}

// A pseudo-random number in [0, 1) (an LCG).
fn rnd() {
    if state.seed == 0 { state.seed = (now() * 1000.0).to_int() % 2147483648 + 1; }
    state.seed = (state.seed * 1103515245 + 12345) % 2147483648;
    state.seed.to_float() / 2147483648.0
}

fn handle_read(info, gen) {
    if gen != state.gen || state.phase != "stirring" || state.done || state.busy { return; }
    read();
}

fn read() {
    state.busy = true;
    state.sent += 1;
    state.tries += 1;
    if state.next == "o" {
        measure(#{ od: 1 }, "handle_reading");
    } else {
        measure(#{ spectra: #{ led: #{ bands: ["CLEAR"], gain: LED_GAIN, steps: 255, light: led_light() } } }, "handle_reading");
    }
}

fn handle_reading(info, result) {
    state.recv += 1;
    if state.recv != state.sent { return; }                 // from an earlier phase
    state.busy = false;
    let kind = state.next;
    state.next = if kind == "o" { "c" } else { "o" };
    let m = persist.model;
    if info.error != () { log_warn(`stirring reading: ${info.error}`); }
    let r = if kind == "o" {
        if result.od == () || result.od.len() == 0 { () } else { result.od[0] }
    } else {
        if result.spectra == () || result.spectra.led == () { () } else { max(result.spectra.led.CLEAR - m.dark, 1.0) }
    };
    if r != () && r > 0.0 && m.len() > 0 && kind in m.ref {
        let d = r.ln() - m.ref[kind];
        state.reads.push([kind, d]);
        record(#{ kind: kind, d: d, raw: r, t_read: now() - state.t0 });
        state.n[kind] += 1;
        state.s[kind] += d;
        state.q[kind] += d * d;
        if m.n >= WARM {
            state.sum = lam(m);
            // Clearly stirred: in stuck mode at once (the vortex is back), else once
            // the readings the model learns from are taken.
            if state.sum <= -STOP && (m.stuck || state.reads.len() >= MIN_READS) { state.done = true; }
            // In stuck mode also once clearly still, but only with a reading of
            // each kind (one OD reading can miss the vortex: M3, 1 phase in 6):
            // back to the sweep.
            if m.stuck && state.sum >= STOP && state.n.o > 0 && state.n.c > 0 { state.done = true; }
        } else if state.reads.len() >= MIN_READS {
            state.done = true;
        }
    }
    if state.tries >= (if persist.model.len() > 0 && persist.model.stuck { FREE_READS } else { MAX_READS }) { state.done = true; }
    if state.phase != "stirring" { return; }
    if state.done { end_stirring(); return; }
    on(after(GAP_S), "handle_read", state.gen);
}

// Our hold ran out (readings too slow): the stirrer stops anyway.
fn handle_expired(info) {
    if state.phase == "stirring" {
        state.phase = "";
        state.gen += 1;
        chemostat.stir_override = -1.0;
        if state.reads.len() > 0 { judge(); }
    }
}

// Enough readings: the verdict; in stuck mode the next round while the phase lasts;
// else the stirrer may stop.
fn end_stirring() {
    if state.reads.len() > 0 { judge(); }
    if persist.model.stuck && now() - state.t0 < FREE_S {
        state.gen += 1;
        free_round();
        return;
    }
    state.phase = "";
    state.gen += 1;                      // drop pending reads
    chemostat.stir_override = -1.0;
    release("chemostat.stirring");
}

// ---- settled ------------------------------------------------------------------

fn handle_settled(info) {
    state.phase = "settled";
    state.settled = #{};
    hold("chemostat.settled", 10.0);
    measure(#{ spectra: #{
        dark: #{ bands: ["CLEAR"], gain: LED_GAIN, steps: 255 },            // whatever is on: normally nothing
        led:  #{ bands: ["CLEAR"], gain: LED_GAIN, steps: 255, light: led_light() },
    } }, "handle_settled_led");
}

fn handle_settled_led(info, result) {
    release("chemostat.settled");
    if state.phase != "settled" { return; }
    if info.error != () { log_warn(`settled measurement: ${info.error}`); }
    let s = result.spectra;
    if s != () && s.dark != () && s.led != () {
        state.settled.dark = s.dark.CLEAR;
        state.settled.c = max(s.led.CLEAR - s.dark.CLEAR, 1.0);
    }
    if "o" in state.settled { settle(); }
}

// od's settled measurement of this cycle.
fn handle_od(info, value) {
    if state.phase != "settled" || od.raw <= 0.0 { return; }
    state.settled.o = od.raw;
    state.settled.o_sd = od.spread;
    if "c" in state.settled { settle(); }
}

fn led_light() { let l = #{}; l[LED] = LED_LEVEL; l }

// ---- learning -------------------------------------------------------------------

fn handle_relearn(info) {
    persist.model = #{};
    stirring_monitor.stirring_stuck = 0.0;
    stirring_monitor.detectable = 0.0;
    stirring_monitor.armed = 0.0;
    stirring_monitor.status = "relearning";
}

fn new_model(level) {
    let m = #{ level: level, n: 0, n0: 0, still: 0, stuck: false, p: EPS, dark: 0.0, L: 0.0,
               ref: #{}, w: #{}, dv: #{}, mu: #{}, w1: #{}, c1: #{}, warm: #{} };
    for k in KINDS { m.w[k] = 0.0; m.dv[k] = 0.0; m.mu[k] = 0.0; m.w1[k] = 0.0; m.c1[k] = 0.0; m.warm[k] = []; }
    m
}

// The settled readings of a cycle: the reference for the next stirring phase,
// the scatter of a still reading (w, OD only: od.spread) and the change of the
// reference between cycles (dv).
fn settle() {
    let st = state.settled;
    state.settled = #{};
    state.phase = "";
    let m = persist.model;
    let level = chemostat.stir_level;
    if m.len() == 0 || m.level != level {
        m = new_model(level);
    }
    m.n0 += 1;
    let a = 1.0 / min(m.n0, TAU);
    let ref = #{ o: st.o.ln(), c: st.c.ln() };
    // A single OD reading scatters by od.spread around the mean (log: relative).
    let w = #{ o: (st.o_sd / st.o) ** 2, c: 0.0 };
    for k in KINDS {
        if k in m.ref {
            let d2 = (ref[k] - m.ref[k]) ** 2;     // drift between cycles (and, for c, the shot's scatter, twice)
            if m.n0 > 5 { d2 = min(d2, WINS * WINS * max(m.dv[k], FLOOR0[k] * FLOOR0[k])); }
            m.dv[k] += a * (d2 - m.dv[k]);
        }
        m.w[k] += a * (w[k] - m.w[k]);
    }
    m.ref = ref;
    m.dark = st.dark;
    persist.model = m;
}

// The variances of kind `k`: W, the scatter of one reading, and C, the error
// common to a phase's readings, for still (0) and turning (1). Still: the
// settled reference's change between cycles (dv); LED C has one settled shot
// per cycle, so its own scatter is not seen apart from dv.
fn vars(m, k) {
    let F2 = FLOOR0[k] * FLOOR0[k];
    let C0 = max(m.dv[k], F2);
    let W0 = if k == "o" { max(m.w.o, F2) } else { C0 };
    #{ W0: W0, C0: C0, W1: max(m.w1[k], W0), C1: max(m.c1[k], C0) }
}

// The log-likelihood of n readings with sum s and sum of squares q: d = mu + c + e,
// c ~ N(0, C) common to them, e ~ N(0, W) each (without the 2 pi terms).
fn ll(n, s, q, mu, W, C) {
    let mm = s / n;
    let SS = max(q - n * mm * mm, 0.0);
    -0.5 * ((n - 1.0) * W.ln() + (W + n * C).ln() + SS / W + n * (mm - mu) * (mm - mu) / (W + n * C))
}

// The evidence stuck : turning of the phase's readings so far.
fn lam(m) {
    let L = 0.0;
    for k in KINDS { L += lam_kind(m, k); }
    L
}

// The part of the phase's evidence from the readings of kind `k` (0 without any).
fn lam_kind(m, k) {
    let n = state.n[k].to_float();
    if n < 1.0 { return 0.0; }
    let v = vars(m, k);
    ll(n, state.s[k], state.q[k], 0.0, v.W0, v.C0) - ll(n, state.s[k], state.q[k], m.mu[k], v.W1, v.C1)
}

// What the readings of each kind said, for the records: how many, and their evidence.
fn parts(m) {
    #{ n_o: state.n["o"], n_c: state.n["c"], lam_o: lam_kind(m, "o"), lam_c: lam_kind(m, "c") }
}

// The mean M and variance V of a stuck phase's evidence with n readings of each
// kind (the model taken as true).
fn stuck_moments(m, n) {
    let M = 0.0;
    let V = 0.0;
    for k in KINDS {
        let v = vars(m, k);
        let S0 = v.W0 + n * v.C0;
        let S1 = v.W1 + n * v.C1;
        let g = 1.0 - v.W0 / v.W1;
        let mu = m.mu[k];
        let a = -0.5 + S0 / (2.0 * S1);
        let b = -mu * (n * S0).sqrt() / S1;
        let c = n * mu * mu / (2.0 * S1);
        M += 0.5 * ((n - 1.0) * (v.W1 / v.W0).ln() + (S1 / S0).ln()) - g * (n - 1.0) / 2.0 + a + c;
        V += g * g * (n - 1.0) / 2.0 + 2.0 * a * a + b * b;
    }
    [M, V]
}

// Wiggle the bar for about `s` seconds at the next stirring phase.
fn wiggle(s) { state.wiggle = clamp(s, SHAKE_MIN, SHAKE_MAX); }

// `armed`: the chance that a bar stuck from now on is believed stuck (p > 0.9)
// within ARMED_CYCLES cycles. A stuck cycle's evidence, N(M, V) for MAX_READS
// readings (half of each kind), through the clip by Gauss-Hermite (5 points);
// the sum over ARMED_CYCLES cycles, taken as normal, must lift the belief from
// about EPS (where turning keeps it) to 0.9.
const ARMED_CYCLES = 3;                  // the least possible (by CLIP): armed < 1 = not always that fast
const GH_X = [0.0, 1.3556262, -1.3556262, 2.8569700, -2.8569700];
const GH_W = [0.5333333, 0.2220759, 0.2220759, 0.0112574, 0.0112574];
fn armed(m) {
    let mv = stuck_moments(m, (MAX_READS / 2).to_float());
    if mv[0] <= 0.0 { return 0.0; }
    let e1 = 0.0;
    let e2 = 0.0;
    for i in 0..5 {
        let L = clamp(mv[0] + mv[1].sqrt() * GH_X[i], -CLIP, CLIP);
        e1 += GH_W[i] * L;
        e2 += GH_W[i] * L * L;
    }
    let var = max(e2 - e1 * e1, 0.0);
    let need = (0.9 / 0.1).ln() - EPS.ln() - ARMED_CYCLES * (1.0 - DELTA).ln();
    let n_c = ARMED_CYCLES.to_float();
    phi((n_c * e1 - need) / (n_c * var + 0.01).sqrt())
}

// The standard normal distribution function (Abramowitz and Stegun 7.1.26).
fn phi(z) {
    let x = z.abs() / 2.0.sqrt();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let erf = 1.0 - t * (0.254829592 + t * (-0.284496736 + t * (1.421413741 + t * (-1.453152027 + t * 1.061405429)))) * (-x * x).exp();
    if z >= 0.0 { 0.5 * (1.0 + erf) } else { 0.5 * (1.0 - erf) }
}

// The stirring phase is over: its verdict, then learn from its readings.
fn judge() {
    let m = persist.model;
    let reads = state.reads;
    state.reads = [];

    // Stuck mode: a round that shows the vortex ends it; nothing is learned.
    if m.stuck {
        if state.sum <= -STOP {
            m.stuck = false;
            m.p = P_SHAKE;
            stirring_monitor.status = "watching (the bar was freed)";
            log("the stir bar turns again");
        }
        persist.model = m;
        stirring_monitor.stirring_stuck = m.p;
        record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), sum: state.sum, freeing: m.stuck } + parts(m));
        return;
    }

    // Warm-up: the bar is assumed to turn, but a cycle in which no reading
    // differs visibly from the settled culture is not learned from: the bar may
    // be stuck already (M4, run 8), or the vortex miss the optics.
    if m.n < WARM {
        let visible = false;
        for rd in reads { let v = vars(m, rd[0]); if rd[1].abs() > VISIBLE * (v.W0 + v.C0).sqrt() { visible = true; } }
        if !visible {
            m.still += 1;
            persist.model = m;
            if m.still < WARM { wiggle(SHAKE_MIN + SHAKE_STEP * (m.still - 1)); }
            stirring_monitor.status = if m.still >= WARM {
                `no vortex seen in ${m.still} cycles: the bar may be stuck, or the vortex not reach the optics at this level`
            } else {
                `learning: ${m.n} of ${WARM} cycles (${m.still} in a row without a visible vortex)`
            };
            record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), still: m.still, n_o: state.n["o"], n_c: state.n["c"] });
            return;
        }
        m.still = 0;
    }
    m.n += 1;

    // Warm-up: collect each kind's mean and pair scatter; at its end the model of
    // stirred readings starts at the medians (a few odd cycles must not make it
    // too wide): mu, w1 (0.455: the median of chi-square, 1 d.o.f.), c1.
    if m.n <= WARM {
        for k in KINDS { let ms = mean_s2(reads, k); if ms[0] > 0 { m.warm[k].push(ms); } }
        if m.n == WARM {
            for k in KINDS {
                if m.warm[k].len() > 0 {
                    let means = [];
                    let s2s = [];
                    for x in m.warm[k] { means.push(x[1]); if x[0] == 2 { s2s.push(x[2]); } }
                    let mm = median_mad(means);
                    m.mu[k] = mm[0];
                    m.w1[k] = if s2s.len() > 0 { median_mad(s2s)[0] / 0.455 } else { 0.0 };
                    m.c1[k] = max((1.4826 * mm[1]) ** 2 - m.w1[k] / 2.0, 0.0);
                }
                m.warm[k] = [];
            }
        }
        persist.model = m;
        stirring_monitor.status = `learning: ${m.n} of ${WARM} cycles`;
        record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), n_o: state.n["o"], n_c: state.n["c"] });
        return;
    }

    // The cycle's evidence, and the forward filter.
    let L = clamp(state.sum, -CLIP, CLIP);
    let what = parts(m);                // (before learning changes the model)
    let pp = m.p * (1.0 - DELTA) + (1.0 - m.p) * EPS;
    let lo = clamp((pp / (1.0 - pp)).ln() + L, -500.0, 500.0);
    m.p = 1.0 / (1.0 + (-lo).exp());
    m.L = L;
    let det = stuck_moments(m, (MAX_READS / 2).to_float())[0];

    // Learn the model of stirred readings from the first MIN_READS readings
    // (not selected by the stop), paused in proportion to the belief, and not
    // from a cycle that looks more still than stirred.
    let a = if L < 0.0 { (1.0 - m.p) / TAU } else { 0.0 };
    if a > 0.0 {
        let first_reads = if reads.len() > MIN_READS { reads.extract(0, MIN_READS) } else { reads };
        for k in KINDS {
            let ms = mean_s2(first_reads, k);
            let n = ms[0].to_float();
            if n < 1.0 { continue; }
            let v = vars(m, k);
            let w = WINS * (v.C1 + v.W1 / n).sqrt();
            let dm = clamp(ms[1] - m.mu[k], -w, w);
            m.mu[k] += a * dm;
            m.c1[k] += a * (dm * dm - m.w1[k] / n - m.c1[k]);
            if n == 2.0 { m.w1[k] += a * (min(ms[2], 9.0 * v.W1) - m.w1[k]); }
        }
    }

    persist.model = m;
    stirring_monitor.stirring_stuck = m.p;
    if m.p > P_STUCK {
        m.stuck = true;
        persist.model = m;
        state.sweep_i = 0;
        log_warn("the stir bar is stuck: freeing it");
    } else if m.p >= P_SHAKE && L > 0.0 {
        // Only after a cycle that looked still: without evidence the filter
        // relaxes to EPS / (EPS + DELTA), above P_SHAKE.
        wiggle(SHAKE_MIN + (SHAKE_MAX - SHAKE_MIN) * (logit(m.p) - logit(P_SHAKE)) / (logit(P_STUCK) - logit(P_SHAKE)));
    }
    stirring_monitor.detectable = min(det, 99.0);
    stirring_monitor.armed = armed(m);
    stirring_monitor.status = if m.stuck { "the stir bar is stuck: freeing it" }
                              else if det < 0.3 { "cannot tell a stuck bar at this stirring level" } else { "watching" };
    let vo = vars(m, "o");
    let vc = vars(m, "c");
    record(what + #{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), sum: state.sum, evidence: L,
              mu_o: m.mu.o, mu_c: m.mu.c, w1_o: vo.W1, w1_c: vc.W1, c1_o: vo.C1, c1_c: vc.C1,
              w0_o: vo.W0, c0_o: vo.C0, c0_c: vc.C0 });
}

// The first reading of kind `k` (0 if none).
fn first(reads, k) {
    for rd in reads { if rd[0] == k { return rd[1]; } }
    0.0
}

// The median of `xs` and their median absolute deviation.
fn median_mad(xs) {
    let s = xs;
    s.sort();
    let med = s[s.len() / 2];
    let d = [];
    for x in xs { d.push((x - med).abs()); }
    d.sort();
    [med, d[d.len() / 2]]
}

// Of the readings of kind `k`: [count, mean, pair variance (d1 - d2)^2 / 2 of the first two].
fn mean_s2(reads, k) {
    let ds = [];
    for rd in reads { if rd[0] == k { ds.push(rd[1]); } }
    if ds.len() == 0 { return [0, 0.0, 0.0]; }
    let sum = 0.0;
    for d in ds { sum += d; }
    let s2 = if ds.len() >= 2 { (ds[0] - ds[1]) ** 2 / 2.0 } else { 0.0 };
    [ds.len(), sum / ds.len().to_float(), s2]
}

fn logit(p) { (p / (1.0 - p)).ln() }
