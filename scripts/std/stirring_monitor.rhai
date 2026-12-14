// std/stirring_monitor.rhai: watches for a stuck stir bar.
//
// Every cycle it compares the stirred culture with the settled one. While the
// chemostat still stirs (it holds `chemostat.stirring`) it takes 4 OD readings
// and the scatter of LED C (500 nm, CLEAR band) against the dark; once the
// culture has settled (it holds `chemostat.settled`) the scatter again, and it
// takes the OD readings that `od` makes then (`od.raw`, `od.spread`). A cycle
// whose settled OD does not arrive (od not calibrated) uses the scatter alone.
//
// From these it learns how the stirred culture differs from the settled one
// (see `learn`), and from that how much it believes the bar is stuck. It assumes
// that the bar turns in the first WARM cycles after an activation without a
// model, a change of the stirring level, or a press of Relearn.

describe(#{ title: "Stirring monitor",
            description: "Learns how the stirred culture differs from the settled one, and from that whether the stir bar is stuck." });
needs(["chemostat", "od"]);
export("stirring_stuck", #{ default: 0.0, min: 0.0, max: 1.0, record: true, label: "Stirring stuck", group: "Stirring monitor",
                            plot: "Stirring", overview: true, precision: 2,
                            description: "how much the monitor believes that the stir bar is stuck (0 to 1)" });
export("detectable", #{ default: 0.0, record: true, label: "Detectability", group: "Stirring monitor", advanced: true, precision: 2,
                        description: "how much a stuck cycle tells (nats); below about 0.3 the monitor is nearly blind" });
export("status", #{ default: "", persist: false, label: "Monitor status", group: "Stirring monitor" });
export("relearn", #{ type: "event", label: "Relearn", group: "Stirring monitor",
                     description: "forget what was learned; the bar must turn for the next 20 cycles" });

// LED C: no light below 460 nm (shorter wavelengths may be mutagenic).
const LED = "LEDC";
const LED_LEVEL = 0.1;                   // legacy default level of the LEDs
const LED_GAIN = 9;                      // 256x: in water about 3000 counts settled, room for the vortex's rise
const HOLD_S = 15.0;                     // the longest the chemostat waits for us

on(event("chemostat.stirring"), "handle_stirring");
on(event("chemostat.settled"), "handle_settled");
on(updated("od.spread"), "handle_od");
on(event("stirring_monitor.relearn"), "handle_relearn");

state.phase = "";                        // "stirred", "settled" or "": what is being measured
state.cycle = #{};                       // the measurements of this cycle

// The learner (designed and checked against the recorded data, docs/measurements/stuck-stirrer/):
// a two-state forward filter, turning or stuck, over per-cycle features.
const FEATURES = ["s", "c"];             // s: the OD spread, c: LED C's scatter (log ratios stirred/settled)
const WARM = 20;                         // cycles that only learn: the bar is assumed to turn
const TAU = 50;                          // cycles: forgetting
const EPS = 0.00001;                     // P(turning -> stuck) per cycle; sets the false-alarm rate
const DELTA = 0.01;                      // P(stuck -> turning) per cycle
const CLIP = 4.0;                        // nats: cap of the evidence, per feature and per cycle
const WINS = 3.0;                        // learning winsorises at 3 SD
const PI0 = 0.05;                        // the share of turning cycles that look stuck: start
const PI_MIN = 0.02;
const PI_MAX = 0.9;
const CV_EPS = 0.0001;                   // added to the relative spread
const FLOOR = #{ s: 0.3, c: 0.003 };     // the least SD of a feature

persist.model = #{};                     // empty: nothing learned yet

// ---- measuring ----------------------------------------------------------

// The chemostat emits `stirring` only while it stirs.
fn handle_stirring(info) {
    finish();                            // a previous cycle still open: without its settled OD
    state.phase = "stirred";
    state.cycle = #{ level: chemostat.stir_level };
    hold("chemostat.stirring", HOLD_S);
    measure(request(true), "handle_stirred");
}

fn handle_stirred(info, result) {
    release("chemostat.stirring");
    if state.phase != "stirred" { return; }
    state.phase = "";
    if info.error != () { log_warn(`stirred measurement: ${info.error}`); }
    if result.od == () || result.spectra == () { state.cycle = #{}; return; }
    let led = led_of(result);
    if led == () { state.cycle = #{}; return; }
    state.cycle.od_on = mean(result.od);
    state.cycle.sd_on = sd(result.od);
    state.cycle.led_on = led;
}

fn handle_settled(info) {
    if !("led_on" in state.cycle) { return; }   // no stirred measurement this cycle
    state.phase = "settled";
    hold("chemostat.settled", 10.0);
    measure(request(false), "handle_settled_led");
}

fn handle_settled_led(info, result) {
    release("chemostat.settled");
    if state.phase != "settled" { return; }
    if info.error != () { log_warn(`settled measurement: ${info.error}`); }
    let led = if result.spectra == () { () } else { led_of(result) };
    if led == () { state.cycle = #{}; state.phase = ""; return; }
    state.cycle.led_off = led;
    if "od_off" in state.cycle { finish(); }
}

// od's settled measurement of this cycle.
fn handle_od(info, value) {
    if state.phase != "settled" || !("led_on" in state.cycle) { return; }
    state.cycle.od_off = od.raw;
    state.cycle.sd_off = od.spread;
    if "led_off" in state.cycle { finish(); }
}

// The cycle is complete (or as complete as it gets): learn from it.
fn finish() {
    let c = state.cycle;
    state.cycle = #{};
    state.phase = "";
    if !("led_on" in c) || !("led_off" in c) { return; }
    learn(c);
}

fn request(with_od) {
    let req = #{ spectra: #{
        dark: #{ bands: ["CLEAR"], gain: LED_GAIN, steps: 255 },   // whatever is on: normally nothing
        led:  #{ bands: ["CLEAR"], gain: LED_GAIN, steps: 255, light: led_light() },
    } };
    if with_od { req.od = 4; }
    req
}

fn led_light() { let l = #{}; l[LED] = LED_LEVEL; l }

// LED C's scatter: its CLEAR counts above the dark ones (at least 1).
fn led_of(result) {
    let s = result.spectra;
    if s.dark == () || s.led == () { return (); }
    max(s.led.CLEAR - s.dark.CLEAR, 1.0)
}

fn mean(xs) {
    let sum = 0.0;
    for x in xs { sum += x; }
    sum / xs.len()
}

fn sd(xs) {
    let n = xs.len();
    if n < 2 { return 0.0; }
    let m = mean(xs);
    let ss = 0.0;
    for x in xs { ss += (x - m) * (x - m); }
    (ss / (n - 1)).sqrt()
}

// ---- learning -------------------------------------------------------------

fn handle_relearn(info) {
    persist.model = #{};
    stirring_monitor.stirring_stuck = 0.0;
    stirring_monitor.detectable = 0.0;
    stirring_monitor.status = "relearning";
}

fn new_model(level) {
    let m = #{ level: level, n: 0, n0: 0, p: EPS / (EPS + DELTA), pi: PI0, mu: #{}, v: #{}, v0: #{}, prev: #{}, warm: #{} };
    for f in FEATURES { m.mu[f] = 0.0; m.v[f] = 0.0; m.v0[f] = 0.0; m.prev[f] = (); m.warm[f] = []; }
    m
}

// One cycle `c`: the features, then the noise of a stuck cycle, then the
// belief, then the model of a turning bar.
fn learn(c) {
    let m = persist.model;
    if m.len() == 0 || m.level != c.level { m = new_model(c.level); }

    // Log ratios stirred/settled (x), and the settled values (y). Without the
    // settled OD (od not calibrated) only the scatter.
    let x = #{};
    let y = #{};
    if "od_off" in c && c.od_off > 0.0 && c.od_on > 0.0 {
        y.s = (c.sd_off / c.od_off + CV_EPS).ln();
        x.s = (c.sd_on / c.od_on + CV_EPS).ln() - y.s;
    }
    y.c = c.led_off.ln();
    x.c = c.led_on.ln() - y.c;

    // 1. A stuck stirred measurement is another settled one: its noise is that
    //    between consecutive settled measurements, learned always, also while stuck.
    m.n0 += 1;
    let a0 = 1.0 / min(m.n0, TAU);
    for f in FEATURES {
        if !(f in y) { continue; }
        if m.prev[f] != () {
            let d2 = (y[f] - m.prev[f]) ** 2;
            if m.n0 > 5 { d2 = min(d2, WINS * WINS * max(m.v0[f], FLOOR[f] * FLOOR[f])); }
            m.v0[f] += a0 * (d2 - m.v0[f]);
        }
        m.prev[f] = y[f];
    }
    m.n += 1;
    let V = #{};                         // one variance for both models
    for f in FEATURES { V[f] = max(max(m.v[f], m.v0[f]), FLOOR[f] * FLOOR[f]); }

    // 2. Warm-up: collect only. At its end the model of the turning bar starts
    //    at the median and the median absolute deviation: a few odd cycles (on the
    //    device, at the start) must not make it so wide that it cannot tell.
    if m.n <= WARM {
        for f in FEATURES {
            if f in x { m.warm[f].push(x[f]); }
        }
        if m.n == WARM {
            for f in FEATURES {
                if m.warm[f].len() > 0 {
                    let mm = median_mad(m.warm[f]);
                    m.mu[f] = mm[0];
                    m.v[f] = (1.4826 * mm[1]) ** 2;
                }
                m.warm[f] = [];
            }
        }
        persist.model = m;
        stirring_monitor.status = `learning: ${m.n} of ${WARM} cycles`;
        record(#{ led_on: c.led_on, led_off: c.led_off, x_s: if "s" in x { x.s } else { 0.0 }, x_c: x.c });
        return;
    }

    // 3. Evidence stuck : turning (a shift of the mean only), with a share pi of
    //    turning cycles that look stuck.
    let L = 0.0;
    let det = 0.0;
    for f in FEATURES {
        if f in x { L += clamp(m.mu[f] * (m.mu[f] - 2.0 * x[f]) / (2.0 * V[f]), -CLIP, CLIP); }
        det += m.mu[f] * m.mu[f] / (2.0 * V[f]);
    }
    L = clamp(L, -CLIP, CLIP);
    let eL = (-L).exp();
    let r = m.pi / (m.pi + (1.0 - m.pi) * eL);   // "this turning cycle merely looks stuck"
    L = -(m.pi + (1.0 - m.pi) * eL).ln();
    det = min(det, -(m.pi.ln()));

    // 4. The forward filter.
    let pp = m.p * (1.0 - DELTA) + (1.0 - m.p) * EPS;
    let lo = clamp((pp / (1.0 - pp)).ln() + L, -500.0, 500.0);
    m.p = 1.0 / (1.0 + (-lo).exp());

    // 5. Learn the turning model, paused in proportion to the belief.
    let a = (1.0 - m.p) / TAU;
    m.pi = clamp(m.pi + a * (r - m.pi), PI_MIN, PI_MAX);
    a *= 1.0 - r;
    for f in FEATURES {
        if f in x { let s = step(m.mu[f], m.v[f], x[f], a, V[f], true); m.mu[f] = s[0]; m.v[f] = s[1]; }
    }

    persist.model = m;
    stirring_monitor.stirring_stuck = m.p;
    stirring_monitor.detectable = det;
    stirring_monitor.status = if m.p > 0.9 { "the stir bar is stuck" }
                              else if det < 0.3 { "cannot tell a stuck bar at this stirring level" } else { "watching" };
    record(#{ led_on: c.led_on, led_off: c.led_off, x_s: if "s" in x { x.s } else { 0.0 }, x_c: x.c, mu_s: m.mu.s, mu_c: m.mu.c,
              v_s: V.s, v_c: V.c, pi: m.pi, evidence: L });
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
// WINS SD: the new [mu, v].
fn step(mu, v, x, a, var, robust) {
    let d = x - mu;
    if robust { let w = WINS * var.sqrt(); d = clamp(d, -w, w); }
    [mu + a * d, (1.0 - a) * (v + a * d * d)]
}
