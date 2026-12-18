//! The starvation watchdog (docs/design.md 11.7, docs/kernel.md §5): reboots
//! the board when the stack's real-time threads get no CPU.
//!
//! * **The canary** (`sup-canary`, `SCHED_FIFO` [`prio::CANARY`], just below
//!   the stack's lowest real-time priority) wakes every 100 ms, counts and
//!   pets the board's hardware watchdog (`/dev/watchdog0`, the SoC's WDT1;
//!   timeout 60 s). It runs only when no real-time thread at the stack's
//!   priorities or above wants the CPU. A spin in our own code doesn't stop
//!   it for long: `RLIMIT_RTTIME` kills the spinning process after 1 s.
//!   What stops it is starvation from above, e.g. an interrupt storm (the
//!   kernel's interrupt threads run at 50).
//! * **The soft path** (`sup-starvation`, normal priority, nice -20) checks
//!   the count every 10 s. The kernel's real-time limit
//!   (`sched_rt_runtime_us` 950 000 per 1 s) leaves normal threads 50 ms a
//!   second even then, so it still runs. Count unchanged: it logs (without
//!   blocking), starts the salvage and waits 15 s; still unchanged: it
//!   `sync()`s and reboots. That starts 25–35 s after the
//!   canary's last pet.
//! * **The salvage** (a separate process, `chibio-supervisor --salvage`,
//!   started by the soft path, so it inherits its normal priority and nice
//!   -20; a salvage that hangs or crashes doesn't touch the soft path)
//!   looks for an interrupt
//!   storm (an interrupt firing more than 20 000 times a second) and sets
//!   that interrupt's kernel thread just below the canary. The stack runs
//!   again; for the I2C controller (`omap_i2c`), the HAL's stuck transfer
//!   then times out and the driver resets the controller, which ends the
//!   storm (if not, the HAL's recovery reloads the driver, which ends the
//!   thread and starts a new one at the kernel's default: a new one that
//!   storms on is lowered too). The priority is restored once the storm has
//!   stopped for 5 s, or after 5 minutes (then the watchdog takes over),
//!   and only on the thread lowered.
//! * **The hardware watchdog** resets the SoC 60 s after the last pet if the
//!   soft path can't run either (a storm in the hard interrupt handler, a
//!   hung kernel). Only with `--watchdog-device` (`chibiosq.service`:
//!   `/dev/watchdog0`); without it the soft path runs alone. A clean stop
//!   disarms it (the magic close, `V`); if the supervisor dies, it stays
//!   armed, and systemd's restart (2 s) reopens and pets it.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chibio_cq::rt::{self, Sched, prio};

/// The settings (the defaults in [`Config::new`]; tests shorten them).
#[derive(Clone, Debug)]
pub struct Config {
    /// The hardware watchdog's device (`None`: the soft path runs alone). If
    /// it can't be opened (no such device, no permission) likewise (logged).
    pub device: Option<PathBuf>,
    /// The hardware watchdog's timeout.
    pub hw_timeout: Duration,
    /// How often the canary counts and pets.
    pub pet_interval: Duration,
    /// How often the soft path looks at the count.
    pub check_interval: Duration,
    /// How long the soft path waits after a stall before rebooting.
    pub grace: Duration,
    /// Interrupts per second above which an interrupt counts as a storm.
    pub storm_rate: u64,
    /// How long the salvage keeps a storming interrupt's thread lowered.
    pub salvage_limit: Duration,
    /// Whether the soft path starts the salvage (off in tests).
    pub salvage: bool,
}

impl Config {
    /// The production settings.
    pub fn new(device: Option<PathBuf>) -> Config {
        Config {
            device,
            hw_timeout: Duration::from_secs(60),
            pet_interval: Duration::from_millis(100),
            check_interval: Duration::from_secs(10),
            grace: Duration::from_secs(15),
            storm_rate: 20_000,
            salvage_limit: Duration::from_secs(300),
            salvage: true,
        }
    }
}

/// What the soft path does to reboot (production: [`reboot_now`]).
pub type RebootFn = Arc<dyn Fn() + Send + Sync>;

/// `sync()`, then reboot at once (`RB_AUTOBOOT`), without stopping
/// services: they are starved anyway.
pub fn reboot_now() {
    // SAFETY: plain syscalls without pointers.
    unsafe {
        libc::sync();
        if libc::reboot(libc::RB_AUTOBOOT) != 0 {
            tracing::error!("starvation watchdog: reboot failed: {}", std::io::Error::last_os_error());
        }
    }
}

/// The running watchdog; [`Watchdog::disarm`] at a clean stop.
pub struct Watchdog {
    stop: Arc<AtomicBool>,
    canary: Option<JoinHandle<Option<File>>>,
    /// The canary's count (tests).
    #[cfg_attr(not(test), allow(dead_code))]
    count: Arc<AtomicU64>,
    /// Tests: the canary skips its pets and counts while set.
    #[cfg_attr(not(test), allow(dead_code))]
    freeze: Arc<AtomicBool>,
}

impl Watchdog {
    /// Starts the canary and the soft path.
    pub fn start(cfg: Config, reboot: RebootFn) -> Watchdog {
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicU64::new(0));
        let freeze = Arc::new(AtomicBool::new(false));
        let dev = open_device(&cfg);
        let canary = {
            let (stop, count, freeze, interval) = (stop.clone(), count.clone(), freeze.clone(), cfg.pet_interval);
            std::thread::Builder::new()
                .name("sup-canary".into())
                .spawn(move || canary(dev, interval, &stop, &count, &freeze))
                .expect("spawning sup-canary")
        };
        {
            let (stop, count) = (stop.clone(), count.clone());
            std::thread::Builder::new()
                .name("sup-starvation".into())
                .spawn(move || soft_path(&cfg, &stop, &count, &reboot))
                .expect("spawning sup-starvation");
        }
        Watchdog { stop, canary: Some(canary), count, freeze }
    }

    /// Stops the canary and disarms the hardware watchdog (the magic close).
    /// The soft path stops at its next check.
    pub fn disarm(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let Some(h) = self.canary.take() else { return };
        match h.join() {
            Ok(Some(mut f)) => {
                if let Err(e) = f.write_all(b"V") {
                    tracing::error!("starvation watchdog: disarming failed ({e}); the board resets in 60 s");
                } else {
                    tracing::info!("starvation watchdog: disarmed");
                }
            }
            Ok(None) => {}
            Err(_) => tracing::error!("starvation watchdog: the canary panicked; the hardware watchdog stays armed"),
        }
    }
}

fn open_device(cfg: &Config) -> Option<File> {
    let Some(device) = &cfg.device else {
        tracing::info!("starvation watchdog: soft path only (no --watchdog-device)");
        return None;
    };
    match OpenOptions::new().write(true).open(device) {
        Ok(f) => {
            let mut t = libc::c_int::try_from(cfg.hw_timeout.as_secs()).unwrap_or(60);
            // SAFETY: WDIOC_SETTIMEOUT reads and writes one int.
            let r = unsafe { libc::ioctl(f.as_raw_fd(), WDIOC_SETTIMEOUT as _, &mut t as *mut libc::c_int) };
            if r != 0 {
                tracing::warn!(
                    device = %device.display(),
                    "starvation watchdog: cannot set the timeout ({}); the device's own applies",
                    std::io::Error::last_os_error()
                );
            }
            tracing::info!(device = %device.display(), timeout_s = t, "starvation watchdog: hardware watchdog armed");
            Some(f)
        }
        Err(e) => {
            tracing::warn!(
                device = %device.display(),
                "starvation watchdog: no hardware watchdog ({e}); the soft path runs alone"
            );
            None
        }
    }
}

/// `_IOWR('W', 6, int)`.
const WDIOC_SETTIMEOUT: u32 = 0xC004_5706;

fn canary(
    dev: Option<File>,
    interval: Duration,
    stop: &AtomicBool,
    count: &AtomicU64,
    freeze: &AtomicBool,
) -> Option<File> {
    rt::set_current("sup-canary", prio::CANARY);
    let mut dev = dev;
    while !stop.load(Ordering::SeqCst) {
        std::thread::sleep(interval);
        if freeze.load(Ordering::SeqCst) {
            continue;
        }
        count.fetch_add(1, Ordering::SeqCst);
        if let Some(f) = dev.as_mut() {
            // Any write pets it (not a `V`: that would allow the release).
            let _ = f.write(b".");
        }
    }
    dev
}

fn soft_path(cfg: &Config, stop: &AtomicBool, count: &AtomicU64, reboot: &RebootFn) {
    rt::set_current("sup-starvation", Sched::Other { nice: -20 });
    let mut salvage: Option<std::process::Child> = None;
    let mut last = count.load(Ordering::SeqCst);
    loop {
        std::thread::sleep(cfg.check_interval);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let now = count.load(Ordering::SeqCst);
        if now != last {
            last = now;
            continue;
        }
        let msg = format!(
            "starvation watchdog: the canary has not run for over {} s; salvaging, then rebooting in {} s",
            cfg.check_interval.as_secs(),
            cfg.grace.as_secs()
        );
        tracing::error!("{msg}");
        kmsg(&msg);
        // One at a time: a salvage still running (it may watch a storm for
        // minutes) is left alone.
        if salvage.as_mut().is_none_or(|c| !matches!(c.try_wait(), Ok(None))) {
            salvage = spawn_salvage(cfg);
        }
        std::thread::sleep(cfg.grace);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let after = count.load(Ordering::SeqCst);
        if after != now {
            tracing::warn!("starvation watchdog: the canary runs again; no reboot");
            kmsg("starvation watchdog: the canary runs again; no reboot");
            last = after;
            continue;
        }
        let msg = "starvation watchdog: the canary is still starved: sync and reboot";
        tracing::error!("{msg}");
        kmsg(msg);
        reboot();
        return;
    }
}

// ---------------------------------------------------------------------------
// Salvage: interrupt storms
// ---------------------------------------------------------------------------

/// Starts `<this executable> --salvage` (no salvage in tests:
/// [`Config::salvage`] off).
fn spawn_salvage(cfg: &Config) -> Option<std::process::Child> {
    if !cfg.salvage {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    match std::process::Command::new(exe).arg("--salvage").stdin(std::process::Stdio::null()).spawn() {
        Ok(c) => Some(c),
        Err(e) => {
            tracing::error!("starvation watchdog: cannot start the salvage: {e}");
            None
        }
    }
}

/// The salvage process (`chibio-supervisor --salvage`): finds interrupt
/// storms and lowers their threads until they end (see the module).
pub fn salvage_main() {
    salvage(&Config::new(None));
}

fn salvage(cfg: &Config) {
    let Some(mut rates) = irq_rates(Duration::from_secs(1)) else { return };
    let watched: Vec<u32> = rates.iter().filter(|&(_, &r)| r > cfg.storm_rate).map(|(&irq, _)| irq).collect();
    if watched.is_empty() {
        tracing::warn!("starvation watchdog: no interrupt storm found; nothing to salvage");
        return;
    }
    let low = match prio::CANARY {
        Sched::Fifo(p) => libc::c_int::from(p) - 1,
        Sched::Other { .. } => 1,
    };
    // Interrupt -> (pid, priority before) of the thread lowered last. A
    // driver reload (the HAL's recovery) ends the thread and starts a new
    // one at the kernel's default; it is found by name every round, so a
    // new one that storms on is lowered too.
    let mut lowered: BTreeMap<u32, (i32, libc::c_int)> = BTreeMap::new();
    let start = Instant::now();
    let mut quiet = 0;
    loop {
        let storming: Vec<(u32, u64)> = watched
            .iter()
            .filter_map(|irq| rates.get(irq).map(|&r| (*irq, r)))
            .filter(|&(_, r)| r > cfg.storm_rate)
            .collect();
        for &(irq, rate) in &storming {
            lower(irq, rate, low, &mut lowered);
        }
        quiet = if storming.is_empty() { quiet + 1 } else { 0 };
        if quiet >= 5 || start.elapsed() >= cfg.salvage_limit {
            break;
        }
        let Some(r) = irq_rates(Duration::from_secs(1)) else { break };
        rates = r;
    }
    let ended = quiet >= 5;
    for (irq, (pid, old)) in lowered {
        // Only the thread lowered, still at the lowered priority: a new one
        // (or a reused pid) is left as it is.
        let restored = irq_thread(irq) == Some(pid) && fifo_prio(pid) == Some(low) && set_fifo(pid, old);
        let what = if restored {
            format!("its thread is back at FIFO {old}")
        } else {
            "its thread was re-created (a driver reload) and runs at the kernel's default".to_string()
        };
        let msg = if ended {
            format!("starvation watchdog: the storm on irq {irq} ended; {what}")
        } else {
            format!(
                "starvation watchdog: the storm on irq {irq} persists after {} s; {what} (the watchdog takes over)",
                cfg.salvage_limit.as_secs()
            )
        };
        tracing::warn!("{msg}");
        kmsg(&msg);
    }
}

/// Lowers interrupt `irq`'s current thread to `low` if it runs above it.
fn lower(irq: u32, rate: u64, low: libc::c_int, lowered: &mut BTreeMap<u32, (i32, libc::c_int)>) {
    let Some(pid) = irq_thread(irq) else {
        tracing::error!(irq, rate, "starvation watchdog: interrupt storm without an interrupt thread; can't salvage");
        return;
    };
    let Some(old) = fifo_prio(pid) else { return };
    if old <= low || !set_fifo(pid, low) {
        return;
    }
    let again = if lowered.contains_key(&irq) { " (a new thread: the driver was reloaded)" } else { "" };
    let msg = format!(
        "starvation watchdog: interrupt storm on irq {irq} ({rate}/s): its thread (pid {pid}) set from FIFO {old} to \
         {low}{again}"
    );
    tracing::error!("{msg}");
    kmsg(&msg);
    lowered.insert(irq, (pid, old));
}

/// Interrupts per second over `over`, by number.
fn irq_rates(over: Duration) -> Option<BTreeMap<u32, u64>> {
    let a = parse_interrupts(&std::fs::read_to_string("/proc/interrupts").ok()?);
    let t = Instant::now();
    std::thread::sleep(over);
    let b = parse_interrupts(&std::fs::read_to_string("/proc/interrupts").ok()?);
    let secs = t.elapsed().as_secs_f64().max(0.001);
    Some(
        b.iter()
            .filter_map(|(irq, &n)| a.get(irq).map(|&m| (*irq, (n.saturating_sub(m) as f64 / secs) as u64)))
            .collect(),
    )
}

/// `/proc/interrupts`: numbered lines, their counts summed over the CPUs.
fn parse_interrupts(text: &str) -> BTreeMap<u32, u64> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let Some((num, rest)) = line.trim_start().split_once(':') else { continue };
        let Ok(irq) = num.parse::<u32>() else { continue };
        let total = rest.split_whitespace().map_while(|w| w.parse::<u64>().ok()).sum();
        out.insert(irq, total);
    }
    out
}

/// The pid of interrupt `irq`'s kernel thread (`irq/<n>-<name>`).
fn irq_thread(irq: u32) -> Option<i32> {
    let prefix = format!("irq/{irq}-");
    std::fs::read_dir("/proc").ok()?.flatten().find_map(|e| {
        let pid: i32 = e.file_name().to_str()?.parse().ok()?;
        let comm = std::fs::read_to_string(e.path().join("comm")).ok()?;
        comm.starts_with(&prefix).then_some(pid)
    })
}

fn fifo_prio(pid: i32) -> Option<libc::c_int> {
    match rt::current_policy(pid) {
        Ok((libc::SCHED_FIFO, p)) => Some(p),
        _ => None,
    }
}

fn set_fifo(pid: i32, p: libc::c_int) -> bool {
    let param = libc::sched_param { sched_priority: p };
    // SAFETY: the kernel reads one sched_param.
    if unsafe { libc::sched_setscheduler(pid, libc::SCHED_FIFO, &param) } == 0 {
        true
    } else {
        tracing::error!(pid, prio = p, "starvation watchdog: cannot set FIFO: {}", std::io::Error::last_os_error());
        false
    }
}

// ---------------------------------------------------------------------------
// Logging without blocking
// ---------------------------------------------------------------------------

/// The kernel log (never blocks; reaches the journal once journald runs).
fn kmsg(msg: &str) {
    if let Ok(mut f) = OpenOptions::new().write(true).custom_flags(libc::O_NONBLOCK).open("/dev/kmsg") {
        let _ = f.write_all(format!("<3>chibio-supervisor: {msg}\n").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn cfg(dir: &Path) -> Config {
        Config {
            device: Some(dir.join("watchdog")),
            hw_timeout: Duration::from_secs(60),
            pet_interval: Duration::from_millis(10),
            check_interval: Duration::from_millis(100),
            grace: Duration::from_millis(150),
            storm_rate: u64::MAX,
            salvage_limit: Duration::from_secs(1),
            salvage: false,
        }
    }

    fn reboot_counter() -> (RebootFn, Arc<AtomicU64>) {
        let n = Arc::new(AtomicU64::new(0));
        let m = n.clone();
        (Arc::new(move || { m.fetch_add(1, Ordering::SeqCst); }), n)
    }

    #[test]
    fn parses_proc_interrupts() {
        let t = "           CPU0       \n 16:   74852761      INTC  68 Level     gp_timer\n 38:  406484036      INTC  30 Level     4819c000.i2c\nIPI0:          0  CPU wakeup interrupts\nErr:          0\n";
        let m = parse_interrupts(t);
        assert_eq!(m.get(&16), Some(&74_852_761));
        assert_eq!(m.get(&38), Some(&406_484_036));
        assert_eq!(m.len(), 2);
        let two = " 38:  5  7  INTC  30 Level  x\n";
        assert_eq!(parse_interrupts(two).get(&38), Some(&12));
    }

    #[test]
    fn a_running_canary_pets_and_no_reboot_then_disarms() {
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let dev = c.device.clone().unwrap();
        std::fs::write(&dev, b"").unwrap();
        let (reboot, n) = reboot_counter();
        let w = Watchdog::start(c.clone(), reboot);
        std::thread::sleep(Duration::from_millis(600));
        assert!(w.count.load(Ordering::SeqCst) > 10);
        w.disarm();
        assert_eq!(n.load(Ordering::SeqCst), 0);
        let written = std::fs::read(&dev).unwrap();
        assert!(written.len() > 10 && written.ends_with(b"V"), "{written:?}");
        assert!(written[..written.len() - 1].iter().all(|&b| b == b'.'));
    }

    #[test]
    fn a_starved_canary_reboots_after_the_grace() {
        let d = tempfile::tempdir().unwrap();
        let c = cfg(d.path());
        let (reboot, n) = reboot_counter();
        let w = Watchdog::start(c.clone(), reboot);
        std::thread::sleep(Duration::from_millis(50));
        w.freeze.store(true, Ordering::SeqCst);
        // Detected within two checks (200 ms), rebooted 150 ms later.
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(n.load(Ordering::SeqCst), 1);
        w.disarm();
    }

    #[test]
    fn a_canary_that_recovers_within_the_grace_cancels_the_reboot() {
        let d = tempfile::tempdir().unwrap();
        let mut c = cfg(d.path());
        c.grace = Duration::from_millis(400);
        let (reboot, n) = reboot_counter();
        let w = Watchdog::start(c.clone(), reboot);
        std::thread::sleep(Duration::from_millis(50));
        w.freeze.store(true, Ordering::SeqCst);
        // Stalled at the next or the one after (≤ 200 ms); resumed within the grace.
        std::thread::sleep(Duration::from_millis(300));
        w.freeze.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(n.load(Ordering::SeqCst), 0);
        w.disarm();
    }
}
