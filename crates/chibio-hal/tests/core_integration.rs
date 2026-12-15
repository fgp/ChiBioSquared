//! `HalCore<RealBackend>` over `FakeBus`: the real drivers under the shared
//! core (scan, routing, envelope, jam quarantine).

#![cfg(target_os = "linux")]

mod common;

use std::time::Duration;

use chibio_api::hal::{Controller, FaultReason, HalConfig, OutputLevel, ReactorState};
use chibio_api::ids::{Output, Resource, Slot};
use chibio_hal::fake::{FakeBus, ReactorConfig};
use chibio_hal_core::{HalCore, HalCoreOptions};
use std::sync::Arc;

#[test]
fn core_over_real_backend() {
    let fake = FakeBus::new();
    fake.plug(Slot::M0, ReactorConfig { internal_c: 25.0, ..ReactorConfig::default() });
    fake.plug(Slot::M2, ReactorConfig { internal_c: 30.0, id_words: [1, 2, 3, 4], ..ReactorConfig::default() });
    fake.state().recording = false;
    let be = Arc::new(common::backend(&fake));
    let mut cfg = HalConfig::default();
    cfg.watchdog.boot_wait = Duration::from_millis(10);
    let core = HalCore::start(be, chibio_clock::SystemClock::shared(), cfg, HalCoreOptions::default()).unwrap();

    let devices = core.devices().unwrap();
    assert_eq!(devices.len(), 2);
    assert!(devices.iter().all(|d| d.state == chibio_api::hal::DeviceState::Ready));
    let m0 = devices.iter().find(|d| d.slot == Slot::M0).unwrap().device_id.clone();
    let m2 = devices.iter().find(|d| d.slot == Slot::M2).unwrap().device_id.clone();
    assert_eq!(m0.as_str(), "4660221363903052651");
    assert_eq!(m2.as_str(), "1234");

    let r0 = core.reactor(&m0);
    assert_eq!(r0.read_temperatures().unwrap().internal, Some(25.0));
    assert_eq!(core.reactor(&m2).read_temperatures().unwrap().internal, Some(30.0));

    let lease = r0.acquire("test", &[Resource::Output(Output::Heat)], Duration::from_secs(10)).unwrap().lease;
    assert!(r0.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.3)], None).is_err(), "HEAT needs a TTL");
    r0.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(1))).unwrap();
    let duty = fake.with_reactor(Slot::M0, |r| r.pwm.duty(0x3E));
    assert!((duty - 0.3).abs() < 0.001, "{duty}");
    std::thread::sleep(Duration::from_millis(1600));
    assert_eq!(fake.with_reactor(Slot::M0, |r| r.pwm.duty(0x3E)), 0.0, "TTL switched it off");

    // A jam on M2 quarantines M2 only.
    fake.set_jam(Slot::M2, true);
    assert!(core.reactor(&m2).read_temperatures().is_err());
    let info = core.reactor(&m2).info().unwrap();
    assert!(matches!(info.state, ReactorState::Faulted { reason: FaultReason::BusJam { .. } }), "{:?}", info.state);
    assert_eq!(r0.read_temperatures().unwrap().internal, Some(25.0));
    core.shutdown();
}
