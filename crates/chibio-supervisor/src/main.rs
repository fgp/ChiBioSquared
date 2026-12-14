//! `chibio-supervisor` — the main process of `chibio-control.service`
//! (docs/design.md, "Supervisor"). It does no hardware work itself.
//!
//! Start-up: clock trust → current experiment (pointer repaired before any
//! reactor reads it) → serve `ControlService` on `<socket-dir>/control.sock`
//! → spawn `chibio-hal` and wait until it answers → `scan` → one
//! `chibio-reactor --device <id>` per present device. Children that survive
//! an earlier supervisor (found by their sockets) are adopted instead of
//! spawned. See `supervisor.rs` for monitoring, rescans and experiments, and
//! docs/DEVELOPMENT.md ("Running the full stack").
//!
//! SIGTERM / SIGINT: stop the reactor processes (they write their final
//! checkpoints), then the HAL (all-off, watchdog stop), stop serving, exit 0.

mod children;
mod supervisor;
mod trust;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use chibio_clock::SystemClock;
use chibio_rpc::runtime::RpcRuntime;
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
    #[arg(long, env = "CHIBIO_DATA_DIR", default_value = chibio_control::storage::DEFAULT_DATA_DIR)]
    data_dir: PathBuf,
    /// Directory of the `chibio-hal` and `chibio-reactor` binaries (default:
    /// the directory of this executable).
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    /// The user's script library for the reactors (default: their default,
    /// `<data-dir>/scripts`).
    #[arg(long)]
    script_dir: Option<PathBuf>,
    /// The system script library (the shipped scripts) for the reactors,
    /// searched before the user's (default: none).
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
    /// Seconds between durability ticks (`wal_checkpoint(PASSIVE)` of the
    /// experiment database: the one fsync that makes the commits durable).
    #[arg(long, default_value_t = 900.0)]
    wal_checkpoint_interval: f64,
    /// Seconds between liveness polls of each child.
    #[arg(long, default_value_t = 5.0)]
    ping_interval: f64,
    /// Consecutive failed polls before a running child is killed.
    #[arg(long, default_value_t = 6)]
    max_poll_failures: u32,
    /// Seconds a new HAL gets to become ready.
    #[arg(long, default_value_t = 120.0)]
    hal_ready_timeout: f64,
    /// Seconds a new reactor process gets to answer (joining a long
    /// experiment reads its records first).
    #[arg(long, default_value_t = 600.0)]
    reactor_ready_timeout: f64,
    /// Upper bound of the respawn back-off, seconds.
    #[arg(long, default_value_t = 60.0)]
    max_backoff: f64,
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
}

fn main() -> anyhow::Result<()> {
    // A log line that cannot be written is lost, not reported with `eprintln!`
    // (which panics when stderr fails too).
    tracing_subscriber::fmt()
        .log_internal_errors(false)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let args = Args::parse();
    let socket_dir = chibio_rpc::socket_dir(args.socket_dir.as_deref());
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
        wal_checkpoint_interval: secs(args.wal_checkpoint_interval),
        ping_interval: secs(args.ping_interval),
        max_poll_failures: args.max_poll_failures.max(1),
        hal_ready_timeout: secs(args.hal_ready_timeout),
        reactor_ready_timeout: secs(args.reactor_ready_timeout),
        max_backoff: secs(args.max_backoff),
        // Longer than the reactor's own bounded shutdown (25 s,
        // chibio-control main.rs `SHUTDOWN_BOUND`), so a restart lets it
        // finish its final checkpoint and release; the
        // same 30 s as the supervisor's own shutdown.
        stop_grace: Duration::from_secs(30),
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

    let rt = RpcRuntime::new().context("RPC runtime")?;
    let control_socket = chibio_rpc::control_socket(&cfg.socket_dir);
    let sup = Supervisor::new(cfg, SystemClock::shared(), rt.handle())?;
    let listener = chibio_rpc::sock::bind(&control_socket).with_context(|| {
        format!(
            "binding {} (is another supervisor running?)",
            control_socket.display()
        )
    })?;
    let server =
        chibio_rpc::server::serve_supervisor(&rt.handle(), listener, Arc::new(Served(sup.clone())))
            .context("serving ControlService")?;
    tracing::info!(socket = %control_socket.display(), "serving ControlService");
    sup.start();

    rt.handle().block_on(async {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("SIGINT handler");
        tokio::select! {
            _ = term.recv() => tracing::info!("SIGTERM: shutting down"),
            _ = int.recv() => tracing::info!("SIGINT: shutting down"),
        }
    });

    sup.shutdown();
    server.shutdown();
    tracing::info!("chibio-supervisor stopped");
    Ok(())
}
