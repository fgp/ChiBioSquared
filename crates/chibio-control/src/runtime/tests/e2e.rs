//! End to end on virtual time: scripts → store → adapters → `HalCore<SimBackend>`
//! (simulated reactor physics). Every thread (HAL core, adapters, scripts,
//! monitor) is a `VirtualClock` participant.

use super::*;
use chibio_api::hal::{Controller, HalConfig};
use chibio_api::ids::{Output, Slot};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{SimBackend, SimBuilder};

const THERMOSTAT: &str = r#"
export("target", #{ unit: "°C", min: 0.0, max: 50.0, default: 33.0, direction: "bidirectional",
                    record: true, role: "temperature_setpoint" });
own(["heater"]);
on(every(30.0), "control");
state.integral = 0.0;
fn control(info) { measure(#{ temperatures: true }, "measured"); }
fn measured(info, result) {
    if info.error != () { throw info.error; }
    let t = result.temperatures;
    if t.ir == () { throw "IR thermometer did not answer"; }
    let e = thermostat.target - t.ir;
    let p = if e.abs() < 2.0 { 0.25 * e } else { 0.5 * e };
    if e.abs() < 2.0 { state.integral = clamp(state.integral + 0.0005 * 30.0 * e, 0.0, 1.0); }
    hw.heater.duty = clamp(p + state.integral, 0.0, 1.0);
}
"#;

const CYCLE: &str = r#"
own(["stir", "pump1", "pump2"]);
export("od", #{ default: 0.0, record: true });
export("fail", #{ direction: "input", default: false });
on(every(60.0), "cycle");
state.cycles = 0;
fn cycle(info) {
    if cycle.fail { throw "asked to fail"; }
    hw.stir.level = 0.0;
    on(after(5.0), "settled");
}
fn settled(info) { measure(#{ od: 4 }, "measured"); }
fn measured(info, result) {
    if info.error != () { throw info.error; }
    let sum = 0.0;
    for r in result.od { sum += r; }
    cycle.od = sum / 4.0;
    record(#{ od: cycle.od });
    pump_run("pump1", 3.0);
    pump_run("pump2", 17.0);
    hw.stir.level = 0.5;
    state.cycles += 1;
}
"#;

struct Sim {
    clock: Arc<VirtualClock>,
    sim: SimBackend,
    _hal: HalCore<SimBackend>,
    store: Arc<Store>,
    _adt: crate::adapters::AdapterThread,
    rec: Arc<MemoryRecorder>,
    host: ScriptHost,
}

fn sim() -> Sim {
    let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
    let c: Arc<dyn Clock> = clock.clone();
    let sim = SimBuilder::new(c.clone()).seed(7).first_n(1).build();
    sim.set_temp(Slot::M0, 25.0);
    clock.set_auto_advance(true);
    let hal = HalCore::start(
        Arc::new(sim.clone()),
        c.clone(),
        HalConfig::default(),
        HalCoreOptions {
                // The confirmation probes sleep on the clock, and these rigs
                // scan from the thread that advances virtual time.
                scan_confirm_probes: 0,
                ..HalCoreOptions::default()
            },
    )
    .expect("HAL core");
    let id = hal.devices().unwrap()[0].device_id.clone();
    let reactor = hal.reactor(&id);
    let info = reactor.info().unwrap();
    let safety = hal.hal_info().unwrap().safety;
    let store = Store::new(c.clone());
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
            .with_recorder(rec.clone()),
    );
    clock.set_auto_advance(false);
    Sim {
        clock,
        sim,
        _hal: hal,
        store,
        _adt: adt,
        rec,
        host,
    }
}

impl Sim {
    fn run_for(&self, secs: f64) {
        let t = self.clock.now() + Duration::from_secs_f64(secs);
        let reached = self.clock.run_until(t);
        assert_eq!(reached, t, "simulation stalled:\n{}", self.clock.describe());
    }
}

#[test]
fn standard_scripts_against_hal_core_and_simulator() {
    let s = sim();
    s.host
        .load(&[
            ("thermostat".into(), THERMOSTAT.into()),
            ("cycle".into(), CYCLE.into()),
        ])
        .unwrap();
    s.host.start(StartOptions::default()).unwrap();
    super::activate_all(&s.host);
    s.run_for(20.0 * 60.0 + 30.0);

    // The thermostat heats towards 33 °C.
    let snap = s.sim.snapshot(Slot::M0).unwrap();
    assert!(snap.temp_c > 27.0 && snap.temp_c < 35.0, "{snap:?}");
    assert!(s.store.get_f64("hw.heater.duty").unwrap() >= 0.0);
    // The cycle measured OD and drives pumps and the stirrer.
    let st = s.host.script_state("cycle").unwrap();
    assert!(st["cycles"].as_i64().unwrap() >= 19, "{st:?}");
    let od = s.store.get_f64("cycle.od").unwrap();
    assert!(od > 0.0, "od {od}");
    assert!(s.rec.samples().len() >= 19);
    assert!(s.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0);
    assert!(s.sim.op_count(Slot::M0, chibio_sim::OpKind::SetPump) > 0);

    // The cycle's runs fail; it stays active and owns its resources (the
    // failure is a diagnostic), and the thermostat carries on.
    s.store
        .write("cycle.fail", Value::Bool(true), Writer::Api)
        .unwrap();
    s.run_for(4.0 * 60.0);
    let cyc = s.host.status()[1].clone();
    assert!(matches!(cyc.state, ScriptState::Idle | ScriptState::InHandler { .. }), "{cyc:?}");
    assert!(cyc.last_error.is_some());
    assert_eq!(s.store.owner_of("pump1"), Some(Owner::Script("cycle".into())));
    assert!(s.host.status()[0].last_error.is_none());
    let runs = s.rec.runs("thermostat").len();
    s.run_for(120.0);
    assert_eq!(s.rec.runs("thermostat").len(), runs + 8); // a tick and a result every 30 s
    // The next successful run clears the diagnostic.
    s.store
        .write("cycle.fail", Value::Bool(false), Writer::Api)
        .unwrap();
    s.run_for(120.0);
    assert!(s.host.status()[1].last_error.is_none());

    s.clock.set_auto_advance(true);
    s.host.stop();
    assert_eq!(s.store.owner_of("heater"), Some(Owner::None));
}
