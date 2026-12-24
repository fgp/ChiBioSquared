//! The adapters over the command queue ([`CqHalOps`]), against a HAL
//! served by `chibio-cq` (a [`MockReactor`] behind `SyncHal`).

use super::*;
use crate::adapters::ops::CqHalOps;
use chibio_api::hal::{
    Controller, DeviceSummary, HalAdmin, HalHealth, HalInfo, ReactorInfo, SlotStatus, TimedAction,
};
use chibio_api::ids::{DeviceId, Slot};
use chibio_cq::services::hal as wire;
use std::time::Instant;

/// One [`MockReactor`] as the HAL (every device is it); no admin.
struct OneDevice(Arc<MockReactor>);

fn no_admin<T>() -> HalResult<T> {
    Err(HalError::Internal { message: "not in this test".into() })
}

impl Controller for OneDevice {
    fn devices(&self) -> HalResult<Vec<DeviceSummary>> {
        Ok(vec![])
    }
    fn reactor(&self, _: &DeviceId) -> Arc<dyn Reactor> {
        self.0.clone()
    }
    fn scan(&self) -> HalResult<Vec<DeviceSummary>> {
        Ok(vec![])
    }
    fn health(&self) -> HalResult<HalHealth> {
        no_admin()
    }
    fn hal_info(&self) -> HalResult<HalInfo> {
        no_admin()
    }
}

impl HalAdmin for OneDevice {
    fn force_release(&self, _: &DeviceId, _: Option<&str>) -> HalResult<u32> {
        no_admin()
    }
    fn all_off(&self, _: &DeviceId) -> HalResult<()> {
        no_admin()
    }
    fn all_off_everywhere(&self) -> HalResult<()> {
        no_admin()
    }
    fn reset_fault(&self, _: &DeviceId) -> HalResult<ReactorInfo> {
        no_admin()
    }
    fn reset_heater_lock(&self, _: &DeviceId) -> HalResult<()> {
        no_admin()
    }
    fn reprobe_slot(&self, _: Slot) -> HalResult<SlotStatus> {
        no_admin()
    }
    fn sim_set_od(&self, _: &DeviceId, _: f64) -> HalResult<()> {
        no_admin()
    }
    fn fault_inject(&self, _: chibio_api::fault::FaultSpec) -> HalResult<chibio_api::fault::FaultId> {
        no_admin()
    }
    fn fault_clear(&self, _: Option<chibio_api::fault::FaultId>) -> HalResult<u32> {
        no_admin()
    }
    fn fault_list(&self) -> HalResult<Vec<chibio_api::fault::ActiveFault>> {
        no_admin()
    }
    fn sim_snapshot(&self, _: &DeviceId) -> HalResult<chibio_api::fault::SimSnapshot> {
        no_admin()
    }
}

/// The HAL served over the command queue, and the adapters (on the
/// system clock, their thread running) calling it with split calls.
struct Rig {
    mock: Arc<MockReactor>,
    store: Arc<Store>,
    ad: Arc<RawAdapters>,
    _t: AdapterThread,
    _srv: chibio_cq::Server,
    _dir: tempfile::TempDir,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hal.sock");
    let mock = MockReactor::new();
    mock.set_clock(Arc::new(SystemClock));
    let hal = Arc::new(OneDevice(mock.clone()));
    let srv = wire::serve(wire::server_builder().listener(&sock), Arc::new(wire::SyncHal::new(hal.clone(), hal))).unwrap();
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let safety = SafetyConfig::default();
    let store = Store::new();
    declare_standard(
        &store,
        &safety,
        &DeviceFacts { id: "dev1".into(), slot: "M0".into(), led_version: 1, boot_epoch: 1 },
    )
    .unwrap();
    let ad = RawAdapters::new(store.clone(), mock.clone(), clock, HealthRegistry::new(), AdapterConfig::from_safety(&safety));
    ad.set_ops(CqHalOps::factory(wire::HalClient::new(&sock, "test"), DeviceId::new("dev1").unwrap())());
    let t = ad.spawn();
    Rig { mock, store, ad, _t: t, _srv: srv, _dir: dir }
}

/// A start the HAL makes in time, but whose answer arrives well after
/// the start's deadline (here the HAL takes 4 s to start the pump, the
/// deadline is 2 s away, room for the connection and the lease's
/// acquire on a slow machine): the script is told that it started, not
/// `Timeout`. The deadline is the HAL's alone; a sent start is waited for
/// (review 3, B3).
#[test]
fn a_late_answer_to_a_start_made_in_time_is_success() {
    let r = rig();
    r.mock.set_pump_delay(Duration::from_millis(4000));
    let o = Owner::Script("a".into());
    r.store.claim(&["pump1"], &o).unwrap();
    let t0 = Instant::now();
    let deadline = SystemClock.now() + Duration::from_millis(2000);
    let ad = r.ad.clone();
    let res = std::thread::spawn(move || {
        ad.start_action(&o, &TimedAction::Pump { pump: PumpId::P1, direction: Direction::Forward }, 5 * SEC, None, deadline)
    })
    .join()
    .unwrap();
    assert!(res.is_ok(), "{res:?}");
    assert!(t0.elapsed() >= Duration::from_millis(4000), "{:?}", t0.elapsed());
    assert!(r.mock.calls().iter().any(|c| matches!(c, Call::RunPump { pump: PumpId::P1, .. })), "{:?}", r.mock.calls());
}

/// A HAL that does not answer a start (here: it takes 3 s), the
/// connection open: once the HAL is found hung, the dropped connection
/// ends the waiting start at once with `Unavailable` (outcome unknown),
/// and the old connection's late answer is never taken. The next calls go
/// out on a new connection and work.
#[test]
fn dropping_the_hal_connection_ends_a_waiting_start() {
    let r = rig();
    r.mock.set_pump_delay(Duration::from_millis(3000));
    let o = Owner::Script("a".into());
    r.store.claim(&["pump1"], &o).unwrap();
    let deadline = SystemClock.now() + Duration::from_secs(10);
    let ad = r.ad.clone();
    let o2 = o.clone();
    let start = std::thread::spawn(move || {
        let res = ad.start_action(&o2, &TimedAction::Pump { pump: PumpId::P1, direction: Direction::Forward }, 5 * SEC, None, deadline);
        (res, Instant::now())
    });
    // The lease is taken and the start sent; the HAL holds it.
    std::thread::sleep(Duration::from_millis(1000));
    assert!(!start.is_finished(), "the start waits for the HAL");
    let dropped = Instant::now();
    r.ad.drop_hal_connection();
    let (res, at) = start.join().unwrap();
    assert!(matches!(res, Err(HalError::Unavailable { .. })), "{res:?}");
    assert!(at.duration_since(dropped) < Duration::from_millis(1000), "{:?}", at.duration_since(dropped));
    // The HAL answers again: it makes the start it held (the outcome was
    // unknown, as `Unavailable` says), its answer goes to the old
    // connection, unread. A new start goes out on a new connection.
    r.mock.set_pump_delay(Duration::ZERO);
    let p1 = |dir| r.mock.calls().into_iter().filter(|c| matches!(c, Call::RunPump { pump: PumpId::P1, direction, .. } if *direction == dir)).count();
    let t0 = Instant::now();
    while p1(Direction::Forward) == 0 && t0.elapsed() < Duration::from_secs(10) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(p1(Direction::Forward), 1, "{:?}", r.mock.calls());
    let deadline = SystemClock.now() + Duration::from_secs(10);
    let res = r.ad.start_action(&o, &TimedAction::Pump { pump: PumpId::P1, direction: Direction::Reverse }, 5 * SEC, None, deadline);
    assert!(res.is_ok(), "{res:?}");
    assert_eq!((p1(Direction::Forward), p1(Direction::Reverse)), (1, 1), "{:?}", r.mock.calls());
}
