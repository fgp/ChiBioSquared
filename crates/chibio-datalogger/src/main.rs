//! `chibio-datalogger` — the datalogger process (docs/design.md
//! 7.7): takes the reactors' records and state over the command
//! queue, commits the records every `--commit-interval`, and serves
//! subscriptions. Serves `<socket-dir>/datalogger.sock` (the stack) and
//! `<socket-dir>/datalogger.ext.sock` (the RPC service), and holds
//! `<socket-dir>/datalogger.lock` (with its pid) for its whole life.
//!
//! At start it opens the experiment the supervisor's current-experiment
//! pointer names, if that hasn't ended; while that fails it tries again
//! every 5 s (`datalogger/alert/open` says why). On SIGTERM, SIGINT or the end of
//! its parent pipe (`--parent-pipe`) it runs the stop sequence of design.md
//! 7.7: it commits what it holds, writes what still arrives until every
//! reactor's connection has ended (at most 30 s), writes the clean-stop
//! mark if they all did, checkpoints the WAL and exits. A second signal
//! exits at once (what is held is then lost, marked as a gap later).
//!
//! Exit codes: 0 after a clean shutdown; 1 if it could not start (lock held,
//! socket in use) or the final commit failed.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use chibio_clock::{Signal, SystemClock};
use chibio_cq::pidlock::{self, PidLock};
use chibio_datalogger::{Datalogger, DataloggerConfig, STOP_WAIT, serve};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "chibio-datalogger", version, about = "Chi.Bio datalogger: records and state of the reactors")]
struct Args {
    /// Socket directory: `datalogger.sock`, `datalogger.ext.sock`,
    /// `datalogger.lock` (default: $CHIBIO_SOCKET_DIR or /tmp/chibio, as
    /// the rest of the stack).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Data root (`state/`, `experiments/`), as the supervisor's.
    #[arg(long, env = "CHIBIO_DATA_DIR", default_value = chibio_datalogger::DEFAULT_DATA_ROOT)]
    data_root: PathBuf,
    /// Seconds between commits of all devices.
    #[arg(long, env = "CHIBIO_COMMIT_INTERVAL", default_value = "60", value_parser = parse_seconds)]
    commit_interval: Duration,
    /// Log filter (`error|warn|info|debug|trace` or an `EnvFilter` string);
    /// `RUST_LOG` overrides it.
    #[arg(long, default_value = "info")]
    log_level: String,
    /// The read end of the supervisor's pipe (design.md 5; the supervisor
    /// passes 3): at its end of file the datalogger stops as on SIGTERM.
    #[arg(long)]
    parent_pipe: Option<i32>,
}

fn parse_seconds(s: &str) -> Result<Duration, String> {
    let v: f64 = s.trim().trim_end_matches('s').parse().map_err(|e| format!("{s:?}: {e}"))?;
    if !(v.is_finite() && v > 0.0) {
        return Err(format!("{s:?}: must be a positive number of seconds"));
    }
    Ok(Duration::from_secs_f64(v))
}

static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_signal(_: libc::c_int) {
    // A second signal means the shutdown hangs (a stuck disk): leave at
    // once. What is held is lost and becomes a marked gap.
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

fn main() -> ExitCode {
    let args = Args::parse();
    // Not real time (design.md 11.6): explicitly `SCHED_OTHER`, nice 0, before
    // any thread starts (they inherit it). The supervisor starts this
    // process in a session (and autogroup) of its own.
    chibio_cq::rt::init(chibio_cq::rt::mode_from_env());
    chibio_cq::rt::set_current("main", chibio_cq::rt::NORMAL);
    chibio_cq::logging::init(&args.log_level, &[]);
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::from(1)
        }
    }
}

fn run(args: &Args) -> Result<(), String> {
    install_signal_handlers();
    if let Some(fd) = args.parent_pipe {
        chibio_cq::parent_pipe::watch(fd).map_err(|e| format!("the parent pipe: {e}"))?;
    }
    let socket_dir = chibio_cq::sock::socket_dir(args.socket_dir.as_deref());
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        socket_dir = %socket_dir.display(),
        data_root = %args.data_root.display(),
        commit_interval = ?args.commit_interval,
        "chibio-datalogger starting"
    );
    let dir = &socket_dir;
    if !dir.exists() {
        std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(chibio_cq::sock::DIR_MODE);
        std::fs::set_permissions(dir, mode).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // One datalogger per socket directory, held before anything is served
    // or opened; the supervisor finds (and adopts) the holder by it.
    let lock_path = dir.join("datalogger.lock");
    let _lock = PidLock::try_acquire(&lock_path).map_err(|e| {
        let holder = pidlock::holder(&lock_path).map_or("pid unknown".to_string(), |p| format!("pid {p}"));
        format!("another chibio-datalogger runs ({holder}): {}: {e}", lock_path.display())
    })?;

    let cfg = DataloggerConfig { commit_interval: args.commit_interval, ..DataloggerConfig::new(&args.data_root) };
    let ds = Datalogger::new(SystemClock::shared(), cfg);
    // (If it can't be opened, the committer tries again, `OPEN_RETRY`.)
    match ds.open_current() {
        Some(folder) => tracing::info!("current experiment {folder} open"),
        None => tracing::info!("no current experiment open"),
    }
    ds.spawn_committer().map_err(|e| format!("starting the committer: {e}"))?;
    ds.spawn_clock_watch().map_err(|e| format!("starting the clock watch: {e}"))?;
    let server = serve::serve(serve::server_builder(dir), ds.clone()).map_err(|e| format!("serving in {}: {e}", dir.display()))?;
    tracing::info!(incarnation = ds.incarnation(), "serving");

    while SIGNALS.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::info!("signal received: stopping");
    // The stop sequence (design.md 7.7): commit what is held; keep reading
    // and write what still arrives (the reactors' last records and
    // commits); when every reactor's connection has ended, or after
    // STOP_WAIT, stop reading, write the rest and the clean-stop mark (only
    // if every stream ended), checkpoint the WAL, exit.
    ds.begin_stop();
    let done = Arc::new(Signal::new());
    let writer = ds.spawn_shutdown_writer(done.clone()).map_err(|e| format!("starting the shutdown writer: {e}"))?;
    let t0 = Instant::now();
    while ds.reactors_connected() && t0.elapsed() < STOP_WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
    let clean = !ds.reactors_connected();
    if !clean {
        tracing::warn!("a reactor's connection is still open after {STOP_WAIT:?}: giving up waiting");
    }
    // Whatever was read is dispatched before the server stops.
    server.shutdown();
    done.raise();
    let _ = writer.join();
    ds.finish_stop(clean).map_err(|e| format!("final commit: {e}"))?;
    tracing::info!(clean, "chibio-datalogger stopped");
    Ok(())
}
