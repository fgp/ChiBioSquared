//! The real backend: [`Backend`] / [`SlotBackend`] over the multiplexed bus
//! and the GPIOs (chibio_api::backend; docs/hal.md, "Backends and drivers").
//!
//! Construct it with [`RealBackend::open_linux`] on the device, or with
//! [`RealBackend::new`] over any [`I2cBus`] (e.g. [`crate::fake::FakeBus`]).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chibio_api::backend::{
    Backend, BackendError, PumpDrive, ShotResult, SlotBackend, SlotInit, SpectrumShot, TempSensor,
};
use chibio_api::hal::{BackendKind, BusHealth};
use chibio_api::ids::{DeviceId, Output, PumpId, Slot};

use crate::bus::{Bus, BusConfig, OpError, Retry};
use crate::drivers::pca9685::{self, Confirm};
use crate::drivers::{as7341, dac, leds, mcp9808, mlx90614};
use crate::gpio::{self, OutputPin, RealSleeper, Sleeper, SysfsPin};
use crate::i2c::{I2cBus, LinuxI2c};

/// Where the hardware is (defaults: the Chi.Bio control board on a
/// BeagleBone Black).
#[derive(Clone, Debug)]
pub struct LinuxConfig {
    pub i2c_dev: PathBuf,
    pub watchdog_gpio: u32,
    pub mux_reset_gpio: u32,
    pub latch_gpio: u32,
    pub bus: BusConfig,
}

impl Default for LinuxConfig {
    fn default() -> Self {
        LinuxConfig {
            i2c_dev: PathBuf::from("/dev/i2c-2"),
            watchdog_gpio: gpio::WATCHDOG_GPIO,
            mux_reset_gpio: gpio::MUX_RESET_GPIO,
            latch_gpio: gpio::LATCH_GPIO,
            bus: BusConfig::default(),
        }
    }
}

/// Legacy `toggleWatchdog`: high for 50 ms.
const WATCHDOG_HIGH: std::time::Duration = std::time::Duration::from_millis(50);

/// The real hardware backend.
pub struct RealBackend {
    bus: Arc<Bus>,
    watchdog: Mutex<Box<dyn OutputPin>>,
}

impl RealBackend {
    /// Opens `/dev/i2c-2` and sets up the GPIOs in the order of the legacy
    /// start-up: the watchdog pin is set up and toggled first; then the
    /// multiplexer RESET and the D-latch are each driven low (by the set-up)
    /// and then high. So every start also resets the multiplexer. The caller
    /// goes on toggling the watchdog. Does no I2C traffic.
    pub fn open_linux(cfg: LinuxConfig) -> std::io::Result<RealBackend> {
        let i2c = LinuxI2c::open(&cfg.i2c_dev)?;
        let mut watchdog = SysfsPin::setup(cfg.watchdog_gpio)?;
        watchdog.set(true)?;
        std::thread::sleep(WATCHDOG_HIGH);
        watchdog.set(false)?;
        let mut reset = SysfsPin::setup(cfg.mux_reset_gpio)?;
        reset.set(true)?;
        let mut latch = SysfsPin::setup(cfg.latch_gpio)?;
        latch.set(true)?;
        RealBackend::new(Box::new(i2c), Box::new(watchdog), Box::new(reset), Arc::new(RealSleeper), cfg.bus)
    }

    /// Builds a backend from parts (tests: `FakeBus` and fake pins).
    pub fn new(
        i2c: Box<dyn I2cBus>,
        watchdog: Box<dyn OutputPin>,
        mux_reset: Box<dyn OutputPin>,
        sleeper: Arc<dyn Sleeper>,
        cfg: BusConfig,
    ) -> std::io::Result<RealBackend> {
        let bus = Arc::new(Bus::new(i2c, mux_reset, sleeper, cfg)?);
        Ok(RealBackend { bus, watchdog: Mutex::new(watchdog) })
    }

    /// The shared bus (diagnostics).
    pub fn bus(&self) -> &Arc<Bus> {
        &self.bus
    }

    /// A slot handle (same as [`Backend::open_slot`], infallible).
    pub fn slot(&self, slot: Slot) -> RealSlot {
        RealSlot { bus: self.bus.clone(), slot }
    }
}

impl Backend for RealBackend {
    type Slot = RealSlot;

    fn kind(&self) -> BackendKind {
        BackendKind::Real
    }

    fn slots(&self) -> Vec<Slot> {
        Slot::ALL.to_vec()
    }

    fn open_slot(&self, slot: Slot) -> Result<RealSlot, BackendError> {
        Ok(self.slot(slot))
    }

    fn set_watchdog_pin(&self, high: bool) -> Result<(), BackendError> {
        if high {
            self.bus.note_watchdog_toggle();
        }
        let mut pin = self.watchdog.lock().unwrap_or_else(|e| e.into_inner());
        pin.set(high).map_err(|e| BackendError::Mux { detail: format!("watchdog pin: {e}") })
    }

    fn bus_health(&self) -> BusHealth {
        self.bus.health()
    }

    fn recover_bus(&self) -> Result<(), BackendError> {
        self.bus.recover_or_reload().map_err(|detail| BackendError::Mux { detail })
    }
}

/// One slot of the real backend.
pub struct RealSlot {
    bus: Arc<Bus>,
    slot: Slot,
}

fn invalid(detail: String) -> BackendError {
    BackendError::InvalidArgument { detail }
}

fn check_level(output: impl std::fmt::Display, level: f64) -> Result<(), BackendError> {
    if level.is_finite() && (0.0..=1.0).contains(&level) {
        Ok(())
    } else {
        Err(invalid(format!("{output}: level {level} outside [0, 1]")))
    }
}

impl RealSlot {
    fn burst<T>(
        &self,
        retry: Retry,
        f: impl FnMut(&mut crate::bus::Dev<'_>) -> Result<T, OpError>,
    ) -> Result<T, BackendError> {
        self.bus.burst(self.slot, retry, f)
    }

    /// Legacy `turnEverythingOff` (optionally with the PCA9685 start-up, as
    /// on the legacy first use): DAC 0; reactor PCA9685 all-call 0 (read
    /// back); pump PCA9685 all-call 0 (repeated); stirrer, heater, UV 0 (read
    /// back). Every step is attempted; the first error is returned.
    fn off_sequence(&mut self, startup: bool) -> Result<(), BackendError> {
        type Step = Box<dyn FnMut(&mut crate::bus::Dev<'_>) -> Result<(), OpError>>;
        let mut steps: Vec<Step> = vec![
            Box::new(|d| Ok(dac::zero(d)?)),
            Box::new(move |d| {
                if startup {
                    pca9685::startup(d, pca9685::REACTOR_ADDR, pca9685::REACTOR_PRESCALE)?;
                }
                pca9685::set_pwm(d, pca9685::REACTOR_ADDR, pca9685::ALL, 0.0, Confirm::ReadBack)
            }),
            Box::new(move |d| {
                if startup {
                    pca9685::startup(d, pca9685::PUMP_ADDR, pca9685::PUMP_PRESCALE)?;
                }
                pca9685::set_pwm(d, pca9685::PUMP_ADDR, pca9685::ALL, 0.0, Confirm::Repeat)
            }),
        ];
        for o in [Output::Stir, Output::Heat, Output::Uv] {
            let ch = pca9685::output_channel(o).expect("PWM output");
            steps.push(Box::new(move |d| pca9685::set_pwm(d, pca9685::REACTOR_ADDR, ch, 0.0, Confirm::ReadBack)));
        }
        let mut first: Option<BackendError> = None;
        for step in &mut steps {
            if let Err(e) = self.burst(Retry::Standard, step) {
                // Stop on bus-level errors: a jammed slot must not be selected again.
                let fatal = matches!(e, BackendError::BusJam { .. } | BackendError::Mux { .. });
                first.get_or_insert(e);
                if fatal {
                    break;
                }
            }
        }
        match first {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Minimal emergency stop for a slot that may be jamming the bus with its
    /// heater or UV on: **one** burst, a single attempt (no retries), reactor
    /// PCA9685 heater, UV and ALL_LED channels to 0 (ON and OFF registers),
    /// no read-back. Used as `SlotBackend::emergency_off` (called once by
    /// the core after a jam with HEAT/UV possibly on, followed by
    /// `recover_bus`). A jam
    /// during this burst is still handled (mux reset) and reported.
    pub fn emergency_off(&mut self) -> Result<(), BackendError> {
        let chans = [
            pca9685::output_channel(Output::Heat).expect("PWM"),
            pca9685::output_channel(Output::Uv).expect("PWM"),
            pca9685::ALL,
        ];
        self.burst(Retry::Once, |d| {
            for ch in chans {
                for reg in [ch.on_l, ch.on_h(), ch.off_l(), ch.off_h()] {
                    d.write8(pca9685::REACTOR_ADDR, reg, 0)?;
                }
            }
            Ok(())
        })
    }

    /// One LED probe of the version detection: `(baseline, lit)`.
    fn led_probe(&mut self, led: Output) -> Result<(u16, u16), BackendError> {
        let shot = leds::detection_shot();
        let base = as7341::measure(&self.bus, self.slot, &shot)?.counts[0];
        self.set_output(led, leds::PROBE_LEVEL)?;
        let lit = as7341::measure(&self.bus, self.slot, &shot);
        let off = self.set_output(led, 0.0);
        let lit = lit?.counts[0];
        off?;
        Ok((base, lit))
    }

    fn detect_leds(&mut self) -> Result<SlotInit, BackendError> {
        let mut present = [false; 2];
        for (i, (led, _)) in leds::PROBES.iter().enumerate() {
            let (base, lit) = self.led_probe(*led)?;
            tracing::debug!(slot = %self.slot, %led, base, lit, "LED version probe");
            present[i] = leds::responds(base, lit);
        }
        let (led_version, led_version_guessed) = leds::decide(present[0], present[1]);
        Ok(SlotInit { led_version, led_version_guessed })
    }
}

impl RealSlot {
    /// **Diagnostics only** (`chibio-hal-diag pwm-sweep`, never through the
    /// HAL): sets the prescale of the reactor PCA9685, i.e. the PWM frequency
    /// of every reactor output (≈ 25 MHz / (4096 × (prescale + 1)); legacy
    /// `0x03` ≈ 1526 Hz). [`SlotBackend::init`] restores the legacy prescale;
    /// until then [`SlotBackend::power_lost`] reports a power loss.
    pub fn diag_set_reactor_prescale(&mut self, prescale: u8) -> Result<(), BackendError> {
        self.burst(Retry::Standard, |d| pca9685::set_prescale(d, pca9685::REACTOR_ADDR, prescale))
    }
}

impl SlotBackend for RealSlot {
    fn slot(&self) -> Slot {
        self.slot
    }

    fn emergency_off(&mut self) -> Result<(), BackendError> {
        // The inherent single-burst implementation above.
        RealSlot::emergency_off(self)
    }

    fn probe(&mut self) -> Result<bool, BackendError> {
        match self.burst(Retry::Probe, |d| Ok(mcp9808::read_raw(d, mcp9808::INTERNAL_ADDR)?)) {
            Ok(_) => Ok(true),
            Err(BackendError::NoDevice { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn read_device_id(&mut self) -> Result<DeviceId, BackendError> {
        self.burst(Retry::Standard, mlx90614::read_id)
    }

    fn init(&mut self) -> Result<SlotInit, BackendError> {
        self.off_sequence(true)?;
        match self.detect_leds() {
            Ok(r) => Ok(r),
            Err(e) => {
                if !matches!(e, BackendError::BusJam { .. } | BackendError::Mux { .. }) {
                    let _ = self.off_sequence(false);
                }
                Err(e)
            }
        }
    }

    fn power_lost(&mut self) -> Result<bool, BackendError> {
        self.burst(Retry::Standard, pca9685::power_lost)
    }

    fn set_output(&mut self, output: Output, level: f64) -> Result<(), BackendError> {
        check_level(output, level)?;
        match pca9685::output_channel(output) {
            None => self.burst(Retry::Standard, |d| Ok(dac::set_laser(d, level)?)),
            Some(ch) => self.burst(Retry::Standard, |d| {
                pca9685::set_pwm(d, pca9685::REACTOR_ADDR, ch, level, Confirm::ReadBack)
            }),
        }
    }

    fn set_pump(&mut self, pump: PumpId, drive: PumpDrive) -> Result<(), BackendError> {
        let (in1, in2) = pca9685::pump_channels(pump);
        // Legacy PumpModulation: off = In1 0, In2 0, In1 0, In2 0;
        // forward = In1 1, In2 0; reverse = In1 0, In2 1.
        let steps: &[(pca9685::Channel, f64)] = match drive {
            PumpDrive::Off => &[(in1, 0.0), (in2, 0.0), (in1, 0.0), (in2, 0.0)],
            PumpDrive::Forward => &[(in1, 1.0), (in2, 0.0)],
            PumpDrive::Reverse => &[(in1, 0.0), (in2, 1.0)],
        };
        self.burst(Retry::Standard, |d| {
            for &(ch, level) in steps {
                pca9685::set_pwm(d, pca9685::PUMP_ADDR, ch, level, Confirm::Repeat)?;
            }
            Ok(())
        })
    }

    fn read_temperature(&mut self, sensor: TempSensor) -> Result<f64, BackendError> {
        match sensor {
            TempSensor::Internal => self
                .burst(Retry::Standard, |d| Ok(mcp9808::read_raw(d, mcp9808::INTERNAL_ADDR)?))
                .map(mcp9808::decode),
            TempSensor::External => self
                .burst(Retry::Standard, |d| Ok(mcp9808::read_raw(d, mcp9808::EXTERNAL_ADDR)?))
                .map(mcp9808::decode),
            TempSensor::Ir => self
                .burst(Retry::Standard, mlx90614::read_temperature_raw)
                .map(mlx90614::decode_temperature),
        }
    }

    fn read_spectrum(&mut self, shot: &SpectrumShot) -> Result<ShotResult, BackendError> {
        as7341::measure(&self.bus, self.slot, shot)
    }

    fn all_off(&mut self) -> Result<(), BackendError> {
        self.off_sequence(false)
    }
}
