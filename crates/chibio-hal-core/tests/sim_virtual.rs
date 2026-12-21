//! The key scenarios against `HalCore<SimBackend>` on a `VirtualClock`
//! (docs/hal.md, "The simulator"): real thermal dynamics, a low
//! configuration and legacy timings, simulated time only.
//!
//! Time is frozen between `run()` calls (auto-advance off); the test thread
//! is not a participant, so HAL calls complete at the frozen time.

use std::sync::Arc;
use std::time::Duration;

use chibio_api::hal::{
    Controller, DeviceState, FaultReason, HalAdmin, HalConfig, HalError, OutputLevel, Reactor, ReactorState,
    SlotContent,
};
use chibio_api::safety::HeaterLockReason;
use chibio_api::{DeviceId, LeaseId, Led, Output, Resource, Slot};
use chibio_clock::{Clock, EpochMs, VirtualClock};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::{ReactorConfig, SimBackend, SimBuilder};

const ID0: &str = "49163623021729157794";
const ID1: &str = "12296622731729157794";

fn id(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}
fn s(n: u64) -> Duration {
    Duration::from_secs(n)
}

struct VRig {
    clock: Arc<VirtualClock>,
    sim: SimBackend,
    hal: HalCore<SimBackend>,
}

impl VRig {
    fn new() -> Self {
        let clock = VirtualClock::new(EpochMs(1_800_000_000_000));
        let sim = SimBuilder::new(clock.clone())
            .seed(7)
            .reactor(Slot::M0, ReactorConfig::with_id(ID0))
            .reactor(Slot::M1, ReactorConfig::with_id(ID1))
            .watchdog_powers_reactors(Duration::from_millis(1700))
            .build();
        // Auto-advance during start-up (boot wait, initial scan), then frozen.
        clock.set_auto_advance(true);
        let hal = HalCore::start(
            Arc::new(sim.clone()),
            clock.clone(),
            HalConfig::default(),
            HalCoreOptions::default(),
        )
        .expect("start");
        clock.set_auto_advance(false);
        let h = hal.health().unwrap();
        assert!(h.healthy);
        VRig { clock, sim, hal }
    }

    fn run(&self, d: Duration) {
        let t = self.clock.now() + d;
        assert_eq!(
            self.clock.run_until(t),
            t,
            "simulation stalled:\n{}",
            self.clock.describe()
        );
    }

    fn rx(&self, d: &str) -> Arc<dyn Reactor> {
        self.hal.reactor(&id(d))
    }

    fn level(&self, slot: Slot, o: Output) -> f64 {
        self.sim.output_level(slot, o).unwrap_or(0.0)
    }
}

fn lv(o: Output, l: f64) -> OutputLevel {
    OutputLevel::new(o, l)
}

#[test]
fn startup_scan_and_watchdog_on_virtual_time() {
    let r = VRig::new();
    let devs = r.hal.devices().unwrap();
    assert_eq!(devs.len(), 2);
    assert!(
        devs.iter()
            .all(|d| d.state == DeviceState::Ready && r.hal.reactor(&d.device_id).info().unwrap().boot_epoch == 1)
    );
    let k0 = r.sim.watchdog_stats().rising_edges;
    r.run(s(10));
    let k = r.sim.watchdog_stats().rising_edges - k0;
    assert!(
        (49..=51).contains(&k),
        "legacy 200 ms period: {k} kicks in 10 s"
    );
    assert!(r.sim.snapshot(Slot::M0).unwrap().powered);
}

#[test]
fn lease_and_ttl_expiry_on_virtual_time() {
    let r = VRig::new();
    let rx = r.rx(ID0);
    let g = rx
        .acquire(
            "dev/a",
            &[
                Resource::Output(Output::Led(Led::A)),
                Resource::Output(Output::Uv),
            ],
            s(30),
        )
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Led(Led::A), 0.5)], None)
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Uv, 0.2)], Some(s(5)))
        .unwrap();
    r.run(Duration::from_millis(4900));
    assert!(r.level(Slot::M0, Output::Uv) > 0.0);
    r.run(Duration::from_millis(400));
    assert_eq!(r.level(Slot::M0, Output::Uv), 0.0, "UV TTL");
    assert!(r.level(Slot::M0, Output::Led(Led::A)) > 0.0);
    r.run(s(25));
    assert_eq!(r.level(Slot::M0, Output::Led(Led::A)), 0.0, "lease expiry");
    assert!(matches!(
        rx.set_outputs(g.lease, &[lv(Output::Led(Led::A), 0.5)], None),
        Err(HalError::LeaseExpired { .. })
    ));
}

/// Drives the heater at full duty with legacy-style TTL renewal (every 10 s,
/// TTL 30 s) until `stop` returns true or `limit` passes.
fn heat_until(
    r: &VRig,
    rx: &dyn Reactor,
    lease: LeaseId,
    limit: Duration,
    mut stop: impl FnMut() -> bool,
) -> bool {
    let end = r.clock.now() + limit;
    while r.clock.now() < end {
        rx.renew(lease, s(60)).unwrap();
        if rx.info().unwrap().heater_lock.is_none() {
            rx.set_outputs(lease, &[lv(Output::Heat, 1.0)], Some(s(30)))
                .unwrap();
        }
        for _ in 0..10 {
            r.run(s(1));
            if stop() {
                return true;
            }
        }
    }
    false
}

#[test]
fn thermal_interlock_with_real_dynamics() {
    let r = VRig::new();
    let rx = r.rx(ID0);
    let g = rx
        .acquire("dev/thermostat", &[Resource::Output(Output::Heat)], s(60))
        .unwrap();
    let t0 = r.sim.snapshot(Slot::M0).unwrap().temp_c;
    assert!((t0 - 25.0).abs() < 0.5);
    // Heat at full power: the HAL's own IR reads trip the 70 °C cut-off.
    // (At 55 °C ambient, to get there within minutes: the vial's time constant is
    // about 2200 s.)
    r.sim.set_ambient(Slot::M0, 55.0);
    let tripped = heat_until(&r, &*rx, g.lease, s(1500), || {
        rx.info().unwrap().heater_lock.is_some()
    });
    assert!(tripped, "cut-off reached");
    let lock = rx.info().unwrap().heater_lock.unwrap();
    let HeaterLockReason::OverTemperature { ir_c, cutoff_c } = lock.reason;
    assert_eq!(cutoff_c, 70.0);
    assert!(ir_c > 70.0 && ir_c < 70.5, "tripped promptly: {ir_c}");
    assert_eq!(r.level(Slot::M0, Output::Heat), 0.0, "heater off");
    // What the heater stored (its 30 s lag) still flows into the vial after the cut:
    // about 1 °C at full duty.
    let mut peak = r.sim.snapshot(Slot::M0).unwrap().temp_c;
    for _ in 0..180 {
        rx.renew(g.lease, s(60)).unwrap();
        r.run(s(1));
        peak = peak.max(r.sim.snapshot(Slot::M0).unwrap().temp_c);
    }
    assert!(peak < 71.5, "overshoot beyond the cut-off only from the heater's lag: {peak}");
    assert!(matches!(
        rx.set_outputs(g.lease, &[lv(Output::Heat, 1.0)], Some(s(30))),
        Err(HalError::HeaterLocked { .. })
    ));
    // It cools; the HAL keeps reading and unlocks below 68 °C.
    let mut unlocked_at = None;
    for _ in 0..1200 {
        rx.renew(g.lease, s(60)).unwrap();
        r.run(s(1));
        if rx.info().unwrap().heater_lock.is_none() {
            unlocked_at = Some(r.sim.snapshot(Slot::M0).unwrap().temp_c);
            break;
        }
    }
    let t = unlocked_at.expect("auto-unlock while cooling");
    assert!(t < 68.2 && t > 67.0, "unlocked just below cut-off − 2: {t}");
    rx.set_outputs(g.lease, &[lv(Output::Heat, 1.0)], Some(s(30)))
        .unwrap();
}

#[test]
fn heater_ttl_expires_when_client_stops_renewing() {
    let r = VRig::new();
    let rx = r.rx(ID0);
    let g = rx
        .acquire("dev/thermostat", &[Resource::Output(Output::Heat)], s(120))
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Heat, 0.5)], Some(s(30)))
        .unwrap();
    r.run(Duration::from_millis(29_900));
    assert!(r.level(Slot::M0, Output::Heat) > 0.0);
    r.run(Duration::from_millis(400));
    assert_eq!(
        r.level(Slot::M0, Output::Heat),
        0.0,
        "client died: heater off at its TTL"
    );
}

#[test]
fn bus_jam_quarantine_and_backoff_recovery() {
    let r = VRig::new();
    r.sim.set_bus_jam(Slot::M1, true);
    assert!(matches!(
        r.rx(ID1).read_temperatures(),
        Err(HalError::Bus { .. })
    ));
    assert!(matches!(
        r.rx(ID1).info().unwrap().state,
        ReactorState::Faulted {
            reason: FaultReason::BusJam { .. }
        }
    ));
    let p0 = r.sim.op_count(Slot::M1, chibio_sim::OpKind::Probe);
    r.run(s(29));
    assert_eq!(
        r.sim.op_count(Slot::M1, chibio_sim::OpKind::Probe),
        p0,
        "quarantined"
    );
    r.rx(ID0).read_temperatures().unwrap();
    r.run(s(2));
    assert_eq!(
        r.sim.op_count(Slot::M1, chibio_sim::OpKind::Probe),
        p0 + 1,
        "re-probe at 30 s"
    );
    r.sim.set_bus_jam(Slot::M1, false);
    r.run(s(55)); // next re-probe 60 s after the first one
    assert!(matches!(
        r.rx(ID1).info().unwrap().state,
        ReactorState::Faulted { .. }
    ));
    r.run(s(8));
    let info = r.rx(ID1).info().unwrap();
    assert_eq!(
        (info.state, info.boot_epoch),
        (ReactorState::Ready, 2),
        "re-probe at 30 + 60 s"
    );
    assert!(r.hal.health().unwrap().healthy);
}

#[test]
fn jammed_heating_reactor_triggers_controlled_power_cycle() {
    let r = VRig::new();
    let rx0 = r.rx(ID0);
    let rx1 = r.rx(ID1);
    let g = rx0
        .acquire("dev/thermostat", &[Resource::Output(Output::Heat)], s(60))
        .unwrap();
    rx0.set_outputs(g.lease, &[lv(Output::Heat, 1.0)], Some(s(30)))
        .unwrap();
    r.run(s(10));
    // Moisture crash: the slot jams while the heater is on.
    r.sim.set_bus_jam(Slot::M0, true);
    r.run(s(3)); // the interlock's own IR read hits the jam
    assert!(matches!(
        rx0.info().unwrap().state,
        ReactorState::Faulted {
            reason: FaultReason::BusJam { .. }
        }
    ));
    assert_eq!(
        r.sim.op_count(Slot::M0, chibio_sim::OpKind::EmergencyOff),
        1
    );
    assert!(
        r.level(Slot::M0, Output::Heat) > 0.9,
        "unreachable heater still on"
    );
    // Within the heater TTL (≤ 30 s from the last set) the power cycle runs.
    let mut cut = false;
    for _ in 0..40 {
        r.run(s(1));
        if !r.sim.snapshot(Slot::M0).unwrap().powered {
            cut = true;
            break;
        }
    }
    assert!(cut, "power cut by the watchdog");
    let mut t_hot = r.sim.snapshot(Slot::M0).unwrap().temp_c;
    assert!(!r.hal.health().unwrap().healthy);
    assert!(
        matches!(rx1.read_temperatures(), Err(HalError::Unavailable { .. })),
        "paused"
    );
    assert_eq!(r.level(Slot::M0, Output::Heat), 0.0);
    // Watchdog resumes after powercycle_off_s; boot wait; everything re-initialised.
    r.run(s(8));
    let i1 = rx1.info().unwrap();
    assert_eq!((i1.state, i1.boot_epoch), (ReactorState::Ready, 2));
    rx1.read_temperatures().unwrap();
    assert!(r.hal.health().unwrap().healthy);
    assert!(r.sim.snapshot(Slot::M1).unwrap().powered);
    // The jammed reactor cools down (heater off; after the heat its 30 s lag stored has
    // reached the vial) and stays quarantined with the normal back-off.
    for _ in 0..180 {
        r.run(s(1));
        t_hot = t_hot.max(r.sim.snapshot(Slot::M0).unwrap().temp_c);
    }
    let t_now = r.sim.snapshot(Slot::M0).unwrap().temp_c;
    assert!(t_now < t_hot, "cooling: {t_hot} → {t_now}");
    let st = r
        .hal
        .health()
        .unwrap()
        .slots
        .into_iter()
        .find(|x| x.slot == Slot::M0)
        .unwrap();
    assert!(
        matches!(st.content, SlotContent::Jammed { retry_in_s, .. } if retry_in_s <= 300)
    );
    // The jam clears (e.g. it dried); after the back-off it is re-admitted.
    r.sim.set_bus_jam(Slot::M0, false);
    r.run(s(300));
    let i0 = rx0.info().unwrap();
    assert_eq!(i0.state, ReactorState::Ready);
    assert!(i0.outputs.is_empty());
}

#[test]
fn moves_and_duplicates_on_virtual_time() {
    let r = VRig::new();
    let rx0 = r.rx(ID0);
    let g = rx0
        .acquire("dev/a", &[Resource::Output(Output::Stir)], s(60))
        .unwrap();
    rx0.set_outputs(g.lease, &[lv(Output::Stir, 0.5)], None)
        .unwrap();
    r.run(s(3));
    assert!(
        (r.level(Slot::M0, Output::Stir) - 0.5).abs() < 1e-3,
        "spin-up done"
    );
    r.sim.move_reactor(Slot::M0, Slot::M3);
    r.hal.scan().unwrap();
    let i = rx0.info().unwrap();
    assert_eq!(
        (i.slot, i.state, i.boot_epoch, i.leases.len()),
        (Some(Slot::M3), ReactorState::Ready, 2, 1)
    );
    rx0.read_temperatures().unwrap();
    // A bad ID read: M1 now reports ID0 too.
    r.sim.set_device_id(Slot::M1, id(ID0));
    r.hal.scan().unwrap();
    assert!(matches!(
        rx0.info().unwrap().state,
        ReactorState::Faulted {
            reason: FaultReason::DuplicateId { .. }
        }
    ));
    r.sim.set_device_id(Slot::M1, id(ID1));
    r.hal.scan().unwrap();
    assert_eq!(rx0.info().unwrap().state, ReactorState::Ready);
    assert_eq!(r.rx(ID1).info().unwrap().state, ReactorState::Ready);
    // Reprobe-now on an empty slot.
    assert_eq!(
        r.hal.reprobe_slot(Slot::M7).unwrap().content,
        SlotContent::Empty
    );
}

/// At most `MAX_ACTIVE_FAULTS` (16) injected faults at a time: the 17th is
/// refused and nothing changes; after a clear there is room again.
#[test]
fn a_17th_fault_is_refused() {
    use chibio_api::backend::TempSensor;
    use chibio_api::fault::{FaultKind, FaultSpec, FaultTarget, SensorFault};
    use chibio_api::limits::MAX_ACTIVE_FAULTS;
    let r = VRig::new();
    let spec = |v: f64| {
        FaultSpec::new(
            FaultTarget::Device { device: id(ID0) },
            FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Fixed { value: v } },
        )
    };
    assert_eq!(MAX_ACTIVE_FAULTS, 16);
    let ids: Vec<_> = (0..MAX_ACTIVE_FAULTS).map(|i| r.hal.fault_inject(spec(30.0 + i as f64)).unwrap()).collect();
    assert!(matches!(r.hal.fault_inject(spec(50.0)), Err(HalError::InvalidArgument { .. })));
    assert_eq!(r.hal.fault_list().unwrap().len(), MAX_ACTIVE_FAULTS);
    assert_eq!(r.hal.fault_clear(Some(ids[0])).unwrap(), 1);
    r.hal.fault_inject(spec(50.0)).unwrap();
    assert_eq!(r.hal.fault_list().unwrap().len(), MAX_ACTIVE_FAULTS);
}
