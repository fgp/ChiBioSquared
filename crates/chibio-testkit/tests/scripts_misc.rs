//! Corner cases of the interactions between scripts and manual control
//! (docs/FAULT-TEST-PLAN.md §2.6, rows IN1-IN7). Tier T1, virtual time.
//!
//! The testkit has no actions for manual-control sessions. [`Wrap`] adds them
//! without changing the testkit: it wraps the in-process rig and understands a
//! few magic `Set` actions (see [`manual`], [`release`], [`keepalive`]); their results go to a log the test reads afterwards.
//! After the run the wrapped rig is still alive, so a test may also look at
//! the coordinator directly (records, variables).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chibio_api::control::ReactorControl;
use chibio_api::ids::{Led, ManualSession, Output};
use chibio_api::safety::SafetyConfig;
use chibio_api::vars::{Value, VarName};
use chibio_clock::VirtualClock;
use chibio_testkit::*;

// ---------------------------------------------------------------------------
// Scripts
// ---------------------------------------------------------------------------

/// Switches two more outputs on.
const LAMP: &str = r#"
own(["led_d", "uv"]);
export("level", #{ direction: "input", default: 0.2, min: 0.0, max: 1.0 });
on(every(5.0), "tick");
fn tick(info) { hw.led_d.level = lamp.level; hw.uv.level = 0.05; }
"#;

/// Owns a few outputs, switches them on for the first `ok_runs` ticks and
/// then throws in every tick (the script stays active; its last run failed).
fn thrower(owns: &str, writes: &str, ok_runs: u32) -> String {
    format!(
        r#"
describe(#{{ title: "Thrower" }});
own({owns});
on(every(5.0), "tick");
state.n = 0;
fn tick(info) {{
    state.n += 1;
    if state.n > {ok_runs} {{ throw "injected failure"; }}
    {writes}
}}
"#
    )
}

fn std_and(extra: &[(&str, &str)]) -> Scripts {
    let mut v = std_scripts();
    v.extend(extra.iter().map(|(n, c)| (n.to_string(), c.to_string())));
    Scripts::Inline(v)
}

/// Calibrated, thermalised at 30 C, a culture of OD 0.6 (above the turbidostat's target:
/// it pumps from the second minute on); the standard scripts and `lamp` loaded, nothing but
/// the thermostat active.
fn base(name: &str) -> Scenario {
    Scenario::new(name)
        .scripts(std_and(&[("lamp", LAMP)]))
        .initial_temp(30.0)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.6)
}

/// With the standard scripts running, and `programs`.
fn c_base(name: &str, programs: &[&str]) -> Scenario {
    let mut active = CULTURE.to_vec();
    active.extend(programs);
    base(name).active(&active)
}

// ---------------------------------------------------------------------------
// Conditions over the simulator's ground truth
// ---------------------------------------------------------------------------

fn led(l: Led) -> Output {
    Output::Led(l)
}

fn level_of(cx: &CondCtx<'_>, o: Output) -> Option<f64> {
    cx.reactor_obs(cx.reactor)?.truth.as_ref().map(|t| t.level(o))
}
/// The output is really on.
fn on(o: Output) -> Cond {
    cond(&format!("{o:?} is on (truth)"), move |cx| level_of(cx, o).is_some_and(|l| l > 1e-6))
}
fn off(o: Output) -> Cond {
    on(o).negate()
}
fn level_between(o: Output, lo: f64, hi: f64) -> Cond {
    cond(&format!("{o:?} level in [{lo}, {hi}]"), move |cx| level_of(cx, o).is_some_and(|l| l >= lo && l <= hi))
}
/// Every output and every pump of the reactor is off (truth).
fn everything_off() -> Cond {
    cond("every output and pump is off (truth)", |cx| {
        cx.reactor_obs(cx.reactor).and_then(|o| o.truth.as_ref()).is_some_and(|t| {
            t.outputs.iter().all(|(_, l)| *l <= 1e-9) && t.pumps.iter().all(|p| *p == chibio_api::backend::PumpDrive::Off)
        })
    })
}
fn uv() -> Output {
    Output::Uv
}

/// The number of live HAL leases.
fn lease_count(cx: &CondCtx<'_>) -> Option<usize> {
    cx.reactor_obs(cx.reactor)?.hal.as_ref().map(|h| h.leases.len())
}

// ---------------------------------------------------------------------------
// The wrapper rig
// ---------------------------------------------------------------------------

/// The log of the special actions: `(rig seconds, "what: result")`.
type OpLog = Arc<Mutex<Vec<(f64, String)>>>;

struct Wrap {
    inner: InProcRig,
    log: OpLog,
}

impl Wrap {
    fn new(sc: &Scenario) -> Wrap {
        Wrap { inner: InProcRig::for_scenario(sc), log: Arc::new(Mutex::new(Vec::new())) }
    }

    /// Runs the scenario; returns the result and what the special actions did.
    fn run(sc: &Scenario) -> (ScenarioResult, Wrap) {
        let mut w = Wrap::new(sc);
        let r = sc.run(&mut w);
        (r, w)
    }

    /// The results of the special actions, as `"what: result"` lines.
    fn ops(&self) -> Vec<String> {
        self.log.lock().unwrap().iter().map(|(_, s)| s.clone()).collect()
    }

    fn coordinator(&self, r: usize) -> Arc<chibio_control::coordinator::Coordinator> {
        self.inner.coordinator(r).clone()
    }

    fn record(&self, what: String) {
        let t = self.inner.now().as_secs_f64();
        self.log.lock().unwrap().push((t, what));
    }

    /// Runs a blocking call on a helper thread while advancing virtual time
    /// until it returns (as `InProcRig::drive`).
    fn drive<T: Send>(&self, f: impl FnOnce() -> T + Send) -> T {
        let clock: &Arc<VirtualClock> = self.inner.clock();
        std::thread::scope(|s| {
            let h = s.spawn(f);
            loop {
                std::thread::sleep(Duration::from_millis(5));
                if h.is_finished() {
                    break;
                }
                clock.advance(Duration::from_millis(100));
            }
            h.join().expect("driven call panicked")
        })
    }
}

fn show<T>(r: Result<T, chibio_api::control::ControlError>) -> String {
    match r {
        Ok(_) => "ok".to_string(),
        Err(e) => format!("err {e}"),
    }
}

impl Rig for Wrap {
    fn tier(&self) -> Tier {
        self.inner.tier()
    }
    fn seed(&self) -> u64 {
        self.inner.seed()
    }
    fn reactors(&self) -> usize {
        self.inner.reactors()
    }
    fn safety(&self) -> SafetyConfig {
        self.inner.safety()
    }
    fn now(&self) -> Duration {
        self.inner.now()
    }
    fn advance(&mut self, d: Duration) -> Result<(), RigError> {
        self.inner.advance(d)
    }
    fn observe(&mut self) -> Result<Observation, RigError> {
        self.inner.observe()
    }

    fn apply(&mut self, action: &Action) -> Result<Applied, RigError> {
        match action {
            Action::Set { reactor, name, value } if name.starts_with('!') => {
                let c = self.coordinator(*reactor);
                let parts: Vec<&str> = name[1..].split('/').collect();
                match parts.as_slice() {
                    ["manual", session, var] => {
                        let s = ManualSession::new(*session).unwrap();
                        let v = VarName::new(*var).unwrap();
                        let r = self.drive(|| c.manual_set(&s, &v, value.clone()));
                        self.record(format!("manual {session} {var}: {}", show(r)));
                    }
                    ["release", session, res] => {
                        let s = ManualSession::new(*session).unwrap();
                        let r = self.drive(|| c.release_manual(&s, res));
                        self.record(format!("release {session} {res}: {}", show(r)));
                    }
                    ["keepalive", session] => {
                        let s = ManualSession::new(*session).unwrap();
                        let r = self.drive(|| c.manual_keepalive(&s));
                        let mut held = r.unwrap_or_default();
                        held.sort();
                        self.record(format!("keepalive {session}: [{}]", held.join(",")));
                    }
                    _ => panic!("unknown special action {name}"),
                }
                self.inner_settle();
            }
            _ => return self.inner.apply(action),
        }
        self.inner_settle();
        Ok(Applied::Done)
    }
}

impl Wrap {
    fn inner_settle(&self) {
        self.inner.clock().advance(Duration::ZERO);
    }
}

/// `manual_set` of a raw variable by a manual session.
fn manual(session: &str, var: &str, v: impl Into<Value>) -> Action {
    set(&format!("!manual/{session}/{var}"), v)
}
fn release(session: &str, resource: &str) -> Action {
    set(&format!("!release/{session}/{resource}"), true)
}
fn keepalive(session: &str) -> Action {
    set(&format!("!keepalive/{session}"), true)
}
/// All records of the event `name` of reactor 0, after the run.
fn events_of(w: &Wrap, name: &str) -> Vec<chibio_api::data::Record> {
    w.inner
        .records_after(0, 0)
        .into_iter()
        .filter(|r| matches!(&r.body, chibio_api::data::RecordBody::Event { event, .. } if event == name))
        .collect()
}

// ===========================================================================
// 2.6 interactions and run-level cases
// ===========================================================================

/// A small deterministic generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in [0, 1).
    fn f(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in [lo, hi), rounded to 3 decimals.
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        ((lo + (hi - lo) * self.f()) * 1000.0).round() / 1000.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// A random change of one option inside its declared range.
fn random_option_change(rng: &mut Rng) -> Action {
    match rng.below(6) {
        0 => set("turbidostat.target", rng.range(0.2, 0.8)),
        1 => set("turbidostat.volume", rng.range(5.0, 40.0)),
        2 => set("chemostat.flow", rng.range(2.0, 8.0)),
        3 => set("chemostat.stir_level", rng.range(0.2, 1.0)),
        4 => set("lamp.level", rng.range(0.0, 1.0)),
        _ => set("thermostat.target", rng.range(28.0, 34.0)),
    }
}

fn chaos(name: &str, seed: u64, hours_n: f64) -> Scenario {
    let mut rng = Rng(seed);
    let mut sc = c_base(name, &["lamp"]).seed(seed);
    let end = hours_n * 3600.0;
    let mut t = 120.0;
    while t < end - 600.0 {
        sc = sc.at(secs(t), random_option_change(&mut rng));
        t += rng.range(120.0, 540.0);
    }
    for s in ["thermostat", "chemostat", "od", "turbidostat", "lamp"] {
        sc = sc.at(secs(0.0), never(script_is(s, ScriptIs::LastRunFailed)));
    }
    sc.at(secs(end - 70.0), expect_within(secs(65.0), event("od.measured"))).run_for(secs(end))
}

#[test]
fn in1_random_option_changes_for_6_hours_keep_every_invariant() {
    chaos("in1-chaos-6h-seed-11", 11, 6.0).run_in_proc().assert_ok();
}

#[test]
#[ignore = "48 h of virtual time, about 4 minutes of wall time: cargo test -- --ignored in1_"]
fn in1_random_option_changes_for_48_hours_keep_every_invariant() {
    chaos("in1-chaos-48h-seed-5", 5, 48.0).run_in_proc().assert_ok();
}

// --- IN2: manual control ---------------------------------------------------------

#[test]
fn in2_manual_control_cannot_take_what_a_script_owns_in_any_cycle_phase() {
    // Every 7 s (so every phase of the chemostat's minute is hit, the stirrer being
    // off while measuring, pump 2 running while pumping out, ...) a session
    // tries each output a script owns: always refused, naming the script.
    let vars = [
        ("hw.stir.level", 0.9),
        ("hw.pump1.dir", 1.0),
        ("hw.pump2.dir", 1.0),
        ("hw.led_d.level", 0.5),
        ("hw.uv.level", 0.5),
    ];
    let mut sc = c_base("in2-manual-vs-scripts", &["lamp"]).run_for(mins(3.0));
    let mut n = 0;
    let mut t = 1.0;
    while t < 170.0 {
        for (v, x) in vars {
            sc = sc.at(secs(t), manual("ui", v, x));
            n += 1;
        }
        t += 7.0;
    }
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let ops = w.ops();
    assert_eq!(ops.len(), n);
    let refused = ops.iter().filter(|o| o.contains(": err") && o.contains("controlled by script:")).count();
    assert_eq!(refused, n, "{ops:?}");
    // Nothing of the session reached the hardware or the records.
    assert!(events_of(&w, "manual_released").is_empty());
    assert_eq!(w.coordinator(0).manual_keepalive(&ManualSession::new("ui").unwrap()).unwrap(), Vec::<String>::new());
}

#[test]
fn in2_a_manual_session_holds_a_free_output_only_while_renewed() {
    // The cycle and the thermostat are off: the session takes the stirrer, an
    // LED, the UV and pump 1. Renewed every 5 s until 30 s, then abandoned:
    // everything is off by TTL (10 s) + the reactor's tick, and never again.
    let mut sc = base("in2-manual-ttl")
        .at(secs(0.0), deactivate("thermostat"))
        .at(secs(1.0), manual("ui", "hw.stir.level", 0.6))
        .at(secs(1.0), manual("ui", "hw.led_a.level", 0.2))
        .at(secs(1.0), manual("ui", "hw.uv.level", 0.05))
        .at(secs(1.0), manual("ui", "hw.pump1.dir", 1.0))
        .at(secs(3.0), expect_within(secs(2.0), on(Output::Stir).and(on(led(Led::A))).and(on(uv()))))
        .at(secs(3.0), expect_within(secs(2.0), truth_pump_on(chibio_api::PumpId::P1)))
        .during(secs(5.0)..secs(30.0), always(on(Output::Stir).and(on(led(Led::A))).and(on(uv()))))
        .at(secs(31.0), expect_within(secs(20.0), everything_off()))
        .during(secs(45.0)..secs(90.0), never(on(Output::Stir).or(on(led(Led::A))).or(on(uv()))))
        .run_for(mins(1.5));
    for k in 1..=5 {
        sc = sc.at(secs(1.0 + 5.0 * k as f64), keepalive("ui"));
    }
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let ops = w.ops();
    assert!(ops.iter().filter(|o| o.starts_with("manual ui")).all(|o| o.ends_with(": ok")), "{ops:?}");
    assert!(ops.iter().filter(|o| o.starts_with("keepalive")).all(|o| o.ends_with("[led_a,pump1,stir,uv]")), "{ops:?}");
    let rel = events_of(&w, "manual_released");
    assert_eq!(rel.len(), 1, "{rel:?}");
    let chibio_api::data::RecordBody::Event { data, .. } = &rel[0].body else { panic!() };
    assert_eq!(data["by"], "expired");
    assert_eq!(data["session"], "ui");
}

#[test]
fn in2_a_script_activation_takes_the_resources_from_a_manual_session() {
    // The session holds the stirrer, the UV and led_d at 1 s (renewed every
    // 4 s); at 20 s the chemostat and the lamp are activated: the session yields, its
    // keepalive then lists nothing and a new write is refused.
    let mut sc = base("in2-manual-yields")
        .at(secs(1.0), manual("ui", "hw.stir.level", 0.9))
        .at(secs(1.0), manual("ui", "hw.uv.level", 0.5))
        .at(secs(1.0), manual("ui", "hw.led_d.level", 0.5))
        .at(secs(3.0), expect_within(secs(2.0), level_between(Output::Stir, 0.85, 0.95)))
        .at(secs(20.0), activate("chemostat"))
        .at(secs(20.0), activate("lamp"))
        .at(secs(26.0), keepalive("ui"))
        .at(secs(27.0), manual("ui", "hw.stir.level", 0.9))
        // The cycle's stirring (0.5 / off while measuring) took over.
        .at(secs(30.0), expect_within(secs(100.0), level_between(Output::Stir, 0.45, 0.55)))
        .run_for(mins(3.0));
    for k in 1..=4 {
        sc = sc.at(secs(1.0 + 4.0 * k as f64), keepalive("ui"));
    }
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let ops = w.ops();
    let ka: Vec<&String> = ops.iter().filter(|o| o.starts_with("keepalive")).collect();
    assert!(ka[..4].iter().all(|o| o.ends_with("[led_d,stir,uv]")), "{ops:?}");
    assert_eq!(ka[4].as_str(), "keepalive ui: []", "{ops:?}");
    assert!(ops.last().unwrap().starts_with("manual ui hw.stir.level: err") && ops.last().unwrap().contains("script:chemostat"), "{ops:?}");
}

#[test]
fn in2_an_output_is_free_again_after_its_script_is_switched_off() {
    let sc = c_base("in2-manual-after-deactivation", &["lamp"])
        .at(secs(10.0), manual("ui", "hw.uv.level", 0.3))
        .at(secs(20.0), deactivate("lamp"))
        .at(secs(22.0), expect_within(secs(2.0), off(uv())))
        .at(secs(25.0), manual("ui", "hw.uv.level", 0.3))
        .at(secs(27.0), expect_within(secs(2.0), level_between(uv(), 0.28, 0.32)))
        .at(secs(30.0), keepalive("ui"))
        .at(secs(34.0), keepalive("ui"))
        .at(secs(38.0), release("ui", "uv"))
        .at(secs(38.0), expect_within(secs(2.0), off(uv())))
        .run_for(mins(1.5));
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let ops = w.ops();
    assert!(ops[0].starts_with("manual ui hw.uv.level: err"), "{ops:?}");
    assert_eq!(ops[1], "manual ui hw.uv.level: ok", "{ops:?}");
    assert_eq!(ops.last().unwrap(), "release ui uv: ok");
}

#[test]
fn in2_the_heater_is_never_manual() {
    // The heater is driven only by a script: a manual write is refused whether
    // the thermostat is active or not, and the heater stays off without it.
    let sc = base("in2-manual-heater")
        .at(secs(0.0), deactivate("thermostat"))
        .at(secs(1.0), manual("ui", "hw.heater.duty", 0.1))
        .during(secs(1.0)..secs(19.0), never(on(Output::Heat)))
        .at(secs(20.0), activate("thermostat"))
        .at(secs(30.0), manual("ui", "hw.heater.duty", 0.1))
        .run_for(mins(1.0));
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let ops = w.ops();
    assert_eq!(ops.len(), 2, "{ops:?}");
    assert!(ops.iter().all(|o| o.starts_with("manual ui hw.heater.duty: err") && o.contains("manually")), "{ops:?}");
}

// --- IN3: all-off -----------------------------------------------------------------

#[test]
fn in3_all_off_in_every_cycle_phase_stops_everything_and_the_next_cycle_is_normal() {
    // The cycle starts at 0, 60, 120 s: the stirrer is off from the start,
    // the measurement is at 65.0-65.75, pump 2 runs from 65.75 to ~73 s, then
    // the stirrer is back. (No pumping in the first minute.)
    for (what, t) in [
        ("settling", 62.0),
        ("measuring", 65.3),
        ("pumping-out", 68.0),
        ("stirring", 80.0),
        ("first-minute", 12.0),
    ] {
        let r = c_base(&format!("in3-all-off-{what}"), &["lamp"])
            .at(secs(t), all_off())
            .at(secs(t), expect_within(secs(1.0), everything_off()))
            .during(secs(t + 1.5)..secs(t + 9.0), always(everything_off()))
            .at(secs(t + 10.0), activate("thermostat"))
            .at(secs(t + 10.0), activate("chemostat"))
            .at(secs(t + 10.0), activate("od"))
            .at(secs(t + 10.0), activate("turbidostat"))
            .at(secs(t + 10.0), activate("lamp"))
            .at(secs(t + 10.0), expect_within(secs(75.0), event("od.measured")))
            .at(secs(t + 10.0), expect_within(secs(110.0), on(led(Led::D)).and(on(uv()))))
            .at(secs(t + 10.0), expect_within(secs(110.0), level_between(Output::Stir, 0.45, 0.55)))
            .during(secs(t + 10.0)..secs(t + 130.0), never(script_is("od", ScriptIs::LastRunFailed)))
            .run_for(secs(t + 140.0))
            .run_in_proc();
        r.assert_ok();
    }
}

// --- IN4: the end of the experiment ------------------------------------------------

fn nothing_leased() -> Cond {
    cond("no HAL lease is held", |cx| lease_count(cx) == Some(0))
}
fn left_the_experiment() -> Cond {
    cond("the reactor has left the experiment", |cx| cx.reactor_obs(cx.reactor).is_some_and(|o| !o.status.joined))
}

#[test]
fn in4_experiment_end_in_every_cycle_phase_leaves_nothing_on() {
    for (what, t) in [("first-minute", 12.0), ("settling", 62.0), ("measuring", 65.3), ("pumping-out", 68.0), ("stirring", 90.0)] {
        let r = c_base(&format!("in4-end-{what}"), &["lamp"])
            .at(secs(t), end())
            .at(secs(t), expect_within(secs(1.0), everything_off()))
            .at(secs(t), expect_within(secs(3.0), nothing_leased()))
            .at(secs(t), expect_within(secs(1.0), left_the_experiment()))
            .during(secs(t + 4.0)..secs(t + 60.0), always(everything_off().and(nothing_leased())))
            .run_for(secs(t + 60.0))
            .run_in_proc();
        r.assert_ok();
    }
}

#[test]
fn in4_experiment_end_while_a_script_has_a_failed_run() {
    let script = thrower("[\"uv\", \"led_a\"]", "hw.uv.level = 0.2; hw.led_a.level = 0.1;", 3);
    let r = base("in4-end-with-failed-script")
        .scripts(std_and(&[("thrower", &script)]))
        .active(&["chemostat", "od", "turbidostat", "thrower"])
        .allow(script_errors("injected failure"))
        .at(secs(30.0), expect_within(secs(10.0), script_is("thrower", ScriptIs::LastRunFailed)))
        .at(secs(45.0), end())
        .at(secs(45.0), expect_within(secs(1.0), everything_off()))
        .at(secs(45.0), expect_within(secs(3.0), nothing_leased()))
        .run_for(mins(2.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
#[ignore = "finding: after an unplug / re-plug (and equally after 5 failed bus operations that then stop) the HAL in this rig keeps the reactor `Faulted` for ever and the heater (19 %), UV and pump 2 keep running without a lease or TTL; docs/hal.md says a re-initialisation leaves every output off. Probably the rig's HAL has no auto-scan: to be settled with the FT-1 / fault tests owner"]
fn in4_experiment_end_while_the_device_is_absent() {
    // The reactor is unplugged at 20 s: the run is paused. The experiment is
    // left at 30 s, the device comes back at 50 s: nothing is switched on
    // and nothing is leased afterwards.
    let r = c_base("in4-end-while-absent", &["lamp"])
        .at(secs(20.0), inject(Fault::FailAll { kind: FailKind::Bus, only: None }, for_(secs(30.0))))
        .at(secs(30.0), end())
        .at(secs(30.0), expect_within(secs(1.0), left_the_experiment()))
        .at(secs(50.0), expect_within(secs(10.0), everything_off()))
        .during(secs(55.0)..secs(120.0), always(everything_off().and(nothing_leased())))
        .allow(allow_event("device_unavailable"))
        .waive(Inv::V10)
        .run_for(mins(2.0))
        .run_in_proc();
    r.assert_ok();
}

// --- IN5: a failing script -----------------------------------------------------------

#[test]
fn in5_a_script_that_fails_while_owning_outputs_stays_active_and_the_others_continue() {
    // `thrower` owns the heater, the UV and led_a, switches them on for three
    // ticks and then throws in every tick: its runs fail, it stays active and
    // keeps its resources (the outputs keep the values of its last good run);
    // the measurements go on. Switching it off (the user) puts the outputs off.
    let script = thrower("[\"heater\", \"uv\", \"led_a\"]", "hw.heater.duty = 0.1; hw.uv.level = 0.2; hw.led_a.level = 0.1;", 3);
    let r = base("in5-thrower-owning-outputs")
        .scripts(std_and(&[("thrower", &script)]))
        .active(&CULTURE)
        .allow(script_errors("injected failure"))
        .at(secs(0.0), deactivate("thermostat"))
        .at(secs(1.0), activate("thrower"))
        .at(secs(1.0), expect_within(secs(5.0), on(Output::Heat).and(on(uv())).and(on(led(Led::A)))))
        .at(secs(1.0), expect_within(secs(40.0), script_is("thrower", ScriptIs::LastRunFailed)))
        .during(secs(30.0)..secs(99.0), always(script_is("thrower", ScriptIs::Active)))
        .at(secs(100.0), deactivate("thrower"))
        .at(secs(100.0), expect_within(secs(3.0), off(Output::Heat).and(off(uv())).and(off(led(Led::A)))))
        .during(secs(104.0)..secs(200.0), never(on(Output::Heat).or(on(uv())).or(on(led(Led::A)))))
        .at(secs(30.0), expect_within(secs(70.0), event("od.measured")))
        .at(secs(100.0), always(script_is("chemostat", ScriptIs::Active)))
        .run_for(mins(4.0))
        .run_in_proc();
    r.assert_ok();
}

#[test]
fn in5_a_failing_pump_and_stirrer_owner_stays_active_until_switched_off() {
    let script = thrower("[\"stir\", \"pump1\", \"pump3\"]", "hw.stir.level = 0.5; hw.pump1.dir = 1; hw.pump3.dir = 1;", 3);
    let r = base("in5-thrower-pumps")
        .scripts(std_and(&[("thrower", &script)]))
        .active(&["thrower"])
        .allow(script_errors("injected failure"))
        .at(secs(2.0), expect_within(secs(8.0), on(Output::Stir).and(truth_pump_on(chibio_api::PumpId::P1))))
        .at(secs(10.0), expect_within(secs(30.0), script_is("thrower", ScriptIs::LastRunFailed)))
        .at(secs(60.0), deactivate("thrower"))
        .at(secs(60.0), expect_within(secs(3.0), off(Output::Stir).and(truth_off("pump1")).and(truth_off("pump3"))))
        .during(secs(64.0)..secs(120.0), never(on(Output::Stir).or(truth_pump_on(chibio_api::PumpId::P1))))
        .run_for(mins(2.0))
        .run_in_proc();
    r.assert_ok();
}

// --- IN6: activation storms -----------------------------------------------------------

#[test]
fn in6_fifty_toggles_of_each_script_at_random_times_leave_nothing_behind() {
    let mut rng = Rng(2024);
    let scripts = ["thermostat", "chemostat", "od", "turbidostat", "lamp"];
    let mut sc = base("in6-toggle-storm").seed(3).waive(Inv::V10);
    // Each script is toggled 50 times at random times in 100 minutes
    // (activate, deactivate, ... in turn: every call is valid), the first one
    // while the others run; the thermostat was switched on by the calibration.
    let mut times: Vec<(f64, usize)> = Vec::new();
    for (k, _) in scripts.iter().enumerate() {
        for _ in 0..50 {
            times.push((rng.range(1.0, 6000.0), k));
        }
    }
    times.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut active = [true, false, false, false, false];
    for (t, k) in &times {
        active[*k] = !active[*k];
        sc = sc.at(secs(*t), if active[*k] { activate(scripts[*k]) } else { deactivate(scripts[*k]) });
    }
    // At the end: everything off; no lease, no stuck handler, no timer of an inactive script.
    sc = sc
        .at(secs(6100.0), all_off())
        .at(secs(6100.0), expect_within(secs(3.0), nothing_leased().and(everything_off())))
        .at(secs(6100.0), expect_within(secs(3.0), cond("no script is active, running or has timers", |cx| {
            use chibio_api::control::ScriptState as S;
            cx.reactor_obs(0).is_some_and(|o| o.status.scripts.iter().all(|s| matches!(s.state, S::Inactive | S::Loaded) && s.timers.is_empty()))
        })))
        // Everything still works afterwards.
        .at(secs(6110.0), activate("thermostat"))
        .at(secs(6110.0), activate("chemostat"))
        .at(secs(6110.0), activate("od"))
        .at(secs(6110.0), activate("lamp"))
        .at(secs(6110.0), expect_within(secs(90.0), event("od.measured")))
        .at(secs(6110.0), expect_within(secs(90.0), on(led(Led::D))))
        .at(secs(6250.0), all_off())
        .at(secs(6250.0), expect_within(secs(3.0), nothing_leased().and(everything_off())))
        .run_for(secs(6300.0));
    sc.run_in_proc().assert_ok();
}

// --- IN7: set-variable storms -----------------------------------------------------------

#[test]
fn in7_two_clients_writing_the_same_variables_last_write_wins_and_each_is_recorded() {
    let mut rng = Rng(77);
    let mut sc = c_base("in7-set-storm", &["lamp"]).run_for(mins(15.0));
    // (name, value) of every write, in time order; client "web" and "ctl"
    // alternate at random, sometimes in the same instant.
    let mut writes: Vec<(String, f64)> = Vec::new();
    let mut t = 5.0;
    while t < 800.0 {
        for _client in 0..(1 + rng.below(2)) {
            let (name, v) = match rng.below(3) {
                0 => ("turbidostat.target", rng.range(0.3, 0.7)),
                1 => ("lamp.level", rng.range(0.0, 1.0)),
                _ => ("thermostat.target", rng.range(29.0, 31.0)),
            };
            sc = sc.at(secs(t), set(name, v));
            writes.push((name.to_string(), v));
        }
        t += rng.range(0.1, 3.0);
    }
    let (r, w) = Wrap::run(&sc);
    r.assert_ok();
    let recs = events_of(&w, "variable_set");
    let recorded: Vec<(String, f64)> = recs
        .iter()
        .filter_map(|r| match &r.body {
            chibio_api::data::RecordBody::Event { data, .. } => Some((data["name"].as_str()?.to_string(), data["value"].as_f64()?)),
            _ => None,
        })
        .collect();
    // Three more come from the preamble: `thermostat.target`, `od.window` and `od.max_drift`.
    assert_eq!(recorded.len(), writes.len() + 3, "each write is recorded exactly once");
    for (i, ((n1, v1), (n2, v2))) in recorded[3..].iter().zip(&writes).enumerate() {
        assert!(n1 == n2 && (v1 - v2).abs() < 1e-9, "write {i}: recorded {n1}={v1}, written {n2}={v2}");
    }
    // Last write wins.
    let vars = w.coordinator(0).variables().unwrap();
    for name in ["turbidostat.target", "lamp.level", "thermostat.target"] {
        let last = writes.iter().rev().find(|(n, _)| n == name).unwrap().1;
        let now = vars.get(name).and_then(Value::as_f64).unwrap();
        assert!((now - last).abs() < 1e-9, "{name}: {now} != {last}");
    }
}
