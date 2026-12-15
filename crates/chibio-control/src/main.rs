//! `chibio-reactor --device <id>` — one process per present reactor
//! (docs/design.md, "Reactor process").
//!
//! * Connects to the HAL (`HalClient`, lazy reconnect; while the HAL is
//!   unreachable the run pauses with its state kept and resumes when it is
//!   back, re-applying outputs after a `boot_epoch` change).
//! * Joins the current experiment from `state/current_experiment.json`
//!   (resuming a run that was running).
//! * Serves its method table on the command queue:
//!   `<socket-dir>/reactor-<device-id>.sock` (the supervisor) and
//!   `reactor-<device-id>.ext.sock` (outside clients), with the lanes
//!   `api`, `lifecycle` and `measure` (`coordinator::serve`).
//! * Sends its records, checkpoints and current state to the datalogger
//!   (`<socket-dir>/datalogger.sock`), and loads a run from it.
//! * Clock trust: the supervisor's `time_status` over the command queue
//!   (interim, until the reactor's clock trust goes in WP13b2), or
//!   systemd-timesyncd's flag file when the supervisor is unreachable.
//! * `--parent-pipe 3` (from the supervisor): end of file there is a
//!   SIGTERM (`chibio_cq::parent_pipe`).
//! * SIGTERM / SIGINT: stop serving, stop the scripts, send the records,
//!   write a forced checkpoint (the run resumes after a restart), release the
//!   leases, exit 0. Bounded: a second signal, or 25 s, releases the leases
//!   and exits 1 without the final checkpoint. Signals are counted by a
//!   plain handler; the process links no tokio.

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::Context;
use chibio_api::hal::Controller;
use chibio_api::ids::DeviceId;
use chibio_clock::SystemClock;
use chibio_control::coordinator::trust::{ClockTrustSource, SupervisorTrust, TimesyncFile};
use chibio_control::coordinator::datalink::DataloggerLink;
use chibio_control::coordinator::{BootClock, Coordinator, CoordinatorConfig};
use chibio_control::storage::DEFAULT_DATA_DIR;
use chibio_cq::service::CallOptions;
use chibio_cq::services::datalogger::{ReactorDatalogger, socket_path};
use chibio_cq::services::hal::HalClient;
use chibio_cq::services::reactor as reactor_wire;
use chibio_cq::services::supervisor::{self as supervisor_wire, SupervisorClient};
use clap::Parser;

/// Deadline of the reactor's polls of the HAL (`info`, `hal_info`).
const HAL_POLL_DEADLINE: Duration = Duration::from_secs(3);
/// How long a clean shutdown may take before the process leaves anyway.
/// Must stay below the supervisor's `stop_grace` (30 s), which sends SIGKILL.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(25);
/// How long the hurried exit waits for the leases to be released.
const RELEASE_BOUND: Duration = Duration::from_secs(5);
/// Deadline of the datalogger's `open` and `commit` (a commit of everything
/// held): with the send queue's drain it stays within the coordinator's
/// wait for a forced point (`sink::FORCED_WAIT`) and the shutdown bound.
const DATALOGGER_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Parser, Debug)]
#[command(
    name = "chibio-reactor",
    version,
    about = "Chi.Bio reactor process (one per device)"
)]
struct Args {
    /// Device ID of the reactor (the IR thermometer's ID).
    #[arg(long)]
    device: String,
    /// Socket directory (default: $CHIBIO_SOCKET_DIR or /tmp/chibio).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Data root.
    #[arg(long, env = "CHIBIO_DATA_DIR", default_value = DEFAULT_DATA_DIR)]
    data_dir: PathBuf,
    /// HAL socket (default: <socket-dir>/hal.sock).
    #[arg(long)]
    hal_socket: Option<PathBuf>,
    /// Datalogger socket (default: <socket-dir>/datalogger.sock).
    #[arg(long)]
    datalogger_socket: Option<PathBuf>,
    /// Do not ask the supervisor for the clock trust state; use only
    /// /run/systemd/timesync/synchronized.
    #[arg(long)]
    no_supervisor: bool,
    /// The read end of the supervisor's pipe (proposal 7; the supervisor
    /// passes 3): at its end of file the process shuts down as on SIGTERM.
    #[arg(long)]
    parent_pipe: Option<i32>,
}

/// A panic of the coordinator's maintenance thread or the adapter thread
/// would leave a process that still serves RPCs but no longer expires manual
/// sessions, checkpoints, flushes records or drives the outputs: abort, so
/// the supervisor restarts the reactor (the same rule as the HAL's threads).
/// Panics elsewhere (RPC handlers, script threads) are caught where they
/// happen and not affected.
fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("<unnamed>").to_string();
        tracing::error!(thread = %name, "panic: {info}");
        default(info);
        if name == "coordinator" || name == "adapters" {
            // (Not `eprintln!`, which panics if stderr cannot be written.)
            let _ = writeln!(std::io::stderr(), "chibio-reactor: panic in thread {name}: aborting");
            std::process::abort();
        }
    }));
}

/// SIGTERM and SIGINT received so far (counted by [`on_signal`]).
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
    install_panic_hook();
    // Before the parent pipe's watcher, which raises SIGTERM.
    install_signal_handlers();
    // Non-blocking: a stalled log reader must not stop the control loops.
    let log = chibio_cq::logging::init("info");
    let args = Args::parse();
    let device =
        DeviceId::new(args.device.clone()).map_err(|e| anyhow::anyhow!("--device: {e}"))?;
    let socket_dir = chibio_cq::sock::socket_dir(args.socket_dir.as_deref());
    let hal_socket = args
        .hal_socket
        .clone()
        .unwrap_or_else(|| chibio_cq::services::hal::socket_path(&socket_dir));
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        device = %device,
        data_dir = %args.data_dir.display(),
        socket_dir = %socket_dir.display(),
        "chibio-reactor starting"
    );

    // One process per device: held for our whole life, before any file of
    // the device is touched.
    let lock_path = reactor_wire::lock_path(&socket_dir, &device);
    std::fs::create_dir_all(&socket_dir).with_context(|| format!("creating {}", socket_dir.display()))?;
    let _lock = chibio_cq::pidlock::PidLock::try_acquire(&lock_path).map_err(|e| {
        let holder = chibio_cq::pidlock::holder(&lock_path);
        anyhow::anyhow!(
            "another chibio-reactor serves {device} ({}): {e}",
            holder.map_or("pid unknown".to_string(), |p| format!("pid {p}"))
        )
    })?;

    if let Some(fd) = args.parent_pipe {
        chibio_cq::parent_pipe::watch(fd).context("the parent pipe")?;
    }
    // `info` and `hal_info` are answered from memory by the HAL and polled
    // every 2 s: a short deadline, so three failed polls of a hung HAL pause
    // the run within ≈ 15 s rather than 3 × 30 s.
    let hal_options = CallOptions {
        method_deadlines: [("info", HAL_POLL_DEADLINE), ("hal_info", HAL_POLL_DEADLINE)]
            .into_iter()
            .map(|(m, d)| (m.to_string(), d))
            .collect(),
        ..Default::default()
    };
    let hal: Arc<dyn Controller> =
        Arc::new(HalClient::new(&hal_socket, format!("reactor-{device}")).with_options(hal_options));
    let ds_socket = args.datalogger_socket.clone().unwrap_or_else(|| socket_path(&socket_dir));
    let datalogger: Arc<dyn DataloggerLink> = Arc::new(
        ReactorDatalogger::new(&ds_socket, format!("reactor-{device}")).with_options(CallOptions {
            method_deadlines: [("open", DATALOGGER_DEADLINE), ("commit", DATALOGGER_DEADLINE)]
                .into_iter()
                .map(|(m, d)| (m.to_string(), d))
                .collect(),
            ..Default::default()
        }),
    );
    let fallback = Box::new(TimesyncFile::default());
    let trust: Arc<dyn ClockTrustSource> = if args.no_supervisor {
        Arc::new(TimesyncFile::default())
    } else {
        Arc::new(SupervisorTrust {
            supervisor: SupervisorClient::new(supervisor_wire::socket_path(&socket_dir), format!("reactor-{device}/trust")),
            fallback,
        })
    };
    let mut cfg = CoordinatorConfig::new(device.clone(), &args.data_dir);
    cfg.boot = BootClock::kernel();
    let coordinator = Coordinator::new(cfg, SystemClock::shared(), hal, trust, datalogger)
        .map_err(|e| anyhow::anyhow!("starting the coordinator: {e}"))?;
    match coordinator.join_current() {
        Ok(Some(e)) => tracing::info!(experiment = %e.folder, "joined the current experiment"),
        Ok(None) => tracing::info!("no current experiment"),
        Err(e) => tracing::error!("joining the current experiment: {e}"),
    }

    let server = chibio_control::coordinator::serve(&socket_dir, &device, coordinator.clone())
        .with_context(|| format!("serving in {}", socket_dir.display()))?;
    tracing::info!(paths = ?server.paths(), "serving");

    // Wait for a signal; then shut down on a helper thread, bounded: a second
    // signal or `SHUTDOWN_BOUND` ends the wait. Either way the leases are
    // released (outputs go safe) before the process exits.
    while SIGNALS.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::info!("SIGTERM or SIGINT: shutting down");

    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let c = coordinator.clone();
    std::thread::Builder::new()
        .name("shutdown".into())
        .spawn(move || {
            // Stop serving first (a lane busy with a measurement is waited
            // for, within the bound below), then the coordinator's shutdown.
            server.shutdown();
            c.shutdown();
            let _ = done_tx.send(());
        })
        .context("spawning the shutdown thread")?;
    let t0 = Instant::now();
    let clean = loop {
        match done_rx.recv_timeout(Duration::from_millis(50)) {
            Ok(()) => break true,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break false,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
        if SIGNALS.load(Ordering::SeqCst) >= 2 {
            tracing::warn!("second signal: leaving at once");
            break false;
        }
        if t0.elapsed() >= SHUTDOWN_BOUND {
            tracing::error!("shutdown took longer than {SHUTDOWN_BOUND:?}: leaving");
            break false;
        }
    };
    if clean {
        tracing::info!("checkpoint written; exiting");
        return Ok(());
    }
    // Hurried exit: all-off through the lease release (bounded: it waits for
    // the adapter's current HAL call), then out. The run resumes from the
    // last checkpoint.
    let c = coordinator.clone();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let _ = std::thread::Builder::new().name("release".into()).spawn(move || {
        c.release_all();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(RELEASE_BOUND);
    tracing::error!("exiting without a final checkpoint");
    drop(log);
    std::process::exit(1);
}
