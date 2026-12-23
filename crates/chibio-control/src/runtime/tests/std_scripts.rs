//! Tests of the standard script library `scripts/std/`: the thermostat's handler on a mock
//! reactor; `legacy_control` compared with the legacy vectors in `tests/fixtures/vectors/*.json`;
//! loading of every script; and simulations, scripts → store → adapters →
//! `HalCore<SimBackend>` on a `VirtualClock`. (`chemostat`, `od` and `turbidostat`:
//! `coordinator::tests::nextgen`.)


use chibio_api::hal::{Controller, HalConfig};
use chibio_api::backend::PumpDrive;
use chibio_api::ids::{Led, Output, PumpId, Slot};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{PhysicsParams, ReactorConfig, SimBackend, SimBuilder};
use serde_json::{Value as J, json};

use super::*;

const THERMOSTAT: &str = include_str!("../../../../../scripts/std/thermostat.rhai");
const CHEMOSTAT: &str = include_str!("../../../../../scripts/std/chemostat.rhai");
const OD: &str = include_str!("../../../../../scripts/std/od.rhai");
const TURBIDOSTAT: &str = include_str!("../../../../../scripts/std/turbidostat.rhai");
const FLUORESCENCE: &str = include_str!("../../../../../scripts/std/fluorescence.rhai");
const ZIGZAG: &str = include_str!("../../../../../scripts/std/zigzag.rhai");
const LEGACY_CONTROL: &str = include_str!("../../../../../scripts/std/legacy_control.rhai");

const ALL: &[(&str, &str)] = &[
    ("thermostat", THERMOSTAT),
    ("chemostat", CHEMOSTAT),
    ("od", OD),
    ("turbidostat", TURBIDOSTAT),
    ("fluorescence", FLUORESCENCE),
    ("zigzag", ZIGZAG),
    ("legacy_control", LEGACY_CONTROL),
];

fn src(name: &str) -> &'static str {
    ALL.iter().find(|(n, _)| *n == name).unwrap().1
}

// ---------------------------------------------------------------------------
// Calling pure functions through the runtime's engine
// ---------------------------------------------------------------------------

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() <= 1e-12 + 1e-12 * b.abs()
}

fn vectors(name: &str) -> J {
    let p = format!(
        "{}/../../tests/fixtures/vectors/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}")))
        .unwrap()
}

/// Compares `got[gk]` with `want[wk]` (numbers within tolerance).
fn cmp(errs: &mut Vec<String>, ctx: &str, what: &str, got: &J, want: &J) {
    match (got.as_f64(), want.as_f64()) {
        (Some(g), Some(w)) if close(g, w) => {}
        _ => errs.push(format!("{ctx}: {what}: got {got}, legacy {want}")),
    }
}

// ---------------------------------------------------------------------------
// The thermostat script itself on the mock reactor: one control run per step,
// the IR and external temperature set per run.
// ---------------------------------------------------------------------------

struct Rig {
    h: H,
    runs: u32,
    external: f64,
}

impl Rig {
    /// A fresh thermostat. The target is 30 unless changed.
    fn new() -> Rig {
        let h = harness_full(Limits::default(), |rec, _| rec, SafetyConfig::default());
        h.load(&[("thermostat", THERMOSTAT)]).unwrap();
        h.host.start(StartOptions::default()).unwrap();
        let r = Rig { h, runs: 0, external: 24.0 };
        assert!(r.api("thermostat.target", 30.0));
        r
    }

    /// Writes a variable through the API; false if it is rejected.
    fn api(&self, name: &str, v: f64) -> bool {
        crate::adapters::testutil::api_write(&self.h.store, name, Value::Float(v)).is_ok()
    }

    /// One control run with the IR reading `ir` (None: no answer): the first
    /// at the activation, the others 30 s later. Returns `thermalized`.
    fn step(&mut self, ir: Option<f64>) -> bool {
        self.step_g(ir, false)
    }

    /// Like `step`; `glitch`: the HAL's glitch filter replaced the reading
    /// (`ir` is then the previous good value).
    fn step_g(&mut self, ir: Option<f64>, glitch: bool) -> bool {
        self.h.reactor.set_temps(chibio_api::hal::Temperatures {
            internal: Some(25.0),
            external: Some(self.external),
            ir,
            ir_glitch: glitch,
        });
        if self.runs == 0 {
            self.h.activate("thermostat");
        } else {
            self.h.adv(30.0);
        }
        self.runs += 1;
        self.thermalized()
    }

    /// After 15 readings of 30 at the target 30.
    fn thermalized_at_30() -> Self {
        let mut r = Rig::new();
        for _ in 0..15 {
            r.step(Some(30.0));
        }
        assert!(r.thermalized());
        r
    }
    fn thermalized(&self) -> bool {
        self.h.get("thermostat.thermalized") == Value::Bool(true)
    }
    fn duty(&self) -> f64 {
        self.h.f("hw.heater.duty")
    }
    fn mem(&self, key: &str) -> f64 {
        self.h.state("thermostat")[key].as_f64().unwrap()
    }
    /// Consecutive runs without a usable reading.
    fn faults(&self) -> f64 {
        self.mem("faults")
    }
}

#[test]
fn thermostat_blind_runs_and_usable_readings() {
    // A reading is usable if present and not a glitch; any value is (the
    // HAL filters the glitches, the legacy rule). `faults` counts the
    // consecutive blind runs.
    let mut r = Rig::new();
    r.step(Some(34.0));
    assert_eq!(r.faults(), 0.0);
    r.step(None); // no answer
    assert_eq!(r.faults(), 1.0);
    r.step_g(Some(34.0), true); // glitch: the previous value, flagged
    assert_eq!(r.faults(), 2.0);
    r.step(Some(-1.0)); // far from the last one, but a real reading
    assert_eq!(r.faults(), 0.0);
    r.step(Some(60.0));
    assert_eq!(r.faults(), 0.0);
    // A glitch or a missing reading at the very first run: blind, duty 0.
    let mut r = Rig::new();
    r.step_g(Some(30.0), true);
    assert_eq!((r.faults(), r.duty()), (1.0, 0.0));
    let mut r = Rig::new();
    r.step(None);
    assert_eq!((r.faults(), r.duty()), (1.0, 0.0));

    // Flying blind: the duty starts at the estimated steady duty (fresh estimate: 0.15
    // at 37 C, 0.15 - 7/70 = 0.05 at 30 C) and decays by 0.02 per run.
    let mut r = Rig::new();
    r.step(Some(30.0));
    let mut want = 0.05;
    for _ in 0..4 {
        r.step(None);
        want = f64::max(want - 0.02, 0.0);
        assert!((r.duty() - want).abs() < 1e-3, "duty {} want {want}", r.duty());
    }
    assert_eq!(r.duty(), 0.0);
    // A usable reading ends it.
    r.step(Some(30.0));
    assert_eq!((r.faults(), r.mem("blind")), (0.0, -1.0));
}

/// `thermalized` (the IIR-smoothed temperature within 0.5 deg C of the
/// target for 3 readings in a row; tau 120 s), runs 30 s apart. The target is 30.
#[test]
fn thermalized_after_three_readings() {
    let mut r = Rig::new();
    // The first usable reading initialises the filter and counts.
    assert!(!r.step(Some(30.1)));
    assert_eq!(r.mem("ir_smooth"), 30.1);
    // A reading that puts it out of bounds starts the count again ...
    assert!(!r.step(Some(40.0)));
    assert_eq!(r.mem("in_tolerance"), 0.0);
    let mut n = 0;
    while r.mem("in_tolerance") == 0.0 {
        assert!(!r.step(Some(29.0)));
        n += 1;
        assert!(n < 20, "never within bounds");
    }
    // ... and a missing one does not count.
    assert!(!r.step(None));
    assert!(!r.step(Some(30.0)));
    assert!(r.step(Some(30.0)));
    assert_eq!(r.mem("thermalized_target"), 30.0);
}

#[test]
fn thermalized_stays_when_the_temperature_wanders_off() {
    let mut r = Rig::thermalized_at_30();
    for _ in 0..30 {
        assert!(r.step(Some(33.0)));
    }
    assert_eq!(r.mem("in_tolerance"), 0.0);
    // A new target counts from zero, also if it is changed back.
    assert!(r.api("thermostat.target", 29.8));
    assert!(!r.step(Some(33.0)));
    assert!(r.api("thermostat.target", 30.0));
    assert!(!r.step(Some(33.0)));
}

#[test]
fn thermalized_survives_a_small_target_change() {
    let mut r = Rig::thermalized_at_30();
    assert!(r.api("thermostat.target", 30.4));
    assert!(r.step(Some(30.0)), "still within bounds: true in the same run");
    assert_eq!(r.mem("thermalized_target"), 30.4);
    // Without a reading the change resets it; the next reading sets it again.
    assert!(r.api("thermostat.target", 30.0));
    assert!(!r.step(None));
    assert!(r.step(Some(30.0)));
}

#[test]
fn thermalized_after_a_target_change_needs_the_temperature_to_arrive() {
    let mut r = Rig::thermalized_at_30();
    // Target 33 while the temperature is still 30: false at once, and the
    // temperature rising to 33 takes the filter's lag plus three readings.
    assert!(r.api("thermostat.target", 33.0));
    assert!(!r.step(Some(30.0)));
    let mut ir = 30.0;
    let mut first_in = None;
    for k in 0..60 {
        ir = (ir + 0.5_f64).min(33.0);
        let th = r.step(Some(ir));
        if (r.mem("ir_smooth") - 33.0).abs() <= 0.5 && first_in.is_none() {
            first_in = Some(k);
            assert!(!th, "only one reading");
        }
        if th {
            assert!(k == first_in.unwrap() + 2, "k {k}, first {first_in:?}");
            assert!((r.mem("ir_smooth") - 33.0).abs() <= 0.5);
            return;
        }
    }
    panic!("never thermalized at the new target");
}

#[test]
fn thermalized_on_a_blind_run() {
    let mut r = Rig::thermalized_at_30();
    // A blind run changes nothing, a glitch (the HAL's replacement value) neither.
    assert!(r.step(None));
    assert!(r.step_g(Some(30.0), true));
    assert_eq!((r.mem("ir_smooth"), r.mem("in_tolerance"), r.faults()), (30.0, 3.0, 2.0));
    assert!(r.step(Some(30.0)));
    // Without a reading for longer than 300 s: false.
    for _ in 0..10 {
        assert!(r.step(None));
    }
    assert!(!r.step(None));
    // It takes three readings again.
    assert!(!r.step(Some(30.0)));
    assert!(!r.step(Some(30.0)));
    assert!(r.step(Some(30.0)));
}

// ---------------------------------------------------------------------------
// Custom programs (pure functions; hand-computed from the legacy formulas)
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

#[test]
fn every_script_loads_and_legacy_control_excludes_the_others() {
    let h = harness();
    h.load(ALL).unwrap();
    h.host.start(StartOptions::default()).unwrap();
    for n in ["thermostat", "chemostat", "od", "turbidostat", "fluorescence", "zigzag"] {
        h.host.activate(n).unwrap();
    }
    assert!(h.host.activate("legacy_control").is_err());
    h.host.deactivate_all("user");
    h.host.activate("legacy_control").unwrap();
    assert!(h.host.activate("thermostat").is_err());
    assert!(h.host.activate("chemostat").is_err());
    h.host.stop();
}

// ---------------------------------------------------------------------------
// Simulation: scripts → store → adapters → HalCore<SimBackend> on virtual time
// ---------------------------------------------------------------------------

struct Sim {
    clock: Arc<VirtualClock>,
    sim: SimBackend,
    _hal: HalCore<SimBackend>,
    store: Arc<Store>,
    _adt: crate::adapters::AdapterThread,
    host: ScriptHost,
    logs: chibio_cq::logging::capture::Captured,
    _log: tracing::dispatcher::DefaultGuard,
}

fn sim(physics: PhysicsParams, initial_od: f64, seed: u64) -> Sim {
    let (dispatch, logs) = chibio_cq::logging::capture::dispatch();
    let log_guard = tracing::dispatcher::set_default(&dispatch);
    let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
    let c: Arc<dyn Clock> = clock.clone();
    let cfg = ReactorConfig {
        initial_od,
        initial_temp_c: Some(25.0),
        physics,
        ..ReactorConfig::default()
    };
    let sim = SimBuilder::new(c.clone()).seed(seed).reactor(Slot::M0, cfg).build();
    clock.set_auto_advance(true);
    let hal = HalCore::start(
        Arc::new(sim.clone()),
        c.clone(),
        HalConfig::default(),
        HalCoreOptions {
                // The confirmation probes sleep on the clock, and these rigs
                // scan from the thread that advances virtual time (TIMING-FIX
                // review M1).
                scan_confirm_probes: 0,
                ..HalCoreOptions::default()
            },
    )
    .expect("HAL core");
    let id = hal.devices().unwrap()[0].device_id.clone();
    let reactor = hal.reactor(&id);
    let info = reactor.info().unwrap();
    let safety = hal.hal_info().unwrap().safety;
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts {
            id: id.to_string(),
            slot: "M0".into(),
            led_version: 1,
            boot_epoch: info.boot_epoch as i64,
        },
    )
    .unwrap();
    let health = HealthRegistry::new();
    let ad = RawAdapters::new(
        store.clone(),
        reactor.clone(),
        c.clone(),
        health.clone(),
        AdapterConfig::from_safety(&safety),
    );
    let adt = ad.spawn();
    let rec = MemoryRecorder::new();
    let hw = Hardware::new(reactor, c.clone(), ad);
    let host = ScriptHost::new(
        RuntimeEnv::new(store.clone(), c, health)
            .with_hardware(hw)
            .with_recorder(rec),
    );
    clock.set_auto_advance(false);
    Sim { clock, sim, _hal: hal, store, _adt: adt, host, logs, _log: log_guard }
}

impl Sim {
    fn start(&self, scripts: &[&str], initial: &[(&str, Value)]) {
        let v: Vec<(String, String)> =
            scripts.iter().map(|n| (n.to_string(), src(n).to_string())).collect();
        self.host.load(&v).unwrap();
        self.host.start(StartOptions::default()).unwrap();
        let mut iv = std::collections::BTreeMap::new();
        for (k, x) in initial {
            iv.insert(chibio_api::vars::VarName::new(*k).unwrap(), x.clone());
        }
        // Options are set while the scripts are inactive.
        for (k, v) in iv {
            crate::adapters::testutil::api_write(&self.store, k.as_str(), v).unwrap();
        }
        for n in scripts {
            self.host.activate(n).unwrap();
        }
    }

    fn run_for(&self, secs: f64) {
        let t = self.clock.now() + Duration::from_secs_f64(secs);
        let reached = self.clock.run_until(t);
        assert_eq!(reached, t, "simulation stalled:\n{}", self.clock.describe());
    }

    fn f(&self, name: &str) -> f64 {
        self.store.get_f64(name).unwrap()
    }

    fn assert_healthy(&self) {
        for s in self.host.status() {
            assert!(
                s.last_error.is_none(),
                "the last run of script {} failed: {:?}",
                s.name,
                s.last_error
            );
        }
        let errs: Vec<_> = self.logs.all().into_iter().filter(|r| r.target == crate::runtime::FAILURE_TARGET).collect();
        assert!(errs.is_empty(), "script failures: {errs:?}");
    }

    fn finish(self) {
        self.clock.set_auto_advance(true);
        self.host.stop();
        assert_eq!(self.store.owner_of("heater"), Some(Owner::None));
    }
}

/// A regulated reactor whose IR thermometer fails (no answer, then garbage):
/// the thermostat keeps heating with a decaying duty instead of switching
/// off, never runs away, and resumes normal control when the sensor is back.
#[test]
fn thermostat_flies_blind_while_the_ir_thermometer_fails() {
    use chibio_api::backend::TempSensor;
    use chibio_sim::{FailKind, SensorFault};
    let s = sim(PhysicsParams::default(), 0.05, 13);
    s.start(&["thermostat"], &[("thermostat.target", Value::Float(34.0))]);
    s.run_for(3.0 * 3600.0); // settle at the set-point
    let steady = s.f("hw.heater.duty");
    assert!(steady > 0.0, "no steady heating ({steady})");

    let faults = || s.host.script_state("thermostat").unwrap()["faults"].as_f64().unwrap();

    // No answer: the first blind run's duty is the estimated steady duty less 0.02, every
    // further one 0.02 less, 0 within 50 runs, and it stays 0; no failure.
    s.sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Fail(FailKind::Bus)));
    let mut d_prev = f64::NAN;
    let mut runs_seen = 0.0;
    for _ in 0..(60 * 60) {
        s.run_for(1.0);
        let n = faults();
        if n == runs_seen {
            continue;
        }
        runs_seen = n;
        let d = s.f("hw.heater.duty");
        if n == 1.0 {
            assert!((d - (steady - 0.02)).abs() < 0.05, "first blind run: duty {d}, steady duty {steady}");
        } else {
            assert!((d - (d_prev - 0.02).max(0.0)).abs() < 1e-9, "run {n}: duty {d_prev} -> {d}");
        }
        d_prev = d;
        if n >= 51.0 {
            break;
        }
    }
    assert!(runs_seen >= 51.0, "only {runs_seen} blind runs");
    assert_eq!(s.f("hw.heater.duty"), 0.0, "duty not 0 after 51 blind runs");
    s.run_for(600.0);
    assert_eq!(s.f("hw.heater.duty"), 0.0, "heater came back on while still blind");
    // One warning at the first blind run, at most one when the duty reached 0,
    // none per run.
    let logs = format!("{:?}", super::script_logs(&s.logs, tracing::Level::WARN));
    assert_eq!(logs.matches("flying blind").count(), 1, "{logs}");
    assert!(logs.matches("has decayed to 0").count() <= 1, "{logs}");
    assert!(s.sim.snapshot(Slot::M0).unwrap().temp_c < 36.0);

    // Sensor back for a while, then garbage above 100 deg C: the HAL's glitch
    // filter flags it, handled like a missing reading.
    s.sim.set_sensor_fault(Slot::M0, TempSensor::Ir, None);
    s.run_for(600.0);
    assert_eq!(faults(), 0.0);
    assert!(s.f("hw.heater.duty") > 0.0, "heater stayed off after the readings returned");
    s.sim.set_sensor_fault(Slot::M0, TempSensor::Ir, Some(SensorFault::Fixed(120.0)));
    let before = s.f("hw.heater.duty");
    s.run_for(120.0);
    assert!(faults() >= 3.0);
    assert!(s.f("hw.heater.duty") < before, "garbage raised the duty: {}", s.f("hw.heater.duty"));
    assert!(s.sim.snapshot(Slot::M0).unwrap().temp_c < 36.0);

    // Sensor back: normal control resumes and holds the set-point again.
    s.sim.set_sensor_fault(Slot::M0, TempSensor::Ir, None);
    s.run_for(2.0 * 3600.0);
    assert_eq!(faults(), 0.0);
    let t = s.sim.snapshot(Slot::M0).unwrap().temp_c;
    assert!((t - 34.0).abs() < 1.0, "not back at the set-point: {t}");
    s.assert_healthy();
    s.finish();
}

/// `pulse` / `pump_run` (docs/controlscripts.md, "Timed actions") on the simulated HAL: HAL-timed,
/// a `done` event when they end, a warning if one ended early, and errors.
#[test]
fn timed_actions_report_their_end() {
    let s = sim(PhysicsParams::default(), 0.3, 21);
    let src = r#"
        own(["led_d", "uv", "pump3"]);
        declare_event("lit"); declare_event("dosed"); declare_event("bad");
        declare_variable("log", #{ defaultvalue: "" });
        on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(1.0), "handle_tick"); }   // after the adapters took the lease
        on(event("t.lit"), "handle_lit");
        on(event("t.dosed"), "handle_dosed");
        on(event("t.bad"), "handle_bad");
        fn handle_tick(info) {
            pulse("led_d", 0.2, 3.0, #{ done: "lit", args: ["D"] });
            pump_run("pump3", 2.0, #{ dir: -1, done: "dosed" });
            pulse("uv", 0.5, 5000.0, #{ done: "bad" });   // > max_pulse (3600 s): the HAL rejects it
        }
        fn handle_lit(info, data) { t.log += data + "lit@" + info.time.round() + ";"; }
        fn handle_dosed(info) { t.log += "dosed;"; }
        fn handle_bad(info)   { t.log += "bad;"; }
    "#;
    s.host.load(&[("t".to_string(), src.to_string())]).unwrap();
    s.host.start(StartOptions::default()).unwrap();
    super::activate_all(&s.host);
    s.run_for(2.0);
    let lvl = s.sim.output_level(Slot::M0, Output::Led(Led::D)).unwrap();
    assert!((lvl - 0.2).abs() < 1e-3, "{lvl}");
    assert_eq!(s.sim.pump_drive(Slot::M0, PumpId::P3), Some(PumpDrive::Reverse));
    assert_eq!(s.store.get("t.log").unwrap(), Value::String("bad;".into()));
    assert!(s.host.status()[0].last_error.is_none(), "a rejected action is not a failed run");
    s.run_for(4.0);
    assert_eq!(s.sim.output_level(Slot::M0, Output::Led(Led::D)), Some(0.0));
    let log = s.store.get("t.log").unwrap().to_string();
    assert!(log.contains("Dlit@4") && log.contains("dosed;"), "{log}");
    assert_eq!(s.sim.pump_drive(Slot::M0, PumpId::P3), Some(PumpDrive::Off));
    // hw.led_d.level stayed 0 throughout: the pulse is the HAL's.
    assert_eq!(s.f("hw.led_d.level"), 0.0);
    s.finish();
}

#[test]
fn timed_action_arguments_are_checked() {
    let h = super::harness();
    for (body, err) in [
        (r#"pulse("led_e", 0.2, 3.0);"#, "not owned by this script"),
        (r#"pulse("stir", 0.2, 3.0);"#, "not a timed resource"),
        (r#"pulse("led_d", 0.0, 3.0);"#, "level must be in (0, 1]"),
        (r#"pulse("led_d", 0.2, 0.0);"#, "seconds must be"),
        (r#"hw.led_d.level = 0.1; pulse("led_d", 0.2, 3.0);"#, "hw.led_d.level must be 0"),
        (r#"pump_run("pump1", -1.0);"#, "seconds must be"),
        (r#"hw.pump1.dir = 1; pump_run("pump1", 2.0);"#, "hw.pump1.dir must be 0"),
        (r#"pump_run("pump1", 2.0, #{ dir: 2 });"#, "dir must be 1 or -1"),
        (r#"pump_run("pump1", 2.0, #{ speed: 1 });"#, "unknown option"),
    ] {
        let h2 = super::harness();
        let src = format!(
            r#"own(["led_d", "pump1"]); on(every(100.0), "handle_tick"); fn handle_tick(info) {{ {body} }}"#
        );
        h2.run(&[("x", &src)]);
        h2.adv(1.0);
        let e = h2.errors("x");
        assert!(e.first().is_some_and(|m| m.contains(err)), "{body}: {e:?}");
    }
    drop(h);
}

/// A timed action that ends early (the HAL reports `fault`) is a warning in
/// the script's log; its `done` event still comes.
#[test]
fn a_timed_action_ending_early_warns() {
    use crate::adapters::testutil::Call;
    use chibio_api::hal::{ActionCompletion, CompletionReason, TimedAction};
    let h = super::harness();
    h.run(&[(
        "t",
        r#"
        own(["led_d"]);
        declare_event("lit");
        declare_variable("n", #{ defaultvalue: 0 });
        on(lifecycle("started"), "kickoff"); fn kickoff(info) { on(after(1.0), "handle_tick"); }
        on(event("t.lit"), "handle_lit");
        fn handle_tick(info) { pulse("led_d", 0.2, 10.0, #{ done: "lit" }); }
        fn handle_lit(info)  { t.n += 1; }
    "#,
    )]);
    h.adapters.step(); // takes the lease for t's resources
    h.adv(1.0);
    let tag = h
        .reactor
        .calls()
        .into_iter()
        .find_map(|c| match c {
            Call::Pulse { tag, .. } => tag,
            _ => None,
        })
        .unwrap_or_else(|| panic!("no tagged pulse: {:?} {:?}", h.reactor.calls(), h.errors("t")));
    h.reactor.push_completion(ActionCompletion {
        seq: 0,
        tag,
        action: TimedAction::Pulse { output: Output::Led(Led::D), level: 0.2 },
        requested: Duration::from_secs(10),
        ran: Duration::from_secs(2),
        age: Duration::ZERO,
        reason: CompletionReason::Fault,
    });
    // The completion thread polls the mock in real time.
    let t0 = std::time::Instant::now();
    while h.store.get("t.n").unwrap() != Value::Int(1) {
        assert!(t0.elapsed() < Duration::from_secs(5), "no done event");
        std::thread::sleep(Duration::from_millis(20));
        h.settle();
    }
    let logs = format!("{:?}", h.script_logs(tracing::Level::WARN));
    assert!(logs.contains("led_d ended early (fault) after 2.0 s of 10.0 s"), "{logs}");
}

// ---------------------------------------------------------------------------
// `thermostat.thermalized`
// ---------------------------------------------------------------------------

#[test]
fn thermalized_in_the_simulation() {
    let s = sim(PhysicsParams::default(), 0.0, 5);
    s.sim.set_temp(Slot::M0, 30.0);
    s.start(&["thermostat"], &[("thermostat.target", Value::Float(30.0))]);
    let th = |s: &Sim| s.store.get("thermostat.thermalized").unwrap() == Value::Bool(true);
    // Three readings: at 0, 30 and 60 s.
    s.run_for(45.0);
    assert!(!th(&s));
    s.run_for(30.0);
    assert!(th(&s), "three readings");
    // Deactivation: false at once (`persist: false`) and the first run after the
    // next activation starts from false although the temperature is fine.
    s.host.deactivate("thermostat", "user").unwrap();
    assert!(!th(&s));
    s.host.activate("thermostat").unwrap();
    s.run_for(1.0);
    assert!(!th(&s));
    s.assert_healthy();
    s.finish();
}

/// A fresh simulated reactor (25 C ambient, default physics) reaches
/// `thermostat.thermalized` at a target of 35 without any other option
/// changes: full heating, then a landing on the target without a notable overshoot
/// (the minimum time at full duty is about 7 min).
#[test]
fn a_fresh_simulation_thermalizes() {
    for seed in [1, 5, 9] {
        let s = sim(PhysicsParams::default(), 0.0, seed);
        s.start(&["thermostat"], &[("thermostat.target", Value::Float(35.0))]);
        let th = |s: &Sim| s.store.get("thermostat.thermalized").unwrap() == Value::Bool(true);
        s.run_for(300.0);
        assert!(!th(&s), "seed {seed}: thermalized after 5 min");
        let mut peak: f64 = 0.0;
        for _ in 0..60 {
            s.run_for(10.0);
            peak = peak.max(s.sim.snapshot(Slot::M0).unwrap().temp_c);
        }
        assert!(th(&s), "seed {seed}: not thermalized after 15 min, IR {}", s.sim.snapshot(Slot::M0).unwrap().temp_c);
        for _ in 0..90 {
            s.run_for(10.0);
            peak = peak.max(s.sim.snapshot(Slot::M0).unwrap().temp_c);
        }
        let ir = s.sim.snapshot(Slot::M0).unwrap().temp_c;
        assert!((ir - 35.0).abs() < 0.3, "seed {seed}: IR {ir}");
        assert!(peak < 35.4, "seed {seed}: overshoot to {peak}");
        s.assert_healthy();
        s.finish();
    }
}

// ---------------------------------------------------------------------------
// legacy_control
// ---------------------------------------------------------------------------

/// Replays a `regulate_od*.json` file through `legacy_control`'s handlers: each step is a
/// fresh activation with the legacy state as the script's `persist` defaults and the OD
/// in place of the measured one; compared 5 s later (settled, measured, regulated).
/// Returns (compared, skipped) steps.
fn replay_legacy_control(file: &str) -> (usize, usize) {
    let v = vectors(file);
    let (mut errs, mut steps, mut skipped) = (Vec::new(), 0, 0);
    for case in v["cases"].as_array().unwrap() {
        let cname = case["name"].as_str().unwrap();
        for (k, st) in case["steps"].as_array().unwrap().iter().enumerate() {
            let ctx = format!("{file}/{cname}[{k}]");
            let (inp, want) = (&st["input"], &st["output"]);
            let f = |k: &str| inp[k].as_f64().unwrap();
            // Legacy crashes, and what the options or the script cannot be given.
            if !want["exception"].is_null() || f("OD.target") < 0.0 || f("Experiment.cycles") < 1.0 {
                skipped += 1;
                continue;
            }
            let on = |k: &str| inp[k] == json!(1);
            let mut code = LEGACY_CONTROL.to_string();
            let mut put = |from: &str, to: String| {
                assert!(code.contains(from), "{from}");
                code = code.replacen(from, &to, 1); // (the declaration comes first)
            };
            let array = |k: &str, n: usize| {
                let a = inp[k].as_array().unwrap();
                let a: Vec<f64> = a[a.len().saturating_sub(n)..].iter().map(|x| x.as_f64().unwrap()).collect();
                format!("{a:?}")
            };
            put("persist.cycles = 0;", format!("persist.cycles = {};", f("Experiment.cycles") as i64 - 1));
            put("persist.od_record = [];", format!("persist.od_record = {};", array("OD.record", 1)));
            put("persist.time_record = [];", format!("persist.time_record = {};", array("time.record", 2)));
            put("persist.pump1_record = [];", format!("persist.pump1_record = {};", array("Pump1.record", 10)));
            put("persist.od_integral = 0.0;", format!("persist.od_integral = {:?};", f("OD.Integral")));
            put("persist.od_integral2 = 0.0;", format!("persist.od_integral2 = {:?};", f("OD.Integral2")));
            put("persist.zigzag_target = 0.0;", format!("persist.zigzag_target = {:?};", f("Zigzag.target")));
            put("persist.zigzag_switch = 0;", format!("persist.zigzag_switch = {};", f("Zigzag.SwitchPoint") as i64));
            put("persist.zigzag_was_on = false;", format!("persist.zigzag_was_on = {};", on("Zigzag.ON")));
            put("growth_rate\", #{ defaultvalue: 2.0,", format!("growth_rate\", #{{ defaultvalue: {:?},", f("GrowthRate.current")));
            put("let od_now = mean_od(readings);", format!("let od_now = {:?};", f("OD.current")));

            let h = harness();
            h.load(&[("legacy_control", &code)]).unwrap();
            h.host.start(StartOptions::default()).unwrap();
            let set = |k: &str, v: Value| h.set_api(&format!("legacy_control.{k}"), v);
            set("od_on", Value::Bool(true));
            set("od_target", Value::Float(f("OD.target")));
            set("volume", Value::Float(f("Volume.target")));
            set("chemostat_on", Value::Bool(on("Chemostat.ON")));
            set("chemostat_p1", Value::Float(f("Chemostat.p1")));
            set("zigzag_on", Value::Bool(on("Zigzag.ON")));
            set("zigzag_width", Value::Float(f("Zigzag.Zig")));
            set("pump1_direction", Value::Int(f("Pump1.direction") as i64));
            set("pump2_direction", Value::Int(f("Pump2.direction") as i64));
            h.activate("legacy_control");
            h.adv(7.0); // settle 5 s + the pauses between the 4 readings
            assert!(h.errors("legacy_control").is_empty(), "{ctx}: {:?}", h.errors("legacy_control"));
            let m = h.state("legacy_control");
            assert_eq!(m["cycles"], inp["Experiment.cycles"], "{ctx}");
            steps += 1;
            cmp(&mut errs, &ctx, "Pump1.target", &json!(h.f("legacy_control.pump1_rate")), &want["Pump1.target"]);
            cmp(&mut errs, &ctx, "Pump2.target", &json!(h.f("legacy_control.pump2_rate")), &want["Pump2.target"]);
            cmp(&mut errs, &ctx, "OD.Integral", &m["od_integral"], &want["OD.Integral"]);
            cmp(&mut errs, &ctx, "OD.Integral2", &m["od_integral2"], &want["OD.Integral2"]);
            cmp(&mut errs, &ctx, "Zigzag.target", &m["zigzag_target"], &want["Zigzag.target"]);
            cmp(&mut errs, &ctx, "Zigzag.SwitchPoint", &m["zigzag_switch"], &want["Zigzag.SwitchPoint"]);
            cmp(&mut errs, &ctx, "GrowthRate.current", &json!(h.f("legacy_control.growth_rate")), &want["GrowthRate.current"]);
        }
    }
    assert!(errs.is_empty(), "{} mismatches:\n{}", errs.len(), errs.join("\n"));
    (steps, skipped)
}

#[test]
fn legacy_control_regulation_matches_legacy_vectors() {
    let (steps, skipped) = replay_legacy_control("regulate_od");
    assert_eq!(steps + skipped, 94);
    assert!(skipped <= 4, "{skipped}"); // cycle 0, target < 0, two legacy crashes
    assert_eq!(replay_legacy_control("regulate_od_random"), (300, 0));
}

/// `zigzag` decides when to grow and when to dilute, and estimates the growth rate, like
/// legacy's `Zigzag`.
#[test]
fn zigzag_matches_legacy_vectors() {
    let od = r#"declare_variable("value", #{ defaultvalue: 0.0, direction: "bidirectional" });"#;
    let turbidostat = r#"declare_variable("target", #{ defaultvalue: 0.5, direction: "bidirectional" });
        declare_condition("od_updated");
        on(updated("od.value"), "od"); on(released("od_updated"), "done");
        fn od(info, v) { emit("od_updated", v); } fn done(info) {}"#;
    let v = vectors("zigzag");
    let (mut errs, mut steps) = (Vec::new(), 0);
    for case in v["cases"].as_array().unwrap() {
        for (k, st) in case["steps"].as_array().unwrap().iter().enumerate() {
            let ctx = format!("{}[{k}]", case["name"].as_str().unwrap());
            let (inp, want) = (&st["input"], &st["output"]);
            let f = |k: &str| inp[k].as_f64().unwrap();
            let mut code = src("zigzag").to_string();
            let mut put = |from: &str, to: String| {
                assert!(code.contains(from), "{from}");
                code = code.replacen(from, &to, 1);
            };
            if let Some(last) = inp["OD.record"].as_array().unwrap().last() {
                put("state.last_od = 0.0;", format!("state.last_od = {:?};", last.as_f64().unwrap()));
                put("state.last_time = -1.0;", "state.last_time = 0.0;".into());
            }
            put("state.readings = 0;", format!("state.readings = {};", f("Experiment.cycles") as i64 - 1));
            put("state.growing = true;", format!("state.growing = {};", f("Zigzag.target") == 5.0));
            put("state.switched = 0;", format!("state.switched = {};", f("Zigzag.SwitchPoint") as i64));
            put("growth_rate\", #{ defaultvalue: 2.0,", format!("growth_rate\", #{{ defaultvalue: {:?},", f("GrowthRate.current")));
            let h = harness();
            h.load(&[("od", od), ("turbidostat", turbidostat), ("zigzag", &code)]).unwrap();
            h.host.start(StartOptions::default()).unwrap();
            h.set_api("zigzag.target", Value::Float(f("OD.target")));
            h.set_api("zigzag.width", Value::Float(f("Zigzag.Zig")));
            for s in ["od", "turbidostat", "zigzag"] {
                h.activate(s);
            }
            h.adv(60.0);
            h.set_api("od.value", Value::Float(f("OD.current")));
            h.adv(5.0);
            assert!(h.errors("zigzag").is_empty(), "{ctx}: {:?}", h.errors("zigzag"));
            let m = h.state("zigzag");
            let target = &want["Zigzag.target"];
            assert_eq!(m["growing"], json!(*target == json!(5.0)), "{ctx}");
            // (0 is legacy's target before the first change.)
            if *target != json!(5.0) && *target != json!(0.0) {
                cmp(&mut errs, &ctx, "Zigzag.target", &json!(h.f("turbidostat.target")), target);
            }
            cmp(&mut errs, &ctx, "Zigzag.SwitchPoint", &m["switched"], &want["Zigzag.SwitchPoint"]);
            cmp(&mut errs, &ctx, "GrowthRate.current", &json!(h.f("zigzag.growth_rate")), &want["GrowthRate.current"]);
            steps += 1;
        }
    }
    assert!(errs.is_empty(), "{} mismatches:\n{}", errs.len(), errs.join("\n"));
    assert!(steps > 200, "{steps}");
}

/// The chain of a cycle: what happens when, in two consecutive cycles, and that pump 1 is
/// restarted by every regulation step although its rate does not change (legacy).
#[test]
fn legacy_control_cycle_chain() {
    let s = sim(PhysicsParams::default(), 0.3, 5);
    s.start(
        &["legacy_control"],
        &[
            ("legacy_control.thermostat_target", Value::Float(33.0)),
            ("legacy_control.od_zero", Value::Float(20_000.0)),
            ("legacy_control.od_on", Value::Bool(true)),
            ("legacy_control.chemostat_on", Value::Bool(true)),
            ("legacy_control.chemostat_p1", Value::Float(0.05)),
            ("legacy_control.light_on", Value::Bool(true)),
        ],
    );
    // Switching times of pump 1, pump 2, the stirrer and the light.
    let mut log: Vec<(f64, usize, bool)> = Vec::new();
    let mut was = [false; 4];
    for i in 1..=(20 * 60 * 10) {
        s.run_for(0.1);
        let lv = |o| s.sim.output_level(Slot::M0, o).unwrap_or(0.0) > 0.0;
        let pump = |p| s.sim.pump_drive(Slot::M0, p) == Some(PumpDrive::Forward);
        let is = [pump(PumpId::P1), pump(PumpId::P2), lv(Output::Stir), lv(Output::Led(Led::D))];
        for k in 0..4 {
            if is[k] != was[k] {
                log.push((i as f64 / 10.0, k, is[k]));
            }
        }
        was = is;
    }
    s.assert_healthy();
    let times = |k: usize, on: bool| -> Vec<f64> {
        log.iter().filter(|e| e.1 == k && e.2 == on).map(|e| e.0).collect()
    };
    let (p1, p2, stir, light) = (times(0, true), times(1, true), times(2, true), times(3, true));
    assert!(p1.len() == 20 && p2.len() == 20 && stir.len() == 20 && light.len() == 20, "{log:?}");
    for c in 0..20 {
        let reg = p1[c] - 60.0 * c as f64; // the regulation step, in its cycle
        assert!((5.0..12.0).contains(&reg), "cycle {}: pump 1 on at {reg}", c + 1);
        assert!((p2[c] - p1[c]).abs() < 0.3 && (light[c] - p1[c]).abs() < 0.3, "cycle {}", c + 1);
        // Pump 2's on-time: 63 s x 0.25 in the flush cycles, else 63 s x (4 x 0.05 + 0.07).
        let on = 63.0 * if (c + 1) % 5 == 1 { 0.25 } else { 0.27 };
        assert!((times(0, false)[c] - p1[c] - 3.15).abs() < 0.3, "cycle {}: pump 1's on-time", c + 1);
        assert!((times(1, false)[c] - p2[c] - on).abs() < 0.3, "cycle {}: pump 2's on-time", c + 1);
        assert!((stir[c] - p1[c] - on - 0.5).abs() < 0.4, "cycle {}: the stirrer waits for pump 2", c + 1);
    }
    for (k, t) in times(2, false).iter().enumerate() {
        assert!((t - 60.0 * (k + 1) as f64).abs() < 0.5, "stirrer off at {t}");
        assert!((times(3, false)[k] - t).abs() < 0.3, "light off with the stirrer");
    }
    s.finish();
}

/// The controls of the legacy UI act at once, not at the next tick or cycle.
#[test]
fn legacy_control_switches_act_at_once() {
    let s = sim(PhysicsParams::default(), 0.3, 5);
    s.start(
        &["legacy_control"],
        &[
            ("legacy_control.thermostat_target", Value::Float(33.0)),
            ("legacy_control.od_zero", Value::Float(20_000.0)),
            ("legacy_control.od_on", Value::Bool(true)),
            ("legacy_control.light_on", Value::Bool(true)),
        ],
    );
    let start = s.clock.now();
    let until = |t: f64| s.run_for(t - (s.clock.now() - start).as_secs_f64());
    let set = |k: &str, v: Value| {
        crate::adapters::testutil::api_write(&s.store, &format!("legacy_control.{k}"), v).unwrap();
        s.run_for(0.05);
    };
    let level = |o| s.sim.output_level(Slot::M0, o).unwrap_or(0.0);
    let pump2 = || s.sim.pump_drive(Slot::M0, PumpId::P2) == Some(PumpDrive::Forward);

    // OD regulation off during the pump-out (a flush, 15.75 s): the pumps stop. On again:
    // they stay off until the next regulation step.
    until(15.0);
    assert!(pump2());
    set("od_on", Value::Bool(false));
    assert!(!pump2());
    set("od_on", Value::Bool(true));
    until(50.0);
    assert!(!pump2());
    // The records of the cycle are made after the pump-out: no pumping.
    assert_eq!(s.host.script_state("legacy_control").unwrap()["pump1_record"], json!([0.0]));

    // The stirring level, while stirring: at once, without a spin-up.
    assert!((level(Output::Stir) - 0.5).abs() < 0.01);
    set("stir_level", Value::Float(0.6));
    assert!((level(Output::Stir) - 0.6).abs() < 0.01);

    // Thermostat off: the heater is off at once. On: a step at once. The old chain's last
    // step (due about 90 s) switches the heater off, until the new chain's step at 103 s.
    until(70.0);
    assert!(level(Output::Heat) > 0.0);
    set("thermostat_on", Value::Bool(false));
    assert_eq!(level(Output::Heat), 0.0);
    until(73.0);
    set("thermostat_on", Value::Bool(true));
    until(75.0);
    assert!(level(Output::Heat) > 0.0);
    until(95.0);
    assert_eq!(level(Output::Heat), 0.0, "switched off by the superseded chain");
    until(105.0);
    assert!(level(Output::Heat) > 0.0);

    // The light's intensity, and the light off.
    assert!((level(Output::Led(Led::D)) - 0.1).abs() < 0.01);
    set("light_level", Value::Float(0.3));
    assert!((level(Output::Led(Led::D)) - 0.3).abs() < 0.01);
    set("light_on", Value::Bool(false));
    assert_eq!(level(Output::Led(Led::D)), 0.0);

    // The cycles are undisturbed.
    until(175.0);
    assert_eq!(s.store.get("legacy_control.cycles").unwrap(), Value::Int(3));
    s.assert_healthy();
    s.finish();
}

/// In a cycle longer than 63 s (pump 2 is on for 63 s x 2.07) pump 1 runs
/// again; both stop at once, for good, when the regulation is switched off.
#[test]
fn legacy_control_repeats_and_stops_the_pumps() {
    let s = sim(PhysicsParams::default(), 0.3, 11);
    s.start(
        &["legacy_control"],
        &[
            ("legacy_control.thermostat_on", Value::Bool(false)),
            ("legacy_control.od_on", Value::Bool(true)),
            ("legacy_control.chemostat_on", Value::Bool(true)),
            ("legacy_control.chemostat_p1", Value::Float(0.5)),
            ("legacy_control.pump1_direction", Value::Int(-1)),
        ],
    );
    // (In the first, flush cycle pump 2 is on for 63 s x 0.25 only.)
    s.run_for(60.0 + 10.0);
    let drives = |s: &Sim| [PumpId::P1, PumpId::P2].map(|p| s.sim.pump_drive(Slot::M0, p).unwrap());
    use PumpDrive::{Forward, Off, Reverse};
    assert_eq!(drives(&s), [Reverse, Forward]);
    assert_eq!(s.f("legacy_control.pump1_rate"), -0.5);
    s.run_for(35.0);
    assert_eq!(drives(&s), [Off, Forward]);
    s.run_for(40.0);
    assert_eq!(drives(&s), [Reverse, Forward], "repeated after 63 s");
    crate::adapters::testutil::api_write(&s.store, "legacy_control.od_on", Value::Bool(false)).unwrap();
    s.run_for(1.0);
    assert_eq!(drives(&s), [Off, Off]);
    assert_eq!(s.f("legacy_control.pump1_rate"), 0.0);
    for _ in 0..12 {
        s.run_for(10.0);
        assert_eq!(drives(&s), [Off, Off]);
    }
    s.assert_healthy();
    s.finish();
}

// ---------------------------------------------------------------------------
// The thermostat against the medium, the heater lag and the pumps' randomness
// (docs/thermostat-v2/report.tex). The baselines: the legacy PI controller and the
// PI controller with a learned gain on the medium rate.
// ---------------------------------------------------------------------------

const LEGACY_PI: &str = include_str!("thermostat_variants/legacy_pi.rhai");
const PI_FF: &str = include_str!("thermostat_variants/pi_ff.rhai");

/// One sample of a thermostat run, every 10 s.
#[derive(Clone, Copy, Debug)]
struct Row {
    t: f64,
    temp: f64,
    duty: f64,
    target: f64,
    rate: f64,
    /// what the chemostat commands the medium pump to run for, in seconds a cycle
    dosed: f64,
    /// the IR reading, as the thermostat sees it (the device's records are of this)
    ir: f64,
}

/// A thermostat run of `secs` with the thermostat `code` and the chemostat, whose
/// medium rate (pump seconds a cycle) follows `rate`; `at` is called every 10 s before the
/// step (e.g. to change the physics). The chemostat ramps the medium rate in over
/// `smoothing` cycles; `plan` cycles of the coming rates are announced in `pump1_plan`, as
/// a turbidostat that plans ahead would.
#[allow(clippy::too_many_arguments)]
fn thermo_run(
    code: &str,
    physics: PhysicsParams,
    seed: u64,
    t0: f64,
    secs: f64,
    target: &dyn Fn(f64) -> f64,
    rate: &dyn Fn(f64) -> f64,
    smoothing: i64,
    plan: usize,
    at: &dyn Fn(&Sim, f64),
) -> Vec<Row> {
    let s = sim(physics, 0.3, seed);
    s.sim.set_temp(Slot::M0, t0);
    let v = vec![("thermostat".to_string(), code.to_string()), ("chemostat".to_string(), CHEMOSTAT.to_string())];
    s.host.load(&v).unwrap();
    s.host.start(StartOptions::default()).unwrap();
    let w = |k: &str, x: f64| crate::adapters::testutil::api_write(&s.store, k, Value::Float(x)).unwrap();
    w("thermostat.target", target(0.0));
    w("chemostat.dose_limit", 10.0);     // not the subject here: it must not clip the trains
    w("chemostat.pump1_rate", rate(0.0));
    crate::adapters::testutil::api_write(&s.store, "chemostat.pump1_smoothing", Value::Int(smoothing)).unwrap();
    s.host.activate("thermostat").unwrap();
    s.host.activate("chemostat").unwrap();
    let (mut rows, mut tgt, mut r) = (Vec::new(), target(0.0), rate(0.0));
    let mut t = 0.0;
    while t < secs {
        at(&s, t);
        if target(t) != tgt {
            tgt = target(t);
            w("thermostat.target", tgt);
        }
        if rate(t) != r {
            r = rate(t);
            w("chemostat.pump1_rate", r);
        }
        if plan > 0 {
            let p: Vec<String> = (1..=plan).map(|i| format!("{}", rate(t + 60.0 * i as f64))).collect();
            crate::adapters::testutil::api_write(&s.store, "chemostat.pump1_plan", Value::String(p.join(","))).unwrap();
        }
        s.run_for(10.0);
        t += 10.0;
        rows.push(Row { t, temp: s.sim.snapshot(Slot::M0).unwrap().temp_c, duty: s.f("hw.heater.duty"), target: tgt, rate: r, dosed: s.f("chemostat.pump1_dosed"), ir: s.store.get_f64("hw.temp.ir").unwrap_or(f64::NAN) });
    }
    s.assert_healthy();
    s.finish();
    rows
}

/// Device-like physics: the pump delivers about a quarter of what the chemostat
/// assumes (1.05 against 4 ml/s), with 15 % scatter per run and a 25 % drift; the
/// medium mixes in at 29 C, which gives the device's extra duty of about 0.23 per ml/min
/// (experiment of 2026-12-18); IR noise 0.12 C; the heater lag `lag`.
fn dosing_physics(lag: f64) -> PhysicsParams {
    PhysicsParams {
        heater_lag_s: lag,
        medium_c: Some(29.0),
        pump_flow_ml_s: [1.05, 1.05, 4.0, 4.0],
        // The pump's error is in starting and stopping, not in the flow while it turns
        // (docs/measurements/flowrate.tex: the delivered volume scales with the run
        // time, and the spread across burst lengths of 0.9-1.8 s is about 7 %). So most
        // of it is an error on the duration; what is left is a small residual scatter
        // and a slow drift.
        pump_run_time_jitter_s: 0.1,
        pump_flow_jitter_rel: 0.02,
        pump_flow_drift_rel: 0.10,
        // The device's OD reading has a one-step standard deviation of 0.022 OD
        // (docs/measurements/flowrate.tex); the simulator's default is a twentieth of that.
        count_noise_rel: 0.07,
        ir_noise_c: 0.12,
        ..PhysicsParams::default()
    }
}

/// The other device observation this work started from: on 2026-12-18 a train of medium
/// cooled the culture by about 1 degree and it overshot by about as much when the
/// train ended. That run had the device's configuration --- legacy PI, legacy dosing
/// without a ramp, and `chemostat.flow` at its default of 4.0 against a pump really
/// delivering about 1.05, so each dose was the dose limit clipped to a quarter of its
/// nominal volume. This reproduces that configuration and prints what the simulator
/// does, so the two can be compared.
///
/// Nothing here is asserted beyond the plant being healthy: the device figure is not
/// archived in the repository, so this is a sanity check to be read, not a test.
/// `cargo test --release -p chibio-control --lib -- dosing_droop_against_the_device --ignored --nocapture`
#[test]
#[ignore]
fn dosing_droop_against_the_device() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let phys = PhysicsParams { mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0, ..dosing_physics(40.0) };
    for (what, told, smoothing, limit) in [
        ("as the device ran it", 4.0f64, 1i64, 0.0f64),
        ("with this branch's ramp", 4.0, 4, 0.0),
        ("told the truth, the same real dose", 1.05, 1, 0.0),
        ("told the truth, a four-second limit", 1.05, 1, 4.0),
    ] {
        let (mut down, mut up, mut dosed) = (Vec::new(), Vec::new(), Vec::new());
        for seed in [21u64, 22, 23] {
            let rows = loop_run_told(Some(ZIGZAG), LEGACY_PI, TURBIDOSTAT, 0, smoothing, phys.clone(), seed, 0.3, &steady, 4.0 * h, &|_, _| {}, told, limit, 0.0);
            let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
            let m: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
            down.push(m.iter().cloned().fold(0.0f64, f64::min));
            up.push(m.iter().cloned().fold(0.0f64, f64::max));
            let runs: Vec<f64> = late.iter().filter(|r| r.dosed > 0.0).map(|r| r.dosed * phys.pump_flow_ml_s[0]).collect();
            if !runs.is_empty() {
                dosed.push(runs.iter().sum::<f64>() / runs.len() as f64);
            }
        }
        let mean = |v: &Vec<f64>| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
        eprintln!(
            "{what}: coldest 1-min mean {:.2} K below the target, warmest {:.2} K above (device: about 1 K each way); {:.2} real ml per dosing cycle",
            -mean(&down), mean(&up), mean(&dosed)
        );
    }
}

/// The simulator against the one thermal record the repository holds: the cold start of
/// 2026-12-10 (docs/measurements/thermostat-convergence-2026-12-10.md), M0 from
/// 25.9 degrees and M2 from 25.5, both to a target of 35, with the legacy PI. The device
/// held full duty until 241 and 271 s, passed 34.0 at 241 and 361 s, 34.5 at 351 and
/// 411 s, and settled at a duty of 0.12 with the IR scattering by 0.10 to 0.16.
///
/// This is the only check in this report that ties the plant to the device, and what it
/// decides is the heater lag, which nothing else measures: the fitted dead time there was
/// 0 to 15 s, while the simulator uses 40 s on the strength of a dosing experiment that
/// is not archived. A lag much longer than the truth would make the ramp and the plan
/// look better than they are.
/// `cargo test --release -p chibio-control --lib -- cold_start_against_the_device --ignored --nocapture`
#[test]
#[ignore]
fn cold_start_against_the_device() {
    for lag in [0.0f64, 15.0, 40.0, 85.0] {
        let (mut sat, mut t34, mut t345, mut duty, mut sd) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for seed in [21u64, 22, 23] {
            let phys = PhysicsParams { ambient_c: 25.9, heater_lag_s: lag, ir_noise_c: 0.12, ..PhysicsParams::default() };
            let rows = thermo_run(LEGACY_PI, phys, seed, 25.9, 3000.0, &|_| 35.0, &|_| 0.0, 1, 0, NO_EVENTS);
            let after = |f: &dyn Fn(&Row) -> bool| rows.iter().find(|r| f(r)).map(|r| r.t).unwrap_or(f64::NAN);
            // The device's figures are of the reading, so these are too.
            sat.push(rows.iter().take_while(|r| r.duty > 0.99).last().map(|r| r.t).unwrap_or(f64::NAN));
            t34.push(after(&|r| r.temp > 34.0));
            t345.push(after(&|r| r.temp > 34.5));
            let late: Vec<&Row> = rows.iter().filter(|r| r.t > 2100.0).collect();
            duty.push(late.iter().map(|r| r.duty).sum::<f64>() / late.len() as f64);
            // The device's figure is of the reading, so this one is too.
            let m = late.iter().map(|r| r.ir).sum::<f64>() / late.len() as f64;
            sd.push((late.iter().map(|r| (r.ir - m).powi(2)).sum::<f64>() / late.len() as f64).sqrt());
        }
        let mean = |v: &Vec<f64>| v.iter().sum::<f64>() / v.len() as f64;
        eprintln!(
            "lag {lag:.0}s: full duty until {:.0} s (device 241, 271), 34.0 at {:.0} s (241, 361), 34.5 at {:.0} s (351, 411); settled duty {:.3} (0.121, 0.126), IR sd {:.2} (0.16, 0.10)",
            mean(&sat), mean(&t34), mean(&t345), mean(&duty), mean(&sd)
        );
    }
}

/// The simulated OD reading is as noisy as the device's: a one-step standard deviation
/// near 0.022 OD (docs/measurements/flowrate.tex). Everything the planning loop does
/// rests on forecasts of the OD, so a sensor an order of magnitude too quiet would
/// flatter it.
/// `cargo test --release -p chibio-control --lib -- od_reading_noise --nocapture`
#[test]
fn od_reading_noise_matches_the_device() {
    let steady = |_: f64| 0.5;
    let phys = PhysicsParams { mu_max_per_h: 0.0, ..dosing_physics(40.0) };
    let seen = std::cell::RefCell::new(Vec::new());
    let watch = |s: &Sim, t: f64| {
        if t > 1800.0 {
            let v = s.f("od.value");
            let mut b = seen.borrow_mut();
            if b.last() != Some(&v) {
                b.push(v);
            }
        }
    };
    loop_run_at(None, THERMOSTAT, TURBIDOSTAT, 0, 1, phys, 21, 0.5, &steady, 3600.0, &watch);
    // One-step differences of the OD the script publishes, over the second half.
    let late = seen.into_inner();
    let d: Vec<f64> = late.windows(2).map(|w| w[1] - w[0]).collect();
    let sd = rms(&d) / std::f64::consts::SQRT_2;
    eprintln!("one-step OD sd {sd:.4} over {} steps", d.len());
    assert!((0.010..0.040).contains(&sd), "one-step OD sd {sd:.4}, device 0.022");
}

/// Trains of medium: `on` min at `q` pump seconds a cycle, `off` min without, from `start` s.
fn trains(on: f64, off: f64, q: f64, start: f64) -> impl Fn(f64) -> f64 {
    move |t| {
        if t < start {
            return 0.0;
        }
        if (t - start) % ((on + off) * 60.0) < on * 60.0 { q } else { 0.0 }
    }
}

/// Like a turbidostat: trains of random length and run (0.5-2.75 s a cycle, i.e.
/// 0.5-2.9 ml of the device's pump).
fn turbidostat_like(seed: u64, start: f64) -> impl Fn(f64) -> f64 {
    let mut rng = chibio_sim::rng::Rng::new(seed);
    let mut segs = Vec::new();
    let mut t = start;
    while t < 40.0 * 3600.0 {
        let on = (5.0 + 25.0 * rng.uniform()) * 60.0;
        let off = (5.0 + 20.0 * rng.uniform()) * 60.0;
        segs.push((t, t + on, 0.5 + 2.25 * rng.uniform()));
        t += on + off;
    }
    move |t| segs.iter().find(|s| s.0 <= t && t < s.1).map_or(0.0, |s| s.2)
}

/// 1-min means of the deviation from the target, from `from` s.
fn minute_devs(rows: &[Row], from: f64) -> Vec<f64> {
    rows.iter()
        .filter(|r| r.t > from)
        .collect::<Vec<_>>()
        .chunks(6)
        .map(|c| c.iter().map(|r| r.temp - r.target).sum::<f64>() / c.len() as f64)
        .collect()
}

fn rms(v: &[f64]) -> f64 {
    (v.iter().map(|x| x * x).sum::<f64>() / v.len() as f64).sqrt()
}

const NO_EVENTS: &dyn Fn(&Sim, f64) = &|_, _| {};

const KF_TURBIDOSTAT: &str = include_str!("thermostat_variants/kf_turbidostat.rhai");
const KF_ZIGZAG: &str = include_str!("thermostat_variants/kf_zigzag.rhai");

/// One row of a full-loop run (OD, chemostat, turbidostat, thermostat).
/// Set only by the study whose business is to report a spill rather than fail on it.

#[derive(Clone, Debug)]
struct LoopRow {
    t: f64,
    od: f64,
    temp: f64,
    rate: f64,
    dosed: f64,
    target: f64,
    /// the turbidostat's own growth estimate (the Kalman one), 1/h
    growth: f64,
    /// the zigzag's growth estimate, 1/h (NaN without a zigzag)
    zig_growth: f64,
    /// the heater duty
    duty: f64,
    /// how often the planning zigzag has dropped an announced switch
    retr: i64,
    /// the OD set-point the turbidostat is given: above the band while the zigzag grows
    od_target: f64,
    /// the flow the scripts work with, which the planning zigzag may move under them
    flow: f64,
    /// the turbidostat's own estimate of the pump's real flow (NaN: it publishes none)
    est_flow: f64,
    /// kappa itself: real ml delivered per nominal ml, as the filter has it
    beta: f64,
    /// the filter's relative variance on kappa
    kappa_var: f64,
    /// was this cycle's reading one that could see kappa?
    learning: bool,
    /// what the vial has spilled so far (ml)
    overflow: f64,
}

/// The whole loop in the simulator: the OD script measures, a turbidostat (`turbi`:
/// std or the Kalman one) sets the chemostat's rates, and the Kalman thermostat holds
/// the temperature. `plan` is `plan_cycles` for the Kalman turbidostat (0: it publishes
/// no plan); `smoothing` the chemostat's medium ramp. The culture grows in the
/// simulator; the OD is calibrated by hand (as the testkit's preamble does) so that the
/// run starts at once.
#[allow(clippy::too_many_arguments)]
fn loop_run_zig(zigzag: Option<&str>, thermo: &str, turbi: &str, plan: i64, smoothing: i64, physics: PhysicsParams, seed: u64, od0: f64, target: &dyn Fn(f64) -> f64, secs: f64) -> Vec<LoopRow> {
    loop_run_at(zigzag, thermo, turbi, plan, smoothing, physics, seed, od0, target, secs, &|_, _| {})
}

/// As `loop_run_zig`, but `at(sim, t)` may disturb the plant as the run goes on.
#[allow(clippy::too_many_arguments)]
fn loop_run_at(zigzag: Option<&str>, thermo: &str, turbi: &str, plan: i64, smoothing: i64, physics: PhysicsParams, seed: u64, od0: f64, target: &dyn Fn(f64) -> f64, secs: f64, at: &dyn Fn(&Sim, f64)) -> Vec<LoopRow> {
    let told = physics.pump_flow_ml_s[0];
    loop_run_told(zigzag, thermo, turbi, plan, smoothing, physics, seed, od0, target, secs, at, told, 0.0, 0.0)
}

/// As `loop_run_at`, which tells the scripts the pump's real flow and leaves the dose
/// limit at its default: a mis-set flow is a case of its own, not the default. `told` is
/// the flow the scripts are given and `limit` the dose limit, either 0 to leave the
/// default.
///
/// The two no longer interact. `dose_limit` is a pump time, so what it lets into the
/// vial is that time times the pump's real flow whatever any script believes; and only
/// the production turbidostat reads `chemostat.flow` at all, since its control law is
/// written in millilitres. The Kalman turbidostat reads neither.
#[allow(clippy::too_many_arguments)]
fn loop_run_told(zigzag: Option<&str>, thermo: &str, turbi: &str, plan: i64, smoothing: i64, physics: PhysicsParams, seed: u64, od0: f64, target: &dyn Fn(f64) -> f64, secs: f64, at: &dyn Fn(&Sim, f64), told: f64, limit: f64, share: f64) -> Vec<LoopRow> {
    // Calibrate on the medium (as in the lab), then inoculate: a growing culture drifts
    // too fast for the calibration.
    let s = sim(physics, 0.0, seed);
    s.sim.set_temp(Slot::M0, 37.0);
    let mut v = vec![
        ("thermostat".to_string(), thermo.to_string()),
        ("chemostat".to_string(), CHEMOSTAT.to_string()),
        ("od".to_string(), OD.to_string()),
        ("turbidostat".to_string(), turbi.to_string()),
    ];
    if let Some(z) = zigzag {
        v.push(("zigzag".to_string(), z.to_string()));
    }
    s.host.load(&v).unwrap();
    s.host.start(StartOptions::default()).unwrap();
    let w = |k: &str, x: Value| crate::adapters::testutil::api_write(&s.store, k, x).unwrap();
    w("thermostat.target", Value::Float(37.0));
    w("turbidostat.target", Value::Float(target(0.0)));
    w("chemostat.pump1_smoothing", Value::Int(smoothing));
    if told > 0.0 {
        w("chemostat.flow", Value::Float(told));
    }
    if limit > 0.0 {
        w("chemostat.dose_limit", Value::Float(limit));
    }
    // The planning zigzag's handle: how much of a zigzag period a dilution should take.
    if share > 0.0 {
        w("zigzag.dilution_share", Value::Float(share));
    }
    if turbi != TURBIDOSTAT {
        w("turbidostat.plan_cycles", Value::Int(plan));
    }
    // Calibrate the OD: three settled readings at the known OD, as the testkit does.
    w("od.window", Value::Int(3));
    w("od.max_drift", Value::Float(0.005));
    w("od.true_od", Value::Float(0.0));
    for n in ["thermostat", "chemostat", "od"] {
        s.host.activate(n).unwrap();
    }
    s.host.press("od", "calibrate").unwrap();
    for _ in 0..60 {
        s.run_for(60.0);
        if s.store.get("od.calibrated") == Ok(Value::Bool(true)) {
            break;
        }
    }
    assert_eq!(
        s.store.get("od.calibrated"),
        Ok(Value::Bool(true)),
        "the OD calibration did not finish: {:?}",
        s.store.get("od.status")
    );
    s.sim.set_od(Slot::M0, od0);
    s.host.activate("turbidostat").unwrap();
    if zigzag.is_some() {
        crate::adapters::testutil::api_write(&s.store, "zigzag.target", Value::Float(target(0.0))).unwrap();
        s.host.activate("zigzag").unwrap();
    }
    let mut rows = Vec::new();
    let mut t = 0.0;
    let mut tgt = target(0.0);
    let mut plans = 0usize;
    while t < secs {
        at(&s, t);
        if target(t) != tgt {
            tgt = target(t);
            w("turbidostat.target", Value::Float(tgt));
        }
        s.run_for(10.0);
        t += 10.0;
        let snap = s.sim.snapshot(Slot::M0).unwrap();
        if matches!(s.store.get("chemostat.pump1_plan"), Ok(Value::String(ref p)) if !p.is_empty()) {
            plans += 1;
        }
        rows.push(LoopRow {
            t,
            od: snap.od,
            temp: snap.temp_c,
            rate: s.f("chemostat.pump1_rate"),
            dosed: s.f("chemostat.pump1_dosed"),
            target: tgt,
            growth: s.store.get_f64("turbidostat.growth_rate").unwrap_or(f64::NAN),
            zig_growth: s.store.get_f64("zigzag.growth_rate").unwrap_or(f64::NAN),
            duty: s.f("hw.heater.duty"),
            retr: s.store.get_f64("zigzag.retractions").unwrap_or(0.0) as i64,
            od_target: s.store.get_f64("turbidostat.target").unwrap_or(f64::NAN),
            flow: s.f("chemostat.flow"),
            est_flow: s.store.get_f64("turbidostat.flow").unwrap_or(f64::NAN),
            beta: s.store.get_f64("turbidostat.dilution_rate").unwrap_or(f64::NAN),
            kappa_var: s.store.get_f64("turbidostat.flow_var").unwrap_or(f64::NAN),
            learning: matches!(s.store.get("turbidostat.flow_learning"), Ok(Value::Bool(true))),
            overflow: snap.overflow_ml,
        });
    }
    s.assert_healthy();
    s.finish();
    // No study in this report used to look at this, so none would have noticed the vial
    // spilling. Every loop run now does, except the one study whose subject is the spill.
    let spilt = rows.last().map(|r| r.overflow).unwrap_or(0.0);
    assert!(spilt <= 0.0, "the vial spilt {spilt:.2} ml");
    // The plan must reach the thermostat, or the comparison measures nothing.
    assert_eq!(plan > 0, plans > 0, "pump1_plan published in {plans} of {} samples, plan_cycles {plan}", rows.len());
    rows
}

#[allow(clippy::too_many_arguments)]
fn loop_run_with(thermo: &str, turbi: &str, plan: i64, smoothing: i64, physics: PhysicsParams, seed: u64, od0: f64, target: &dyn Fn(f64) -> f64, secs: f64) -> Vec<LoopRow> {
    loop_run_zig(None, thermo, turbi, plan, smoothing, physics, seed, od0, target, secs)
}

#[allow(clippy::too_many_arguments)]
fn loop_run(turbi: &str, plan: i64, smoothing: i64, physics: PhysicsParams, seed: u64, od0: f64, target: &dyn Fn(f64) -> f64, secs: f64) -> Vec<LoopRow> {
    loop_run_with(THERMOSTAT, turbi, plan, smoothing, physics, seed, od0, target, secs)
}

/// The growth rate the simulator really has at this OD and temperature (the logistic
/// law of chibio-sim: mu_max, reduced by the temperature factor and by the crowding).
fn true_growth(phys: &PhysicsParams, od: f64, temp_c: f64) -> f64 {
    let f_temp = (1.0 - ((temp_c - phys.t_opt_c) / phys.t_width_c).powi(2)).max(0.0);
    phys.mu_max_per_h * f_temp * (1.0 - od / phys.carrying_capacity_od)
}

/// The Kalman turbidostat's filter against the things that break estimators: a burst of
/// bad OD readings, a growth rate that changes abruptly (a temperature shift, a
/// substrate running out) and a pump that suddenly delivers differently (a tube
/// re-seated). It must not dump medium on an artefact, and must find the new truth.
/// `cargo test --release -p chibio-control --lib -- filter_robustness --ignored --nocapture`
#[test]
#[ignore]
fn filter_robustness() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let phys = PhysicsParams { mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0, ..dosing_physics(40.0) };
    // At 2 h: noisy readings for 10 min / the growth rate halves / the pump weakens by a third.
    let noisy: &dyn Fn(&Sim, f64) = &|s, t| {
        if (2.0 * 3600.0..2.0 * 3600.0 + 600.0).contains(&t) {
            s.sim.set_physics(Slot::M0, |p| p.count_noise_rel = 0.08);
        } else if t >= 2.0 * 3600.0 + 600.0 {
            s.sim.set_physics(Slot::M0, |p| p.count_noise_rel = 0.003);
        }
    };
    let slower: &dyn Fn(&Sim, f64) = &|s, t| {
        if t >= 2.0 * 3600.0 {
            s.sim.set_physics(Slot::M0, |p| p.mu_max_per_h = 60.0 * std::f64::consts::LN_2 / 40.0);
        }
    };
    let weaker: &dyn Fn(&Sim, f64) = &|s, t| {
        if t >= 2.0 * 3600.0 {
            s.sim.set_physics(Slot::M0, |p| p.pump_flow_ml_s[0] = 0.7);
        }
    };
    let none: &dyn Fn(&Sim, f64) = &|_, _| {};
    // Each case: the hook, and the plant's mu_max after it (only `growth halves` changes it).
    for (name, at, mu_after) in [
        ("undisturbed", none, phys.mu_max_per_h),
        ("bad OD readings (10 min)", noisy, phys.mu_max_per_h),
        ("growth halves", slower, 60.0 * std::f64::consts::LN_2 / 40.0),
        ("pump weakens by a third", weaker, phys.mu_max_per_h),
    ] {
        let rows = loop_run_at(None, THERMOSTAT, KF_TURBIDOSTAT, 3, 1, phys.clone(), 21, 0.3, &steady, 4.0 * h, at);
        // After the disturbance: has the OD come back, and the growth estimate?
        let after: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 3.0 * h).collect();
        let during: Vec<&LoopRow> = rows.iter().filter(|r| (2.0 * h..3.0 * h).contains(&r.t)).collect();
        let od_worst = |v: &[&LoopRow]| v.iter().fold(0.0f64, |m, r| m.max((r.od - r.target).abs()));
        let dose_most = |v: &[&LoopRow]| v.iter().fold(0.0f64, |m, r| m.max(r.dosed));
        let truth = |r: &LoopRow| {
            let f_temp = (1.0 - ((r.temp - phys.t_opt_c) / phys.t_width_c).powi(2)).max(0.0);
            mu_after * f_temp * (1.0 - r.od / phys.carrying_capacity_od)
        };
        let gerr: Vec<f64> = after.iter().filter(|r| r.growth.is_finite() && r.growth > 0.0).map(|r| r.growth - truth(r)).collect();
        eprintln!(
            "{name}: during: OD worst {:.3}, most dosed {:.1} ml/min; after: OD worst {:.3}, growth err {:+.2}",
            od_worst(&during), dose_most(&during), od_worst(&after),
            if gerr.is_empty() { f64::NAN } else { gerr.iter().sum::<f64>() / gerr.len() as f64 }
        );
    }
}

/// How long a dilution phase takes, against how well the medium pump is calibrated.
/// The turbidostat counts the medium it still owes in nominal ml, so a pump that
/// delivers a quarter of nominal makes it believe it has dosed four times what it has.
/// `cargo test --release -p chibio-control --lib -- dilution_against_calibration --ignored --nocapture`
#[test]
#[ignore]
fn dilution_against_calibration() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    // The real flow is the device's throughout; what changes is what the scripts are
    // told, and whether the medium ramp (which master does not have) is on. The question
    // is whether a mis-set flow lengthens a dilution at all, or only through the dose
    // limit, which it reinterprets.
    let flow = 1.05f64;
    let phys = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    for (what, told, smoothing) in [
        ("told the truth, no ramp", 1.05f64, 1i64),
        ("told the truth, ramp 4", 1.05, 4),
        ("mis-told 4.0, no ramp", 4.0, 1),
        ("mis-told 4.0, ramp 4", 4.0, 4),
    ] {
        for (zig_name, zig, turbi) in [("legacy", ZIGZAG, TURBIDOSTAT), ("planning", KF_ZIGZAG, KF_TURBIDOSTAT)] {
            let plan = if std::ptr::eq(turbi, TURBIDOSTAT) { 0 } else { 3 };
            // What the dose limit really admits: 1.3 real ml either way, so the two
            // calibrations differ in what the scripts believe and in nothing else.
            let limit = 0.0;      // the default, a pump time: the same whatever the scripts are told
            let (mut dil, mut grow, mut rates) = (Vec::new(), Vec::new(), Vec::new());
            for seed in [21u64, 22, 23] {
                let rows = loop_run_told(Some(zig), THERMOSTAT, turbi, plan, smoothing, phys.clone(), seed, 0.3, &steady, 4.0 * h, &|_, _| {}, told, limit, 0.0);
                let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
                let growing: Vec<bool> = late.iter().map(|r| r.od_target > 0.54).collect();
                let secs = if late.len() > 1 { late[1].t - late[0].t } else { 10.0 };
                let mut j = 0;
                while j < growing.len() {
                    let (at, k) = (growing[j], j);
                    while j < growing.len() && growing[j] == at {
                        j += 1;
                    }
                    let len = (j - k) as f64 * secs / 60.0;
                    if k > 0 && j < growing.len() {
                        if at {
                            grow.push(len)
                        } else {
                            dil.push(len);
                            // What it actually asked for while diluting, as a share of
                            // the limit: a controller that is fooled asks for less.
                            // What the vial actually got, in real ml: `dosed` is the
                            // nominal volume the chemostat released in that cycle, which
                            // is the request after any cut the waste run forced; `rate`
                            // is only the request. Real ml is comparable across
                            // calibrations; a share of the limit is not, because the two
                            // turbidostats read the limit in different units.
                            let want: f64 = late[k..j].iter().map(|r| r.dosed * flow).sum::<f64>() / (j - k) as f64;
                            rates.push(want);
                        }
                    }
                }
            }
            let mean = |v: &Vec<f64>| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
            eprintln!(
                "{what} / {zig_name} zigzag: dilution {:.1} min ({} of them), growth {:.1} min; {:.2} real ml a cycle while diluting",
                mean(&dil), dil.len(), mean(&grow), mean(&rates)
            );
        }
    }
}

/// The comparison the report is built on: the loop as it stands, the two steps towards
/// the Kalman thermostat, and the whole planned system; each at the legacy control
/// period and at 10 s; each in steady operation and while zigzagging.
/// `cargo test --release -p chibio-control --lib -- the_four_loops --ignored --nocapture`
#[test]
#[ignore]
fn the_four_loops() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let seeds = [21u64, 22, 23];
    // The medium pump's real flow, and the flow the scripts are told (`chemostat.flow`).
    // Only the legacy turbidostat still reads that setting: it counts what it owes in
    // millilitres, so a flow of 1.05 told as 4 makes it believe it has dosed four times
    // what it has. The planned loop reads it nowhere, so its two rows differ only by
    // chance. The dose limit is a time and is left at its default in both, which is the
    // 1.31 real ml the device delivered: nothing about it depends on what anything was
    // told. Only the zigzag mode runs mis-told; steady is where the calibration cannot
    // show.
    for (cal, flow, told, limit) in [("told", 1.05f64, 1.05f64, 0.0f64), ("mis-told", 1.05, 4.0, 0.0)] {
        let phys = PhysicsParams {
            mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
            pump_flow_ml_s: [flow, flow, 4.0, 4.0],
            ..dosing_physics(40.0)
        };

        for period in [30.0f64, 10.0] {
        // The first three are the loop as the device runs it, changed in one place at a
        // time, and keep legacy dosing: no medium ramp, which master does not have. Only
        // the planned loop brings the ramp, the plan and the planning controllers; what
        // the ramp alone is worth is measured on its own in `what the ramp is worth`.
        for (name, thermo, turbi, zig, plan, smoothing) in [
            ("as it stands (PI)", LEGACY_PI, TURBIDOSTAT, ZIGZAG, 0i64, 1i64),
            ("PI, learnt medium gain", PI_FF, TURBIDOSTAT, ZIGZAG, 0, 1),
            ("Kalman thermostat", THERMOSTAT, TURBIDOSTAT, ZIGZAG, 0, 1),
            ("planned loop", THERMOSTAT, KF_TURBIDOSTAT, KF_ZIGZAG, 3, 1),
        ] {
            let thermo = every(thermo, period);
            for (mode, z) in [("steady", None), ("zigzag", Some(zig))] {
                if cal == "mis-told" && z.is_none() {
                    continue;
                }
                let (mut means, mut ods, mut duties) = (Vec::new(), Vec::new(), Vec::new());
                let (mut retr, mut switches, mut after) = (0i64, 0i64, Vec::new());
                // The worst deviation in a window of fixed length, averaged over
                // windows. A maximum over a window grows with the window, so the window
                // has to be the same for every loop: a "dose train" is not, since the
                // loops dose for 5 to 46 minutes at a stretch. Ten minutes is about one
                // zigzag period, and the window counts everything in it, the pre-heat
                // before a train and the overshoot after it included.
                let mut trains: Vec<f64> = Vec::new();
                // How long the zigzag's own phases last, in minutes, taken from the
                // set-point it gives the turbidostat (above the band: growing).
                let (mut dil_min, mut grow_min) = (Vec::new(), Vec::new());
                for seed in seeds {
                    let rows = loop_run_told(z, &thermo, turbi, plan, smoothing, phys.clone(), seed, 0.3, &steady, 4.0 * h, &|_, _| {}, told, limit, 0.0);
                    let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
                    let m: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
                    // The deviation in the four minutes after a retraction. The counter
                    // is cumulative from the start of the run, so the count it stood at
                    // when the window opens is the baseline; only what happens inside
                    // the window is attributed to a minute of it.
                    let mut hot = late.first().map_or(0, |r| r.retr);
                    for (j, c) in late.chunks(6).enumerate() {
                        let top = c.iter().map(|r| r.retr).max().unwrap_or(hot);
                        if top > hot {
                            hot = top;
                            after.extend(m.iter().skip(j).take(4).copied());
                        }
                    }

                    // The zigzag's phases: runs of cycles in which the set-point is above
                    // the band (growing) or at its bottom (diluting). The first and last
                    // run are dropped, being cut by the window.
                    let grow: Vec<bool> = late.iter().map(|r| r.od_target > 0.54).collect();
                    let secs = if late.len() > 1 { late[1].t - late[0].t } else { 10.0 };
                    let mut j = 0;
                    while j < grow.len() {
                        let (at, k) = (grow[j], j);
                        while j < grow.len() && grow[j] == at {
                            j += 1;
                        }
                        let len = (j - k) as f64 * secs / 60.0;
                        if k > 0 && j < grow.len() {
                            if at { grow_min.push(len) } else { dil_min.push(len) }
                        }
                    }
                    trains.extend(m.chunks(10).filter(|c| c.len() == 10).map(|c| c.iter().fold(0.0f64, |w, x| w.max(x.abs()))));
                    means.extend(m);
                    duties.extend(late.iter().map(|r| r.duty));
                    ods.extend(late.iter().map(|r| r.od));
                    if let (Some(first), Some(last)) = (late.first(), late.last()) {
                        retr += last.retr - first.retr;
                    }
                    // Zigzags counted from the OD itself, so the legacy zigzag (which
                    // keeps no count of its own) is measured the same way.
                    let mut above = false;
                    for r in &late {
                        if r.od > 0.53 {
                            above = true;
                        } else if above && r.od < 0.48 {
                            above = false;
                            switches += 1;
                        }
                    }
                }
                let worst = means.iter().fold(0.0f64, |m, x| m.max(x.abs()));
                let (olo, ohi) = ods.iter().fold((f64::MAX, f64::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
                let cost = if after.is_empty() { f64::NAN } else { after.iter().fold(0.0f64, |m, x| m.max(x.abs())) };
                let tmean = if trains.is_empty() { f64::NAN } else { trains.iter().sum::<f64>() / trains.len() as f64 };
                let mean = |v: &Vec<f64>| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
                let (dm, im) = (mean(&dil_min), mean(&grow_min));
                eprintln!(
                    "pump {flow} {cal} {period:.0}s {name} / {mode}: T rms {:.3} worst {worst:.2}; per 10 min {tmean:.2} ({} windows); dilution {dm:.1} min, growth {im:.1} min; OD [{olo:.2},{ohi:.2}]; duty max {:.2}; {switches} switches, {retr} retracted, worst after a retraction {cost:.2}",
                    rms(&means), trains.len(), duties.iter().fold(0.0f64, |m, x| m.max(*x))
                );
            }
        }
        }
    }
}

/// Can kappa be trusted to translate the dose limit? The limit is the vial's spare
/// headroom, in real ml; the Kalman turbidostat turns it into a nominal request by
/// dividing by its own kappa. That makes a safety bound depend on an estimate, and the
/// estimate is wrong in both directions: too small a kappa raises the cap and the vial
/// takes more real ml than its headroom, too large a kappa lowers it below what a growing
/// culture needs and the reactor starves. This run follows kappa for eight hours -- past
/// the four every table stops at -- and reports both failures where they happen.
/// The dose limit is a pump time, so what it lets into the vial is that time times
/// whatever the pump really delivers -- and nothing in the loop has to believe a flow
/// for that to hold. This measures it: the worst real volume a cycle brought in,
/// against the limit times the pump's true flow, for a short and a long limit, with and
/// without a zigzag. It also reports where beta -- the dilution one pump second makes,
/// the only thing about the pump the filter estimates -- can be trusted, which is only
/// where a set-point moves.
///
/// `cargo test --release -p chibio-control --lib -- the_dose_limit_holds --ignored --nocapture`
#[test]
#[ignore]
fn the_dose_limit_holds_whatever_the_filter_believes() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let flow = 1.05f64;
    let phys = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    // What a 20-minute doubling in 20 ml needs just to stand still, in real ml a minute.
    let need = 20.0 * 60.0 * std::f64::consts::LN_2 / 20.0 / 60.0;
    let beta_true = flow / 20.0;
    for (what, limit) in [("the default limit", 1.25f64), ("a four-second limit", 4.0)] {
        for (mode, zig) in [("steady", None), ("zigzag", Some(KF_ZIGZAG))] {
            for seed in [21u64, 22, 23] {
                let rows = loop_run_told(zig, THERMOSTAT, KF_TURBIDOSTAT, 3, 1, phys.clone(), seed, 0.3, &steady, 8.0 * h, &|_, _| {}, flow, limit, 0.0);
                let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 7.0 * h && r.beta.is_finite() && r.beta > 0.0).collect();
                if late.is_empty() {
                    continue;
                }
                let b_hat = late.iter().map(|r| r.beta).sum::<f64>() / late.len() as f64;
                let b_var = late.iter().map(|r| r.kappa_var).sum::<f64>() / late.len() as f64;
                // What the vial really got, in ml a cycle: the request after the ramp,
                // after the chemostat's dose limit and after any cut the waste run
                // forced, which is `dosed`, not `rate`.
                let after = rows.iter().filter(|r| r.t > 600.0);
                let (mut worst_real, mut worst_asked) = (0.0f64, 0.0f64);
                for r in after {
                    worst_real = worst_real.max(r.dosed * flow);
                    worst_asked = worst_asked.max(r.rate * flow);
                }
                let allowed = limit * flow;
                let od_late = late.iter().map(|r| r.od).sum::<f64>() / late.len() as f64;
                let od_max = rows.iter().map(|r| r.od).fold(0.0f64, f64::max);
                let spilt = rows.last().map(|r| r.overflow).unwrap_or(0.0);
                let learnt = rows.iter().filter(|r| r.learning).count();
                eprintln!(
                    "{what} / {mode} seed {seed}: beta {b_hat:.4} of a true {beta_true:.4} \
                     (flow {:.2} of {flow:.2} ml/s); worst delivered {worst_real:.2} ml against \
                     the {allowed:.2} ml the limit allows, {:.2} times it (asked {worst_asked:.2}); \
                     need {need:.2} ml/min; OD {od_late:.2} (max {od_max:.2}); spilt {spilt:.1} ml; \
                     relative variance {b_var:.4}; learnt in {learnt} of {} samples",
                    b_hat * 20.0, worst_real / allowed, rows.len()
                );
            }
        }
    }
}

/// Kappa -- the factor between the configured flow and the pump's real one -- must not
/// wander where the readings cannot see it. What one cycle observes of (growth, kappa) is
/// a single direction, so at a steady dilution rate a growth rate and a dilution that
/// cancel are indistinguishable; a filter that keeps a random walk on kappa there lets
/// the two run away, each explaining the other. The turbidostat therefore holds kappa
/// fixed unless the dilution rate changes.
///
/// Both settings of the flow are run, because what "wandering" means differs: told the
/// truth the estimate should stay where it is, and mis-told it should stay wrong until a
/// zigzag gives it something to learn from.
/// `cargo test --release -p chibio-control --lib -- kappa_is_held --ignored --nocapture`
#[test]
#[ignore]
fn kappa_is_held_where_it_is_not_identifiable() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let flow = 1.05f64;
    let phys = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    let truth = 60.0 * std::f64::consts::LN_2 / 20.0;
    for (what, told) in [("told the truth", 1.05f64), ("mis-told 4.0", 4.0)] {
        // The third case is a band so narrow that the OD noise (0.003 relative, about
        // 0.0015 at this OD) is half of it: the switches are then driven by noise rather
        // than by the culture, and the legs come out short and ragged.
        // Three bands and a seed. The narrow band is narrower than the OD noise (0.003
        // relative, about 0.0015 here), so its switches are driven by noise rather than
        // by the culture and its legs come out short and ragged. The last case seeds the
        // filter low -- bounds of 0.1 and 1.6 ml/s put the geometric mean at 0.4 -- to see
        // whether it can climb: dosing is capped, so a filter that thinks the pump weak
        // asks for more than the cap allows, and may never dose hard enough to find out.
        // The fifth and sixth cases seed the filter AT the truth -- bounds of 0.55 and 2.0
        // put the geometric mean at 1.05 -- which is the case that decides whether the gate
        // can open at all. With a correct beta the run that would hold the OD is
        // mu*dt/(3600*beta) = 0.66 s, so the gate asks for 1.32 s of pumping while the
        // default limit admits 1.25: the sixth case raises the limit to 4 s to show that
        // the gate opens once there is room for it.
        for (mode, zig, width) in [
            ("steady", None, 0.0),
            ("zigzag", Some(KF_ZIGZAG), 0.0),
            ("narrow zigzag", Some(KF_ZIGZAG), 0.005),
            ("zigzag, seeded low", Some(KF_ZIGZAG), -1.0),
            ("zigzag, seeded true", Some(KF_ZIGZAG), -2.0),
            ("zigzag, seeded true, 4 s limit", Some(KF_ZIGZAG), -3.0),
        ] {
            let narrow: &dyn Fn(&Sim, f64) = &|s, t| {
                if t == 0.0 {
                    crate::adapters::testutil::api_write(&s.store, "zigzag.width", Value::Float(0.005)).unwrap();
                }
            };
            let low: &dyn Fn(&Sim, f64) = &|s, t| {
                if t == 0.0 {
                    crate::adapters::testutil::api_write(&s.store, "chemostat.flow_min", Value::Float(0.1)).unwrap();
                    crate::adapters::testutil::api_write(&s.store, "chemostat.flow_max", Value::Float(1.6)).unwrap();
                }
            };
            let true_seed: &dyn Fn(&Sim, f64) = &|s, t| {
                if t == 0.0 {
                    crate::adapters::testutil::api_write(&s.store, "chemostat.flow_min", Value::Float(0.55)).unwrap();
                    crate::adapters::testutil::api_write(&s.store, "chemostat.flow_max", Value::Float(2.0)).unwrap();
                }
            };
            let at: &dyn Fn(&Sim, f64) = if width > 0.0 {
                narrow
            } else if width == -1.0 {
                low
            } else if width < 0.0 {
                true_seed
            } else {
                &|_, _| {}
            };
            let limit = if width == -3.0 { 4.0 } else { 0.0 };
            let (mut early, mut late, mut mu, mut learnt) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
            for seed in [21u64, 22, 23] {
                let rows = loop_run_told(zig, THERMOSTAT, KF_TURBIDOSTAT, 3, 1, phys.clone(), seed, 0.3, &steady, 4.0 * h, at, told, limit, 0.0);
                let est = |t0: f64, t1: f64| -> Vec<f64> {
                    rows.iter().filter(|r| r.t > t0 && r.t <= t1 && r.est_flow.is_finite() && r.est_flow > 0.0).map(|r| r.est_flow).collect()
                };
                let (a, b) = (est(1800.0, 2400.0), est(3.5 * h, 4.0 * h));
                if a.is_empty() || b.is_empty() {
                    continue;
                }
                early.push(a.iter().sum::<f64>() / a.len() as f64);
                late.push(b.iter().sum::<f64>() / b.len() as f64);
                let g: Vec<f64> = rows.iter().filter(|r| r.t > 3.0 * h && r.growth.is_finite() && r.growth > 0.0).map(|r| r.growth).collect();
                if !g.is_empty() {
                    mu.push(g.iter().sum::<f64>() / g.len() as f64);
                }
                let on = rows.iter().filter(|r| r.learning).count();
                learnt.push(on as f64 / rows.len() as f64);
            }
            let mean = |v: &Vec<f64>| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
            let msg = format!(
                "{what} / {mode}: the estimated flow goes {:.2} -> {:.2} ml/s (really {flow}); growth estimate {:.2} of a true {truth:.2} /h; learning {:.0}% of the time",
                mean(&early), mean(&late), mean(&mu), 100.0 * mean(&learnt)
            );
            eprintln!("{msg}");
            // Steady: nothing to learn from, so nothing may move far, whatever it was
            // told. Zigzagging: the dilution legs are informative, so it must arrive.
            // Only the plain zigzag is asked to learn. The other three are asked to stay
            // put: a band narrower than the noise teaches nothing, and neither does a
            // reactor held at its set-point. The low seed is the gate's one weakness --
            // c is formed from beta, so a beta believed too low never admits it dosed
            // hard -- and the test holds it to being stuck rather than wandering.
            if mode == "zigzag" || mode == "zigzag, seeded true, 4 s limit" {
                assert!((mean(&late) / flow - 1.0).abs() < 0.5, "{msg}");
            } else if mode == "zigzag, seeded true" {
                // Seeded correctly at the default limit the gate cannot open at all: the
                // run it asks for is longer than the limit allows. The estimate must then
                // stay where it was put rather than drift.
                assert!((mean(&late) / flow - 1.0).abs() < 0.25, "{msg}");
            } else {
                let (a, b) = (mean(&early), mean(&late));
                assert!((b / a - 1.0).abs() < 0.25, "the estimate wandered with nothing to learn from: {msg}");
            }
            // The growth rate must not run away to cancel a drifting kappa.
            assert!(mean(&mu) > 0.5 * truth && mean(&mu) < 1.6 * truth, "{msg}");
        }
    }
}

/// What the dose limit costs. The limit sets how long the medium pump may run in a
/// cycle, so it sets the thermal step directly, and it is the one setting that trades
/// the OD loop's authority against the temperature. A run much under 0.2 s cannot be
/// placed accurately (the duration error alone is 0.1 s here), and at the device's
/// 1.05 ml/s the useful range of 0.2 to 4 ml is 0.2 to 4 s.
/// `cargo test --release -p chibio-control --lib -- dose_limit_sweep --ignored --nocapture`
#[test]
#[ignore]
fn dose_limit_sweep() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let flow = 1.05f64;
    let phys = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    // The handle differs between the two loops, which is the point. The loop as it
    // stands has only the dose limit: it doses as hard as that allows until the OD
    // arrives. The planned loop sets how long a dilution should take and lets that
    // decide the dose, with the limit left at the vial's headroom.
    for (name, thermo, turbi, zig, plan, smoothing, shares) in [
        ("as it stands (PI), dose limit", LEGACY_PI, TURBIDOSTAT, ZIGZAG, 0i64, 1i64, false),
        ("planned loop, dilution share", THERMOSTAT, KF_TURBIDOSTAT, KF_ZIGZAG, 3, 1, true),
    ] {
        for setting in if shares { [0.15f64, 0.25, 0.35, 0.5, 0.7] } else { [0.2f64, 0.5, 1.25, 2.0, 4.0] } {
            let limit = if shares { 4.0 } else { setting };
            let (mut means, mut doses, mut dil) = (Vec::new(), Vec::new(), Vec::new());
            // What the dilution leg itself asks for, which is what the share is meant to
            // set: the mean and the largest dose of the cycles whose set-point is below
            // the band, and what the set-point actually did in those cycles.
            let (mut leg, mut peak, mut fall) = (Vec::new(), 0.0f64, Vec::new());
            for seed in [21u64, 22, 23] {
                let rows = loop_run_told(Some(zig), thermo, turbi, plan, smoothing, phys.clone(), seed, 0.3, &steady, 4.0 * h, &|_, _| {}, flow, limit, if shares { setting } else { 0.0 });
                let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
                let m: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
                doses.extend(late.iter().filter(|r| r.dosed > 0.0).map(|r| r.dosed * flow));
                for w in late.windows(2) {
                    if w[0].od_target <= 0.54 {
                        let ml = w[0].dosed * flow / w[0].flow;
                        leg.push(ml);
                        peak = peak.max(ml);
                        if w[1].od_target <= 0.54 && w[0].od_target > 0.0 && w[1].od_target > 0.0 {
                            fall.push((w[0].od_target / w[1].od_target).ln());
                        }
                    }
                }
                let grow: Vec<bool> = late.iter().map(|r| r.od_target > 0.54).collect();
                let secs = if late.len() > 1 { late[1].t - late[0].t } else { 10.0 };
                let mut j = 0;
                while j < grow.len() {
                    let (at, k) = (grow[j], j);
                    while j < grow.len() && grow[j] == at {
                        j += 1;
                    }
                    if k > 0 && j < grow.len() && !at {
                        dil.push((j - k) as f64 * secs / 60.0);
                    }
                }
                means.extend(m);
            }
            let mean = |v: &Vec<f64>| if v.is_empty() { f64::NAN } else { v.iter().sum::<f64>() / v.len() as f64 };
            let worst = means.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            let per10: Vec<f64> = means.chunks(10).filter(|c| c.len() == 10).map(|c| c.iter().fold(0.0f64, |w, x| w.max(x.abs()))).collect();
            eprintln!(
                "{name} {setting}: T rms {:.3} worst {worst:.2}, per 10 min {:.2}; dose {:.2} real ml per dosing cycle; dilution {:.1} min; while diluting {:.2} ml a cycle, at most {peak:.2}, set-point falling {:.4} in ln a cycle",
                rms(&means), mean(&per10), mean(&doses), mean(&dil), mean(&leg), mean(&fall)
            );
        }
    }
}

/// The research question: how much does each cycle of lookahead buy, in steady
/// operation and while zigzagging, and how close does it get to what physics allows?
/// The lookahead k is `plan_cycles`: the turbidostat publishes the doses of the next k
/// cycles, the thermostat reads the rate one learnt heater lag ahead from them. k = 0
/// is no plan at all (the thermostat extrapolates the chemostat's ramp, as before).
/// `cargo test --release -p chibio-control --lib -- lookahead_sweep --ignored --nocapture`
#[test]
#[ignore]
fn lookahead_sweep() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let seeds = [21u64, 22, 23, 24, 25, 26];
    // The device's pump, with the scripts told the truth about it: a mis-set flow is a
    // different experiment (section 5.1), not a lookahead one.
    let flow = 1.05f64;
    let phys = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    for (mode, zig) in [("steady", None), ("zigzag", Some(KF_ZIGZAG))] {
        for k in [0i64, 1, 2, 3, 5] {
            let mut ods: Vec<f64> = Vec::new();
            let (mut means, mut steps, mut duties) = (Vec::new(), Vec::new(), Vec::new());
            for seed in seeds {
                let rows = loop_run_told(zig, THERMOSTAT, KF_TURBIDOSTAT, k, 1, phys.clone(), seed, 0.3, &steady, 4.0 * h, &|_, _| {}, flow, 1.3, 0.0);
                let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
                ods.extend(late.iter().map(|r| r.od));
                means.extend(late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64));
                duties.extend(late.iter().map(|r| r.duty));
                // The step each cycle's dose makes: what the ideal controller halves.
                for r in &late {
                    if r.dosed > 0.0 {
                        // Nominal ml are against the flow in force, which the planning
                        // zigzag moves as it learns.
                        let delivered = r.dosed * phys.pump_flow_ml_s[0];
                        steps.push(delivered / phys.volume_ml * (37.0 - phys.medium_c.unwrap_or(37.0)));
                    }
                }
            }
            let worst = means.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            let step_max = steps.iter().fold(0.0f64, |m, x| m.max(*x));
            let sat = 100.0 * duties.iter().filter(|d| **d > 0.99).count() as f64 / duties.len().max(1) as f64;
            let dmax = duties.iter().fold(0.0f64, |m, x| m.max(*x));
            eprintln!(
                "{mode} k={k}: OD [{:.2},{:.2}]; T rms {:.3} worst {worst:.2}; bound (largest dose step / 2) {:.2}; duty max {dmax:.2}, at the limit {sat:.1}% of the time",
                ods.iter().cloned().fold(f64::INFINITY, f64::min), ods.iter().cloned().fold(0.0f64, f64::max),
                rms(&means), step_max / 2.0
            );
        }
    }
}

/// The whole loop on randomized plants: each run draws its own heater lag, pump flow,
/// scatter and drift, medium temperature, IR noise and doubling time, so that the
/// result is not one lucky plant. Reports the distribution over the runs.
/// `cargo test --release -p chibio-control --lib -- randomized_plants --ignored --nocapture`
#[test]
#[ignore]
fn randomized_plants() {
    let steady = |_: f64| 0.5;
    let mut rng = chibio_sim::rng::Rng::new(7);
    let mut u = |lo: f64, hi: f64| rng.range(lo, hi);
    let mut r1s = Vec::new();
    let mut w1s = Vec::new();
    let mut gerr = Vec::new();
    for i in 0..12u64 {
        let phys = PhysicsParams {
            heater_lag_s: u(10.0, 90.0),
            // The pump delivers a fifth to half of what the chemostat assumes (4 ml/s).
            pump_flow_ml_s: [u(0.8, 2.0), 4.0, 4.0, 4.0],
            pump_flow_jitter_rel: u(0.05, 0.25),
            pump_flow_drift_rel: u(0.1, 0.4),
            medium_c: Some(u(18.0, 32.0)),
            ir_noise_c: u(0.05, 0.2),
            mu_max_per_h: 60.0 * std::f64::consts::LN_2 / u(15.0, 60.0),
            ..dosing_physics(40.0)
        };
        let rows = loop_run_zig(None, THERMOSTAT, KF_TURBIDOSTAT, 3, 1, phys.clone(), 100 + i, 0.3, &steady, 4.0 * 3600.0);
        let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * 3600.0).collect();
        let means: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
        let w = means.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let g: Vec<f64> = late.iter().filter(|r| r.growth.is_finite() && r.growth > 0.0).map(|r| r.growth - true_growth(&phys, r.od, r.temp)).collect();
        eprintln!(
            "lag {:3.0} s, flow {:.1} ml/s, scatter {:.0}%, medium {:3.0} C, IR {:.2}, doubling {:4.1} min: T rms {:.3} worst {w:.2}, growth err rms {:.2}",
            phys.heater_lag_s, phys.pump_flow_ml_s[0], 100.0 * phys.pump_flow_jitter_rel, phys.medium_c.unwrap(), phys.ir_noise_c,
            60.0 * std::f64::consts::LN_2 / phys.mu_max_per_h, rms(&means), if g.is_empty() { f64::NAN } else { rms(&g) }
        );
        r1s.push(rms(&means));
        w1s.push(w);
        if !g.is_empty() {
            gerr.push(rms(&g));
        }
    }
    r1s.sort_by(f64::total_cmp);
    w1s.sort_by(f64::total_cmp);
    gerr.sort_by(f64::total_cmp);
    let med = |v: &[f64]| v[v.len() / 2];
    eprintln!(
        "over {} plants: 1-min mean rms median {:.3} max {:.3}; worst median {:.2} max {:.2}; growth err median {:.2}",
        r1s.len(), med(&r1s), r1s[r1s.len() - 1], med(&w1s), w1s[w1s.len() - 1], med(&gerr)
    );
}

/// What the zigzag is for: the growth rate. The Kalman turbidostat estimates it as part
/// of its own filter, every cycle, without moving the OD target at all; the zigzag has
/// to swing the culture across a band to measure it. How well each does.
/// `cargo test --release -p chibio-control --lib -- growth_estimate --ignored --nocapture`
#[test]
#[ignore]
fn growth_estimate_with_and_without_a_zigzag() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let phys = PhysicsParams { mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0, ..dosing_physics(40.0) };
    for (name, zig, turbi) in [
        ("legacy turbidostat + zigzag", true, TURBIDOSTAT),
        ("Kalman turbidostat + zigzag", true, KF_TURBIDOSTAT),
        ("Kalman turbidostat alone", false, KF_TURBIDOSTAT),
    ] {
        let mut err = Vec::new();
        let mut zerr = Vec::new();
        let (mut olo, mut ohi) = (f64::MAX, f64::MIN);
        let mut temps = Vec::new();
        for seed in [21u64, 22, 23] {
            // The legacy turbidostat publishes no plan.
            let plan = if std::ptr::eq(turbi, TURBIDOSTAT) { 0 } else { 3 };
            let zs = if turbi == KF_TURBIDOSTAT { KF_ZIGZAG } else { ZIGZAG };
            let rows = loop_run_zig(if zig { Some(zs) } else { None }, THERMOSTAT, turbi, plan, 1, phys.clone(), seed, 0.3, &steady, 4.0 * h);
            let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * h).collect();
            for r in &late {
                let truth = true_growth(&phys, r.od, r.temp);
                if r.growth.is_finite() && r.growth > 0.0 {
                    err.push(r.growth - truth);
                }
                if r.zig_growth.is_finite() && r.zig_growth > 0.0 {
                    zerr.push(r.zig_growth - truth);
                }
                olo = olo.min(r.od);
                ohi = ohi.max(r.od);
            }
            let means: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|x| x.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
            temps.extend(means);
        }
        let worst = temps.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let show = |v: &[f64]| if v.is_empty() { "-".to_string() } else { format!("bias {:+.2} rms {:.2}", v.iter().sum::<f64>() / v.len() as f64, rms(v)) };
        eprintln!(
            "{name}: growth (turbidostat) {}; growth (zigzag) {}; OD [{olo:.2},{ohi:.2}]; T rms {:.3} worst {worst:.2}",
            show(&err), show(&zerr), rms(&temps)
        );
    }
}

/// The thermostat with another control period (`PERIOD`, s).
fn thermostat_every(secs: f64) -> String {
    every(THERMOSTAT, secs)
}

/// A thermostat script with another control period; all three variants share the constant.
fn every(src: &str, secs: f64) -> String {
    let from = "const PERIOD = 30.0;";
    assert!(src.contains(from));
    src.replacen(from, &format!("const PERIOD = {secs:?};"), 1)
}

/// One plant over several seeds: the mean rms and the worst case of the 1-minute means,
/// and of the 10-s samples. A single run's worst case is far too noisy to compare.
fn loop_stats(thermo: &str, turbi: &str, plan: i64, phys: &PhysicsParams, seeds: &[u64], hours: f64) -> (f64, f64, f64, f64) {
    let steady = |_: f64| 0.5;
    let (mut r1, mut w1, mut r10, mut w10) = (0.0, 0.0f64, 0.0, 0.0f64);
    for &seed in seeds {
        let rows = loop_run_told(None, thermo, turbi, plan, if turbi == KF_TURBIDOSTAT { 1 } else { 4 }, phys.clone(), seed, 0.3, &steady, hours * 3600.0, &|_, _| {}, phys.pump_flow_ml_s[0], 1.3, 0.0);
        // The same warm-up as every other table here.
        let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > 2.0 * 3600.0).collect();
        let means: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|r| r.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
        let raw: Vec<f64> = late.iter().map(|r| r.temp - 37.0).collect();
        r1 += rms(&means) / seeds.len() as f64;
        w1 = w1.max(means.iter().fold(0.0f64, |m, x| m.max(x.abs())));
        r10 += rms(&raw) / seeds.len() as f64;
        w10 = w10.max(raw.iter().fold(0.0f64, |m, x| m.max(x.abs())));
    }
    (r1, w1, r10, w10)
}

/// The pump's run-to-run scatter is only visible after a dose, in the temperature it
/// leaves: how much the thermostat gains by looking more often.
/// `cargo test --release -p chibio-control --lib -- control_period --ignored --nocapture`
#[test]
#[ignore]
fn control_period_against_pump_scatter() {
    let phys = PhysicsParams { mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0, ..dosing_physics(40.0) };
    let seeds = [21u64, 22, 23, 24];
    for period in [30.0, 20.0, 15.0, 10.0, 5.0] {
        let code = thermostat_every(period);
        let (r1, w1, r10, w10) = loop_stats(&code, KF_TURBIDOSTAT, 3, &phys, &seeds, 4.0);
        eprintln!("period {period:4.0} s: 1-min mean rms {r1:.3} worst {w1:.2}; 10-s rms {r10:.3} worst {w10:.2}");
    }
}

/// The whole loop with the legacy turbidostat and with the Kalman one at several
/// planning lengths, for the report: temperature and OD of a growing culture. Writes
/// `loop-traces/*.csv` next to the target dir. Prints only; slow.
/// `cargo test --release -p chibio-control --lib -- loop_planning --ignored --nocapture`
#[test]
#[ignore]
fn loop_planning_comparison() {
    let dir = std::env::var("LOOP_TRACE_DIR")
        .or_else(|_| std::env::var("CARGO_TARGET_DIR").map(|d| format!("{d}/loop-traces")))
        .expect("LOOP_TRACE_DIR or CARGO_TARGET_DIR");
    std::fs::create_dir_all(&dir).unwrap();
    let h = 3600.0;
    // The device-like pump (a quarter of the nominal flow), cold medium, a 40 s heater
    // lag, and a culture that doubles in 20 min.
    // A culture that doubles in 20 min; the device-like pump (a quarter of the nominal
    // flow), cold medium. `steps`: the OD target drops by a third and comes back, which
    // is where dilution comes in bursts.
    let steady = |_: f64| 0.5;
    let steps = move |t: f64| if (2.0 * h..4.0 * h).contains(&t) { 0.33 } else { 0.5 };
    type Scen<'a> = (&'a str, f64, &'a dyn Fn(f64) -> f64);
    let scen: Vec<Scen> =
        vec![("steady", 40.0, &steady), ("steps", 40.0, &steps), ("steps_lag85", 85.0, &steps)];
    for (sname, lag, target) in &scen {
        let phys = PhysicsParams { mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0, ..dosing_physics(*lag) };
        for (name, turbi, plan) in [
            ("legacy", TURBIDOSTAT, 0),
            ("kf_plan0", KF_TURBIDOSTAT, 0),
            ("kf_plan1", KF_TURBIDOSTAT, 1),
            ("kf_plan3", KF_TURBIDOSTAT, 3),
            ("kf_plan5", KF_TURBIDOSTAT, 5),
        ] {
            let rows = loop_run(turbi, plan, if turbi == KF_TURBIDOSTAT { 1 } else { 4 }, phys.clone(), 21, 0.3, *target, 6.0 * h);
            let mut out = String::from("t,od,temp,rate,dosed,target\n");
            for r in &rows {
                out += &format!("{:.0},{:.4},{:.4},{:.3},{:.3},{:.3}\n", r.t, r.od, r.temp, r.rate, r.dosed, r.target);
            }
            std::fs::write(format!("{dir}/{sname}_{name}.csv"), out).unwrap();
            // From the first hour on (the culture has reached the target by then).
            let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > h).collect();
            let means: Vec<f64> = late.chunks(6).map(|c| c.iter().map(|r| r.temp - 37.0).sum::<f64>() / c.len() as f64).collect();
            let worst = means.iter().fold(0.0f64, |m, x| m.max(x.abs()));
            let (lo, hi) = means.iter().fold((f64::MAX, f64::MIN), |(a, b), x| (a.min(*x), b.max(*x)));
            // The OD against its target, 10 min after each change on (the dilution needs time).
            let settled: Vec<&&LoopRow> = late.iter().filter(|r| (r.t - 2.0 * h).abs() > 600.0 && (r.t - 4.0 * h).abs() > 600.0).collect();
            let od_rms = (settled.iter().map(|r| (r.od - r.target).powi(2)).sum::<f64>() / settled.len() as f64).sqrt();
            let od_worst = settled.iter().fold(0.0f64, |m, r| m.max((r.od - r.target).abs()));
            eprintln!(
                "{sname} {name}: temp rms {:.3} worst {worst:.2} [{lo:+.2},{hi:+.2}]; OD rms {od_rms:.3} worst {od_worst:.3}",
                rms(&means)
            );
        }
    }
}

/// How close the loop is to what physics allows. The culture is cooled by every dose by
/// (v/V)(T - T_medium) at once, and the heater can only warm it back at A per second:
/// that sawtooth is there for any controller, however well informed. The ablation
/// removes, one at a time, what the controller does not know (the IR noise, then the
/// pump's scatter and drift), so that what is left is the sawtooth and the controller's
/// own error.
/// `cargo test --release -p chibio-control --lib -- against_the_ideal --ignored --nocapture`
#[test]
#[ignore]
fn against_the_ideal_controller() {
    let h = 3600.0;
    let steady = |_: f64| 0.5;
    let flow = 1.05f64;
    let base = PhysicsParams {
        mu_max_per_h: 60.0 * std::f64::consts::LN_2 / 20.0,
        pump_flow_ml_s: [flow, flow, 4.0, 4.0],
        ..dosing_physics(40.0)
    };
    let cases: Vec<(&str, PhysicsParams)> = vec![
        ("as the device", base.clone()),
        ("no IR noise", PhysicsParams { ir_noise_c: 0.0, ..base.clone() }),
        ("no IR noise, no pump scatter", PhysicsParams { ir_noise_c: 0.0, pump_flow_jitter_rel: 0.0, pump_flow_drift_rel: 0.0, pump_run_time_jitter_s: 0.0, ..base.clone() }),
        // The OD reading drives the dosing, so its noise reaches the temperature through
        // how much medium is asked for, not through the thermostat at all.
        ("+ a quiet OD reading", PhysicsParams { ir_noise_c: 0.0, pump_flow_jitter_rel: 0.0, pump_flow_drift_rel: 0.0, pump_run_time_jitter_s: 0.0, count_noise_rel: 0.003, ..base.clone() }),
        ("+ warm medium (33 C)", PhysicsParams { ir_noise_c: 0.0, pump_flow_jitter_rel: 0.0, pump_flow_drift_rel: 0.0, pump_run_time_jitter_s: 0.0, count_noise_rel: 0.003, medium_c: Some(33.0), ..base.clone() }),
    ];
    let seeds = [21u64, 22, 23, 24];
    for (name, phys) in &cases {
        let (r1, w1, r10, w10) = loop_stats(THERMOSTAT, KF_TURBIDOSTAT, 3, phys, &seeds, 4.0);
        // The step a dose makes: the delivered volume per cycle over the vial, times the
        // medium's temperature deficit. Half of it is the best any controller can do.
        let rows = loop_run(KF_TURBIDOSTAT, 3, 1, phys.clone(), 21, 0.3, &steady, 2.0 * h);
        let late: Vec<&LoopRow> = rows.iter().filter(|r| r.t > h).collect();
        let dosed: f64 = late.iter().map(|r| r.dosed).sum::<f64>() / late.len() as f64;
        let delivered = dosed * phys.pump_flow_ml_s[0];
        let step = delivered / phys.volume_ml * (37.0 - phys.medium_c.unwrap_or(37.0));
        eprintln!("{name}: 1-min mean rms {r1:.3} worst {w1:.2}; 10-s rms {r10:.3} worst {w10:.2}; dose step {step:.2} (ideal worst {:.2})", step / 2.0);
    }
}

/// With medium trains the Kalman thermostat holds the temperature much closer than
/// the legacy PI controller, and at least as close as the PI controller with a learned
/// medium gain, for a short, a medium and a long heater lag.
#[test]
fn thermostat_compensates_the_medium() {
    // The same seeds at every lag: a lag trend measured one seed per lag is a seed
    // trend as much as a lag one.
    for lag in [15.0f64, 60.0, 85.0] {
        let rate = trains(12.0, 12.0, 1.5, 3600.0);
        let run = |code| {
            let mut v = Vec::new();
            for seed in [3u64, 4, 5] {
                v.push(thermo_run(code, dosing_physics(lag), seed, 37.0, 6.0 * 3600.0, &|_| 37.0, &rate, 1, 0, NO_EVENTS));
            }
            v
        };
        let (kf, pi, legacy) = (run(THERMOSTAT), run(PI_FF), run(LEGACY_PI));
        // From the second train on (the first one teaches the gain).
        let from = 3600.0 + 24.0 * 60.0;
        let pool = |runs: &Vec<Vec<Row>>| -> Vec<f64> { runs.iter().flat_map(|r| minute_devs(r, from)).collect() };
        let (dk, dp, dl) = (pool(&kf), pool(&pi), pool(&legacy));
        let worst = |v: &[f64]| v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let msg = format!(
            "lag {lag}: rms / worst 1-min mean: kalman {:.2} / {:.2}, pi+gain {:.2} / {:.2}, legacy {:.2} / {:.2}",
            rms(&dk), worst(&dk), rms(&dp), worst(&dp), rms(&dl), worst(&dl)
        );
        eprintln!("{msg}");
        assert!(worst(&dk) < 1.3 && rms(&dk) < 0.35, "{msg}");
        // The PI controller with a learned gain comes close at short lags; it is not
        // better.
        assert!(rms(&dk) < 0.5 * rms(&dl) && rms(&dk) < 1.05 * rms(&dp), "{msg}");
    }
}

/// The chemostat's medium ramp: the mean of the last 4 requests, and what it still owes
/// of the requests so far.
#[test]
fn chemostat_ramps_the_medium_in_and_out() {
    let s = sim(PhysicsParams::default(), 0.3, 1);
    s.start(&["chemostat"], &[("chemostat.pump1_rate", Value::Float(8.0)), ("chemostat.pump1_smoothing", Value::Int(4)), ("chemostat.dose_limit", Value::Float(10.0))]);
    let mut seen = Vec::new();
    for k in 0..12 {
        if k == 6 {
            crate::adapters::testutil::api_write(&s.store, "chemostat.pump1_rate", Value::Float(0.0)).unwrap();
        }
        s.run_for(60.0);
        seen.push((s.f("chemostat.pump1_dosed"), s.f("chemostat.pump1_pending")));
    }
    s.assert_healthy();
    // From the first dose on (the first cycle starts within a minute).
    let first = seen.iter().position(|x| x.0 > 0.0).unwrap();
    let got: Vec<_> = seen[first..first + 9].to_vec();
    assert_eq!(&got[..5], &[(2.0, 6.0), (4.0, 10.0), (6.0, 12.0), (8.0, 12.0), (8.0, 12.0)], "{got:?}");
    // After the request drops to 0: 6, 4, 2, 0, owing 6, 2, 0.
    let full = got.iter().rposition(|x| x.0 == 8.0).unwrap();
    assert_eq!(&seen[first + full + 1..][..4], &[(6.0, 6.0), (4.0, 2.0), (2.0, 0.0), (0.0, 0.0)], "{seen:?}");
}

/// A plan of the coming requests (`pump1_plan`, as a turbidostat that plans ahead would
/// write it) lets the thermostat heat before a train's first dose: with a heater lag
/// longer than a cycle the trains leave smaller worst deviations than with the ramp alone.
#[test]
fn thermostat_heats_ahead_of_a_planned_train() {
    let rate = trains(12.0, 12.0, 1.5, 3600.0);
    let from = 3600.0 + 24.0 * 60.0;
    // Three seeds pooled, as above.
    let (mut dr, mut dp) = (Vec::new(), Vec::new());
    for seed in [3u64, 4, 5] {
        let run = |plan| thermo_run(THERMOSTAT, dosing_physics(85.0), seed, 37.0, 6.0 * 3600.0, &|_| 37.0, &rate, 4, plan, NO_EVENTS);
        dr.extend(minute_devs(&run(0), from));
        dp.extend(minute_devs(&run(2), from));
    }
    let worst = |v: &[f64]| v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
    let msg = format!("lag 85: rms / worst 1-min mean: ramp {:.3} / {:.3}, ramp + plan {:.3} / {:.3}", rms(&dr), worst(&dr), rms(&dp), worst(&dp));
    eprintln!("{msg}");
    // What the plan is for is the start of a train, which is where the worst deviations
    // are. Away from those, acting on a forecast costs a little: the plan is a forecast,
    // and on a plant with the device's pump scatter part of it does not come true. So
    // the worst case must improve by a tenth and the rms must not get much worse; it
    // does get somewhat worse (about a fifth here), and that is the trade.
    assert!(rms(&dp) < 1.3 * rms(&dr) && worst(&dp) < 0.9 * worst(&dr), "{msg}");
}

/// With the medium ramp the waste pump still runs, in every cycle, at least 4
/// times as long as the medium pump plus 4.2 s (as in legacy): also while the ramp's
/// tail pumps medium after the request (and the waste rate set with it) dropped to 0.
#[test]
fn chemostat_waste_keeps_up_with_the_ramp_in_every_cycle() {
    let s = sim(PhysicsParams::default(), 0.3, 1);
    s.start(&["chemostat"], &[("chemostat.pump1_smoothing", Value::Int(4)), ("chemostat.dose_limit", Value::Float(10.0))]);
    let set = |p1: f64| {
        // As the turbidostat sets them: the waste for the request, 0 without one.
        let p2 = if p1 > 0.0 { 4.0 * p1 + 4.2 } else { 0.0 };
        crate::adapters::testutil::api_write(&s.store, "chemostat.pump1_rate", Value::Float(p1)).unwrap();
        crate::adapters::testutil::api_write(&s.store, "chemostat.pump2_rate", Value::Float(p2)).unwrap();
    };
    // Requests (pump seconds) per minute: a train, a stop, a short one, a step down, a stop.
    let plan = [2.0, 2.0, 2.0, 2.0, 2.0, 2.0, 0.0, 0.0, 0.75, 0.75, 0.0, 3.0, 3.0, 3.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0];
    let dt = 0.25;
    let mut runs: [Vec<(f64, f64)>; 2] = [Vec::new(), Vec::new()];
    let mut since: [Option<f64>; 2] = [None, None];
    let mut t = 0.0;
    for p1 in plan {
        set(p1);
        for _ in 0..(60.0 / dt) as usize {
            s.run_for(dt);
            t += dt;
            for (i, pump) in [PumpId::P1, PumpId::P2].into_iter().enumerate() {
                let on = s.sim.pump_drive(Slot::M0, pump) != Some(PumpDrive::Off);
                match (on, since[i]) {
                    (true, None) => since[i] = Some(t),
                    (false, Some(t0)) => {
                        runs[i].push((t0, t - t0));
                        since[i] = None;
                    }
                    _ => {}
                }
            }
        }
    }
    s.assert_healthy();
    let [medium, waste] = runs;
    assert!(medium.len() >= 12, "medium runs: {medium:?}");
    for (t0, d) in &medium {
        // The waste run that starts with it.
        let w = waste.iter().find(|(tw, _)| (tw - t0).abs() <= 2.0 * dt).map_or(0.0, |x| x.1);
        // Four times a short medium run, twice a long one, plus the clearing run: a
        // peristaltic pump's error is in starting and stopping, so a 1 s run needs the
        // larger margin and a 5 s run does not.
        let need = 2.0 * d + 2.0 * d.min(2.0) + 4.2;
        assert!(w >= need - 2.0 * dt, "t={t0}: medium {d} s, waste {w} s, needs {need} s\nmedium {medium:?}\nwaste {waste:?}");
    }
}

/// With the chemostat's medium ramp (4 cycles) the thermostat heats ahead of the ramp,
/// with the lag it learnt: the trains leave a third to half less deviation, also for a lag
/// longer than a cycle.
#[test]
fn thermostat_heats_ahead_of_a_medium_ramp() {
    for lag in [15.0, 85.0] {
        let rate = trains(12.0, 12.0, 1.5, 3600.0);
        let from = 3600.0 + 24.0 * 60.0;
        // Three seeds pooled: a worst case taken from one run is seed luck, not a
        // property of the controller.
        let (mut ds, mut dr) = (Vec::new(), Vec::new());
        for seed in [3u64, 4, 5] {
            let run = |smoothing| thermo_run(THERMOSTAT, dosing_physics(lag), seed, 37.0, 6.0 * 3600.0, &|_| 37.0, &rate, smoothing, 0, NO_EVENTS);
            ds.extend(minute_devs(&run(1), from));
            dr.extend(minute_devs(&run(4), from));
        }
        let worst = |v: &[f64]| v.iter().fold(0.0f64, |m, x| m.max(x.abs()));
        let msg = format!("lag {lag}: rms / worst 1-min mean: no ramp {:.2} / {:.2}, ramp {:.2} / {:.2}", rms(&ds), worst(&ds), rms(&dr), worst(&dr));
        eprintln!("{msg}");
        assert!(rms(&dr) < 0.75 * rms(&ds) && worst(&dr) < worst(&ds), "{msg}");
    }
}

/// A cold start learns the heater's lag on the way: whatever the lag, the
/// temperature lands on the target without a notable overshoot.
#[test]
fn thermostat_cold_start_for_any_heater_lag() {
    for (lag, seed) in [(10.0, 1), (40.0, 2), (90.0, 3)] {
        let s = sim(PhysicsParams { heater_lag_s: lag, ir_noise_c: 0.12, ..PhysicsParams::default() }, 0.0, seed);
        s.start(&["thermostat"], &[("thermostat.target", Value::Float(37.0))]);
        let mut peak: f64 = 0.0;
        let mut within = None;
        for k in 0..(90 * 6) {
            s.run_for(10.0);
            let t = s.sim.snapshot(Slot::M0).unwrap().temp_c;
            peak = peak.max(t);
            if within.is_none() && (t - 37.0).abs() < 0.3 {
                within = Some(10.0 * (k + 1) as f64);
            }
        }
        let est = s.host.script_state("thermostat").unwrap()["x"][5].as_f64().unwrap().exp();
        let msg = format!("lag {lag}: within 0.3 C after {within:?} s, peak {peak:.2}, lag estimate {est:.0} s");
        eprintln!("{msg}");
        assert!(within.is_some_and(|w| w < 900.0) && peak < 37.4, "{msg}");
        assert!((est / lag).ln().abs() < 0.4, "{msg}");
        s.assert_healthy();
        s.finish();
    }
}

/// The medium bottle runs empty during dosing (the pump runs, nothing arrives): the
/// feed-forward is unlearnt; the overshoot stays harmless.
#[test]
fn thermostat_survives_an_empty_medium_bottle() {
    let rate = trains(12.0, 12.0, 1.5, 3600.0);
    let empty = |s: &Sim, t: f64| {
        if t == 3.0 * 3600.0 {
            s.sim.set_physics(Slot::M0, |p| p.pump_flow_ml_s[0] = 0.0);
        }
    };
    let rows = thermo_run(THERMOSTAT, dosing_physics(30.0), 7, 37.0, 7.0 * 3600.0, &|_| 37.0, &rate, 1, 0, &empty);
    let peak = rows.iter().filter(|r| r.t > 3.0 * 3600.0).fold(0.0f64, |m, r| m.max(r.temp));
    let late = minute_devs(&rows, 6.0 * 3600.0);
    eprintln!("empty bottle: peak {peak:.2}, last hour rms {:.2}", rms(&late));
    assert!(peak < 39.0, "peak {peak}");
    assert!(rms(&late) < 0.2, "not settled again: {}", rms(&late));
}

/// Writes the traces of the comparison in the report (docs/thermostat-v2/): every
/// scenario with each controller, as CSV in $THERMO_TRACE_DIR (default
/// $CARGO_TARGET_DIR/thermo-traces). Slow: run with
/// `cargo test --release -p chibio-control thermostat_traces -- --ignored`.
#[test]
#[ignore]
fn thermostat_traces() {
    let dir = std::env::var("THERMO_TRACE_DIR")
        .or_else(|_| std::env::var("CARGO_TARGET_DIR").map(|d| format!("{d}/thermo-traces")))
        .expect("THERMO_TRACE_DIR or CARGO_TARGET_DIR");
    std::fs::create_dir_all(&dir).unwrap();
    let h = 3600.0;
    type Sched = Box<dyn Fn(f64) -> f64>;
    let lag_step = |s: &Sim, t: f64| {
        if t == 4.0 * 3600.0 {
            s.sim.set_physics(Slot::M0, |p| p.heater_lag_s = 75.0);
        }
    };
    let empty = |s: &Sim, t: f64| {
        if t == 4.0 * 3600.0 {
            s.sim.set_physics(Slot::M0, |p| p.pump_flow_ml_s[0] = 0.0);
        }
    };
    type Scenario<'a> = (&'a str, PhysicsParams, f64, f64, Sched, Sched, &'a dyn Fn(&Sim, f64));
    let scen: Vec<Scenario> = vec![
        ("cold_lag15", dosing_physics(15.0), 25.0, 1.5 * h, Box::new(|_| 37.0), Box::new(|_| 0.0), NO_EVENTS),
        ("cold_lag40", dosing_physics(40.0), 25.0, 1.5 * h, Box::new(|_| 37.0), Box::new(|_| 0.0), NO_EVENTS),
        ("cold_lag85", dosing_physics(85.0), 25.0, 1.5 * h, Box::new(|_| 37.0), Box::new(|_| 0.0), NO_EVENTS),
        ("steps", dosing_physics(40.0), 37.0, 6.0 * h, Box::new(move |t| if (2.0 * h..4.0 * h).contains(&t) { 30.0 } else { 37.0 }), Box::new(|_| 0.0), NO_EVENTS),
        ("trains", dosing_physics(40.0), 37.0, 7.0 * h, Box::new(|_| 37.0), Box::new(trains(12.0, 12.0, 1.5, h)), NO_EVENTS),
        ("turbidostat", dosing_physics(40.0), 37.0, 10.0 * h, Box::new(|_| 37.0), Box::new(turbidostat_like(11, h)), NO_EVENTS),
        ("cold_medium", PhysicsParams { medium_c: Some(18.0), ..dosing_physics(40.0) }, 37.0, 7.0 * h, Box::new(|_| 37.0), Box::new(trains(12.0, 12.0, 1.0, h)), NO_EVENTS),
        ("lag_step", dosing_physics(30.0), 37.0, 10.0 * h, Box::new(move |t| if (7.0 * h..8.5 * h).contains(&t) { 33.0 } else { 37.0 }), Box::new(turbidostat_like(12, h)), &lag_step),
        ("empty_bottle", dosing_physics(40.0), 37.0, 8.0 * h, Box::new(|_| 37.0), Box::new(trains(12.0, 12.0, 1.5, h)), &empty),
    ];
    let only = std::env::var("THERMO_TRACE_ONLY").ok();
    for (name, phys, t0, secs, target, rate, at) in &scen {
        if only.as_deref().is_some_and(|o| !o.split(',').any(|x| x == *name)) {
            continue;
        }
        let dosing = *t0 >= 30.0 && *name != "steps";
        for (cname, code, smoothing) in [
            ("kalman", THERMOSTAT, 1),
            ("pi_gain", PI_FF, 1),
            ("legacy", LEGACY_PI, 1),
            ("kalman_ramp", THERMOSTAT, 4),
            ("pi_gain_ramp", PI_FF, 4),
        ] {
            if smoothing > 1 && !dosing {
                continue;
            }
            let rows = thermo_run(code, phys.clone(), 21, *t0, *secs, target, rate, smoothing, 0, *at);
            let mut out = String::from("t,temp,duty,target,rate,dosed\n");
            for r in &rows {
                out += &format!("{:.0},{:.4},{:.4},{:.2},{:.3},{:.3}\n", r.t, r.temp, r.duty, r.target, r.rate, r.dosed);
            }
            std::fs::write(format!("{dir}/{name}_{cname}.csv"), out).unwrap();
            // The report's scenario table: for a cold start or a step, when the 1-minute
            // mean first stays within 0.1 K of the target and the largest overshoot
            // after that; for the dosing scenarios, the rms and the range of the
            // 1-minute mean deviation once the first train is over.
            let from = if *t0 < 30.0 { 0.0 } else { h };
            let devs = minute_devs(&rows, from);
            let settle = devs.iter().position(|d| d.abs() <= 0.1).map(|i| {
                // The first minute from which every later minute stays inside the band
                // would be the strict reading; the loose one, the first that does, is
                // what legacy's own figures were quoted as, so both are printed.
                let strict = (i..devs.len()).find(|&j| devs[j..].iter().all(|d| d.abs() <= 0.1)).unwrap_or(i);
                (i, strict)
            });
            let peak = settle.map_or(f64::NAN, |(_, j)| devs[j..].iter().cloned().fold(f64::NEG_INFINITY, f64::max));
            let lo = devs.iter().cloned().fold(f64::INFINITY, f64::min);
            let hi = devs.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
            eprintln!(
                "{name} {cname}: rms {:.3} [{lo:+.2}, {hi:+.2}]; settles at {} min (strictly {}), then peaks {peak:+.2}",
                rms(&devs),
                settle.map_or(-1, |(i, _)| i as i64 + 1),
                settle.map_or(-1, |(_, j)| j as i64 + 1)
            );
        }
    }
}
