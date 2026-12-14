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
//   OD and LED C in turn. Each gives evidence stuck : turning (see `evidence`);
//   measuring stops as soon as the readings show the stirred culture clearly
//   (the sum reaches -CLIP), else after MAX_READS. A turning bar costs a few
//   readings, a stuck one MAX_READS.
//
// The evidence of a cycle feeds a two-state forward filter, turning or stuck.
// The model of the stirred readings is learned per reactor and stirring level;
// in the first WARM cycles after an activation without a model, a change of the
// stirring level, or a press of Relearn, the bar is assumed to turn. The model
// is in docs/measurements/stuck-stirrer/model.md.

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
                   description: "the chance that a bar stuck from now on is noticed within 10 cycles (0: learning, or blind at this level)" });
export("status", #{ default: "", persist: false, label: "Monitor status", group: "Stirring monitor" });
export("relearn", #{ type: "event", label: "Relearn", group: "Stirring monitor",
                     description: "forget what was learned; the bar must turn for the next 20 cycles" });

// LED C: no light below 460 nm (shorter wavelengths may be mutagenic).
const LED = "LEDC";
const LED_LEVEL = 0.1;                   // legacy default level of the LEDs
const LED_GAIN = 9;                      // 256x: in water about 3000 counts settled, room for the vortex's rise
const GAP_S = 0.5;                       // between readings: room for other scripts' measurements
const WARM_READS = 4;                    // readings per stirring phase during the warm-up
const MAX_READS = 8;                     // at most, per stirring phase (a stuck bar gets all)
const HOLD_S = 30.0;                     // the longest we hold `chemostat.stirring`
const VORTEX_S = 4.0;                    // after a pulse train: until the vortex is back (spin-up 1.5 s)

on(event("chemostat.stirring"), "handle_stirring");
on(expired("chemostat.stirring"), "handle_expired");
on(event("chemostat.settled"), "handle_settled");
on(updated("od.spread"), "handle_od");
on(event("stirring_monitor.relearn"), "handle_relearn");

// The learner. Kinds of reading: o (OD, the laser), c (LED C's scatter).
const KINDS = ["o", "c"];
const WARM = 20;                         // cycles that only learn: the bar is assumed to turn
const TAU = 50;                          // cycles: forgetting of the settled statistics
const TAU_R = 100;                       // readings: forgetting of the model of stirred readings
const EPS = 0.00001;                     // P(turning -> stuck) per cycle; sets the false-alarm rate
const DELTA = 0.01;                      // P(stuck -> turning) per cycle
const CLIP = 4.0;                        // nats: cap of the evidence, per reading and per cycle
const WINS = 3.0;                        // learning winsorises at 3 SD
const PI0 = 0.01;                        // the share of turning cycles that look stuck: start
const PI_MIN = 0.002;                    //   (up to 8 readings: a turning bar rarely looks still in all)
const PI_MAX = 0.9;
const FLOOR0 = #{ o: 0.003, c: 0.005 };  // the least SD of a still reading (log); c covers the
                                         // offset of about +0.002 seen between two LED shots
const FLOOR1 = #{ o: 0.003, c: 0.003 };  // the least SD of a stirred reading (log)
// Wiggling: as soon as the bar may be stuck, the next stirring phase begins with
// pulse trains (through `chemostat.stir_override`) of about `wiggle` seconds; the effort grows
// with the belief. A turning bar keeps the belief near 1e-7.
const P_SHAKE = 0.0005;                  // wiggle from this belief on (one still-looking cycle)
const SHAKE_MIN = 1.0;                   // s: the first attempt
const SHAKE_STEP = 4.0;                  // s more per 3 nats (about one stuck cycle)
const SHAKE_MAX = 9.0;                   // s (at most 3 trains of 3 s)
// Stuck mode: above P_STUCK each stirring phase is spent freeing the bar, for up
// to FREE_S: rounds of a random pulse train and FREE_READS readings, until a round
// shows the vortex.
const P_STUCK = 0.9;
const FREE_READS = 4;
const FREE_S = 40.0;                     // s of a stirring phase spent freeing
// Pulse trains: at most TRAIN s each, pulse time (on, then off) log-uniform
// between ON_MIN and the effort / 5 (wiggle) or FREE_ON_MAX (stuck mode).
const TRAIN = 3.0;
const ON_MIN = 0.05;
const FREE_ON_MAX = 2.0;
const VISIBLE = 5.0;                     // warm-up: a cycle counts only if a reading is this many
                                         //   still SDs from the settled one (the bar may be stuck)
const SHIFT = 1.0;                       // a stirred reading tells only if its mean is this many SD
const WIDE = 4.0;                        //   away from the still one, or its variance this many times larger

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
state.sum = 0.0;                         // their evidence
state.done = false;                      // enough readings this phase
state.settled = #{};                     // this cycle's settled readings
state.wiggle = 0.0;                      // s of pulse trains at the next stirring phase
state.trains = [];                       // pulse trains still to come: [on_s, pulses]
state.on_s = 0.0;
state.pulses = 0;
state.seed = 0;

// ---- stirring -----------------------------------------------------------------

fn handle_stirring(info) {
    state.gen += 1;
    state.t0 = now();
    state.phase = "stirring";
    state.reads = [];
    state.tries = 0;
    state.sum = 0.0;
    state.done = persist.model.len() == 0 || !("ref" in persist.model) || persist.model.ref.len() < 2;   // no reference yet
    state.next = "o";
    state.busy = false;
    if state.done { state.phase = ""; return; }
    let m = persist.model;
    hold("chemostat.stirring", if m.stuck { FREE_S + HOLD_S } else { HOLD_S + state.wiggle + VORTEX_S });
    if m.stuck {
        free_round();
    } else if state.wiggle > 0.0 {
        let s = state.wiggle;
        state.wiggle = 0.0;
        let hi = max(ON_MIN, s / 5.0);
        let trains = [];
        let left = s;
        while left > 0.01 {
            let t = train(hi, min(TRAIN, left));
            trains.push(t);
            left -= max(min(TRAIN, left), 2.0 * t[0] * t[1]);
        }
        pulse_trains("wiggle", s, trains);
    } else {
        read();
    }
}

// ---- pulse trains (through chemostat.stir_override, while we hold `stirring`)

fn free_round() {
    state.reads = [];
    state.tries = 0;
    state.sum = 0.0;
    state.next = if rnd() < 0.5 { "o" } else { "c" };
    state.done = false;
    pulse_trains("free", TRAIN, [train(FREE_ON_MAX, TRAIN)]);
}

// A train of about `len` s, pulse time log-uniform in [ON_MIN, hi]: [on_s, pulses].
fn train(hi, len) {
    let d = ON_MIN * (max(hi, ON_MIN) / ON_MIN) ** rnd();
    [d, max(1, (len / (2.0 * d) + 0.5).to_int())]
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
        if m.n >= WARM {
            state.sum += evidence(m, kind, d);
            if state.sum <= -CLIP { state.done = true; }     // clearly stirred
        } else if state.reads.len() >= WARM_READS {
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
    let m = #{ level: level, n: 0, n0: 0, still: 0, stuck: false, p: EPS / (EPS + DELTA), pi: PI0, dark: 0.0,
               ref: #{}, w: #{}, dv: #{}, v0: #{}, mu: #{}, v: #{}, warm: #{} };
    for k in KINDS { m.w[k] = 0.0; m.dv[k] = 0.0; m.v0[k] = FLOOR0[k] * FLOOR0[k]; m.mu[k] = 0.0; m.v[k] = 0.0; m.warm[k] = []; }
    m
}

// The settled readings of a cycle: the reference for the next stirring phase,
// and the scatter of still readings (V0).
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
        // A stirred reading against the reference of the previous cycle, if the bar is stuck.
        m.v0[k] = max(m.w[k] + m.dv[k], FLOOR0[k] * FLOOR0[k]);
    }
    m.ref = ref;
    m.dark = st.dark;
    persist.model = m;
}

// The variances of a still and of a stirred reading of kind `k`, and whether
// the stirred ones differ enough to tell.
fn vars(m, k) {
    let V0 = m.v0[k];
    let V1 = max(max(m.v[k], FLOOR1[k] * FLOOR1[k]), V0);
    let tells = m.mu[k].abs() >= SHIFT * V1.sqrt() || V1 >= WIDE * V0;
    [V0, V1, tells]
}

// Evidence stuck : turning of one reading, d = ln(reading) - ln(reference):
// stuck N(0, V0), turning N(mu, V1).
fn evidence(m, k, d) {
    let vv = vars(m, k);
    if !vv[2] { return 0.0; }
    let V0 = vv[0];
    let V1 = vv[1];
    let mu = m.mu[k];
    clamp(0.5 * (V1 / V0).ln() - d * d / (2.0 * V0) + (d - mu) * (d - mu) / (2.0 * V1), -CLIP, CLIP)
}

// The expected evidence of one stuck reading of kind `k` (the KL divergence).
fn expected(m, k) {
    let vv = vars(m, k);
    if !vv[2] { return 0.0; }
    let mu = m.mu[k];
    min(0.5 * ((vv[1] / vv[0]).ln() + vv[0] / vv[1] + mu * mu / vv[1] - 1.0), CLIP)
}

// Wiggle the bar for about `s` seconds at the next stirring phase.
fn wiggle(s) { state.wiggle = clamp(s, SHAKE_MIN, SHAKE_MAX); }

// `armed`: the chance that a bar stuck from now on is believed stuck (p > 0.9)
// within ARMED_CYCLES cycles. One stuck cycle's evidence S is the sum of
// MAX_READS readings (half of each kind); under "stuck" a reading's evidence is
// clip(c + a z^2 + b z) with z ~ N(0, 1): its mean and variance by
// Gauss-Hermite (5 points), and S taken as normal. Through the cycle's clip and
// the pi cap (Gauss-Hermite again) that gives the mean and variance of a
// cycle's evidence; the sum over ARMED_CYCLES cycles, taken as normal, must
// lift the belief from about EPS (where turning keeps it) to 0.9.
const ARMED_CYCLES = 10;
const GH_X = [0.0, 1.3556262, -1.3556262, 2.8569700, -2.8569700];
const GH_W = [0.5333333, 0.2220759, 0.2220759, 0.0112574, 0.0112574];
fn armed(m) {
    let ms = 0.0;
    let vs = 0.0;
    let n = MAX_READS / 2;
    for k in KINDS {
        let vv = vars(m, k);
        if !vv[2] { continue; }
        let V0 = vv[0];
        let V1 = vv[1];
        let mu = m.mu[k];
        let a = -0.5 + V0 / (2.0 * V1);
        let b = -mu * V0.sqrt() / V1;
        let c = 0.5 * (V1 / V0).ln() + mu * mu / (2.0 * V1);
        let r1 = 0.0;
        let r2 = 0.0;
        for i in 0..5 {
            let z = GH_X[i];
            let l = clamp(c + a * z * z + b * z, -CLIP, CLIP);
            r1 += GH_W[i] * l;
            r2 += GH_W[i] * l * l;
        }
        ms += n * r1;
        vs += n * max(r2 - r1 * r1, 0.0);
    }
    if ms <= 0.0 { return 0.0; }
    let e1 = 0.0;
    let e2 = 0.0;
    for i in 0..5 {
        let L = clamp(ms + vs.sqrt() * GH_X[i], -CLIP, CLIP);
        let Lm = -(m.pi + (1.0 - m.pi) * (-L).exp()).ln();
        e1 += GH_W[i] * Lm;
        e2 += GH_W[i] * Lm * Lm;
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
        if state.sum <= -CLIP {
            m.stuck = false;
            m.p = P_SHAKE;
            stirring_monitor.status = "watching (the bar was freed)";
            log("the stir bar turns again");
        }
        persist.model = m;
        stirring_monitor.stirring_stuck = m.p;
        record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), sum: state.sum, freeing: m.stuck });
        return;
    }

    // Warm-up: the bar is assumed to turn, but a cycle in which no reading
    // differs visibly from the settled culture is not learned from: the bar may
    // be stuck already (M4, run 8), or the vortex miss the optics.
    if m.n < WARM {
        let visible = false;
        for rd in reads { if rd[1].abs() > VISIBLE * m.v0[rd[0]].sqrt() { visible = true; } }
        if !visible {
            m.still += 1;
            persist.model = m;
            if m.still < WARM { wiggle(SHAKE_MIN + SHAKE_STEP * (m.still - 1)); }
            stirring_monitor.status = if m.still >= WARM {
                `no vortex seen in ${m.still} cycles: the bar may be stuck, or the vortex not reach the optics at this level`
            } else {
                `learning: ${m.n} of ${WARM} cycles (${m.still} in a row without a visible vortex)`
            };
            record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), still: m.still });
            return;
        }
        m.still = 0;
    }
    m.n += 1;

    // Warm-up: collect; at its end the model of stirred readings starts at the
    // median and the MAD (a few odd readings must not make it too wide).
    if m.n <= WARM {
        for rd in reads { m.warm[rd[0]].push(rd[1]); }
        if m.n == WARM {
            for k in KINDS {
                if m.warm[k].len() > 0 {
                    let mm = median_mad(m.warm[k]);
                    m.mu[k] = mm[0];
                    m.v[k] = (1.4826 * mm[1]) ** 2;
                }
                m.warm[k] = [];
            }
        }
        persist.model = m;
        stirring_monitor.status = `learning: ${m.n} of ${WARM} cycles`;
        record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c") });
        return;
    }

    // The cycle's evidence, with a share pi of turning cycles that look stuck.
    let L = clamp(state.sum, -CLIP, CLIP);
    let eL = (-L).exp();
    let r = m.pi / (m.pi + (1.0 - m.pi) * eL);   // "this turning cycle merely looks stuck"
    let Lm = -(m.pi + (1.0 - m.pi) * eL).ln();
    let det = 0.0;
    for k in KINDS { det += expected(m, k); }
    det = min(det, -(m.pi.ln()));

    // The forward filter.
    let pp = m.p * (1.0 - DELTA) + (1.0 - m.p) * EPS;
    let lo = clamp((pp / (1.0 - pp)).ln() + Lm, -500.0, 500.0);
    m.p = 1.0 / (1.0 + (-lo).exp());

    // Learn the model of stirred readings, paused in proportion to the belief.
    // pi learns only from cycles that come while the bar is believed to turn:
    // an isolated still-looking cycle raises it, a run of them (stuck) not.
    let a = if pp < P_SHAKE { 1.0 / TAU } else { 0.0 };
    m.pi = clamp(m.pi + a * (r - m.pi), PI_MIN, PI_MAX);
    let ar = (1.0 - m.p) * (1.0 - r) / TAU_R;
    for rd in reads {
        let k = rd[0];
        let V1 = vars(m, k)[1];
        let s = step(m.mu[k], m.v[k], rd[1], ar, V1);
        m.mu[k] = s[0];
        m.v[k] = s[1];
    }

    persist.model = m;
    stirring_monitor.stirring_stuck = m.p;
    if m.p > P_STUCK {
        m.stuck = true;
        persist.model = m;
        log_warn("the stir bar is stuck: freeing it");
    } else if m.p >= P_SHAKE {
        wiggle(SHAKE_MIN + SHAKE_STEP * ((m.p / (1.0 - m.p)).ln() - (P_SHAKE / (1.0 - P_SHAKE)).ln()) / 3.0);
    }
    stirring_monitor.detectable = det;
    stirring_monitor.armed = armed(m);
    stirring_monitor.status = if m.stuck { "the stir bar is stuck: freeing it" }
                              else if det < 0.3 { "cannot tell a stuck bar at this stirring level" } else { "watching" };
    record(#{ reads: reads.len(), first_o: first(reads, "o"), first_c: first(reads, "c"), sum: state.sum, evidence: Lm,
              mu_o: m.mu.o, mu_c: m.mu.c, v1_o: vars(m, "o")[1], v1_c: vars(m, "c")[1], v0_o: m.v0.o, v0_c: m.v0.c, pi: m.pi });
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

// A running mean `mu` and variance `v` with weight `a`, the step winsorised at
// WINS SD of `var`: the new [mu, v].
fn step(mu, v, x, a, var) {
    let w = WINS * var.sqrt();
    let d = clamp(x - mu, -w, w);
    [mu + a * d, (1.0 - a) * (v + a * d * d)]
}
