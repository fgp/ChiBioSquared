//! `chibio-supervisor` — the main process of `chibiosq.service`
//! (docs/design.md 5). It does no hardware work
//! itself.
//!
//! Start-up: clock trust, the parent pipe → serve its method table on the
//! command queue (`<socket-dir>/control.sock`, `control.ext.sock` for the
//! manager; lane `api`) → end what an earlier
//! supervisor left → start, in this order, `chibio-hal`,
//! `chibio-datalogger`, and once the HAL answers and has scanned, one
//! `chibio-reactor --device <id>` per present device. Each child gets the
//! read end of the supervisor's pipe as fd 3 (`--parent-pipe 3`): if the
//! supervisor dies, they all shut down. See `supervisor.rs` for monitoring
//! and rescans, `presence.rs` for the presence notices, and
//! docs/DEVELOPMENT.md ("Running the full stack").
//!
//! SIGTERM / SIGINT: stop the reactor processes (they send their final
//! records and commit), then the datalogger (it writes what still
//! arrives), then the HAL (all-off, watchdog stop), stop serving, exit 0.
//! Signals are counted by a plain handler; the process links no tokio.

mod cgroup;
mod children;
mod presence;
mod publish;
mod starvation;
mod supervisor;
mod trust;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::Context;
use chibio_clock::SystemClock;
use chibio_cq::services::supervisor::{self as wire, SyncSupervisor};
use clap::{Parser, ValueEnum};

use supervisor::{Config, Served, Supervisor};

#[derive(Clone, Copy, Debug, ValueEnum)]
enum BackendArg {
    Real,
    Sim,
}

#[derive(Parser, Debug)]
#[command(
    name = "chibio-supervisor",
    version,
    about = "Chi.Bio supervisor: HAL and reactor processes, experiments, clock trust"
)]
struct Args {
    /// HAL backend (passed to `chibio-hal`).
    #[arg(long, value_enum, default_value = "real")]
    backend: BackendArg,
    /// HAL configuration file (`chibio-hal --config`).
    #[arg(long)]
    hal_config: Option<PathBuf>,
    /// Socket directory (default: $CHIBIO_SOCKET_DIR or /tmp/chibio).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Data root (`state/`, `experiments/`).
    #[arg(long, env = "CHIBIO_DATA_DIR", default_value = "/var/lib/chibiosq")]
    data_dir: PathBuf,
    /// Directory of the `chibio-hal`, `chibio-reactor` and
    /// `chibio-datalogger` binaries (default: the directory of this
    /// executable).
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    /// The user's script library (default: `<data-dir>/scripts`), passed
    /// to the manager (`--script-dir`), which lists it and copies it into
    /// each new experiment. The supervisor itself doesn't read it.
    #[arg(long)]
    script_dir: Option<PathBuf>,
    /// The system script library (the shipped scripts), passed to the
    /// manager like `--script-dir`; searched before the user's: a user file
    /// with the path of a system file is not used (default: none).
    #[arg(long, env = "CHIBIO_SYSTEM_SCRIPT_DIR")]
    system_script_dir: Option<PathBuf>,
    /// systemd-timesyncd's flag file (tests point it elsewhere).
    #[arg(long, default_value = trust::TIMESYNC_FLAG)]
    ntp_flag: PathBuf,
    /// Do not ask `timedatectl` when the flag file is absent.
    #[arg(long)]
    no_timedatectl: bool,
    /// Do not set the system clock on `confirm_time` (tests without
    /// CAP_SYS_TIME); the trust state still becomes `UserConfirmed`.
    #[arg(long)]
    no_set_system_clock: bool,
    /// Seconds between periodic rescans.
    #[arg(long, default_value_t = 60.0)]
    rescan_interval: f64,
    /// Seconds between liveness polls of each child.
    #[arg(long, default_value_t = 5.0)]
    ping_interval: f64,
    /// Consecutive failed polls before a running real-time child (the HAL,
    /// a reactor) is stopped.
    #[arg(long, default_value_t = 6)]
    max_poll_failures: u32,
    /// Seconds without an answer to its liveness call before a
    /// non-real-time child (the datalogger) is stopped.
    #[arg(long, default_value_t = 60.0)]
    nonrt_liveness_timeout: f64,
    /// Seconds a process left by an earlier supervisor gets to stop by
    /// itself (it saw the end of its parent pipe) before SIGTERM.
    #[arg(long, default_value_t = 45.0)]
    leftover_wait: f64,
    /// Seconds a new HAL gets to become ready.
    #[arg(long, default_value_t = 120.0)]
    hal_ready_timeout: f64,
    /// Seconds a new reactor process gets to answer. It starts idle and
    /// reads no records (a join comes later, from the manager), so this
    /// only bounds a hang at start; the value is a leftover of the old
    /// design, when a start read the experiment's records (docs/todos.md).
    #[arg(long, default_value_t = 600.0)]
    reactor_ready_timeout: f64,
    /// Upper bound of the respawn back-off, seconds.
    #[arg(long, default_value_t = 60.0)]
    max_backoff: f64,
    /// Memory limit of each reactor process, MiB (cgroup v2 `memory.max`,
    /// v1 `memory.limit_in_bytes`; 0: none). Needs the supervisor's cgroup delegated (`Delegate=memory`
    /// in `chibiosq.service`); without that the reactors run without it.
    #[arg(long, env = "CHIBIO_REACTOR_MEMORY_MAX", default_value_t = REACTOR_MEMORY_MAX_MIB)]
    reactor_memory_max: u64,
    /// Sim: occupied slots (`chibio-hal --sim-reactors`).
    #[arg(long)]
    sim_reactors: Option<String>,
    /// Sim: seed (`chibio-hal --sim-seed`).
    #[arg(long)]
    sim_seed: Option<u64>,
    /// Sim: initial temperature (`chibio-hal --sim-initial-temp`).
    #[arg(long)]
    sim_initial_temp: Option<f64>,
    /// Sim: initial culture density (`chibio-hal --sim-initial-od`).
    #[arg(long)]
    sim_initial_od: Option<f64>,
    /// Sim: doubling time in minutes (`chibio-hal --sim-doubling-time`).
    #[arg(long)]
    sim_doubling_time: Option<f64>,
    /// Sim: real-hardware operation durations.
    #[arg(long)]
    sim_nominal_latency: bool,
    /// Sim: model the hardware watchdog.
    #[arg(long)]
    sim_watchdog_powers_reactors: bool,
    /// The board's hardware watchdog for the starvation watchdog to arm
    /// (design.md 11.7; `chibiosq.service`: `/dev/watchdog0`). Default:
    /// none, only the soft path: a supervisor killed with SIGKILL leaves an
    /// armed watchdog armed, and the board resets 60 s later unless a new
    /// supervisor pets it, which only systemd's restart ensures.
    #[arg(long)]
    watchdog_device: Option<PathBuf>,
    /// Internal: run the starvation watchdog's salvage and exit (started by
    /// the supervisor itself, design.md 11.7).
    #[arg(long, hide = true)]
    salvage: bool,
}

/// The default memory limit of a reactor process, MiB. Measured
/// (2026-12-17, x86_64 release build, simulator, 8 reactors with the six
/// standard scripts, thermostat and od active, 4 min): cgroup
/// `memory.peak` about 6 MiB per reactor (4 MiB anonymous, VmRSS 12 MB
/// with the shared binary pages). 32 MiB leaves five times that for
/// larger scripts; 8 reactors at the limit take 256 MiB, half the
/// BeagleBone's RAM.
const REACTOR_MEMORY_MAX_MIB: u64 = 32;

/// SIGTERM and SIGINT received so far.
static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    SIGNALS.fetch_add(1, Ordering::SeqCst);
}

fn install_signal_handlers() {
    let handler = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
    // SAFETY: installing a handler that only touches an atomic.
    unsafe {
        libc::signal(libc::SIGTERM, handler);
        libc::signal(libc::SIGINT, handler);
    }
}

fn main() -> anyhow::Result<()> {
    // First, so that `--help` and `--version` only print.
    let args = Args::parse();
    if args.salvage {
        chibio_cq::logging::init("info", &[]);
        starvation::salvage_main();
        return Ok(());
    }
    install_signal_handlers();
    // Non-blocking: a stalled log reader must not stop the supervision.
    chibio_cq::logging::init("info", &[]);
    // Real time with the budget (design.md 11.6), before any thread goes real
    // time.
    chibio_cq::rt::init_realtime(chibio_cq::rt::Budget::KILL);
    let socket_dir = chibio_cq::sock::socket_dir(args.socket_dir.as_deref());
    let bin_dir = match args.bin_dir {
        Some(d) => d,
        None => std::env::current_exe()
            .context("locating this executable")?
            .parent()
            .map(PathBuf::from)
            .context("the executable has no directory")?,
    };
    let mut hal_args = Vec::new();
    if let Some(r) = args.sim_reactors {
        hal_args.extend(["--sim-reactors".to_string(), r]);
    }
    if let Some(s) = args.sim_seed {
        hal_args.extend(["--sim-seed".to_string(), s.to_string()]);
    }
    if let Some(t) = args.sim_initial_temp {
        hal_args.extend(["--sim-initial-temp".to_string(), t.to_string()]);
    }
    if let Some(o) = args.sim_initial_od {
        hal_args.extend(["--sim-initial-od".to_string(), o.to_string()]);
    }
    if let Some(t) = args.sim_doubling_time {
        hal_args.extend(["--sim-doubling-time".to_string(), t.to_string()]);
    }
    if args.sim_nominal_latency {
        hal_args.push("--sim-nominal-latency".into());
    }
    if args.sim_watchdog_powers_reactors {
        hal_args.push("--sim-watchdog-powers-reactors".into());
    }
    let secs = Duration::from_secs_f64;
    let cfg = Config {
        backend: match args.backend {
            BackendArg::Real => "real".into(),
            BackendArg::Sim => "sim".into(),
        },
        hal_config: args.hal_config.map(|p| supervisor::absolute(&p)),
        hal_args,
        socket_dir,
        data_dir: args.data_dir,
        bin_dir,
        script_dir: args.script_dir.map(|p| supervisor::absolute(&p)),
        system_script_dir: args.system_script_dir.map(|p| supervisor::absolute(&p)),
        ntp_flag: args.ntp_flag,
        timedatectl: !args.no_timedatectl,
        set_system_clock: !args.no_set_system_clock,
        rescan_interval: secs(args.rescan_interval),
        ping_interval: secs(args.ping_interval),
        max_poll_failures: args.max_poll_failures.max(1),
        nonrt_liveness_timeout: secs(args.nonrt_liveness_timeout),
        leftover_wait: secs(args.leftover_wait),
        hal_ready_timeout: secs(args.hal_ready_timeout),
        reactor_ready_timeout: secs(args.reactor_ready_timeout),
        max_backoff: secs(args.max_backoff),
        // Longer than the reactor's own bounded shutdown (25 s,
        // chibio-control main.rs `SHUTDOWN_BOUND`), so a restart lets it
        // finish its final checkpoint and release; the
        // same 30 s as the supervisor's own shutdown.
        stop_grace: Duration::from_secs(30),
        reactor_memory_max: args.reactor_memory_max << 20,
    };
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        backend = %cfg.backend,
        data_dir = %cfg.data_dir.display(),
        system_script_dir = ?cfg.system_script_dir,
        socket_dir = %cfg.socket_dir.display(),
        bin_dir = %cfg.bin_dir.display(),
        "chibio-supervisor starting"
    );

    // Before anything else runs: it watches the CPU, not the stack.
    let watchdog = starvation::Watchdog::start(
        starvation::Config::new(args.watchdog_device, &cfg.data_dir),
        Arc::new(starvation::reboot_now),
    );
    let sup = Supervisor::new(cfg, SystemClock::shared())?;
    let socket_dir = sup.cfg.socket_dir.clone();
    let builder =
        wire::server_builder()
            .listener(wire::socket_path(&socket_dir))
            .ext_listener(wire::ext_socket_path(&socket_dir))
            .dispatcher_sched(chibio_cq::rt::prio::SUPERVISOR);
    let server = wire::serve(builder, Arc::new(SyncSupervisor::new(Arc::new(Served(sup.clone())))))
        .with_context(|| format!("serving in {} (is another supervisor running?)", socket_dir.display()))?;
    tracing::info!(paths = ?server.paths(), "serving");
    // `cq-dispatch` watches the system state's data-stream connection.
    sup.set_poster(server.poster());
    sup.start();

    while SIGNALS.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::info!("SIGTERM or SIGINT: shutting down");
    // First: systemd may SIGKILL a stop that takes too long, and a killed
    // supervisor would leave the hardware watchdog armed.
    watchdog.disarm();

    sup.shutdown();
    server.shutdown();
    tracing::info!("chibio-supervisor stopped");
    Ok(())
}
