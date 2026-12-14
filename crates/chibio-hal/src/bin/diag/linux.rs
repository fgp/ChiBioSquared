//! `chibio-hal-diag`: on-device diagnostics of the real backend.
//!
//! Every subcommand:
//! * refuses to run while the legacy `app.py` is running,
//! * takes the hardware lock `/tmp/chibio-hw.lock` (waits up to 10 min),
//! * toggles the watchdog (legacy 50 ms high / 150 ms low) and waits 3 s
//!   before touching I2C,
//! * switches every output off at the end and on error, then stops the
//!   watchdog (the reactors lose power: the safe state).
//!
//! Subcommands: `probe` (read-only, repeatable), `outputs` (LEDs, laser,
//! stirrer, pumps, short heater pulses with an IR cut-off), `stress`
//! (interleaved operations on several slots from one thread per slot), `jam`
//! (stop the watchdog deliberately, observe, resume and recover), `pwm-sweep`
//! (stuck-stirrer test: the stirrer at a fixed duty through every PWM
//! prescale of the reactor chip, with checks whether the bar turns; the one
//! place that changes a PWM frequency, restored to the legacy `0x03` at the
//! end and before every check).
//!
//! Safety limits are hard-coded here (CLAUDE.md): stirrer 0.5 with the legacy
//! spin-up, pumps ≤ 2 s, heater pulses ≤ 1 s at ≤ 0.3 duty with the IR
//! temperature monitored, never above 35 °C.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chibio_api::backend::{Backend, BackendError, PumpDrive, SlotBackend, SpectrumShot, TempSensor};
use chibio_api::ids::{Band, Led, Output, PumpId, Slot};
use chibio_hal::{LinuxConfig, RealBackend, RealSlot};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Chi.Bio real-backend diagnostics (holds the hardware lock, drives the watchdog)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Slots to use (default: all for probe, M0 for the others).
    #[arg(long, value_delimiter = ',', global = true)]
    slots: Vec<Slot>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Read-only: probe, ID, temperatures, a dark spectrum; repeated.
    Probe {
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        /// Also run init() (PCA9685 set-up, all off, LED detection with
        /// LEDG/LEDH at 0.1 for ≈ 0.25 s each).
        #[arg(long)]
        init: bool,
    },
    /// Exercise outputs within the legacy envelope (see module docs).
    Outputs {
        /// Include heater pulses.
        #[arg(long)]
        heat: bool,
        /// Include pumps.
        #[arg(long)]
        pumps: bool,
        /// Include the stirrer.
        #[arg(long)]
        stir: bool,
    },
    /// Interleaved temperature reads and PWM writes, one thread per slot.
    Stress {
        #[arg(long, default_value_t = 2000)]
        iterations: u32,
    },
    /// Stop toggling the watchdog for `--off-secs`, keep operating, then
    /// resume and recover.
    Jam {
        #[arg(long, default_value_t = 5.0)]
        off_secs: f64,
    },
    /// Stuck-stirrer test (docs/measurements/stuck-stirrer/): on the first
    /// `--slots` entry, the stirrer at `--level` for `--each-s` at every
    /// reactor prescale from `--from` to `--to` (everything else off), and
    /// every `--check-every` prescales a check at the legacy prescale
    /// (spin-up, 0.9, two laser OD shots; the bar turns if the OD reading
    /// drops below 0.8 × the reading with the stirrer off). Stops at the
    /// first check that sees the bar turn.
    PwmSweep {
        #[arg(long, default_value_t = 3)]
        from: u8,
        #[arg(long, default_value_t = 255)]
        to: u8,
        #[arg(long, default_value_t = 0.5)]
        level: f64,
        #[arg(long, default_value_t = 5.0)]
        each_s: f64,
        #[arg(long, default_value_t = 10)]
        check_every: u32,
    },
    /// Run `HalCore<RealBackend>` (the core drives the
    /// watchdog): scan, temperatures, leases, a laser measurement, stirrer
    /// spin-up, a 1 s pump run, a heater pulse with a 1 s TTL, envelope
    /// rejections, on the first `--slots` entry (default M0).
    Core,
    /// Verify `emergency_off` electrically on each given slot (default M0): init, LEDA
    /// 0.1 and a ≈ 30 ms heater pulse at 0.1 (only with IR ≤ 33 °C), then the
    /// single-burst emergency off and a read-back of the PWM registers.
    EmergencyOff,
}

// ---------------------------------------------------------------------------
// Lock, legacy check, watchdog
use chibio_hal::hwlock::{self, HW_LOCK_PATH, legacy_running};

fn hardware_lock() -> Result<hwlock::HwLock> {
    eprintln!("taking {HW_LOCK_PATH} (waiting up to 10 min) ...");
    hwlock::HwLock::acquire_wait(std::path::Path::new(HW_LOCK_PATH), Duration::from_secs(600)).context("hardware lock")
}


struct Watchdog {
    run: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    kicks: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl Watchdog {
    fn start(be: Arc<RealBackend>) -> Watchdog {
        let run = Arc::new(AtomicBool::new(true));
        let stop = Arc::new(AtomicBool::new(false));
        let kicks = Arc::new(AtomicU64::new(0));
        let (r, s, k) = (run.clone(), stop.clone(), kicks.clone());
        let thread = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                if r.load(Ordering::Relaxed) {
                    let _ = be.set_watchdog_pin(true);
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = be.set_watchdog_pin(false);
                    k.fetch_add(1, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(150));
                } else {
                    let _ = be.set_watchdog_pin(false);
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let _ = be.set_watchdog_pin(false);
        });
        Watchdog { run, stop, kicks, thread: Some(thread) }
    }

    fn pause(&self, paused: bool) {
        self.run.store(!paused, Ordering::Relaxed);
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OpStat {
    n: u64,
    errors: BTreeMap<String, u64>,
    total: Duration,
    max: Duration,
}

#[derive(Default, Clone)]
struct Stats(Arc<Mutex<BTreeMap<String, OpStat>>>);

impl Stats {
    fn time<T>(&self, name: &str, f: impl FnOnce() -> Result<T, BackendError>) -> Result<T, BackendError> {
        let t0 = Instant::now();
        let r = f();
        let dt = t0.elapsed();
        let mut m = self.0.lock().unwrap();
        let s = m.entry(name.to_string()).or_default();
        s.n += 1;
        s.total += dt;
        s.max = s.max.max(dt);
        if let Err(e) = &r {
            let kind = format!("{e:?}").split_whitespace().next().unwrap_or("?").to_string();
            *s.errors.entry(kind).or_default() += 1;
            eprintln!("  {name}: ERROR {e}");
        }
        r
    }

    fn print(&self) {
        println!("{:<28} {:>7} {:>8} {:>9} {:>9}  errors", "operation", "n", "errors", "avg ms", "max ms");
        for (k, s) in self.0.lock().unwrap().iter() {
            let errs: u64 = s.errors.values().sum();
            println!(
                "{:<28} {:>7} {:>8} {:>9.2} {:>9.2}  {:?}",
                k,
                s.n,
                errs,
                s.total.as_secs_f64() * 1000.0 / s.n.max(1) as f64,
                s.max.as_secs_f64() * 1000.0,
                s.errors
            );
        }
    }
}

// ---------------------------------------------------------------------------

pub fn main() -> Result<()> {
    let cli = Cli::parse();
    if legacy_running() {
        bail!("the legacy app.py is running: stop it first (systemctl stop chibio-legacy)");
    }
    let _lock = hardware_lock()?;
    let be = Arc::new(RealBackend::open_linux(LinuxConfig::default()).context("opening the hardware")?);
    if matches!(cli.cmd, Cmd::Core) {
        let slot = cli.slots.first().copied().unwrap_or(Slot::M0);
        return core_test(be, slot);
    }
    let wd = Watchdog::start(be.clone());
    println!("watchdog toggling; waiting 3 s for the reactors to power up");
    std::thread::sleep(Duration::from_secs(3));

    let default_slots = match cli.cmd {
        Cmd::Probe { .. } => Slot::ALL.to_vec(),
        _ => vec![Slot::M0],
    };
    let slots = if cli.slots.is_empty() { default_slots } else { cli.slots.clone() };
    let stats = Stats::default();
    let result = match cli.cmd {
        Cmd::Probe { repeat, init } => probe(&be, &slots, repeat, init, &stats),
        Cmd::Outputs { heat, pumps, stir } => outputs(&be, &slots, heat, pumps, stir, &stats),
        Cmd::Stress { iterations } => stress(&be, &slots, iterations, &stats, &wd),
        Cmd::Jam { off_secs } => jam(&be, &slots, off_secs, &stats, &wd),
        Cmd::EmergencyOff => emergency_off(&be, &slots),
        Cmd::PwmSweep { from, to, level, each_s, check_every } => {
            pwm_sweep(&be, slots[0], from, to, level, each_s, check_every, &stats)
        }
        Cmd::Core => unreachable!(),
    };
    // Everything off, always.
    for &s in &slots {
        let mut h = be.slot(s);
        if let Ok(true) = h.probe() {
            if let Err(e) = h.all_off() {
                eprintln!("all_off({s}) failed: {e}");
            }
        }
    }
    println!("--- per-operation statistics");
    stats.print();
    println!("--- bus: {:?}", be.bus().stats());
    println!("--- health: {:?}", be.bus_health());
    println!("--- watchdog kicks: {}", wd.kicks.load(Ordering::Relaxed));
    drop(wd);
    result
}

fn probe(be: &RealBackend, slots: &[Slot], repeat: u32, init: bool, st: &Stats) -> Result<()> {
    for rep in 0..repeat {
        for &slot in slots {
            let mut h = be.slot(slot);
            let Ok(present) = st.time("probe", || h.probe()) else { continue };
            if !present {
                if rep == 0 {
                    println!("{slot}: empty");
                }
                continue;
            }
            let id = st.time("read_device_id", || h.read_device_id());
            if init && rep == 0 {
                if let Ok(r) = st.time("init", || h.init()) {
                    println!("{slot}: init {r:?}");
                }
            }
            let ti = st.time("temp_internal", || h.read_temperature(TempSensor::Internal));
            let te = st.time("temp_external", || h.read_temperature(TempSensor::External));
            let tir = st.time("temp_ir", || h.read_temperature(TempSensor::Ir));
            let pl = st.time("power_lost", || h.power_lost());
            let spec = if rep % 10 == 0 {
                let a = st.time("spectrum_dark_6", || {
                    h.read_spectrum(&SpectrumShot { bands: Band::ALL[..6].to_vec(), gain: 10, steps: 100 })
                });
                let b = st.time("spectrum_dark_5", || {
                    h.read_spectrum(&SpectrumShot { bands: Band::ALL[6..].to_vec(), gain: 10, steps: 100 })
                });
                format!("{:?} {:?}", a.map(|r| r.counts), b.map(|r| r.counts))
            } else {
                String::new()
            };
            if rep == 0 || rep + 1 == repeat {
                println!(
                    "[{rep}] {slot}: id={} int={:?} ext={:?} ir={:?} power_lost={:?} {spec}",
                    id.map(|d| d.to_string()).unwrap_or_else(|e| format!("ERR {e}")),
                    ti,
                    te,
                    tir,
                    pl
                );
            }
        }
    }
    Ok(())
}

fn ir(h: &mut RealSlot, st: &Stats) -> Result<f64> {
    let t = st.time("temp_ir", || h.read_temperature(TempSensor::Ir))?;
    if !(5.0..=40.0).contains(&t) {
        bail!("implausible IR temperature {t}");
    }
    Ok(t)
}

#[allow(clippy::too_many_arguments)]
fn pwm_sweep(
    be: &RealBackend,
    slot: Slot,
    from: u8,
    to: u8,
    level: f64,
    each_s: f64,
    check_every: u32,
    st: &Stats,
) -> Result<()> {
    if !(0.0..=1.0).contains(&level) || !(0.5..=20.0).contains(&each_s) || from < 3 || to < from {
        bail!("level in [0, 1], each-s in [0.5, 20], 3 <= from <= to");
    }
    let mut h = be.slot(slot);
    if !st.time("probe", || h.probe())? {
        bail!("{slot}: empty");
    }
    println!("{slot}: id {}", st.time("read_device_id", || h.read_device_id())?);
    println!("{slot}: init {:?}", st.time("init", || h.init())?);
    let r = sweep_inner(&mut h, slot, from, to, level, each_s, check_every, st);
    // Always back to the legacy PWM frequency, everything off.
    let back = st.time("prescale", || h.diag_set_reactor_prescale(0x03));
    let off = st.time("all_off", || h.all_off());
    println!("{slot}: prescale back to 0x03: {back:?}, all off: {off:?}");
    r
}

#[allow(clippy::too_many_arguments)]
fn sweep_inner(
    h: &mut RealSlot,
    slot: Slot,
    from: u8,
    to: u8,
    level: f64,
    each_s: f64,
    check_every: u32,
    st: &Stats,
) -> Result<()> {
    // Laser as in the legacy OD measurement: 0.5, CLEAR, gain 1, 255 steps.
    let od_shot = SpectrumShot { bands: vec![Band::Clear], gain: 1, steps: 255 };
    let od = |h: &mut RealSlot| -> Result<f64> {
        st.time("set_output", || h.set_output(Output::Laser650, 0.5))?;
        let mut sum = 0.0;
        for _ in 0..2 {
            sum += st.time("spectrum", || h.read_spectrum(&od_shot))?.counts[0] as f64;
        }
        st.time("set_output", || h.set_output(Output::Laser650, 0.0))?;
        Ok(sum / 2.0)
    };
    std::thread::sleep(Duration::from_secs(3));
    let base = od(h)?;
    println!("{slot}: OD reading with the stirrer off: {base:.0}");
    let check = |h: &mut RealSlot, after: &str| -> Result<bool> {
        st.time("prescale", || h.diag_set_reactor_prescale(0x03))?;
        st.time("set_output", || h.set_output(Output::Stir, 1.0))?;
        std::thread::sleep(Duration::from_millis(1500));
        st.time("set_output", || h.set_output(Output::Stir, 0.9))?;
        std::thread::sleep(Duration::from_secs(4));
        let m = od(h)?;
        st.time("set_output", || h.set_output(Output::Stir, 0.0))?;
        let turns = m < 0.8 * base;
        println!("{slot}: check after {after}: OD reading at 0.9 {m:.0} ({:.2} of off): {}", m / base, if turns { "TURNS" } else { "still" });
        std::thread::sleep(Duration::from_secs(2));
        Ok(turns)
    };
    if check(h, "nothing")? {
        return Ok(());
    }
    let mut since = 0;
    for p in from..=to {
        let hz = 25e6 / (4096.0 * (p as f64 + 1.0));
        println!("{slot}: prescale {p} ({hz:.1} Hz), stirrer {level} for {each_s} s");
        // Only the stirrer may run at an odd PWM frequency: every other output
        // of the reactor chip off (read back) before the change. The laser
        // (DAC) and the pumps (their own chip) are not affected, and off too.
        others_off(h, st)?;
        st.time("prescale", || h.diag_set_reactor_prescale(p))?;
        st.time("set_output", || h.set_output(Output::Stir, level))?;
        std::thread::sleep(Duration::from_secs_f64(each_s));
        st.time("set_output", || h.set_output(Output::Stir, 0.0))?;
        since += 1;
        if (since >= check_every || p == to) && check(h, &format!("prescale {p}"))? {
            return Ok(());
        }
        if since >= check_every {
            since = 0;
        }
    }
    println!("{slot}: still stuck after the whole sweep");
    Ok(())
}

/// Every output but the stirrer off: heater, UV, the LEDs (reactor chip, read
/// back), the laser and the pumps.
fn others_off(h: &mut RealSlot, st: &Stats) -> Result<()> {
    let mut outs = vec![Output::Heat, Output::Uv, Output::Laser650];
    outs.extend(Led::ALL.iter().map(|&l| Output::Led(l)));
    for o in outs {
        st.time("set_output", || h.set_output(o, 0.0))?;
    }
    for p in PumpId::ALL {
        st.time("set_pump", || h.set_pump(p, PumpDrive::Off))?;
    }
    Ok(())
}

fn outputs(be: &RealBackend, slots: &[Slot], heat: bool, pumps: bool, stir: bool, st: &Stats) -> Result<()> {
    for &slot in slots {
        let mut h = be.slot(slot);
        if !st.time("probe", || h.probe())? {
            println!("{slot}: empty, skipped");
            continue;
        }
        println!("{slot}: id {}", st.time("read_device_id", || h.read_device_id())?);
        println!("{slot}: init {:?}", st.time("init", || h.init())?);
        // LEDs at 0.1, each with a spectrum shot (read-back verified on every write).
        let shot = SpectrumShot { bands: Band::ALL[..6].to_vec(), gain: 4, steps: 50 };
        let dark = st.time("spectrum", || h.read_spectrum(&shot))?;
        println!("{slot}: dark {:?}", dark.counts);
        for led in Led::ALL {
            st.time("set_output", || h.set_output(Output::Led(led), 0.1))?;
            let r = st.time("spectrum", || h.read_spectrum(&shot));
            st.time("set_output", || h.set_output(Output::Led(led), 0.0))?;
            println!("{slot}: LED{} @0.1 {:?}", led.letter(), r?.counts);
        }
        st.time("set_output", || h.set_output(Output::Uv, 0.0))?;
        // Laser as in the legacy OD measurement: 0.5, CLEAR, gain 1, 255 steps.
        let od = SpectrumShot { bands: vec![Band::Clear, Band::Nm670], gain: 1, steps: 255 };
        let d = st.time("spectrum", || h.read_spectrum(&od))?;
        st.time("set_output", || h.set_output(Output::Laser650, 0.5))?;
        let l = st.time("spectrum", || h.read_spectrum(&od));
        st.time("set_output", || h.set_output(Output::Laser650, 0.0))?;
        println!("{slot}: laser 0.5: dark {:?} lit {:?}", d.counts, l?.counts);

        if stir {
            // Legacy spin-up for target 0.5: 1.0 for 1.5 s, 0.5 for 0.75 s, then 0.5.
            println!("{slot}: stirrer spin-up to 0.5");
            st.time("set_output", || h.set_output(Output::Stir, 1.0))?;
            std::thread::sleep(Duration::from_millis(1500));
            st.time("set_output", || h.set_output(Output::Stir, 0.5))?;
            std::thread::sleep(Duration::from_millis(750));
            st.time("set_output", || h.set_output(Output::Stir, 0.5))?;
            std::thread::sleep(Duration::from_secs(3));
            st.time("set_output", || h.set_output(Output::Stir, 0.0))?;
        }
        if pumps {
            for p in PumpId::ALL {
                for drive in [PumpDrive::Forward, PumpDrive::Reverse] {
                    println!("{slot}: {p} {drive:?} for 1 s");
                    let r = st.time("set_pump", || h.set_pump(p, drive));
                    std::thread::sleep(Duration::from_secs(1));
                    st.time("set_pump", || h.set_pump(p, PumpDrive::Off))?;
                    r?;
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        }
        if heat {
            heater_pulses(&mut h, st)?;
        }
        st.time("all_off", || h.all_off())?;
    }
    Ok(())
}

/// ≤ 1 s pulses at 0.3 duty, IR read every 100 ms during the pulse, hard
/// cut-off: IR > 35 °C, a rise > 1 °C in one pulse, a failed or implausible
/// read. The heater is switched off after every pulse, on every error path.
fn heater_pulses(h: &mut RealSlot, st: &Stats) -> Result<()> {
    const DUTY: f64 = 0.3;
    const CUTOFF_C: f64 = 35.0;
    let slot = h.slot();
    let start = ir(h, st)?;
    println!("{slot}: heater test, IR {start:.2} °C");
    if start > 33.0 {
        bail!("IR {start} °C already near the 35 °C limit: no heating");
    }
    for pulse in 0..3 {
        let before = ir(h, st)?;
        let t0 = Instant::now();
        let mut peak = before;
        let on = st.time("set_output", || h.set_output(Output::Heat, DUTY));
        let mut fault: Option<String> = on.err().map(|e| e.to_string());
        while fault.is_none() && t0.elapsed() < Duration::from_millis(900) {
            std::thread::sleep(Duration::from_millis(100));
            match ir(h, st) {
                Ok(t) => {
                    peak = peak.max(t);
                    if t > CUTOFF_C || t - before > 1.0 {
                        fault = Some(format!("IR {t:.2} °C (before {before:.2})"));
                    }
                }
                Err(e) => fault = Some(e.to_string()),
            }
        }
        // Off, retried until it sticks.
        let mut off_ok = false;
        for _ in 0..5 {
            if st.time("set_output", || h.set_output(Output::Heat, 0.0)).is_ok() {
                off_ok = true;
                break;
            }
        }
        let on_for = t0.elapsed();
        if !off_ok {
            bail!("HEATER OFF FAILED on {slot}: the watchdog will be stopped (power off)");
        }
        if let Some(f) = fault {
            bail!("heater pulse aborted on {slot}: {f}");
        }
        std::thread::sleep(Duration::from_secs(2));
        let after = ir(h, st)?;
        println!(
            "{slot}: heat pulse {pulse}: {DUTY} for {:.2} s, IR before {before:.2} peak {peak:.2} after 2 s {after:.2} °C",
            on_for.as_secs_f64()
        );
        std::thread::sleep(Duration::from_secs(3));
    }
    Ok(())
}

fn stress(be: &Arc<RealBackend>, slots: &[Slot], iterations: u32, st: &Stats, _wd: &Watchdog) -> Result<()> {
    let mut threads = Vec::new();
    for &slot in slots {
        let be = be.clone();
        let st = st.clone();
        threads.push(std::thread::spawn(move || -> Result<()> {
            let mut h = be.slot(slot);
            if !st.time("probe", || h.probe())? {
                bail!("{slot} is empty");
            }
            st.time("init", || h.init())?;
            for i in 0..iterations {
                let _ = st.time("temp_internal", || h.read_temperature(TempSensor::Internal));
                let _ = st.time("temp_ir", || h.read_temperature(TempSensor::Ir));
                let level = if i % 2 == 0 { 0.02 } else { 0.0 };
                let _ = st.time("set_output", || h.set_output(Output::Led(Led::A), level));
                let _ = st.time("set_output_heat0", || h.set_output(Output::Heat, 0.0));
                if i % 200 == 0 {
                    let _ = st.time("spectrum", || {
                        h.read_spectrum(&SpectrumShot { bands: vec![Band::Clear], gain: 4, steps: 20 })
                    });
                    let _ = st.time("power_lost", || h.power_lost());
                    println!("{slot}: {i}/{iterations}");
                }
            }
            st.time("all_off", || h.all_off())?;
            Ok(())
        }));
    }
    for t in threads {
        t.join().map_err(|_| anyhow::anyhow!("stress thread panicked"))??;
    }
    Ok(())
}

fn jam(be: &Arc<RealBackend>, slots: &[Slot], off_secs: f64, st: &Stats, wd: &Watchdog) -> Result<()> {
    for &slot in slots {
        let mut h = be.slot(slot);
        st.time("probe", || h.probe())?;
        st.time("init", || h.init())?;
        st.time("temp_internal", || h.read_temperature(TempSensor::Internal))?;
    }
    println!("stopping the watchdog for {off_secs} s");
    wd.pause(true);
    let t0 = Instant::now();
    let mut log: Vec<String> = Vec::new();
    while t0.elapsed() < Duration::from_secs_f64(off_secs) {
        for &slot in slots {
            let mut h = be.slot(slot);
            let t1 = Instant::now();
            let r = st.time("during_jam_temp", || h.read_temperature(TempSensor::Internal));
            let line = format!(
                "t={:5.2}s {slot}: {:?} in {:.0} ms",
                t0.elapsed().as_secs_f64(),
                r.map_err(|e| format!("{e:?}").chars().take(160).collect::<String>()),
                t1.elapsed().as_secs_f64() * 1000.0
            );
            if log.last().map(|l| l[9..] != line[9..]).unwrap_or(true) {
                println!("{line}");
            }
            log.push(line);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    println!("health during jam: {:?}", be.bus_health());
    println!("resuming the watchdog");
    wd.pause(false);
    std::thread::sleep(Duration::from_secs(3));
    let t1 = Instant::now();
    let rec = st.time("recover_bus", || be.recover_bus());
    println!("recover_bus: {rec:?} in {:.0} ms", t1.elapsed().as_secs_f64() * 1000.0);
    for &slot in slots {
        let mut h = be.slot(slot);
        let p = st.time("probe", || h.probe());
        let pl = st.time("power_lost", || h.power_lost());
        println!("{slot}: probe {p:?}, power_lost {pl:?}");
        let i = st.time("init", || h.init());
        let pl2 = st.time("power_lost", || h.power_lost());
        let t = st.time("temp_internal", || h.read_temperature(TempSensor::Internal));
        println!("{slot}: init {i:?}, power_lost {pl2:?}, temp {t:?}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// HalCore<RealBackend>
// ---------------------------------------------------------------------------

fn core_test(be: Arc<RealBackend>, slot: Slot) -> Result<()> {
    use chibio_api::hal::{Controller, HalConfig, HalError, OutputLevel, DeviceState, SpectrumRequest};
    use chibio_api::ids::{Direction, Resource};
    use chibio_hal_core::{HalCore, HalCoreOptions};

    let cfg = HalConfig::default();
    let t0 = Instant::now();
    let core = HalCore::start(be.clone(), chibio_clock::SystemClock::shared(), cfg, HalCoreOptions::default())
        .map_err(|e| anyhow::anyhow!("HalCore::start: {e}"))?;
    println!("core started in {:.2} s", t0.elapsed().as_secs_f64());
    let res = (|| -> Result<()> {
        let health = core.health().map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("health: healthy={} bus={:?} watchdog={:?}", health.healthy, health.bus.map(|b| b.state), health.watchdog);
        let devices = core.devices().map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut target = None;
        for d in &devices {
            println!("device {} slot {:?} state {:?} led {:?}", d.device_id, d.slot, d.state, d.led_version);
            if d.slot == slot && d.state == DeviceState::Ready {
                target = Some(d.device_id.clone());
            }
        }
        for d in &devices {
            let r = core.reactor(&d.device_id);
            for _ in 0..3 {
                println!("{}: {:?}", d.device_id, r.read_temperatures());
            }
        }
        let Some(id) = target else { bail!("no Ready reactor in {slot}") };
        let r = core.reactor(&id);
        let res: Vec<Resource> = vec![
            Resource::Output(Output::Heat),
            Resource::Output(Output::Stir),
            Resource::Output(Output::Laser650),
            Resource::Pump(PumpId::P1),
        ];
        let lease = r.acquire("diag/core", &res, Duration::from_secs(30)).map_err(|e| anyhow::anyhow!("{e}"))?.lease;
        let e = |e: HalError| anyhow::anyhow!("{e}");

        let sp = r
            .measure_spectrum(&SpectrumRequest {
                bands: vec![Band::Clear, Band::Nm670],
                gain: 1,
                steps: 255,
                illumination: vec![OutputLevel::new(Output::Laser650, 0.5)],
                exclusive_optics: true,
            })
            .map_err(e)?;
        println!("laser OD shot: {:?}", sp.readings);

        r.set_outputs(lease, &[OutputLevel::new(Output::Stir, 0.5)], None).map_err(e)?;
        for _ in 0..4 {
            std::thread::sleep(Duration::from_secs(1));
            println!("stir: {:?}", r.info().map(|i| i.outputs));
        }
        r.set_outputs(lease, &[OutputLevel::new(Output::Stir, 0.0)], None).map_err(e)?;

        r.run_pump(lease, PumpId::P1, Direction::Forward, Duration::from_secs(1), None).map_err(e)?;
        println!("pump: {:?}", r.info().map(|i| i.pumps));
        std::thread::sleep(Duration::from_millis(1500));
        println!("pump after 1.5 s: {:?}", r.info().map(|i| i.pumps));

        // Envelope: HEAT needs a TTL ≤ 120 s, duty ≤ 1.
        println!("HEAT without TTL: {:?}", r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.3)], None));
        println!(
            "HEAT TTL 180 s: {:?}",
            r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(180)))
        );
        println!("HEAT 1.5: {:?}", r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 1.5)], Some(Duration::from_secs(1))));

        // Heater pulse: TTL 1 s (the HAL switches it off), own cut-off at 35 °C.
        let t = r.read_temperatures().map_err(e)?;
        let Some(ir) = t.ir else { bail!("no IR temperature: no heating") };
        if !(5.0..=33.0).contains(&ir) {
            bail!("IR {ir} °C: no heating");
        }
        let start = Instant::now();
        let on = r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.3)], Some(Duration::from_secs(1)));
        println!("HEAT 0.3 TTL 1 s: {on:?}");
        let mut off_seen = None;
        while start.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(200));
            // Own cut-off: the HAL no longer trips on missing / stale /
            // implausible reads, so a failed read, a glitch (previous value
            // substituted) or an implausible value stops the test too.
            let t = r.read_temperatures();
            let glitch = t.as_ref().map_or(true, |t| t.ir_glitch);
            let ir = t.as_ref().ok().and_then(|t| t.ir).filter(|v| !glitch && (5.0..=40.0).contains(v));
            if ir.is_none_or(|v| v > 35.0) {
                let _ = r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.0)], None);
                bail!("heater cut-off: IR {ir:?}");
            }
            let heat_on = r.info().map(|i| i.outputs.iter().any(|o| o.output == Output::Heat)).unwrap_or(true);
            if !heat_on && off_seen.is_none() {
                off_seen = Some(start.elapsed());
            }
        }
        let _ = r.set_outputs(lease, &[OutputLevel::new(Output::Heat, 0.0)], None);
        println!("heater switched off by the TTL after {off_seen:?}; IR now {:?}", r.read_temperatures().map(|t| t.ir));
        if off_seen.is_none_or(|d| d > Duration::from_millis(1600)) {
            bail!("heater TTL not honoured in time: {off_seen:?}");
        }
        r.release(lease).map_err(e)?;
        println!("health: {:?}", core.health().map(|h| (h.healthy, h.bus)));
        Ok(())
    })();
    core.shutdown();
    println!("core shut down; bus {:?}", be.bus().stats());
    res
}

// ---------------------------------------------------------------------------
// emergency_off
// ---------------------------------------------------------------------------

/// Raw `(ON, OFF)` 16-bit register pairs of a reactor PCA9685 channel.
fn read_channel(be: &RealBackend, slot: Slot, ch: chibio_hal::drivers::pca9685::Channel) -> Result<(u16, u16)> {
    use chibio_hal::bus::Retry;
    use chibio_hal::drivers::pca9685::REACTOR_ADDR;
    be.bus()
        .burst(slot, Retry::Standard, |d| {
            let on = u16::from(d.read8(REACTOR_ADDR, ch.on_l)?) | (u16::from(d.read8(REACTOR_ADDR, ch.on_h())?) << 8);
            let off = u16::from(d.read8(REACTOR_ADDR, ch.off_l())?) | (u16::from(d.read8(REACTOR_ADDR, ch.off_h())?) << 8);
            Ok((on, off))
        })
        .map_err(|e| anyhow::anyhow!("read-back: {e}"))
}

/// Sets LEDA 0.1 and the heater 0.1 (a few ms: the pulse ends with the
/// emergency off itself; IR is checked <= 33 C first), calls
/// `emergency_off`, and reads the PWM registers back before any other write.
fn emergency_off(be: &RealBackend, slots: &[Slot]) -> Result<()> {
    use chibio_hal::drivers::pca9685::output_channel;
    let watched = [Output::Led(Led::A), Output::Heat, Output::Uv, Output::Stir];
    let mut failures = 0;
    for &slot in slots {
        let mut h = be.slot(slot);
        let e = |e: BackendError| anyhow::anyhow!("{e}");
        if !h.probe().map_err(e)? {
            println!("{slot}: empty, skipped");
            continue;
        }
        println!("{slot}: init {:?}", h.init().map_err(e)?);
        let ir = h.read_temperature(TempSensor::Ir).map_err(e)?;
        if !(5.0..=33.0).contains(&ir) {
            bail!("{slot}: IR {ir} C: no heating");
        }
        let run = (|| -> Result<()> {
            h.set_output(Output::Led(Led::A), 0.1).map_err(e)?;
            h.set_output(Output::Heat, 0.1).map_err(e)?;
            let before: Vec<_> = watched.iter().map(|o| (*o, read_channel(be, slot, output_channel(*o).unwrap()))).collect();
            let t = Instant::now();
            h.emergency_off().map_err(|x| anyhow::anyhow!("emergency_off: {x}"))?;
            println!("{slot}: emergency_off took {:.1} ms", t.elapsed().as_secs_f64() * 1000.0);
            let after: Vec<_> = watched.iter().map(|o| (*o, read_channel(be, slot, output_channel(*o).unwrap()))).collect();
            println!("{slot}: before (ON, OFF) = {before:?}");
            println!("{slot}: after  (ON, OFF) = {after:?}");
            for (o, r) in &after {
                if !matches!(r, Ok((0, 0))) {
                    failures += 1;
                    println!("{slot}: {o} NOT off after emergency_off: {r:?}");
                }
            }
            let heater_was_on = before.iter().any(|(o, r)| *o == Output::Heat && matches!(r, Ok((0, off)) if *off > 0));
            let led_was_on = before.iter().any(|(o, r)| matches!(o, Output::Led(_)) && matches!(r, Ok((0, off)) if *off > 0));
            if !heater_was_on || !led_was_on {
                failures += 1;
                println!("{slot}: heater/LED were not on before emergency_off: the check proves nothing");
            }
            Ok(())
        })();
        // Whatever happened: everything off again (with read-back).
        let off = h.all_off();
        run?;
        off.map_err(e)?;
    }
    if failures > 0 {
        bail!("emergency_off check failed ({failures})");
    }
    println!("emergency_off: PASS (heater and LED channels read back 0 right after the call)");
    Ok(())
}
