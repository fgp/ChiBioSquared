//! PCA9685 PWM chips: `0x60` on the reactor (LEDs, UV, stirrer, heater) and
//! `0x61` on the pump board (H-bridge inputs).
//!
//! Legacy `setPWM`, register for register:
//! * start-up (legacy: first use per chip): MODE1 `0x10` (sleep, all-call
//!   off) → `0x04 = 0xE6` (SUBADR3 off the multiplexer's `0x74`) → PRESCALE
//!   (`0x03` reactor ≈ 1526 Hz, `0x1E` pumps ≈ 200 Hz); the PWM write that
//!   follows wakes the chip (MODE1 `0x00`).
//! * every write: MODE1 `0x00`, ON_L `0`, ON_H `0`, OFF_L, OFF_H with
//!   `OFF = int(level × 4095.99)`; pumps repeat the four channel writes;
//!   the reactor chip reads OFF_L, OFF_H, ON_L, ON_H back and compares.
//!
//! The prescales are constants: no API can change the PWM frequency. The one
//! exception is [`set_prescale`], for the on-device diagnostics tool only
//! (`chibio-hal-diag pwm-sweep`, stuck-stirrer tests).

use chibio_api::ids::{Led, Output, PumpId};

use crate::bus::{Dev, OpError};

pub const REACTOR_ADDR: u8 = 0x60;
pub const PUMP_ADDR: u8 = 0x61;
/// ≈ 1526 Hz (legacy `0x03`).
pub const REACTOR_PRESCALE: u8 = 0x03;
/// ≈ 200 Hz (legacy `0x1e`; also the power-on default).
pub const PUMP_PRESCALE: u8 = 0x1e;

pub const REG_MODE1: u8 = 0x00;
pub const REG_SUBADR3: u8 = 0x04;
pub const REG_PRESCALE: u8 = 0xFE;
/// MODE1 at power-on: SLEEP | ALLCALL.
pub const MODE1_POWER_ON: u8 = 0x11;
const MODE1_SLEEP: u8 = 0x10;

/// One PWM channel, identified by its `LEDn_ON_L` register.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Channel {
    pub on_l: u8,
}

impl Channel {
    pub const fn on_h(self) -> u8 {
        self.on_l + 1
    }
    pub const fn off_l(self) -> u8 {
        self.on_l + 2
    }
    pub const fn off_h(self) -> u8 {
        self.on_l + 3
    }
}

/// The ALL_LED registers (`0xFA`–`0xFD`).
pub const ALL: Channel = Channel { on_l: 0xFA };

/// Reactor-chip channel of an output (legacy `sysItems`); `None` for the
/// laser (DAC).
pub fn output_channel(o: Output) -> Option<Channel> {
    let on_l = match o {
        Output::Stir => 0x06,
        Output::Heat => 0x3E,
        Output::Uv => 0x42,
        Output::Led(Led::A) => 0x0E,
        Output::Led(Led::B) => 0x16,
        Output::Led(Led::C) => 0x0A,
        Output::Led(Led::D) => 0x1A,
        Output::Led(Led::E) => 0x22,
        Output::Led(Led::F) => 0x1E,
        Output::Led(Led::G) => 0x12,
        Output::Led(Led::H) => 0x26,
        Output::Led(Led::I) => 0x2E,
        Output::Laser650 => return None,
    };
    Some(Channel { on_l })
}

/// Pump-board channels `(In1, In2)` of a pump (legacy `sysItems`).
pub fn pump_channels(p: PumpId) -> (Channel, Channel) {
    let base = 0x06 + 0x08 * (p.number() - 1);
    (Channel { on_l: base }, Channel { on_l: base + 4 })
}

/// `OFF` count of a level: `int(level × 4095.99)` (level already in [0, 1]).
pub fn off_count(level: f64) -> u16 {
    (level.clamp(0.0, 1.0) * 4095.99) as u16
}

/// Start-up: sleep with all-call off, SUBADR3 moved, prescale. The next
/// [`set_pwm`] wakes the chip.
pub fn startup(dev: &mut Dev<'_>, addr: u8, prescale: u8) -> Result<(), OpError> {
    dev.write8(addr, REG_MODE1, MODE1_SLEEP)?;
    dev.write8(addr, REG_SUBADR3, 0xE6)?;
    dev.write8(addr, REG_PRESCALE, prescale)?;
    Ok(())
}

/// **Diagnostics only** (`chibio-hal-diag pwm-sweep`): changes the PWM
/// frequency of a running chip. Sleep (keeping the sub-address set-up),
/// prescale, wake; the next [`set_pwm`] restarts the channels. Every channel
/// keeps its duty. `prescale` is clamped to the chip's 3..=255.
pub fn set_prescale(dev: &mut Dev<'_>, addr: u8, prescale: u8) -> Result<(), OpError> {
    dev.write8(addr, REG_MODE1, MODE1_SLEEP)?;
    dev.write8(addr, REG_PRESCALE, prescale.max(3))?;
    dev.write8(addr, REG_MODE1, 0x00)?;
    Ok(())
}

/// How [`set_pwm`] confirms the write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Confirm {
    /// Read OFF_L, OFF_H, ON_L, ON_H back and compare (reactor chip).
    ReadBack,
    /// Write the four channel registers twice, no read-back (pump board).
    Repeat,
}

/// Legacy `setPWM` (one attempt; the burst retries on failure).
pub fn set_pwm(dev: &mut Dev<'_>, addr: u8, ch: Channel, level: f64, confirm: Confirm) -> Result<(), OpError> {
    let off = off_count(level);
    let (lo, hi) = ((off & 0xFF) as u8, (off >> 8) as u8);
    dev.write8(addr, REG_MODE1, 0x00)?;
    let rounds = if confirm == Confirm::Repeat { 2 } else { 1 };
    for _ in 0..rounds {
        dev.write8(addr, ch.on_l, 0)?;
        dev.write8(addr, ch.on_h(), 0)?;
        dev.write8(addr, ch.off_l(), lo)?;
        dev.write8(addr, ch.off_h(), hi)?;
    }
    if confirm == Confirm::ReadBack {
        let got = [
            dev.read8(addr, ch.off_l())?,
            dev.read8(addr, ch.off_h())?,
            dev.read8(addr, ch.on_l)?,
            dev.read8(addr, ch.on_h())?,
        ];
        if got != [lo, hi, 0, 0] {
            return Err(OpError::Verify(format!(
                "PCA9685 0x{addr:02x} channel 0x{:02x}: read back OFF={:02x}{:02x} ON={:02x}{:02x}, expected OFF={hi:02x}{lo:02x} ON=0000",
                ch.on_l, got[1], got[0], got[3], got[2]
            )));
        }
    }
    Ok(())
}

/// Reads MODE1 and PRESCALE of the reactor chip and MODE1 of the pump chip:
/// `true` if either chip is back at its power-on state (SLEEP or ALLCALL set,
/// or the reactor prescale is not `0x03`), i.e. the reactor lost power since
/// its initialisation.
pub fn power_lost(dev: &mut Dev<'_>) -> Result<bool, OpError> {
    let mode1 = dev.read8(REACTOR_ADDR, REG_MODE1)?;
    let prescale = dev.read8(REACTOR_ADDR, REG_PRESCALE)?;
    let pump_mode1 = dev.read8(PUMP_ADDR, REG_MODE1)?;
    Ok(mode1 & MODE1_POWER_ON != 0 || prescale != REACTOR_PRESCALE || pump_mode1 & MODE1_POWER_ON != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_channels() {
        assert_eq!(off_count(0.0), 0);
        assert_eq!(off_count(0.5), 2047);
        assert_eq!(off_count(1.0), 4095);
        assert_eq!(off_count(0.1), 409);
        assert_eq!(pump_channels(PumpId::P1), (Channel { on_l: 0x06 }, Channel { on_l: 0x0A }));
        assert_eq!(pump_channels(PumpId::P4), (Channel { on_l: 0x1E }, Channel { on_l: 0x22 }));
        assert_eq!(output_channel(Output::Heat), Some(Channel { on_l: 0x3E }));
        assert_eq!(output_channel(Output::Laser650), None);
    }
}
