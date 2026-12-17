//! The shared I2C bus behind the multiplexer (TCA9548A-style at `0x74`):
//! bursts, retries, jam detection and multiplexer reset
//! (docs/hal.md, "Executor" and "Faults and recovery").
//!
//! # Bursts
//! All reactor traffic runs in **bursts** ([`Bus::burst`]): take the bus lock,
//! select the slot's channel (`write8(0x00, mask)`, legacy wire format),
//! verify it by reading the multiplexer back, run the transfers, deselect
//! (`write8(0x00, 0)`), release the lock. The lock is **never held across a
//! sleep** ([`crate::gpio::sleep`] panics if one is attempted); back-off
//! sleeps, chip timing waits and the reset pulse happen outside it.
//!
//! The legacy `I2CCom` made one burst per register access; a driver here may
//! group several accesses of one operation into one burst (an intended
//! difference: the device-level register sequence is unchanged, only the
//! number of select/deselect pairs differs).
//!
//! # Failure classification
//! | What failed | Class | Reaction |
//! |---|---|---|
//! | multiplexer write/read-back NACK or mismatch | mux, transient | back-off retries (10/20/40 ms), then one mux reset + attempt, then [`BackendError::Mux`] |
//! | multiplexer **write** times out (bus stuck with nothing selected) | mux | immediate mux reset + attempt, then `Mux` |
//! | a transfer **times out** after the slot was selected and verified (incl. the read-back and the deselect) | **jam of this slot** | no retry: mux reset (P8_15 low 100 ms, high 100 ms), verify the bus with no channel selected → [`BackendError::BusJam`]; still stuck → `Mux` |
//! | device NACK / other error / verification mismatch | device, transient | back-off retries; then `NoDevice` (NACK) or `Bus` |
//!
//! A jam needs a working multiplexer reset (control board V1.2+). Without it
//! the verification fails and the error is `Mux`, so the core escalates to a
//! global `BusFault` (which stops the watchdog and power-cycles every
//! reactor), as the plan requires.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chibio_api::backend::BackendError;
use chibio_api::hal::{BusHealth, BusState};
use chibio_api::ids::Slot;

use crate::gpio::{self, OutputPin, Sleeper};
use crate::i2c::{I2cBus, I2cError, I2cOp};

/// The multiplexer's address.
pub const MUX_ADDR: u8 = 0x74;

/// Timing of the bus layer. Defaults: the plan's back-off and the legacy
/// reset pulse.
#[derive(Clone, Debug)]
pub struct BusConfig {
    /// Sleeps between attempts of a failed burst (docs/hal.md, "Error classes").
    pub backoff: Vec<Duration>,
    /// Multiplexer RESET low time (legacy 0.1 s).
    pub reset_low: Duration,
    /// Wait after releasing RESET (legacy 0.1 s).
    pub reset_high: Duration,
    /// The bus counts as `Degraded` for this long after a mux error, reset or
    /// jam.
    pub degraded_for: Duration,
    /// Unusable for longer than this → `BusState::Fault` (`bus_fault_after`).
    pub fault_after: Duration,
    /// Once the watchdog has not been toggled for this long, the power may be
    /// off (as `POWER_DROP_AFTER` of the core): the bus is not used.
    pub power_drop_after: Duration,
    /// How long the bus stays unused after the power returned (the core
    /// waits longer, `boot_wait`).
    pub power_up: Duration,
    /// After that many failed recoveries in a row, the I2C driver is
    /// reloaded (and after as many more, again).
    pub reload_after: u32,
}

impl Default for BusConfig {
    fn default() -> Self {
        BusConfig {
            backoff: vec![Duration::from_millis(10), Duration::from_millis(20), Duration::from_millis(40)],
            reset_low: Duration::from_millis(100),
            reset_high: Duration::from_millis(100),
            degraded_for: Duration::from_secs(60),
            fault_after: Duration::from_secs(10),
            power_drop_after: Duration::from_millis(1500),
            power_up: Duration::from_millis(1500),
            reload_after: 5,
        }
    }
}

/// Retry policy of one burst.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Retry {
    /// 3 retries with the configured back-off.
    Standard,
    /// The presence probe: 3 attempts in total, no back-off, and NACKs are
    /// not counted as transient errors (an empty slot is normal). Legacy:
    /// three immediate tries of the internal thermometer.
    Probe,
    /// A single attempt (jams and mux problems are still handled).
    Once,
}

/// An error inside a burst closure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpError {
    I2c(I2cError),
    /// A read-back did not match (PCA9685 verification) or data is nonsense.
    Verify(String),
}

impl From<I2cError> for OpError {
    fn from(e: I2cError) -> Self {
        OpError::I2c(e)
    }
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::I2c(e) => e.fmt(f),
            OpError::Verify(s) => write!(f, "verification failed: {s}"),
        }
    }
}

/// Transfers to the chips of the selected slot, inside a burst.
pub struct Dev<'a> {
    i2c: &'a mut dyn I2cBus,
    slot: Slot,
}

impl Dev<'_> {
    pub fn slot(&self) -> Slot {
        self.slot
    }

    /// Legacy `write8(reg, value)`.
    pub fn write8(&mut self, addr: u8, reg: u8, value: u8) -> Result<(), I2cError> {
        debug_assert_ne!(addr, MUX_ADDR);
        self.i2c.exec(addr, I2cOp::WriteByteData(reg, value)).map(|_| ())
    }

    /// Legacy `readU8(reg)`.
    pub fn read8(&mut self, addr: u8, reg: u8) -> Result<u8, I2cError> {
        debug_assert_ne!(addr, MUX_ADDR);
        self.i2c.exec(addr, I2cOp::ReadByteData(reg)).map(|v| v as u8)
    }

    /// SMBus `read_word_data(reg)`: first wire byte in the low byte.
    pub fn read_word(&mut self, addr: u8, reg: u8) -> Result<u16, I2cError> {
        debug_assert_ne!(addr, MUX_ADDR);
        self.i2c.exec(addr, I2cOp::ReadWordData(reg))
    }
}

enum AttemptErr {
    Mux { detail: String, timeout: bool },
    /// The very first select of this process timed out.
    FirstSelect(String),
    Jam(String),
    Device(OpError),
}

struct Inner {
    i2c: Box<dyn I2cBus>,
    /// A slot was selected before (or at least tried).
    selected: bool,
    recovering: bool,
    /// The I2C driver is being reloaded (`i2c` is a [`NoBus`] meanwhile).
    reloading: bool,
    /// Failed recoveries in a row.
    failed_recoveries: u32,
}

/// What the watchdog toggling says about the power of the multiplexer and the
/// reactors. Nothing is known before the first toggle.
#[derive(Default)]
struct Power {
    last_toggle: Option<Instant>,
    /// Since when the power has been back after a gap.
    on_since: Option<Instant>,
}

#[derive(Default)]
struct Track {
    stats: BusStats,
    unusable_since: Option<Instant>,
    last_trouble: Option<Instant>,
    last_error: Option<String>,
}

/// Counters for diagnostics (a superset of [`BusHealth`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BusStats {
    pub bursts_ok: u64,
    /// Failed attempts (before retries), excluding probe NACKs.
    pub transient_errors: u64,
    /// Bursts that failed after all retries.
    pub failed_bursts: u64,
    /// Multiplexer resets (P8_15 pulses).
    pub mux_resets: u64,
    /// Jams detected (a slot held the bus).
    pub jams: u64,
    /// Failed multiplexer select/verify attempts.
    pub mux_errors: u64,
    /// Deselects that failed (non-timeout) after a successful burst.
    pub deselect_errors: u64,
    /// Times the I2C driver was reloaded.
    pub driver_reloads: u64,
}

/// The multiplexed bus. Shared (`Arc`) by all slot handles of a backend.
pub struct Bus {
    inner: Mutex<Inner>,
    ready: Condvar,
    reset_pin: Mutex<Box<dyn OutputPin>>,
    sleeper: Arc<dyn Sleeper>,
    track: Mutex<Track>,
    power: Mutex<Power>,
    cfg: BusConfig,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Clears the "holding the bus lock" flag when a burst ends (also on panic).
struct InBurst;

impl InBurst {
    fn enter() -> InBurst {
        gpio::set_in_burst(true);
        InBurst
    }
}

impl Drop for InBurst {
    fn drop(&mut self) {
        gpio::set_in_burst(false);
    }
}

impl Bus {
    /// Wraps a raw bus and the multiplexer RESET pin (driven high now).
    pub fn new(
        i2c: Box<dyn I2cBus>,
        mut reset_pin: Box<dyn OutputPin>,
        sleeper: Arc<dyn Sleeper>,
        cfg: BusConfig,
    ) -> std::io::Result<Bus> {
        reset_pin.set(true)?;
        Ok(Bus {
            inner: Mutex::new(Inner { i2c, selected: false, recovering: false, reloading: false, failed_recoveries: 0 }),
            ready: Condvar::new(),
            reset_pin: Mutex::new(reset_pin),
            sleeper,
            track: Mutex::new(Track::default()),
            power: Mutex::new(Power::default()),
            cfg,
        })
    }

    pub fn sleeper(&self) -> &dyn Sleeper {
        &*self.sleeper
    }

    /// Sleeps (outside any burst).
    pub fn sleep(&self, d: Duration) {
        gpio::sleep(&*self.sleeper, d);
    }

    /// The watchdog is being toggled (to be called before the pin goes high).
    pub fn note_watchdog_toggle(&self) {
        let now = Instant::now();
        let mut p = lock(&self.power);
        if p.last_toggle.is_some_and(|t| now - t > self.cfg.power_drop_after) {
            p.on_since = Some(now);
        }
        p.last_toggle = Some(now);
    }

    /// Why the bus must not be used now, if so: without power the multiplexer
    /// and the pull-ups are off, every transfer fails, and a transfer may
    /// crash the kernel's I2C driver.
    fn unpowered(&self) -> Option<&'static str> {
        let p = lock(&self.power);
        if p.last_toggle.is_some_and(|t| t.elapsed() > self.cfg.power_drop_after) {
            return Some("the power is off (watchdog not toggled)");
        }
        if p.on_since.is_some_and(|t| t.elapsed() < self.cfg.power_up) {
            return Some("the power has only just returned");
        }
        None
    }

    /// Takes the bus lock, waiting while a multiplexer reset is in progress.
    fn lock_ready(&self) -> MutexGuard<'_, Inner> {
        let mut g = lock(&self.inner);
        while g.recovering {
            g = self.ready.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g
    }

    /// Runs `f` as one burst on `slot` (select, verify, `f`, deselect) with
    /// the retry policy and failure classification described in the module
    /// docs. `f` may run several times (retries) and must not sleep.
    pub fn burst<T>(
        &self,
        slot: Slot,
        retry: Retry,
        mut f: impl FnMut(&mut Dev<'_>) -> Result<T, OpError>,
    ) -> Result<T, BackendError> {
        let backoff: Vec<Duration> = match retry {
            Retry::Standard => self.cfg.backoff.clone(),
            Retry::Probe => vec![Duration::ZERO; 2],
            Retry::Once => Vec::new(),
        };
        let mut attempt = 0usize;
        let mut reset_tried = false;
        loop {
            let err = match self.attempt(slot, &mut f) {
                Ok(v) => {
                    let mut t = lock(&self.track);
                    t.stats.bursts_ok += 1;
                    t.unusable_since = None;
                    return Ok(v);
                }
                Err(e) => e,
            };
            // Whatever failed while the power was off says nothing about the
            // bus or the slot.
            if let Some(why) = self.unpowered() {
                return Err(BackendError::BusJam { detail: format!("{slot}: {why}") });
            }
            match err {
                AttemptErr::Jam(detail) => {
                    self.note_transient(&detail, true);
                    return Err(self.handle_jam(slot, detail));
                }
                // Expected at every start, so retry without a multiplexer
                // reset and without reporting the bus as degraded. While the
                // power was off, the dead bus left the I2C controller in a
                // state (apparently a wrong idea of whether the bus is busy)
                // in which it cannot complete the next transfer. We cannot
                // reset the controller directly: the kernel offers no way to.
                // But its driver resets it when a transfer times out, so this
                // timeout is the reset, and the retry works. If the bus is
                // really broken, the retry times out too and is handled as
                // usual below.
                AttemptErr::FirstSelect(detail) => self.note_transient(&detail, false),
                AttemptErr::Mux { detail, timeout } => {
                    {
                        let mut t = lock(&self.track);
                        t.stats.mux_errors += 1;
                    }
                    self.note_transient(&detail, true);
                    if !timeout && attempt < backoff.len() {
                        self.sleep(backoff[attempt]);
                        attempt += 1;
                        continue;
                    }
                    if reset_tried {
                        return Err(self.fail_mux(detail));
                    }
                    reset_tried = true;
                    if let Err(e) = self.recover() {
                        return Err(self.fail_mux(format!("{detail}; {e}")));
                    }
                }
                AttemptErr::Device(e) => {
                    let nack = matches!(e, OpError::I2c(I2cError::Nack(_)));
                    if !(retry == Retry::Probe && nack) {
                        self.note_transient(&format!("{slot}: {e}"), false);
                    }
                    if attempt < backoff.len() {
                        if !backoff[attempt].is_zero() {
                            self.sleep(backoff[attempt]);
                        }
                        attempt += 1;
                        continue;
                    }
                    let detail = format!("{slot}: {e} (after {} attempts)", attempt + 1);
                    if !(retry == Retry::Probe && nack) {
                        // An empty slot is not a bus problem.
                        let mut t = lock(&self.track);
                        t.stats.failed_bursts += 1;
                        t.last_error = Some(detail.clone());
                    }
                    return Err(if nack { BackendError::NoDevice { detail } } else { BackendError::Bus { detail } });
                }
            }
        }
    }

    fn attempt<T>(&self, slot: Slot, f: &mut impl FnMut(&mut Dev<'_>) -> Result<T, OpError>) -> Result<T, AttemptErr> {
        let mut g = self.lock_ready();
        let first = !std::mem::replace(&mut g.selected, true);
        let _in = InBurst::enter();
        // With the lock held: the wait for it may have been long.
        let mut guarded = Guarded { bus: self, i2c: &mut *g.i2c };
        let i2c: &mut dyn I2cBus = &mut guarded;
        let mask = slot.mux_mask();
        if let Err(e) = i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, mask)) {
            let timeout = e.is_timeout();
            if timeout && first {
                return Err(AttemptErr::FirstSelect(format!("selecting {slot}: {e}")));
            }
            if !timeout {
                // Legacy: try to disconnect the multiplexer after a failed select.
                let _ = i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, 0x00));
            }
            return Err(AttemptErr::Mux { detail: format!("selecting {slot}: {e}"), timeout });
        }
        match i2c.exec(MUX_ADDR, I2cOp::ReadByte) {
            Err(e) if e.is_timeout() => {
                return Err(AttemptErr::Jam(format!("{slot}: multiplexer read-back after select: {e}")));
            }
            Err(e) => {
                let _ = i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, 0x00));
                return Err(AttemptErr::Mux { detail: format!("verifying {slot}: {e}"), timeout: false });
            }
            Ok(v) if v as u8 != mask => {
                let _ = i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, 0x00));
                return Err(AttemptErr::Mux {
                    detail: format!("multiplexer read back 0x{v:02x} instead of 0x{mask:02x} ({slot})"),
                    timeout: false,
                });
            }
            Ok(_) => {}
        }
        let res = f(&mut Dev { i2c: &mut *i2c, slot });
        if let Err(OpError::I2c(e)) = &res {
            if e.is_timeout() {
                // Don't touch the bus again; the jam handler resets the mux.
                return Err(AttemptErr::Jam(format!("{slot}: {e}")));
            }
        }
        let d = i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, 0x00));
        drop(_in);
        drop(g);
        match (res, d) {
            (_, Err(e)) if e.is_timeout() => Err(AttemptErr::Jam(format!("{slot}: deselect: {e}"))),
            (Ok(v), Err(e)) => {
                // The operation itself succeeded; the next select overwrites the mask.
                let mut t = lock(&self.track);
                t.stats.deselect_errors += 1;
                t.last_error = Some(format!("{slot}: deselect: {e}"));
                Ok(v)
            }
            (Ok(v), Ok(_)) => Ok(v),
            (Err(e), _) => Err(AttemptErr::Device(e)),
        }
    }

    fn note_transient(&self, detail: &str, trouble: bool) {
        let mut t = lock(&self.track);
        t.stats.transient_errors += 1;
        t.last_error = Some(detail.to_string());
        if trouble {
            t.last_trouble = Some(Instant::now());
        }
    }

    fn fail_mux(&self, detail: String) -> BackendError {
        let mut t = lock(&self.track);
        t.stats.failed_bursts += 1;
        t.last_error = Some(detail.clone());
        t.last_trouble = Some(Instant::now());
        t.unusable_since.get_or_insert_with(Instant::now);
        BackendError::Mux { detail }
    }

    fn handle_jam(&self, slot: Slot, detail: String) -> BackendError {
        lock(&self.track).stats.jams += 1;
        match self.recover() {
            Ok(()) => {
                let detail = format!("{detail}; multiplexer reset, bus free with no channel selected");
                let mut t = lock(&self.track);
                t.stats.failed_bursts += 1;
                t.last_error = Some(detail.clone());
                drop(t);
                tracing::warn!(%slot, "{detail}");
                BackendError::BusJam { detail }
            }
            Err(e) => {
                self.fail_mux(format!("{detail}; bus still unusable after multiplexer reset: {e}"))
            }
        }
    }

    /// Pulses the multiplexer RESET (low, wait, high, wait) and verifies that
    /// the bus works with no channel selected (`write8(0, 0)` + read-back 0).
    ///
    /// Other bursts wait during the reset (they cannot use the bus anyway),
    /// but the bus mutex itself is not held across the pulse's sleeps.
    pub fn recover(&self) -> Result<(), String> {
        self.try_recover(false)
    }

    /// As [`Bus::recover`], and after every `reload_after`-th failure in a
    /// row also reloads the I2C driver. That may take very long; other bursts
    /// fail at once meanwhile.
    pub fn recover_or_reload(&self) -> Result<(), String> {
        self.try_recover(true)
    }

    fn try_recover(&self, may_reload: bool) -> Result<(), String> {
        if let Some(why) = self.unpowered() {
            return Err(format!("not tried: {why}"));
        }
        {
            let mut g = self.lock_ready();
            if g.reloading {
                return Err(RELOADING.into());
            }
            g.recovering = true;
        }
        let pulse = {
            let mut pin = lock(&self.reset_pin);
            let low = pin.set(false);
            if low.is_ok() {
                gpio::sleep(&*self.sleeper, self.cfg.reset_low);
            }
            let high = pin.set(true);
            low.and(high).map_err(|e| format!("multiplexer RESET pin: {e}"))
        };
        if pulse.is_ok() {
            self.sleep(self.cfg.reset_high);
        }
        let verify = {
            let mut g = lock(&self.inner);
            let mut r = self.verify(&mut g);
            g.failed_recoveries = if r.is_ok() { 0 } else { g.failed_recoveries + 1 };
            let reload = may_reload && g.failed_recoveries >= self.cfg.reload_after;
            g.recovering = false;
            g.reloading = reload;
            if reload {
                {
                    let mut t = lock(&self.track);
                    t.stats.driver_reloads += 1;
                    t.unusable_since.get_or_insert_with(Instant::now);
                }
                tracing::error!(failed = g.failed_recoveries, "the bus stays unusable: reloading the I2C driver");
                let mut i2c = std::mem::replace(&mut g.i2c, Box::new(NoBus));
                self.ready.notify_all();
                drop(g);
                let reloaded = i2c.reload_driver();
                g = lock(&self.inner);
                g.i2c = i2c;
                g.reloading = false;
                g.failed_recoveries = 0;
                match reloaded {
                    Ok(()) => {
                        tracing::info!("I2C driver reloaded");
                        r = self.verify(&mut g);
                    }
                    Err(e) => tracing::error!(error = %e, "reloading the I2C driver failed"),
                }
            }
            drop(g);
            self.ready.notify_all();
            r
        };
        let mut t = lock(&self.track);
        t.stats.mux_resets += 1;
        t.last_trouble = Some(Instant::now());
        let r = pulse.and(verify);
        match &r {
            Ok(()) => t.unusable_since = None,
            Err(e) => {
                t.last_error = Some(e.clone());
                t.unusable_since.get_or_insert_with(Instant::now);
            }
        }
        r
    }

    /// Checks that the bus works with no channel selected.
    fn verify(&self, g: &mut Inner) -> Result<(), String> {
        let _in = InBurst::enter();
        let mut i2c = Guarded { bus: self, i2c: &mut *g.i2c };
        match i2c.exec(MUX_ADDR, I2cOp::WriteByteData(0x00, 0x00)).and_then(|_| i2c.exec(MUX_ADDR, I2cOp::ReadByte)) {
            Ok(0) => Ok(()),
            Ok(v) => Err(format!("multiplexer reads 0x{v:02x} after reset, expected 0")),
            Err(e) => Err(format!("no channel selected, but the bus fails: {e}")),
        }
    }

    /// Current health, no I/O.
    pub fn health(&self) -> BusHealth {
        let t = lock(&self.track);
        let now = Instant::now();
        let state = match (t.unusable_since, t.last_trouble) {
            (Some(since), _) if now.duration_since(since) > self.cfg.fault_after => BusState::Fault,
            (Some(_), _) => BusState::Degraded,
            (None, Some(lt)) if now.duration_since(lt) < self.cfg.degraded_for => BusState::Degraded,
            _ => BusState::Ok,
        };
        BusHealth {
            state,
            mux_resets: t.stats.mux_resets,
            transient_errors: t.stats.transient_errors,
            failed_bursts: t.stats.failed_bursts,
            unusable_for: t.unusable_since.map(|since| now.duration_since(since)),
            last_error: t.last_error.clone(),
        }
    }

    /// Diagnostic counters.
    pub fn stats(&self) -> BusStats {
        lock(&self.track).stats.clone()
    }
}

const RELOADING: &str = "the I2C driver is being reloaded";

/// Stands in for the raw bus while its driver is being reloaded.
struct NoBus;

impl I2cBus for NoBus {
    fn exec(&mut self, _addr: u8, _op: I2cOp) -> Result<u16, I2cError> {
        Err(I2cError::Timeout(RELOADING.into()))
    }
}

/// The raw bus, refusing every transfer while the power is off.
struct Guarded<'a> {
    bus: &'a Bus,
    i2c: &'a mut dyn I2cBus,
}

impl I2cBus for Guarded<'_> {
    fn exec(&mut self, addr: u8, op: I2cOp) -> Result<u16, I2cError> {
        match self.bus.unpowered() {
            Some(why) => Err(I2cError::Timeout(why.into())),
            None => self.i2c.exec(addr, op),
        }
    }
}
