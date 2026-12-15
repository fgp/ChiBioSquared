//! `chibio-hal-client`: a small command-line client of the running HAL server
//! (the command queue's `HalClient`, on the external socket `hal.ext.sock`),
//! for testing. The real tool is `chibioctl hal`.
//!
//! The client enforces the CLAUDE.md test limits itself, whatever the HAL
//! allows: heater duty ≤ 0.3 and TTL ≤ 1 s, with an IR cut-off at 35 °C while it
//! watches; stirrer ≤ 0.5; LEDs and laser ≤ 0.5; pumps ≤ 2 s; no UV.
//!
//! ```text
//! chibio-hal-client [--socket-dir D] devices | health | info-hal | scan
//! chibio-hal-client info|temps M0            # device = slot name or device ID
//! chibio-hal-client spectrum M0 --bands CLEAR,nm670 --light LASER650=0.5
//! chibio-hal-client set M0 LEDA=0.1 --hold 2
//! chibio-hal-client set M0 HEAT=0.3 --ttl 1 --hold 3
//! chibio-hal-client pump M0 P1 forward 1.5
//! chibio-hal-client all-off M0 | reprobe M2
//! chibio-hal-client stress --secs 300 M0 M2
//! ```

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use chibio_api::hal::{Controller, HalAdmin, OutputLevel, Reactor, SpectrumRequest};
use chibio_api::ids::{Band, DeviceId, Direction, Led, Output, Resource, Slot};
use chibio_cq::services::hal::{HalClient, ext_socket_path};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(about = "Test client of the chibio-hal server")]
struct Cli {
    /// Socket directory (default `$CHIBIO_SOCKET_DIR` or `/tmp/chibio`).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List all known devices.
    Devices,
    /// HAL health (every page).
    Health,
    /// Backend, version, start time and safety limits of the HAL.
    InfoHal,
    /// Rescan all slots.
    Scan,
    /// Info of one device (slot name `M0`… or device ID).
    Info { device: String },
    /// Read the three thermometers.
    Temps { device: String },
    /// Measure a spectrum.
    Spectrum {
        device: String,
        #[arg(long, value_delimiter = ',', default_value = "CLEAR,nm470,nm670")]
        bands: Vec<Band>,
        #[arg(long, default_value_t = 1)]
        gain: u8,
        #[arg(long, default_value_t = 100)]
        steps: u8,
        /// Illumination `OUTPUT=LEVEL`, e.g. `LASER650=0.5`, `LEDA=0.1`.
        #[arg(long)]
        light: Vec<String>,
        #[arg(long)]
        exclusive: bool,
    },
    /// Set outputs under a lease: `OUTPUT=LEVEL`…, optionally with a TTL,
    /// watch for `--hold` seconds, then set everything back to 0 and release.
    Set {
        device: String,
        levels: Vec<String>,
        /// TTL in seconds (needed for HEAT, ≤ 1 s here).
        #[arg(long)]
        ttl: Option<f64>,
        /// Watch for this many seconds (default 1).
        #[arg(long, default_value_t = 1.0)]
        hold: f64,
    },
    /// Run a pump for at most 2 s.
    Pump { device: String, pump: String, direction: String, secs: f64 },
    /// All outputs of one device off.
    AllOff { device: String },
    /// All outputs of every device off.
    AllOffEverywhere,
    /// Re-probe one slot (`M0`…).
    Reprobe { slot: Slot },
    /// Reset a device's Faulted state.
    ResetFault { device: String },
    /// Concurrency stress: one thread per device (temps, info, spectrum, LED
    /// set/clear) for `--secs`; prints error counts and latency.
    Stress {
        devices: Vec<String>,
        #[arg(long, default_value_t = 60.0)]
        secs: f64,
    },
}

fn show<T: serde::Serialize>(v: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn resolve(client: &HalClient, s: &str) -> Result<DeviceId> {
    if let Ok(slot) = s.parse::<Slot>() {
        let devs = client.devices().map_err(|e| anyhow::anyhow!("{e}"))?;
        return devs
            .iter()
            .find(|d| d.slot == slot)
            .map(|d| d.device_id.clone())
            .with_context(|| format!("no device in slot {slot}"));
    }
    s.parse::<DeviceId>().map_err(|e| anyhow::anyhow!("{e}"))
}

fn parse_level(s: &str) -> Result<OutputLevel> {
    let (o, l) = s.split_once('=').with_context(|| format!("expected OUTPUT=LEVEL, got {s:?}"))?;
    let output: Output = o.parse().map_err(|e| anyhow::anyhow!("{e}"))?;
    let level: f64 = l.parse().with_context(|| format!("bad level {l:?}"))?;
    Ok(OutputLevel::new(output, level))
}

/// The client-side test limits (see the module docs).
fn check_limits(levels: &[OutputLevel], ttl: Option<f64>) -> Result<()> {
    for l in levels {
        match l.output {
            Output::Uv => bail!("UV is not exercised by this client"),
            Output::Heat => {
                if l.level > 0.3 {
                    bail!("heater duty above 0.3 refused");
                }
                if l.level > 0.0 && !ttl.is_some_and(|t| t > 0.0 && t <= 1.0) {
                    bail!("the heater needs --ttl in (0, 1] s");
                }
            }
            _ => {
                if l.level > 0.5 {
                    bail!("{}: level above 0.5 refused", l.output);
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let dir = chibio_cq::sock::socket_dir(cli.socket_dir.as_deref());
    let client = HalClient::new(ext_socket_path(&dir), "chibio-hal-client");
    let e = |e: chibio_api::hal::HalError| anyhow::anyhow!("{e}");
    match cli.cmd {
        Cmd::Devices => show(&client.devices().map_err(e)?),
        Cmd::Health => {
            let mut from = None;
            loop {
                let page = client.health(from).map_err(e)?;
                show(&page)?;
                match page.next {
                    Some(s) => from = Some(s),
                    None => return Ok(()),
                }
            }
        }
        Cmd::InfoHal => show(&client.hal_info().map_err(e)?),
        Cmd::Scan => show(&client.scan().map_err(e)?),
        Cmd::Info { device } => show(&client.device(&resolve(&client, &device)?).info().map_err(e)?),
        Cmd::Temps { device } => show(&client.device(&resolve(&client, &device)?).read_temperatures().map_err(e)?),
        Cmd::Spectrum { device, bands, gain, steps, light, exclusive } => {
            let illumination: Vec<OutputLevel> = light.iter().map(|s| parse_level(s)).collect::<Result<_>>()?;
            check_limits(&illumination, None)?;
            let req = SpectrumRequest { bands, gain, steps, illumination, exclusive_optics: exclusive };
            show(&client.device(&resolve(&client, &device)?).measure_spectrum(&req).map_err(e)?)
        }
        Cmd::Set { device, levels, ttl, hold } => set(&client, &device, &levels, ttl, hold),
        Cmd::Pump { device, pump, direction, secs } => {
            if !(0.0..=2.0).contains(&secs) {
                bail!("pump runs are limited to 2 s here");
            }
            let pump = if pump.len() == 2 { format!("PUMP{}", &pump[1..]) } else { pump };
            let pump: Resource = pump.parse().map_err(|e| anyhow::anyhow!("{e}"))?;
            let Resource::Pump(pump) = pump else { bail!("{pump} is not a pump (P1..P4 / PUMP1..PUMP4)") };
            let direction = match direction.as_str() {
                "forward" | "fwd" => Direction::Forward,
                "reverse" | "rev" => Direction::Reverse,
                other => bail!("direction must be forward|reverse, not {other:?}"),
            };
            let r = client.device(&resolve(&client, &device)?);
            let lease = r.acquire("hal-client/pump", &[Resource::Pump(pump)], Duration::from_secs(10)).map_err(e)?.lease;
            let res = r.run_pump(lease, pump, direction, Duration::from_secs_f64(secs), None);
            println!("pump started: {res:?}");
            let t0 = Instant::now();
            while t0.elapsed() < Duration::from_secs_f64(secs + 0.7) {
                std::thread::sleep(Duration::from_millis(250));
                println!("  t={:.2}s pumps running: {:?}", t0.elapsed().as_secs_f64(), r.info().map(|i| i.pumps.len()));
            }
            let _ = r.stop_pumps(lease);
            r.release(lease).map_err(e)?;
            res.map_err(e)
        }
        Cmd::AllOff { device } => client.all_off(&resolve(&client, &device)?).map_err(e),
        Cmd::AllOffEverywhere => client.all_off_everywhere().map_err(e),
        Cmd::Reprobe { slot } => show(&client.reprobe_slot(slot).map_err(e)?),
        Cmd::ResetFault { device } => show(&client.reset_fault(&resolve(&client, &device)?).map_err(e)?),
        Cmd::Stress { devices, secs } => stress(&client, &devices, secs),
    }
}

fn set(client: &HalClient, device: &str, levels: &[String], ttl: Option<f64>, hold: f64) -> Result<()> {
    let levels: Vec<OutputLevel> = levels.iter().map(|s| parse_level(s)).collect::<Result<_>>()?;
    check_limits(&levels, ttl)?;
    let id = resolve(client, device)?;
    let r = client.device(&id);
    let e = |e: chibio_api::hal::HalError| anyhow::anyhow!("{e}");
    let ir0 = r.read_temperatures().map_err(e)?.ir;
    println!("IR before: {ir0:?}");
    let res: Resource = levels[0].output.into();
    let resources: Vec<Resource> = levels.iter().map(|l| l.output.into()).collect();
    let _ = res;
    let lease = r.acquire("hal-client/set", &resources, Duration::from_secs(10)).map_err(e)?.lease;
    let ttl = ttl.map(Duration::from_secs_f64);
    let heating = levels.iter().any(|l| l.output == Output::Heat && l.level > 0.0);
    let mut result = r.set_outputs(lease, &levels, ttl).map_err(e);
    let t0 = Instant::now();
    let mut heater_off_at = None;
    while result.is_ok() && t0.elapsed() < Duration::from_secs_f64(hold) {
        std::thread::sleep(Duration::from_millis(100));
        let info = r.info().map_err(e);
        // The HAL no longer trips on missing / stale / implausible IR reads:
        // a failed read, a glitch (the HAL then returns the previous value)
        // and an implausible value all count as "no valid reading" here.
        let temps = r.read_temperatures().ok();
        let glitch = temps.as_ref().is_none_or(|t| t.ir_glitch);
        let ir = temps.and_then(|t| t.ir).filter(|v| !glitch && (5.0..=40.0).contains(v));
        if let Ok(info) = &info {
            println!(
                "  t={:.2}s outputs={:?} IR={ir:?}",
                t0.elapsed().as_secs_f64(),
                info.outputs.iter().map(|o| format!("{}={:.2}", o.output, o.level)).collect::<Vec<_>>()
            );
            if heating && heater_off_at.is_none() && !info.outputs.iter().any(|o| o.output == Output::Heat) {
                heater_off_at = Some(t0.elapsed());
            }
        }
        // Own hard cut-off for heating (CLAUDE.md): missing or high IR.
        if heating && ir.is_none_or(|v| v > 35.0) {
            result = Err(anyhow::anyhow!("heater cut-off: IR {ir:?}"));
        }
    }
    if heating {
        println!("heater switched off by the HAL (TTL) after {heater_off_at:?}");
    }
    // Always: everything back to 0 (also the heater), then release.
    let zeros: Vec<OutputLevel> = levels.iter().map(|l| OutputLevel::new(l.output, 0.0)).collect();
    let _ = r.set_outputs(lease, &zeros, None);
    let _ = r.release(lease);
    println!("IR after: {:?}", r.read_temperatures().map(|t| t.ir));
    println!("outputs after: {:?}", r.info().map(|i| i.outputs.len()));
    result
}

// ---------------------------------------------------------------------------
// Stress
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OpStats {
    n: u64,
    errors: u64,
    lat_ms: Vec<f64>,
    first_errors: Vec<String>,
}

fn timed<T>(stats: &mut std::collections::BTreeMap<&'static str, OpStats>, name: &'static str, f: impl FnOnce() -> Result<T, String>) -> Option<T> {
    let t = Instant::now();
    let r = f();
    let s = stats.entry(name).or_default();
    s.n += 1;
    s.lat_ms.push(t.elapsed().as_secs_f64() * 1000.0);
    match r {
        Ok(v) => Some(v),
        Err(m) => {
            s.errors += 1;
            if s.first_errors.len() < 3 {
                s.first_errors.push(m);
            }
            None
        }
    }
}

fn stress(client: &HalClient, devices: &[String], secs: f64) -> Result<()> {
    if devices.is_empty() {
        bail!("give at least one device (slot or ID)");
    }
    let ids: Vec<DeviceId> = devices.iter().map(|d| resolve(client, d)).collect::<Result<_>>()?;
    let stop = Arc::new(AtomicBool::new(false));
    let results = Arc::new(Mutex::new(Vec::new()));
    let socket = client.path().to_path_buf();
    let handles: Vec<_> = ids
        .into_iter()
        .map(|id| {
            let (stop, results, socket) = (stop.clone(), results.clone(), socket.clone());
            std::thread::spawn(move || {
                // A client per thread, like separate reactor processes.
                let client = HalClient::new(socket, "chibio-hal-client/stress");
                let r = client.device(&id);
                let mut stats = std::collections::BTreeMap::new();
                let mut lease: Option<(chibio_api::ids::LeaseId, Instant)> = None;
                let led = Output::Led(Led::A);
                let band_req = SpectrumRequest {
                    bands: vec![Band::Clear, Band::Nm470, Band::Nm670],
                    gain: 1,
                    steps: 50,
                    illumination: vec![],
                    exclusive_optics: false,
                };
                let mut i = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    timed(&mut stats, "temps", || r.read_temperatures().map_err(|e| e.to_string()));
                    timed(&mut stats, "info", || r.info().map_err(|e| e.to_string()));
                    if lease.as_ref().is_none_or(|(_, t)| t.elapsed() > Duration::from_secs(20)) {
                        if let Some((l, _)) = lease.take() {
                            let _ = r.release(l);
                        }
                        lease = timed(&mut stats, "acquire", || {
                            r.acquire("hal-client/stress", &[Resource::Output(led)], Duration::from_secs(60))
                                .map(|g| (g.lease, Instant::now()))
                                .map_err(|e| e.to_string())
                        });
                    }
                    if let Some((l, _)) = &lease {
                        timed(&mut stats, "led_set", || {
                            r.set_outputs(*l, &[OutputLevel::new(led, 0.05)], None).map_err(|e| e.to_string())
                        });
                    }
                    timed(&mut stats, "spectrum", || r.measure_spectrum(&band_req).map_err(|e| e.to_string()));
                    if let Some((l, _)) = &lease {
                        timed(&mut stats, "led_clear", || {
                            r.set_outputs(*l, &[OutputLevel::new(led, 0.0)], None).map_err(|e| e.to_string())
                        });
                    }
                    i += 1;
                }
                if let Some((l, _)) = lease {
                    let _ = r.set_outputs(l, &[OutputLevel::new(led, 0.0)], None);
                    let _ = r.release(l);
                }
                results.lock().unwrap().push((id.to_string(), i, stats));
            })
        })
        .collect();
    std::thread::sleep(Duration::from_secs_f64(secs));
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().map_err(|_| anyhow::anyhow!("stress thread panicked"))?;
    }
    let mut total_errors = 0;
    for (id, iterations, stats) in results.lock().unwrap().iter_mut() {
        println!("device {id}: {iterations} iterations");
        println!("  {:<10} {:>7} {:>6} {:>9} {:>9} {:>9} {:>9}", "op", "n", "errors", "mean ms", "p95 ms", "p99 ms", "max ms");
        for (name, s) in stats.iter_mut() {
            s.lat_ms.sort_by(|a, b| a.total_cmp(b));
            let q = |p: f64| s.lat_ms[((s.lat_ms.len() as f64 * p) as usize).min(s.lat_ms.len() - 1)];
            let mean = s.lat_ms.iter().sum::<f64>() / s.lat_ms.len().max(1) as f64;
            println!("  {:<10} {:>7} {:>6} {:>9.2} {:>9.2} {:>9.2} {:>9.2}", name, s.n, s.errors, mean, q(0.95), q(0.99), q(1.0));
            for m in &s.first_errors {
                println!("      error: {m}");
            }
            total_errors += s.errors;
        }
    }
    println!("total errors: {total_errors}");
    if total_errors > 0 {
        bail!("{total_errors} errors");
    }
    Ok(())
}
