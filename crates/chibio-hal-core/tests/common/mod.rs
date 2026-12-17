//! A scripted mock backend with fault injection, and test helpers.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chibio_api::backend::{
    Backend, BackendError, PumpDrive, ShotResult, SlotBackend, SlotInit, SpectrumShot, TempSensor,
};
use chibio_api::hal::{BackendKind, BusHealth, HalConfig, LedVersion, WatchdogConfig};
use chibio_api::safety::SafetyConfig;
use chibio_api::{Band, DeviceId, Output, PumpId, Resource, Slot};
use chibio_clock::{Clock, MonoTime, SystemClock};
use chibio_hal_core::{HalCore, HalCoreOptions};

#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    Probe,
    ReadId,
    Init,
    PowerLost,
    SetOutput(Output, f64),
    SetPump(PumpId, PumpDrive),
    ReadTemp(TempSensor),
    Spectrum(Vec<Band>, BTreeMap<Output, f64>),
    AllOff,
    EmergencyOff,
}

#[derive(Clone, Debug)]
pub struct MockReactor {
    pub present: bool,
    /// `None`: the ID cannot be read (unidentified).
    pub id: Option<DeviceId>,
    /// Consumed before `id`.
    pub id_script: VecDeque<DeviceId>,
    pub internal: Result<f64, BackendError>,
    pub external: Result<f64, BackendError>,
    pub ir: Result<f64, BackendError>,
    /// Consumed before `ir`.
    pub ir_script: VecDeque<Result<f64, BackendError>>,
    /// Every operation (including probes) fails with `BusJam`.
    pub jam: bool,
    /// The next `fail_next` operations (except probe/read_id) fail with `fail_with`.
    pub fail_next: u32,
    pub fail_with: BackendError,
    /// Spectrum shots fail.
    pub spectrum_fail: bool,
    /// Every operation takes this long (through the clock).
    pub slow: Option<Duration>,
    /// Spectrum shots take this long instead of `slow`.
    pub slow_spectrum: Option<Duration>,
    /// Heater writes (`set_output(Heat, _)`) take this long.
    pub slow_heat_write: Option<Duration>,
    /// The next `probe_nack_next` probes (not ID reads) see an empty slot.
    pub probe_nack_next: u32,
    pub power_lost: bool,
    pub inits: u32,
    pub init_fail: Option<BackendError>,
    /// `emergency_off` gets through even while jammed.
    pub emergency_ok: bool,
    pub outputs: BTreeMap<Output, f64>,
    pub pumps: BTreeMap<PumpId, PumpDrive>,
    /// Writes of these resources to off (0 / `Off`) fail with `Bus`; every
    /// other operation succeeds.
    pub refuse_off: BTreeSet<Resource>,
}

impl MockReactor {
    pub fn new(id: &str) -> Self {
        MockReactor {
            present: true,
            id: Some(DeviceId::new(id).unwrap()),
            id_script: VecDeque::new(),
            internal: Ok(22.0),
            external: Ok(21.0),
            ir: Ok(25.0),
            ir_script: VecDeque::new(),
            jam: false,
            fail_next: 0,
            fail_with: BackendError::Bus {
                detail: "injected".into(),
            },
            spectrum_fail: false,
            slow: None,
            slow_spectrum: None,
            slow_heat_write: None,
            probe_nack_next: 0,
            power_lost: false,
            inits: 0,
            init_fail: None,
            emergency_ok: false,
            outputs: BTreeMap::new(),
            pumps: BTreeMap::new(),
            refuse_off: BTreeSet::new(),
        }
    }

    pub fn out(&self, o: Output) -> f64 {
        self.outputs.get(&o).copied().unwrap_or(0.0)
    }

    pub fn pump(&self, p: PumpId) -> PumpDrive {
        self.pumps.get(&p).copied().unwrap_or(PumpDrive::Off)
    }
}

pub struct World {
    pub reactors: BTreeMap<Slot, MockReactor>,
    /// Every operation fails with `Mux`; `recover_bus` fails while set.
    pub mux_broken: bool,
    pub recover_calls: u32,
    pub pin_log: Vec<(Instant, bool)>,
    pub log: Vec<(Instant, Slot, Call)>,
    /// The same calls with the *clock's* time at entry (virtual-time tests).
    pub tlog: Vec<(MonoTime, Slot, Call)>,
    pub bus: BusHealth,
    /// Watchdog power model: a pin gap longer than this cuts every reactor's
    /// power (outputs off, `power_lost`), like the real watchdog circuit.
    pub wd_trip: Option<Duration>,
    /// Power losses caused by the watchdog model.
    pub wd_power_losses: u32,
    /// The next watchdog pin write first blocks this long (a starved or
    /// stopped process), once.
    pub pin_stall: Option<Duration>,
}

impl World {
    pub fn calls(&self, slot: Slot) -> Vec<Call> {
        self.log
            .iter()
            .filter(|(_, s, _)| *s == slot)
            .map(|(_, _, c)| c.clone())
            .collect()
    }
    pub fn r(&mut self, slot: Slot) -> &mut MockReactor {
        self.reactors.get_mut(&slot).expect("no reactor in slot")
    }
    pub fn kicks(&self) -> usize {
        self.pin_log.iter().filter(|(_, h)| *h).count()
    }
}

#[derive(Clone)]
pub struct MockBackend {
    pub world: Arc<Mutex<World>>,
    clock: Arc<dyn Clock>,
    slots: Vec<Slot>,
}

impl MockBackend {
    pub fn new(clock: Arc<dyn Clock>, slots: Vec<Slot>) -> Self {
        MockBackend {
            world: Arc::new(Mutex::new(World {
                reactors: BTreeMap::new(),
                mux_broken: false,
                recover_calls: 0,
                pin_log: Vec::new(),
                log: Vec::new(),
                tlog: Vec::new(),
                bus: BusHealth::ok(),
                wd_trip: None,
                wd_power_losses: 0,
                pin_stall: None,
            })),
            clock,
            slots,
        }
    }

    pub fn w(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap()
    }
}

impl Backend for MockBackend {
    type Slot = MockSlot;

    fn kind(&self) -> BackendKind {
        BackendKind::Sim
    }
    fn slots(&self) -> Vec<Slot> {
        self.slots.clone()
    }
    fn open_slot(&self, slot: Slot) -> Result<MockSlot, BackendError> {
        Ok(MockSlot {
            slot,
            world: self.world.clone(),
            clock: self.clock.clone(),
        })
    }
    fn set_watchdog_pin(&self, high: bool) -> Result<(), BackendError> {
        let stall = self.w().pin_stall.take();
        if let Some(d) = stall {
            std::thread::sleep(d);
        }
        let mut w = self.w();
        if let (Some(trip), Some((last, _))) = (w.wd_trip, w.pin_log.last()) {
            if last.elapsed() > trip {
                w.wd_power_losses += 1;
                for r in w.reactors.values_mut() {
                    r.outputs.clear();
                    r.pumps.clear();
                    r.power_lost = true;
                }
            }
        }
        w.pin_log.push((Instant::now(), high));
        drop(w);
        Ok(())
    }
    fn bus_health(&self) -> BusHealth {
        self.w().bus.clone()
    }
    fn recover_bus(&self) -> Result<(), BackendError> {
        let mut w = self.w();
        w.recover_calls += 1;
        if w.mux_broken {
            Err(BackendError::Mux {
                detail: "mux still broken".into(),
            })
        } else {
            Ok(())
        }
    }
}

pub struct MockSlot {
    slot: Slot,
    world: Arc<Mutex<World>>,
    clock: Arc<dyn Clock>,
}

#[derive(PartialEq)]
enum Kind {
    Probe,
    Normal,
}

impl MockSlot {
    /// Common prologue: log, slow, mux, presence, jam, injected failures.
    fn enter(&mut self, call: Call, kind: Kind) -> Result<(), BackendError> {
        let is_probe = matches!(call, Call::Probe);
        let slow = {
            let heat = matches!(call, Call::SetOutput(Output::Heat, _));
            let spec = matches!(call, Call::Spectrum(..));
            let mut w = self.world.lock().unwrap();
            w.log.push((Instant::now(), self.slot, call.clone()));
            w.tlog.push((self.clock.now(), self.slot, call));
            w.reactors.get(&self.slot).and_then(|r| match (heat, spec) {
                (true, _) => r.slow_heat_write.or(r.slow),
                (_, true) => r.slow_spectrum.or(r.slow),
                _ => r.slow,
            })
        };
        if let Some(d) = slow {
            self.clock.sleep(d);
        }
        let mut w = self.world.lock().unwrap();
        if w.mux_broken {
            return Err(BackendError::Mux {
                detail: "mux does not respond".into(),
            });
        }
        let Some(r) = w.reactors.get_mut(&self.slot) else {
            return Err(BackendError::NoDevice {
                detail: "nothing plugged in".into(),
            });
        };
        if r.jam {
            return Err(BackendError::BusJam {
                detail: "SDA held low".into(),
            });
        }
        if !r.present {
            return Err(BackendError::NoDevice {
                detail: "nothing plugged in".into(),
            });
        }
        if is_probe && r.probe_nack_next > 0 {
            r.probe_nack_next -= 1;
            return Err(BackendError::NoDevice {
                detail: "injected NACK".into(),
            });
        }
        if kind == Kind::Normal && r.fail_next > 0 {
            r.fail_next -= 1;
            return Err(r.fail_with.clone());
        }
        Ok(())
    }

    fn with<T>(&self, f: impl FnOnce(&mut MockReactor) -> T) -> T {
        let mut w = self.world.lock().unwrap();
        f(w.reactors.get_mut(&self.slot).unwrap())
    }
}

impl SlotBackend for MockSlot {
    fn slot(&self) -> Slot {
        self.slot
    }
    fn probe(&mut self) -> Result<bool, BackendError> {
        match self.enter(Call::Probe, Kind::Probe) {
            Ok(()) => Ok(true),
            Err(BackendError::NoDevice { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }
    fn read_device_id(&mut self) -> Result<DeviceId, BackendError> {
        self.enter(Call::ReadId, Kind::Probe)?;
        self.with(|r| r.id_script.pop_front().or_else(|| r.id.clone())).ok_or(BackendError::Bus {
            detail: "IR thermometer NACK".into(),
        })
    }
    fn init(&mut self) -> Result<SlotInit, BackendError> {
        self.enter(Call::Init, Kind::Normal)?;
        self.with(|r| {
            if let Some(e) = r.init_fail.clone() {
                return Err(e);
            }
            r.inits += 1;
            r.power_lost = false;
            r.outputs.clear();
            r.pumps.clear();
            Ok(SlotInit {
                led_version: LedVersion::V1,
                led_version_guessed: false,
            })
        })
    }
    fn power_lost(&mut self) -> Result<bool, BackendError> {
        self.enter(Call::PowerLost, Kind::Normal)?;
        Ok(self.with(|r| r.power_lost))
    }
    fn set_output(&mut self, output: Output, level: f64) -> Result<(), BackendError> {
        self.enter(Call::SetOutput(output, level), Kind::Normal)?;
        if !(0.0..=1.0).contains(&level) {
            return Err(BackendError::InvalidArgument {
                detail: format!("{level}"),
            });
        }
        if level <= 0.0 && self.with(|r| r.refuse_off.contains(&Resource::Output(output))) {
            return Err(BackendError::Bus { detail: "injected: off-write refused".into() });
        }
        self.with(|r| r.outputs.insert(output, level));
        Ok(())
    }
    fn set_pump(&mut self, pump: PumpId, drive: PumpDrive) -> Result<(), BackendError> {
        self.enter(Call::SetPump(pump, drive), Kind::Normal)?;
        if drive == PumpDrive::Off && self.with(|r| r.refuse_off.contains(&Resource::Pump(pump))) {
            return Err(BackendError::Bus { detail: "injected: off-write refused".into() });
        }
        self.with(|r| r.pumps.insert(pump, drive));
        Ok(())
    }
    fn read_temperature(&mut self, sensor: TempSensor) -> Result<f64, BackendError> {
        self.enter(Call::ReadTemp(sensor), Kind::Normal)?;
        self.with(|r| match sensor {
            TempSensor::Internal => r.internal.clone(),
            TempSensor::External => r.external.clone(),
            TempSensor::Ir => r.ir_script.pop_front().unwrap_or_else(|| r.ir.clone()),
        })
    }
    fn read_spectrum(&mut self, shot: &SpectrumShot) -> Result<ShotResult, BackendError> {
        let lit = self.with(|r| {
            r.outputs
                .iter()
                .filter(|(_, v)| **v > 0.0)
                .map(|(o, v)| (*o, *v))
                .collect()
        });
        self.enter(Call::Spectrum(shot.bands.clone(), lit), Kind::Normal)?;
        if self.with(|r| r.spectrum_fail) {
            return Err(BackendError::Bus {
                detail: "AS7341 failed twice".into(),
            });
        }
        Ok(ShotResult {
            counts: shot.bands.iter().map(|b| 100 + *b as u16).collect(),
            saturated: false,
        })
    }
    fn emergency_off(&mut self) -> Result<(), BackendError> {
        let mut w = self.world.lock().unwrap();
        w.log.push((Instant::now(), self.slot, Call::EmergencyOff));
        if w.mux_broken {
            return Err(BackendError::Mux {
                detail: "mux".into(),
            });
        }
        let Some(r) = w.reactors.get_mut(&self.slot) else {
            return Err(BackendError::NoDevice {
                detail: "empty".into(),
            });
        };
        if r.jam && !r.emergency_ok {
            return Err(BackendError::BusJam {
                detail: "SDA held low".into(),
            });
        }
        for o in [Output::Heat, Output::Uv, Output::Stir] {
            r.outputs.insert(o, 0.0);
        }
        r.outputs.retain(|_, v| *v > 0.0);
        Ok(())
    }

    fn all_off(&mut self) -> Result<(), BackendError> {
        self.enter(Call::AllOff, Kind::Normal)?;
        self.with(|r| {
            r.outputs.clear();
            r.pumps.clear();
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub const ID0: &str = "49163623021729157794";
pub const ID1: &str = "12296622731729157794";

pub fn id(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

pub fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// Short timings for tests (all values within the validated envelope).
pub fn fast_config() -> HalConfig {
    let safety = SafetyConfig {
        interlock_read_interval: ms(100),
        powercycle_off_s: ms(300),
        min_lease: ms(50),
        ..Default::default()
    };
    HalConfig {
        safety,
        watchdog: WatchdogConfig {
            enabled: true,
            high: ms(10),
            low: ms(30),
            boot_wait: ms(100),
        },
        safety_tick: ms(20),
        executor_stuck_after: ms(600),
        bus_fault_after: ms(300),
        ..HalConfig::default()
    }
}

pub fn fast_options() -> HalCoreOptions {
    HalCoreOptions {
        jam_backoff: vec![ms(300), ms(600), ms(1200)],
        locked_read_window: Duration::from_secs(5),
        bus_recover_interval: ms(100),
        scan_confirm_delay: ms(50),
        ..HalCoreOptions::default()
    }
}

pub struct Rig {
    pub hal: HalCore<MockBackend>,
    pub be: MockBackend,
}

impl Rig {
    pub fn w(&self) -> MutexGuard<'_, World> {
        self.be.w()
    }
}

/// Starts a core with reactors in the given slots (8 slots served).
pub fn rig_with(reactors: Vec<(Slot, MockReactor)>, cfg: HalConfig, opts: HalCoreOptions) -> Rig {
    let clock = SystemClock::shared();
    let be = MockBackend::new(clock.clone(), Slot::ALL.to_vec());
    be.w().reactors.extend(reactors);
    let hal = HalCore::start(Arc::new(be.clone()), clock, cfg, opts).expect("start");
    Rig { hal, be }
}

pub fn rig(reactors: Vec<(Slot, MockReactor)>) -> Rig {
    rig_with(reactors, fast_config(), fast_options())
}

/// Polls `f` every 5 ms until it is true or `timeout` passes.
/// Whether `f` becomes true. `timeout` is what to expect; a loaded machine
/// gets at least 15 s, which costs time only if the test fails.
pub fn eventually(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let timeout = timeout.max(Duration::from_secs(15));
    let t0 = Instant::now();
    loop {
        if f() {
            return true;
        }
        if t0.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(ms(5));
    }
}

/// Runs a completion form and waits (real time, 10 s at most) for its
/// answer.
pub fn answer<T: Send + 'static>(start: impl FnOnce(Box<dyn FnOnce(T) + Send>)) -> T {
    let (tx, rx) = std::sync::mpsc::channel();
    start(Box::new(move |r| {
        let _ = tx.send(r);
    }));
    rx.recv_timeout(Duration::from_secs(10)).expect("no answer within 10 s")
}
