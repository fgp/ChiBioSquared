//! `chibio-manager` — the manager process (docs/design.md
//! 2.1): the outside clients' tarpc services on
//! `<socket-dir>/control.json.sock`, `hal.json.sock` and
//! `reactors.json.sock`, forwarded over the command queue; the
//! supervisor's presence notices and `ping` on `manager.sock`. Holds
//! `<socket-dir>/manager.lock` (with its pid) for its whole life.
//!
//! Stops on SIGTERM, SIGINT or the end of its parent pipe (`--parent-pipe`):
//! it holds nothing that needs saving, so it just closes its sockets (a
//! second signal exits at once).
//!
//! Exit codes: 0 after a stop; 1 if it could not start (lock held, socket
//! in use).
//!
//! **Offline mode** (design.md 7.11): `chibio-manager --offline <command>
//! [<json-args>] --data-root …` answers one read of the stack's data
//! without the stack, as the served call would, and prints the reply as
//! JSON: `experiments`, `experiment_state`, `experiment_scripts`,
//! `export_page`, `history`, `records`,
//! `query`; `<json-args>` is an object with the call's arguments (missing
//! ones are `null`). Refused while a manager holds the lock (the stack
//! runs); it holds the lock itself meanwhile. `chibioctl --offline` runs
//! it. Exit code 1 with the error on stderr.
//!
//! Besides those, `describe_scripts {"root": DIR}` loads the library root
//! `DIR` alone (no data root, no lock: also while the stack runs) and
//! prints what an experiment's creation records of a copy of it in the
//! table `scripts`: an array, by path, of `{"path", "sha256", "info",
//! "error"}`, `info` the column's JSON text or `null`, `error` the reason
//! the file does not load or `null`
//! (deploy/upgrade-during-experiment.sh).

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chibio_cq::pidlock::{self, PidLock};
use chibio_manager::local::LocalConfig;
use chibio_manager::server::{Manager, ManagerConfig};
use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "chibio-manager", version, about = "Chi.Bio manager: the outside clients' door to the stack")]
struct Args {
    /// Socket directory (default: $CHIBIO_SOCKET_DIR or /tmp/chibio, as the
    /// rest of the stack).
    #[arg(long)]
    socket_dir: Option<PathBuf>,
    /// Data root (`state/`, `experiments/`), as the supervisor's.
    #[arg(long, env = "CHIBIO_DATA_DIR", default_value = "/var/lib/chibiosq")]
    data_root: PathBuf,
    /// The user's script library (default: `<data-root>/scripts`).
    #[arg(long, env = "CHIBIO_SCRIPT_DIR")]
    script_dir: Option<PathBuf>,
    /// The system scripts, searched before the user's library.
    #[arg(long, env = "CHIBIO_SYSTEM_SCRIPT_DIR")]
    system_script_dir: Option<PathBuf>,
    /// Worker threads of the runtime.
    #[arg(long, default_value_t = 2)]
    workers: usize,
    /// Log filter (`error|warn|info|debug|trace` or an `EnvFilter` string);
    /// `RUST_LOG` overrides it.
    #[arg(long, default_value = "info")]
    log_level: String,
    /// The read end of the supervisor's pipe (design.md 5; the supervisor
    /// passes 3): at its end of file the manager stops as on SIGTERM.
    #[arg(long)]
    parent_pipe: Option<i32>,
    /// The `journalctl` program `logs` runs (a fake one for development
    /// without a journal).
    #[arg(long, env = "CHIBIO_JOURNALCTL", default_value = "journalctl")]
    journalctl: PathBuf,
    /// Offline mode: one command and its arguments as a JSON object.
    #[arg(long, num_args = 1..=2, value_names = ["COMMAND", "JSON_ARGS"])]
    offline: Option<Vec<String>>,
}

static SIGNALS: AtomicUsize = AtomicUsize::new(0);

extern "C" fn on_signal(_: libc::c_int) {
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
    if let Some(cmd) = &args.offline {
        return match offline(&args, cmd) {
            Ok(out) => {
                println!("{out}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("chibio-manager --offline: {e}");
                ExitCode::from(1)
            }
        };
    }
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
    let dir = chibio_cq::sock::socket_dir(args.socket_dir.as_deref());
    let script_dir = args.script_dir.clone().unwrap_or_else(|| args.data_root.join("scripts"));
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        socket_dir = %dir.display(),
        data_root = %args.data_root.display(),
        script_dir = %script_dir.display(),
        "chibio-manager starting"
    );
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(chibio_cq::sock::DIR_MODE);
        std::fs::set_permissions(&dir, mode).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    // One manager per socket directory; the supervisor finds the holder by
    // it.
    let lock_path = chibio_manager::lock_path(&dir);
    let _lock = PidLock::try_acquire(&lock_path).map_err(|e| {
        let holder = pidlock::holder(&lock_path).map_or("pid unknown".to_string(), |p| format!("pid {p}"));
        format!("another chibio-manager runs ({holder}): {}: {e}", lock_path.display())
    })?;
    let mut local = LocalConfig::new(args.data_root.clone(), script_dir, args.system_script_dir.clone());
    local.log_source = std::sync::Arc::new(chibio_manager::journal::JournalCtl { program: args.journalctl.clone() });
    let cfg = ManagerConfig {
        socket_dir: dir.clone(),
        local,
        workers: args.workers,
    };
    let manager = Manager::start(cfg).map_err(|e| format!("serving in {}: {e}", dir.display()))?;
    while SIGNALS.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(50));
    }
    tracing::info!("signal received: stopping");
    manager.shutdown();
    tracing::info!("chibio-manager stopped");
    Ok(())
}

/// Offline mode (see the module docs).
fn offline(args: &Args, cmd: &[String]) -> Result<String, String> {
    use chibio_cq::MonoNs;
    use serde_json::Value as J;
    let a: serde_json::Map<String, J> = match cmd.get(1) {
        Some(s) => serde_json::from_str(s).map_err(|e| format!("the arguments: {e}"))?,
        None => serde_json::Map::new(),
    };
    fn arg<T: serde::de::DeserializeOwned>(a: &serde_json::Map<String, J>, k: &str) -> Result<T, String> {
        serde_json::from_value(a.get(k).cloned().unwrap_or(J::Null)).map_err(|e| format!("argument {k}: {e}"))
    }
    // Reads no data of the stack: no lock.
    if cmd[0] == "describe_scripts" {
        return describe_scripts(&arg::<PathBuf>(&a, "root")?);
    }
    let dir = chibio_cq::sock::socket_dir(args.socket_dir.as_deref());
    let lock_path = chibio_manager::lock_path(&dir);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let _lock = PidLock::try_acquire(&lock_path).map_err(|_| {
        let holder = pidlock::holder(&lock_path).map_or("pid unknown".to_string(), |p| format!("pid {p}"));
        format!("the stack runs (chibio-manager, {holder}): use the online commands")
    })?;
    let script_dir = args.script_dir.clone().unwrap_or_else(|| args.data_root.join("scripts"));
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    let local = chibio_manager::local::Local::new(
        LocalConfig::new(args.data_root.clone(), script_dir, args.system_script_dir.clone()),
        std::sync::Arc::new(chibio_manager::forward::Forwarder::new(&dir)),
        std::sync::Arc::new(chibio_manager::local::PresenceRecord::default()),
        chibio_manager::live::Live::new(&dir),
    );
    let d = MonoNs::after(chibio_cq::service::deadlines::LONG);
    let out: Result<J, chibio_api::control::ControlError> = rt.block_on(async {
        fn j<T: serde::Serialize>(r: Result<T, chibio_api::control::ControlError>) -> Result<J, chibio_api::control::ControlError> {
            r.map(|v| serde_json::to_value(v).unwrap_or(J::Null))
        }
        Ok(match cmd[0].as_str() {
            "experiments" => j(local.experiments(d).await)?,
            "experiment_state" => j(local.experiment_state(d, arg(&a, "experiment").map_err(bad)?).await)?,
            "experiment_scripts" => j(local
                .experiment_scripts(d, arg(&a, "experiment").map_err(bad)?, arg(&a, "include_sources").map_err(bad)?)
                .await)?,
            "export_page" => j(local
                .export_page(d, arg(&a, "experiment").map_err(bad)?, arg(&a, "device").map_err(bad)?, arg(&a, "page").map_err(bad)?)
                .await)?,
            "history" => j(local
                .history(
                    d,
                    arg(&a, "device").map_err(bad)?,
                    arg(&a, "experiment").map_err(bad)?,
                    arg(&a, "query").map_err(bad)?,
                    arg(&a, "page").map_err(bad)?,
                )
                .await)?,
            "records" => j(local
                .records(d, arg(&a, "device").map_err(bad)?, arg(&a, "experiment").map_err(bad)?, arg(&a, "query").map_err(bad)?)
                .await)?,
            "query" => {
                let params: Option<Vec<J>> = arg(&a, "params").map_err(bad)?;
                j(local
                    .query(d, arg(&a, "experiment").map_err(bad)?, arg(&a, "sql").map_err(bad)?, params.unwrap_or_default())
                    .await)?
            }
            other => {
                return Err(bad(format!(
                    "unknown command {other:?} (experiments, experiment_state, experiment_scripts, export_page, history, records, query, describe_scripts)"
                )));
            }
        })
    });
    let out = out.map_err(|e| e.to_string())?;
    serde_json::to_string(&out).map_err(|e| e.to_string())
}

/// `describe_scripts` (see the module docs).
fn describe_scripts(root: &std::path::Path) -> Result<String, String> {
    if !root.is_dir() {
        return Err(format!("no such directory: {}", root.display()));
    }
    let lib = chibio_script::library::ScriptLibrary::new(root);
    let mut files =
        chibio_manager::storage::describe_library(root, &|r, p| lib.describe(r, p)).map_err(|e| e.to_string())?;
    files.sort_by(|a, b| a.path.cmp(&b.path));
    let rows = files
        .iter()
        .map(|f| {
            let (info, error) = chibio_manager::storage::db::script_columns(f).map_err(|e| e.to_string())?;
            Ok(serde_json::json!({"path": f.path, "sha256": f.sha256, "info": info, "error": error}))
        })
        .collect::<Result<Vec<_>, String>>()?;
    serde_json::to_string(&rows).map_err(|e| e.to_string())
}

fn bad(message: String) -> chibio_api::control::ControlError {
    chibio_api::control::ControlError::InvalidArgument { message }
}
