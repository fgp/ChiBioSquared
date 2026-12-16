//! `chibio-hal` — the HAL process: owns `/dev/i2c-2` and the GPIOs
//! (real backend) or runs the simulator (`--backend sim`), and serves the HAL
//! command queue on `<socket-dir>/hal.sock` and `hal.ext.sock`. See `chibio_hal::server` for the start-up
//! and shutdown sequences and docs/DEVELOPMENT.md for how to run it.
//!
//! With `--parent-pipe 3` (from the supervisor) an end of file on that fd
//! is a SIGTERM (`chibio_cq::parent_pipe`): the supervisor is gone.
//!
//! Exit codes: 0 after a graceful shutdown on SIGTERM/SIGINT, 1 if it could
//! not start (invalid configuration, legacy service running, hardware lock
//! held, hardware not accessible, socket in use). A second signal during
//! shutdown exits at once; a panic in a HAL thread aborts the process. In
//! every case the watchdog then stops toggling and the reactors lose power
//! (the documented safe state).

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use chibio_hal::server::{self, SimOptions};
use clap::{Parser, ValueEnum};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BackendArg {
    /// The Linux I2C/GPIO hardware (the device). Takes the hardware lock.
    Real,
    /// The simulator on the system clock (any machine).
    Sim,
}

#[derive(Parser)]
#[command(version, about = "Chi.Bio HAL server: hardware (or simulator) behind the HAL RPC")]
struct Cli {
    /// Which backend to run.
    #[arg(long, value_enum, default_value = "real")]
    backend: BackendArg,
    /// HAL configuration (TOML, `HalConfig`, including `[safety]`). Without
    /// it the defaults apply.
    #[arg(long)]
    config: Option<PathBuf>,
    /// Socket directory (default `$CHIBIO_SOCKET_DIR` or `/tmp/chibio`).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Log filter (`error|warn|info|debug|trace` or an `EnvFilter` string);
    /// `RUST_LOG` overrides it.
    #[arg(long, default_value = "info")]
    log_level: String,
    /// Sim: occupied slots, optionally with fixed device IDs
    /// (`M0,M2` or `M0=4916…,M2=1229…`).
    #[arg(long, default_value = "M0,M2")]
    sim_reactors: String,
    /// Sim: seed of noise and generated device IDs.
    #[arg(long, default_value_t = 0)]
    sim_seed: u64,
    /// Sim: model the hardware watchdog (reactors lose power when the HAL
    /// stops toggling it).
    #[arg(long)]
    sim_watchdog_powers_reactors: bool,
    /// Sim: operations take their real-hardware durations.
    #[arg(long)]
    sim_nominal_latency: bool,
    /// Sim: initial reactor temperature in °C (default ambient 25 °C).
    #[arg(long)]
    sim_initial_temp: Option<f64>,
    /// Sim: initial culture density (default 0: blank vials, no growth;
    /// inoculate later with `chibioctl sim inoculate`).
    #[arg(long, default_value_t = 0.0)]
    sim_initial_od: f64,
    /// Sim: doubling time of a thin culture at 37 °C, in minutes.
    #[arg(long)]
    sim_doubling_time: Option<f64>,
    /// The read end of the supervisor's pipe (proposal 7; the supervisor
    /// passes 3): at its end of file the HAL shuts down as on SIGTERM
    /// (all outputs off first).
    #[arg(long)]
    parent_pipe: Option<i32>,
}

static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    // A second signal means the shutdown hangs: leave at once. The watchdog
    // stops toggling with the process, so the reactors lose power.
    if SIGNALS.fetch_add(1, Ordering::SeqCst) >= 1 {
        // SAFETY: _exit is async-signal-safe.
        unsafe { libc::_exit(1) };
    }
}

fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: installing a handler that only touches an atomic / calls _exit.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

/// A panic in a HAL thread (safety, executors, maintenance, watchdog) must
/// not leave a process running that no longer enforces TTLs or leases: abort,
/// which stops the watchdog toggling and so removes power from the reactors.
/// Panics in RPC handlers are caught per request by the RPC layer and are
/// not affected (those threads are not named `hal-*`).
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>").to_string();
        tracing::error!(thread = %name, "panic: {info}");
        default(info);
        if name.starts_with("hal-") {
            // (Not `eprintln!`, which panics if stderr cannot be written.)
            let _ = writeln!(
                std::io::stderr(),
                "chibio-hal: panic in HAL thread {name}: aborting (the watchdog stops, reactors lose power)"
            );
            std::process::abort();
        }
    }));
}

/// Blocks until SIGTERM/SIGINT. The main thread then runs the shutdown
/// (all-off) at the HAL's real-time priority.
fn wait_for_signal() {
    chibio_cq::rt::set_current("main", chibio_cq::rt::prio::HAL);
    while SIGNALS.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::info!("signal received: shutting down");
}

fn run(cli: Cli) -> Result<()> {
    if let Some(fd) = cli.parent_pipe {
        chibio_cq::parent_pipe::watch(fd).context("the parent pipe")?;
    }
    let cfg = server::load_config(cli.config.as_deref())?;
    let socket_dir = chibio_cq::sock::socket_dir(cli.socket_dir.as_deref());
    match cli.backend {
        #[cfg(not(target_os = "linux"))]
        BackendArg::Real => anyhow::bail!("the real backend needs Linux; use --backend sim"),
        #[cfg(target_os = "linux")]
        BackendArg::Real => {
            let mut hal = server::start_real(cfg, &socket_dir)?;
            wait_for_signal();
            hal.stop();
        }
        BackendArg::Sim => {
            let sim = SimOptions {
                reactors: server::parse_sim_reactors(&cli.sim_reactors).context("--sim-reactors")?,
                seed: cli.sim_seed,
                watchdog_powers_reactors: cli.sim_watchdog_powers_reactors,
                nominal_latency: cli.sim_nominal_latency,
                initial_temp_c: cli.sim_initial_temp,
                initial_od: cli.sim_initial_od,
                doubling_time_min: cli.sim_doubling_time,
            };
            let mut hal = server::start_sim(cfg, &sim, &socket_dir)?;
            wait_for_signal();
            hal.stop();
        }
    }
    tracing::info!("chibio-hal stopped");
    Ok(())
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    // Non-blocking (proposal 10): a stalled log reader must not stop a
    // real-time thread. A line that cannot be written is lost, not
    // reported with `eprintln!` (which panics when stderr fails; a panic in
    // a HAL thread aborts the process).
    let log = chibio_cq::logging::init(&cli.log_level);
    // Real time with the budget (proposal 10), before any thread goes real
    // time.
    chibio_cq::rt::init_realtime(chibio_cq::rt::Budget::KILL);
    install_panic_hook();
    install_signal_handlers();
    let code = match run(cli) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("chibio-hal: {e:#}");
            std::process::ExitCode::FAILURE
        }
    };
    drop(log);
    code
}
