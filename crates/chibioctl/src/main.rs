//! `chibioctl` — the command-line tool of the Chi.Bio stack, for users and
//! agents. It talks to the manager only (docs/design.md
//! 2.1): `control.json.sock` (the supervisor's calls and the manager's own:
//! experiments, the live state, `history`, `records`, `query`),
//! `reactors.json.sock` (the reactor processes) and `hal.json.sock` (the
//! HAL, for diagnostics).
//!
//! **Offline** (`--offline`): without the stack, `export`, `db query`,
//! `experiment list|state|history` and `reactor … records|history` run
//! `chibio-manager --offline` on the data root (`--data-dir`); refused
//! while the stack runs. `chibio-manager` is found next to `chibioctl` (a
//! development deploy: all binaries in one directory), else in
//! `../lib/chibiosq/` (the Debian package: `/usr/bin/chibioctl`,
//! `/usr/lib/chibiosq/chibio-manager`).
//!
//! `script test` runs `chibio-script-test` (found the same way, from
//! `chibio-testkit`; not in the package) with its arguments.
//!
//! A device (`<DEV>`) is a slot name (`M0`), a device ID, or a readable name
//! from the current experiment. `--json` prints machine-readable output.

/// `print!` / `println!` that end the process quietly (exit 0) when the
/// reader of stdout has gone (`chibioctl … | head`), instead of the std
/// macros' panic. SIGPIPE stays ignored, as Rust sets it: a closed socket
/// to the stack must stay an error, not a silent death.
macro_rules! print {
    ($($t:tt)*) => { $crate::write_stdout(format_args!($($t)*)) };
}
macro_rules! println {
    () => { $crate::write_stdout(format_args!("\n")) };
    ($($t:tt)*) => { $crate::write_stdout(format_args!("{}\n", format_args!($($t)*))) };
}

fn write_stdout(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    if let Err(e) = std::io::stdout().lock().write_fmt(args) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        panic!("failed printing to stdout: {e}");
    }
}

mod fault;
mod fmt;
mod manual;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chibio_api::control::{
    ControlError, ControlResult, CreateExperiment, ExperimentScriptFile, ExperimentState, ExportCursor, ExportPage, HistoryPage, HistoryQuery, HistoryRange, MeasureRequest, MemberSpec,
    QueryResult, ReactorControl, RecordFilter, RecordPage, RecordQuery, RunConfig, ScriptSpec,
};
use chibio_api::ids::{DeviceId, ManualSession, Slot};
use chibio_api::stream::{Entry, PlainValue, keys};
use chibio_api::vars::{Value, VarKind, VarName};
use chibio_api::watch::{WatchCursor, WatchFilter, WatchItem, WatchReply};
use chibio_manager::api::{ControlClient, HalClient, ReactorsClient};
use chibio_manager::facade::DeviceReactor;
use clap::{Parser, Subcommand};
use serde_json::{Value as Json, json};

#[derive(Parser)]
#[command(name = "chibioctl", version, about = "Chi.Bio command-line tool")]
struct Cli {
    /// Socket directory (default: $CHIBIO_SOCKET_DIR or /run/chibio).
    #[arg(long, global = true)]
    socket_dir: Option<PathBuf>,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    /// Without the stack: read the data root directly (`chibio-manager
    /// --offline`); refused while the stack runs.
    #[arg(long, global = true)]
    offline: bool,
    /// The data root of `--offline` (default: $CHIBIO_DATA_DIR or
    /// /var/lib/chibiosq).
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Overview: the system state (HAL, processes, clock, experiment) and
    /// the reactors.
    Status,
    /// The live state: a device's keys (default: the system's) under
    /// `--prefix`.
    State {
        device: Option<String>,
        #[arg(long, default_value = "")]
        prefix: String,
    },
    /// Rescan the slots now (new devices get a process).
    Rescan,
    /// Clock trust.
    Time {
        #[command(subcommand)]
        cmd: TimeCmd,
    },
    /// Experiments.
    #[command(alias = "exp")]
    Experiment {
        #[command(subcommand)]
        cmd: ExpCmd,
    },
    /// One reactor process.
    Reactor {
        /// Slot (M0), device ID or readable name.
        device: String,
        #[command(subcommand)]
        cmd: ReactorCmd,
    },
    /// An experiment's data, streamed: the zip the web UI's download gives
    /// (a CSV file per reactor, `settings.json`, `scripts/`), or with
    /// `--device` one reactor's CSV file.
    Export {
        /// Where to write; `-`: standard output.
        path: String,
        /// Experiment folder (default: the current one, else the newest).
        #[arg(long)]
        experiment: Option<String>,
        /// Only this reactor's CSV file instead of the zip (slot, ID or name).
        #[arg(long)]
        device: Option<String>,
    },
    /// The experiment database.
    Db {
        #[command(subcommand)]
        cmd: DbCmd,
    },
    /// HAL-level diagnostics (through the manager, which forwards them to
    /// the HAL).
    Hal {
        #[command(subcommand)]
        cmd: HalCmd,
    },
    /// Fault injection into the simulated hardware (simulator HAL only).
    Fault {
        #[command(subcommand)]
        cmd: FaultCmd,
    },
    /// Simulator control (through the manager to the HAL; the real HAL
    /// refuses it).
    Sim {
        #[command(subcommand)]
        cmd: SimCmd,
    },
    /// Scripts.
    Script {
        #[command(subcommand)]
        cmd: ScriptCmd,
    },
    /// Recording of variables beyond what the scripts declare: a recorded
    /// variable gets a history, which the plots and the CSV export read
    /// (design.md 7.14; without a subcommand: `list`).
    Record {
        #[command(subcommand)]
        cmd: Option<RecordCmd>,
    },
    /// System defaults of script settings: set in each reactor when it
    /// starts in a new experiment, as if the user had set them (without a
    /// subcommand: `list`).
    Defaults {
        #[command(subcommand)]
        cmd: Option<DefaultsCmd>,
    },
    /// Print the manager's live items (the state as it changes, records,
    /// history rows, the system state) until Ctrl-C.
    Watch {
        /// Only these devices (slot, ID or name; default: all).
        device: Vec<String>,
        /// Only keys under this prefix.
        #[arg(long, default_value = "")]
        prefix: String,
        /// Print the current state, then exit.
        #[arg(long)]
        once: bool,
    },
}

#[derive(Subcommand)]
enum DbCmd {
    /// Run SQL on the experiment database as given (read-write: the expert
    /// interface, no safeguards); prints the rows.
    Query {
        sql: String,
        /// A parameter (`?1`, `?2`, …) as JSON (`3`, `"text"`, `null`);
        /// repeatable.
        #[arg(long)]
        param: Vec<String>,
        /// Experiment folder (default: the current one).
        #[arg(long)]
        experiment: Option<String>,
    },
}

#[derive(Subcommand)]
enum TimeCmd {
    /// The clock trust state.
    Status,
    /// Confirm the time (sets the system clock while unconfirmed). TIME:
    /// epoch ms or YYYY-MM-DDTHH:MM:SSZ, e.g. `$(date +%s%3N)` on a trusted
    /// machine.
    Confirm { time: String },
}

#[derive(clap::Args)]
struct HistoryArgs {
    /// Variables (repeatable and/or comma-separated, like the web API's
    /// `names`), e.g. --names od.value,hw.temp.ir.
    #[arg(long, required = true, value_delimiter = ',')]
    names: Vec<String>,
    /// Start of the range, experiment seconds (default 0).
    #[arg(long)]
    from: Option<f64>,
    /// End of the range (default: now).
    #[arg(long)]
    to: Option<f64>,
    /// Buckets (points per series).
    #[arg(long, default_value_t = 500)]
    max_points: u32,
}

impl HistoryArgs {
    fn query(self) -> HistoryQuery {
        HistoryQuery { names: self.names, from_t_exp: self.from, to_t_exp: self.to, max_points: self.max_points }
    }
}

fn print_history(ctx: &Ctx, h: &chibio_api::control::HistoryRange) -> Result<()> {
    ctx.print(h, || {
        println!("range {:.1}..{:.1} s, bucket {:.2} s, up to seq {}", h.from_t_exp, h.to_t_exp, h.bucket_s, h.last_seq);
        for s in &h.series {
            println!("{} ({} points)", s.name, s.points.len());
            for p in &s.points {
                println!(
                    "  t={:>9.1}s {} mean={:.4} min={:.4} max={:.4} n={}",
                    p.t_exp,
                    p.t_real.map(fmt::iso).unwrap_or_else(|| "-".into()),
                    p.mean,
                    p.min,
                    p.max,
                    p.n,
                );
            }
        }
    })
}

#[derive(Subcommand)]
enum ExpCmd {
    /// Create an experiment (needs a trusted clock, or --confirm-time).
    Create {
        name: String,
        #[arg(long)]
        confirm_time: Option<String>,
    },
    /// The current experiment.
    Current,
    /// All experiments, newest first.
    List,
    /// End the current experiment (stops every run).
    End,
    /// The members' scripts and stored state (default: the current one).
    State {
        #[arg(long)]
        experiment: Option<String>,
    },
    /// Show or set the notes of an experiment (default: the current one).
    /// Give TEXT, or --file PATH (`-` = stdin), or --clear to set them.
    Notes {
        /// The new notes.
        text: Option<String>,
        /// Read the new notes from this file (`-` = stdin).
        #[arg(long, conflicts_with_all = ["text", "clear"])]
        file: Option<PathBuf>,
        /// Remove the notes.
        #[arg(long, conflicts_with = "text")]
        clear: bool,
        /// Experiment folder (default: the current one).
        #[arg(long)]
        experiment: Option<String>,
    },
    /// Variable history of a device in an experiment (default: the current
    /// one), committed or not.
    History {
        device: String,
        #[arg(long)]
        experiment: Option<String>,
        #[command(flatten)]
        query: HistoryArgs,
    },
    /// Set (or with --clear remove) a reactor's readable name.
    Name {
        device: String,
        name: Option<String>,
        #[arg(long)]
        clear: bool,
    },
}

#[derive(Subcommand)]
enum ReactorCmd {
    /// The reactor's `status/` and `run/` keys and its join status.
    Status,
    /// Variables (the `var/` keys; with --all also info/config ones).
    Vars {
        #[arg(long)]
        all: bool,
        /// Only names starting with this prefix.
        #[arg(long)]
        prefix: Option<String>,
    },
    /// Write a variable. A raw variable (`hw.heater.duty`,
    /// `hw.pump1.dir`, ...) is manual control in a manual session: it ends
    /// when the session is not renewed for 10 s (the output then goes
    /// safe), i.e. shortly after this command ends unless `--hold`.
    Set {
        name: String,
        value: String,
        /// Raw variables: keep the session alive until Ctrl-C, then release.
        #[arg(long)]
        hold: bool,
        /// Raw variables: use this manual session id (default: a new one).
        #[arg(long)]
        session: Option<String>,
    },
    /// Give a raw resource back from a manual session.
    Release { session: String, resource: String },
    /// Add the reactor to the current experiment with its scripts (all
    /// inactive afterwards; the manager joins it).
    Join {
        /// The standard scripts (thermostat, chemostat, od, turbidostat,
        /// zigzag, fluorescence; the default without --script or --config).
        #[arg(long)]
        std: bool,
        /// A script: NAME=PATH, PATH as the library lists it (`std/od.rhai`),
        /// read by the reactor from the experiment's copy of the library;
        /// repeatable. Scripts are never sent as text.
        #[arg(long)]
        script: Vec<String>,
        /// A run configuration as JSON (`RunConfig`).
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Add a script to the reactor while it runs in the experiment
    /// (switched off; switch it on with `activate`). The script must be in
    /// the experiment's copy of the library.
    AddScript {
        /// Its path as the library lists it (`std/zigzag.rhai`).
        path: String,
        /// The script's name; default: the file's stem.
        #[arg(long)]
        name: Option<String>,
    },
    /// Switch a script on (its options are set before: `reactor set`).
    Activate { script: String },
    /// Switch a script off.
    Deactivate { script: String },
    /// Switch every script off (the reactor stays in the experiment).
    AllOff,
    /// Records (committed and not yet committed).
    Records {
        #[arg(long)]
        experiment: Option<String>,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Show the last LIMIT records.
        #[arg(long)]
        tail: bool,
        /// Then print new records as they arrive (current experiment only).
        #[arg(long)]
        follow: bool,
        /// Newest first: the LIMIT newest records (older than --before).
        #[arg(long)]
        newest: bool,
        /// Newest first, only records with seq < BEFORE (implies --newest).
        #[arg(long)]
        before: Option<u64>,
        /// Only these record kinds (sample, event); repeatable.
        #[arg(long)]
        kind: Vec<String>,
        /// Only these events (script_deactivated, ...); repeatable.
        #[arg(long)]
        event: Vec<String>,
        /// Only records of these sources (a script, runtime, manual, hal);
        /// repeatable.
        #[arg(long)]
        source: Vec<String>,
    },
    /// Variable history: min/max/mean per bucket, committed and not yet
    /// committed values.
    History {
        #[arg(long)]
        experiment: Option<String>,
        #[command(flatten)]
        query: HistoryArgs,
    },
    /// A manual measurement: temps | od [N].
    Measure { what: String, n: Option<u32> },
    /// Restart the process (through the supervisor).
    Restart,
}

#[derive(Subcommand)]
enum HalCmd {
    Devices,
    /// The HAL's health as the supervisor publishes it (`hal/` keys).
    Health,
    /// Backend, version, start time and safety limits of the HAL.
    HalInfo,
    Scan,
    Info {
        device: String,
    },
    Temps {
        device: String,
    },
    /// Re-probe one slot.
    Reprobe {
        slot: Slot,
    },
    /// Switch every output of a device off.
    AllOff {
        device: String,
    },
    ResetFault {
        device: String,
    },
    ResetHeaterLock {
        device: String,
    },
}

#[derive(Subcommand)]
enum SimCmd {
    /// Inoculate a simulated vial: set its true OD (simulator HAL only; the
    /// real HAL refuses).
    Inoculate {
        /// Slot (M0), device ID or readable name.
        device: String,
        /// True culture density (OD), 0 to 10.
        od: f64,
    },
    /// Ground truth of a simulated reactor (true OD, temperatures, outputs,
    /// pump on-times); simulator HAL only, the real HAL refuses.
    Snapshot {
        /// Slot (M0), device ID or readable name.
        device: String,
    },
}

#[derive(Subcommand)]
enum FaultCmd {
    /// Install a fault in the simulated hardware (simulator HAL only; the
    /// real HAL refuses). Prints the fault ID.
    #[command(after_help = fault::KIND_HELP)]
    Inject {
        /// bus, a slot (M0) or device:ID.
        target: Option<String>,
        /// What goes wrong (see below), e.g. `sensor ir fixed 1000`.
        #[arg(num_args = 0.., allow_negative_numbers = true)]
        kind: Vec<String>,
        #[command(flatten)]
        schedule: fault::ScheduleArgs,
        /// The whole FaultSpec as JSON instead of TARGET KIND and the
        /// schedule options.
        #[arg(long = "json-spec", value_name = "JSON")]
        json_spec: Option<String>,
    },
    /// Remove one fault, or all faults; prints how many were removed.
    Clear {
        /// Fault ID (default: all faults).
        id: Option<u64>,
    },
    /// List the installed faults with phase and hit count.
    List,
}

#[derive(Subcommand)]
enum RecordCmd {
    /// The current experiment's variables and the reactors recording each;
    /// with `--all` those no reactor records as well.
    List {
        #[arg(long)]
        all: bool,
    },
    /// Record a variable (`od.spread`) on every reactor of the experiment
    /// that has it. Prints the reactors it was applied on; none means every
    /// reactor refused.
    On { name: String },
    /// Stop recording it. Refused by a reactor whose script declares
    /// `record: true`: a declaration is never taken away.
    Off { name: String },
}

/// One variable in `record list`.
#[derive(serde::Serialize)]
struct RecordRow {
    name: VarName,
    label: Option<String>,
    /// The reactors that record it.
    recorded_by: Vec<DeviceId>,
    /// Every reactor that has it.
    on: Vec<DeviceId>,
}

#[derive(Subcommand)]
enum DefaultsCmd {
    /// The settings of the library's scripts that have a system default;
    /// with `--all` every setting (inputs and bidirectional variables).
    List {
        #[arg(long)]
        all: bool,
    },
    /// The system default of a setting (`chemostat.flow`), if set.
    Get { name: String },
    /// Set the system default of a setting; refused for anything that is
    /// not an input or bidirectional variable of a library script, or a
    /// value that does not fit it.
    Set { name: String, value: String },
    /// Remove the system default of a setting (the script's own applies).
    Unset { name: String },
}

/// One setting in `defaults list`.
#[derive(serde::Serialize)]
struct DefaultRow {
    name: VarName,
    label: Option<String>,
    unit: Option<String>,
    /// The script's own default.
    script_default: chibio_api::vars::Value,
    /// The system default, if set.
    value: Option<chibio_api::vars::Value>,
}

#[derive(Subcommand)]
enum ScriptCmd {
    /// Run a script on the in-process simulator (virtual time):
    /// `chibio-script-test` with these arguments (`--help` there).
    Test {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

struct Ctx {
    socket_dir: PathBuf,
    json: bool,
    offline: Option<PathBuf>,
}

impl Ctx {
    /// The manager's `control.json.sock`.
    fn sup(&self) -> Result<ControlClient> {
        if self.offline.is_some() {
            bail!("this command needs the stack (not --offline)");
        }
        Ok(ControlClient::new(chibio_manager::control_socket(&self.socket_dir)))
    }
    /// The manager's `hal.json.sock`.
    fn hal(&self) -> HalClient {
        HalClient::new(chibio_manager::hal_socket(&self.socket_dir))
    }

    /// One call of the manager's offline mode: `chibio-manager --offline
    /// <command> <args>` (see [`stack_program`]).
    fn offline<T: serde::de::DeserializeOwned>(&self, command: &str, args: Json) -> Result<T> {
        let root = self.offline.as_ref().expect("offline");
        let exe = stack_program("chibio-manager")?;
        let out = Command::new(&exe)
            .arg("--data-root")
            .arg(root)
            .arg("--socket-dir")
            .arg(&self.socket_dir)
            .arg("--offline")
            .arg(command)
            .arg(args.to_string())
            .output()
            .with_context(|| exe.display().to_string())?;
        if !out.status.success() {
            bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
        }
        serde_json::from_slice(&out.stdout).context("the offline answer")
    }

    /// Resolves a device argument: offline as is (a device ID); else a
    /// readable name (the manager's `manager/name/…`) or a slot
    /// (`system/reactor/…`) from the system state, else a device ID, else
    /// a slot from the HAL.
    fn device(&self, s: &str) -> Result<DeviceId> {
        if self.offline.is_some() {
            return DeviceId::new(s).map_err(|e| anyhow!("{s:?}: {e} (--offline: a device ID)"));
        }
        let sys = self.sup()?.state(None, String::new()).unwrap_or_default();
        let slot: Option<Slot> = s.parse().ok();
        for e in &sys {
            if let Some(d) = e.key.strip_prefix("manager/name/")
                && e.value == Some(PlainValue::String(s.to_string()))
            {
                return DeviceId::new(d).map_err(|e| anyhow!("{e}"));
            }
            if let (Some(d), Some(slot), Some(PlainValue::Map(m))) = (e.key.strip_prefix("system/reactor/"), slot, &e.value)
                && m.get("slot") == Some(&PlainValue::String(slot.to_string()))
            {
                return DeviceId::new(d).map_err(|e| anyhow!("{e}"));
            }
        }
        if let Ok(id) = DeviceId::new(s)
            && s.parse::<Slot>().is_err()
        {
            return Ok(id);
        }
        self.hal_device(s)
    }

    fn hal_device(&self, s: &str) -> Result<DeviceId> {
        if let Ok(slot) = s.parse::<Slot>() {
            let devs = self.hal().devices().context("HAL devices")?;
            return devs
                .into_iter()
                .find(|d| d.slot == slot)
                .map(|d| d.device_id)
                .ok_or_else(|| anyhow!("no device in slot {slot}"));
        }
        DeviceId::new(s).map_err(|e| anyhow!("{s:?}: {e}"))
    }

    fn reactor(&self, s: &str) -> Result<DeviceReactor> {
        let id = self.device(s)?;
        Ok(DeviceReactor::new(ReactorsClient::new(chibio_manager::reactors_socket(&self.socket_dir)), id))
    }

    fn print<T: serde::Serialize>(&self, v: &T, human: impl FnOnce()) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(v)?);
        } else {
            human();
        }
        Ok(())
    }

    // --- the reads, online or offline -------------------------------------

    fn history(&self, device: DeviceId, experiment: Option<String>, query: HistoryQuery) -> Result<HistoryRange> {
        let mut page: HistoryPage = self.history_page(&device, &experiment, &query, None)?;
        let mut range = page.range;
        while let Some(next) = page.next {
            page = self.history_page(&device, &experiment, &query, Some(next))?;
            for (all, part) in range.series.iter_mut().zip(page.range.series) {
                all.points.extend(part.points);
            }
        }
        Ok(range)
    }

    fn history_page(
        &self,
        device: &DeviceId,
        experiment: &Option<String>,
        query: &HistoryQuery,
        page: Option<chibio_api::control::HistoryCursor>,
    ) -> Result<HistoryPage> {
        if self.offline.is_some() {
            return self.offline("history", json!({"device": device, "experiment": experiment, "query": query, "page": page}));
        }
        Ok(self.sup()?.history(device.clone(), experiment.clone(), query.clone(), page)?)
    }

    fn records(&self, device: &DeviceId, experiment: &Option<String>, query: RecordQuery) -> Result<RecordPage> {
        if self.offline.is_some() {
            return self.offline("records", json!({"device": device, "experiment": experiment, "query": query}));
        }
        Ok(self.sup()?.records(device.clone(), experiment.clone(), query)?)
    }
}

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("chibioctl: {e:#}");
            std::process::exit(1);
        }
    }
}

fn run(cli: Cli) -> Result<bool> {
    let ctx = Ctx {
        socket_dir: chibio_manager::socket_dir_or(cli.socket_dir.as_deref(), chibio_manager::SERVICE_SOCKET_DIR),
        json: cli.json,
        offline: cli.offline.then(|| {
            cli.data_dir
                .clone()
                .or_else(|| std::env::var_os("CHIBIO_DATA_DIR").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("/var/lib/chibiosq"))
        }),
    };
    match cli.cmd {
        Cmd::Status => status(&ctx)?,
        Cmd::State { device, prefix } => {
            let d = device.map(|d| ctx.device(&d)).transpose()?;
            let v = ctx.sup()?.state(d, prefix)?;
            ctx.print(&v, || print_entries(&v))?;
        }
        Cmd::Rescan => {
            let r = ctx.sup()?.rescan()?;
            ctx.print(&r, || {
                for d in &r {
                    println!(
                        "{:<22} {:<4} {}",
                        d.device_id,
                        d.slot,
                        fmt::device_state(&d.state)
                    );
                }
            })?;
        }
        Cmd::Time { cmd } => {
            let s = match cmd {
                TimeCmd::Status => ctx.sup()?.time_status()?,
                TimeCmd::Confirm { time } => ctx.sup()?.confirm_time(fmt::parse_time(&time)?)?,
            };
            ctx.print(&s, || {
                println!(
                    "trust: {:?} (NTP synchronised: {})",
                    s.trust, s.ntp_synchronized
                );
                println!("now: {}", fmt::iso(s.now));
                if let Some(u) = s.unconfirmed_since {
                    println!("unconfirmed since {}", fmt::iso(u));
                }
                if let Some((t, src)) = s.last_confirmation {
                    println!("last confirmation: {} by {}", fmt::iso(t), src.as_str());
                }
            })?;
        }
        Cmd::Experiment { cmd } => experiment(&ctx, cmd)?,
        Cmd::Reactor { device, cmd } => return reactor(&ctx, &device, cmd),
        Cmd::Export { path, experiment, device } => export(&ctx, &path, experiment, device)?,
        Cmd::Db { cmd: DbCmd::Query { sql, param, experiment } } => {
            let params = param
                .iter()
                .map(|p| serde_json::from_str::<Json>(p).map_err(|e| anyhow!("--param {p:?}: {e}")))
                .collect::<Result<Vec<_>>>()?;
            let r: QueryResult = if ctx.offline.is_some() {
                ctx.offline("query", json!({"experiment": experiment, "sql": sql, "params": params}))?
            } else {
                ctx.sup()?.query(experiment, sql, params)?
            };
            ctx.print(&r, || {
                println!("{}", r.columns.join("\t"));
                for row in &r.rows {
                    let cells: Vec<String> =
                        row.iter().map(|c| c.as_str().map(str::to_string).unwrap_or_else(|| c.to_string())).collect();
                    println!("{}", cells.join("\t"));
                }
            })?;
        }
        Cmd::Hal { cmd } => hal(&ctx, cmd)?,
        Cmd::Sim { cmd: SimCmd::Inoculate { device, od } } => {
            ctx.hal().sim_set_od(ctx.hal_device(&device)?, od)?;
            println!("{device}: OD set to {od}");
        }
        Cmd::Sim { cmd: SimCmd::Snapshot { device } } => {
            let s = ctx
                .hal()
                .sim_snapshot(ctx.hal_device(&device)?)
                .map_err(|e| fault::sim_only("sim snapshot", e))?;
            ctx.print(&s, || fault::print_snapshot(&s))?;
        }
        Cmd::Fault { cmd } => match cmd {
            FaultCmd::Inject { target, kind, schedule, json_spec } => {
                let spec = fault::build_spec(json_spec.as_deref(), target.as_deref(), &kind, &schedule)?;
                let id = ctx.hal().fault_inject(spec).map_err(|e| fault::sim_only("fault inject", e))?;
                ctx.print(&id, || println!("{id}"))?;
            }
            FaultCmd::Clear { id } => {
                let n = ctx
                    .hal()
                    .fault_clear(id.map(chibio_api::fault::FaultId))
                    .map_err(|e| fault::sim_only("fault clear", e))?;
                ctx.print(&n, || println!("{n} fault(s) cleared"))?;
            }
            FaultCmd::List => {
                let l = ctx.hal().fault_list().map_err(|e| fault::sim_only("fault list", e))?;
                ctx.print(&l, || fault::print_faults(&l))?;
            }
        },
        Cmd::Watch { device, prefix, once } => watch(&ctx, device, prefix, once)?,
        Cmd::Record { cmd } => record(&ctx, cmd.unwrap_or(RecordCmd::List { all: false }))?,
        Cmd::Defaults { cmd } => defaults(&ctx, cmd.unwrap_or(DefaultsCmd::List { all: false }))?,
        Cmd::Script { cmd: ScriptCmd::Test { args } } => {
            let exe = stack_program("chibio-script-test")?;
            let st = Command::new(&exe).args(&args).status().with_context(|| exe.display().to_string())?;
            return Ok(st.success());
        }
    }
    Ok(true)
}

/// `chibioctl record ...` (design.md 7.14): the manager's
/// `set_variable_meta`; `list` reads the live view, where a variable's
/// `record` is what the reactor actually applies, declaration and override
/// together.
fn record(ctx: &Ctx, cmd: RecordCmd) -> Result<()> {
    let sup = ctx.sup()?;
    let var = |n: &str| VarName::new(n).map_err(|e| anyhow!("{n:?}: {e}"));
    match cmd {
        RecordCmd::List { all } => {
            let devices: Vec<DeviceId> =
                sup.experiment_state(None)?.reactors.into_iter().map(|r| r.device).collect();
            let mut rows: Vec<RecordRow> = Vec::new();
            for d in &devices {
                for e in sup.state(Some(d.clone()), keys::VAR.to_string())? {
                    let (Some(n), Some(meta)) = (keys::var_name(&e.key), e.meta.as_ref()) else { continue };
                    let Ok(name) = VarName::new(n) else { continue };
                    let row = match rows.iter_mut().find(|r| r.name == name) {
                        Some(r) => r,
                        None => {
                            rows.push(RecordRow { name, label: meta.label.clone(), recorded_by: Vec::new(), on: Vec::new() });
                            rows.last_mut().expect("just pushed")
                        }
                    };
                    row.on.push(d.clone());
                    if meta.record {
                        row.recorded_by.push(d.clone());
                    }
                }
            }
            if !all {
                rows.retain(|r| !r.recorded_by.is_empty());
            }
            ctx.print(&rows, || {
                if rows.is_empty() {
                    println!("nothing is recorded (`record list --all` shows every variable)");
                }
                for r in &rows {
                    let by = if r.recorded_by.len() == r.on.len() && !r.on.is_empty() {
                        "all".to_string()
                    } else if r.recorded_by.is_empty() {
                        "-".to_string()
                    } else {
                        r.recorded_by.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(",")
                    };
                    println!("{:<32} {:<24} {}", r.name.as_str(), by, r.label.as_deref().unwrap_or(""));
                }
            })?;
        }
        RecordCmd::On { .. } | RecordCmd::Off { .. } => {
            let (on, name) = match cmd {
                RecordCmd::On { name } => (true, name),
                RecordCmd::Off { name } => (false, name),
                RecordCmd::List { .. } => unreachable!("matched above"),
            };
            let applied = sup.set_variable_meta(var(&name)?, chibio_api::vars::META_RECORD.to_string(), Value::Bool(on))?;
            ctx.print(&applied, || {
                if applied.is_empty() {
                    println!("{name}: every reactor refused");
                } else {
                    let who = applied.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(", ");
                    println!("{name}: {} on {who}", if on { "recorded" } else { "no longer recorded" });
                }
            })?;
        }
    }
    Ok(())
}

/// `chibioctl defaults ...`: the manager's `get_default`, `set_default`;
/// `list` goes through the library's settings (`scripts`).
fn defaults(ctx: &Ctx, cmd: DefaultsCmd) -> Result<()> {
    let sup = ctx.sup()?;
    let var = |n: &str| VarName::new(n).map_err(|e| anyhow!("{n:?}: {e}"));
    match cmd {
        DefaultsCmd::List { all } => {
            let mut rows: Vec<DefaultRow> = Vec::new();
            for s in sup.scripts()? {
                for m in s.info.variables {
                    if matches!(m.kind, VarKind::Input | VarKind::Bidirectional) && !rows.iter().any(|r| r.name == m.name) {
                        let value = sup.get_default(m.name.clone())?;
                        if all || value.is_some() {
                            rows.push(DefaultRow { name: m.name, label: m.label, unit: m.unit, script_default: m.default, value });
                        }
                    }
                }
            }
            ctx.print(&rows, || {
                if rows.is_empty() {
                    println!("no system defaults (`defaults list --all` shows every setting)");
                }
                for r in &rows {
                    let set = r.value.as_ref().map(fmt::value).unwrap_or_else(|| "-".into());
                    println!(
                        "{:<32} {:>10} {:<6} (script: {}) {}",
                        r.name.as_str(),
                        set,
                        r.unit.as_deref().unwrap_or(""),
                        fmt::value(&r.script_default),
                        r.label.as_deref().unwrap_or("")
                    );
                }
            })?;
        }
        DefaultsCmd::Get { name } => {
            let v = sup.get_default(var(&name)?)?;
            ctx.print(&v, || println!("{name} = {}", v.as_ref().map(fmt::value).unwrap_or_else(|| "(no system default)".into())))?;
        }
        DefaultsCmd::Set { name, value } => {
            let n = var(&name)?;
            sup.set_default(n.clone(), Some(fmt::parse_value(&value)))?;
            let v = sup.get_default(n)?;
            ctx.print(&v, || println!("{name} = {}", v.as_ref().map(fmt::value).unwrap_or_default()))?;
        }
        DefaultsCmd::Unset { name } => {
            sup.set_default(var(&name)?, None)?;
            ctx.print(&json!({"ok": true}), || println!("{name}: no system default"))?;
        }
    }
    Ok(())
}

/// A program of the stack that `chibioctl` runs: next to this binary (a
/// development deploy, all binaries in one directory), else in
/// `../lib/chibiosq/` relative to its directory (the Debian package:
/// `/usr/bin/chibioctl`, the stack's programs in `/usr/lib/chibiosq/`).
/// If neither exists, the path next to this binary (for the error message).
fn stack_program(name: &str) -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    let next = exe.with_file_name(name);
    if next.exists() {
        return Ok(next);
    }
    if let Some(prefix) = exe.parent().and_then(|d| d.parent()) {
        let packaged = prefix.join("lib/chibiosq").join(name);
        if packaged.exists() {
            return Ok(packaged);
        }
    }
    Ok(next)
}

/// The newest experiment of the offline data root.
/// `chibioctl export`: the zip, or one reactor's CSV file, written to
/// `path` (`-`: stdout) as the pages come (`chibio_manager::download`).
fn export(ctx: &Ctx, path: &str, experiment: Option<String>, device: Option<String>) -> Result<()> {
    use std::io::Write;
    use chibio_manager::download::{self, Source};

    let device = device.map(|d| ctx.device(&d)).transpose()?;
    // Default: the current experiment, else the newest one.
    let (folder, mut src): (String, Box<dyn Source + '_>) = if ctx.offline.is_some() {
        let folder = match experiment {
            Some(e) => e,
            None => newest_offline(ctx)?.ok_or_else(|| anyhow!("no experiment"))?,
        };
        (folder, Box::new(Offline(ctx)))
    } else {
        let sup = ctx.sup()?;
        let folder = match experiment {
            Some(e) => e,
            None => match sup.current_experiment()? {
                Some(e) => e.file.folder,
                None => sup.experiments()?.first().map(|e| e.info.file.folder.clone()).ok_or_else(|| anyhow!("no experiment"))?,
            },
        };
        (folder, Box::new(sup))
    };
    let stdout = path == "-";
    let out: Box<dyn Write> = if stdout {
        Box::new(std::io::BufWriter::with_capacity(64 << 10, std::io::stdout().lock()))
    } else {
        Box::new(std::io::BufWriter::with_capacity(64 << 10, std::fs::File::create(path).with_context(|| path.to_string())?))
    };
    let res = match &device {
        Some(d) => download::csv(&mut src, &folder, d, out),
        None => download::zip(&mut src, &folder, out),
    };
    let written = match res {
        Ok(w) => w,
        // The reader of stdout has gone (`chibioctl export - | head`).
        Err(e) if stdout && e.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(e) => {
            if !stdout {
                let _ = std::fs::remove_file(path);
            }
            return Err(anyhow!("exporting {folder}: {e}"));
        }
    };
    if !stdout {
        ctx.print(&json!({"path": path, "rows": written.rows}), || println!("{path}: {} rows", written.rows))?;
    }
    Ok(())
}

/// The calls of a download through `chibio-manager --offline`, one run each.
struct Offline<'a>(&'a Ctx);

fn offline_err(e: anyhow::Error) -> ControlError {
    ControlError::Internal { message: format!("{e:#}") }
}

impl chibio_manager::download::Source for Offline<'_> {
    fn experiment_state(&mut self, folder: &str) -> ControlResult<ExperimentState> {
        self.0.offline("experiment_state", json!({"experiment": folder})).map_err(offline_err)
    }
    fn experiment_scripts(&mut self, folder: &str) -> ControlResult<Vec<ExperimentScriptFile>> {
        self.0.offline("experiment_scripts", json!({"experiment": folder, "include_sources": true})).map_err(offline_err)
    }
    fn export_page(&mut self, folder: &str, device: &DeviceId, page: Option<ExportCursor>) -> ControlResult<ExportPage> {
        self.0.offline("export_page", json!({"experiment": folder, "device": device, "page": page})).map_err(offline_err)
    }
}

fn newest_offline(ctx: &Ctx) -> Result<Option<String>> {
    let all: Vec<Json> = ctx.offline("experiments", json!({}))?;
    Ok(all.first().and_then(|e| e["info"]["folder"].as_str().map(str::to_string)))
}

/// A record's number, or that it is only relayed (not stored).
fn seq_label(seq: Option<u64>) -> String {
    seq.map_or_else(|| "(live only)".into(), |s| format!("#{s}"))
}

fn plain(v: &Option<PlainValue>) -> String {
    match v {
        None => "null".into(),
        Some(PlainValue::String(s)) => s.clone(),
        Some(v) => v.to_json().to_string(),
    }
}

fn print_entries(v: &[Entry]) {
    for e in v {
        println!("{} = {}", e.key, plain(&e.value));
    }
}

fn status(ctx: &Ctx) -> Result<()> {
    let sup = ctx.sup()?;
    let sys = sup.state(None, String::new())?;
    ctx.print(&sys, || {
        for e in &sys {
            // (The reactors' lines below.)
            if !e.key.starts_with("system/reactor/") && !e.key.starts_with("hal/slot/") {
                println!("{} = {}", e.key, plain(&e.value));
            }
        }
        println!("{:<22} {:<4} {:<12} {:<10} {:<22} RUN", "DEVICE", "SLOT", "NAME", "HAL", "PROCESS");
        for e in sys.iter().filter(|e| e.key.starts_with("system/reactor/")) {
            let d = &e.key["system/reactor/".len()..];
            let Some(PlainValue::Map(m)) = &e.value else { continue };
            // A tagged value (`{"state": "running", "pid": 7}`) by its tag.
            let s = |k: &str| match m.get(k).map(PlainValue::to_json) {
                None | Some(Json::Null) => "-".to_string(),
                Some(Json::Object(o)) => match (o.get("state").and_then(Json::as_str), o.get("pid")) {
                    (Some(st), Some(pid)) => format!("{st} (pid {pid})"),
                    (Some(st), None) => st.to_string(),
                    _ => Json::Object(o).to_string(),
                },
                Some(Json::String(x)) => x,
                Some(j) => j.to_string(),
            };
            let name = sys
                .iter()
                .find(|x| x.key == format!("manager/name/{d}") && x.value.is_some())
                .map(|x| plain(&x.value))
                .unwrap_or_else(|| "-".into());
            println!("{d:<22} {:<4} {name:<12} {:<10} {:<22} {}", s("slot"), s("hal_state"), s("process"), s("run_state"));
        }
    })
}

fn experiment(ctx: &Ctx, cmd: ExpCmd) -> Result<()> {
    let show = |e: &chibio_api::control::ExperimentInfo| {
        println!(
            "{}{}  {:?}  created {}{}  devices: {}",
            e.file.folder,
            if e.current { " (current)" } else { "" },
            e.file.name,
            fmt::iso(e.file.created),
            e.file.ended.map(|t| format!(", ended {}", fmt::iso(t))).unwrap_or_default(),
            e.file.devices.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(", ")
        );
        for (d, n) in &e.file.reactor_names {
            println!("    {d} = {n:?}");
        }
    };
    match cmd {
        ExpCmd::Create { name, confirm_time } => {
            let confirm_time = confirm_time.map(|t| fmt::parse_time(&t)).transpose()?;
            let e = ctx.sup()?.create_experiment(CreateExperiment { name, confirm_time, default_config: None, members: Vec::new() })?;
            ctx.print(&e, || show(&e))?;
        }
        ExpCmd::Current => {
            let e = ctx.sup()?.current_experiment()?;
            ctx.print(&e, || match &e {
                Some(e) => show(e),
                None => println!("no current experiment"),
            })?;
        }
        ExpCmd::List => {
            let v: Vec<chibio_api::control::ExperimentEntry> =
                if ctx.offline.is_some() { ctx.offline("experiments", json!({}))? } else { ctx.sup()?.experiments()? };
            ctx.print(&v, || {
                for e in &v {
                    show(&e.info);
                    println!("    condition: {:?}", e.condition);
                }
            })?;
        }
        ExpCmd::End => {
            let e = ctx.sup()?.end_experiment()?;
            ctx.print(&e, || show(&e))?;
        }
        ExpCmd::State { experiment } => {
            let s: chibio_api::control::ExperimentState = if ctx.offline.is_some() {
                ctx.offline("experiment_state", json!({"experiment": experiment}))?
            } else {
                ctx.sup()?.experiment_state(experiment)?
            };
            println!("{}", serde_json::to_string_pretty(&s)?);
        }
        ExpCmd::Notes { text, file, clear, experiment } => {
            let sup = ctx.sup()?;
            let new = match (text, file, clear) {
                (Some(t), _, _) => Some(t),
                (None, Some(f), _) if f.as_os_str() == "-" => {
                    let mut s = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?;
                    Some(s)
                }
                (None, Some(f), _) => Some(
                    std::fs::read_to_string(&f).map_err(|e| anyhow!("{}: {e}", f.display()))?,
                ),
                (None, None, true) => Some(String::new()),
                (None, None, false) => None,
            };
            let e = match new {
                Some(n) => sup.set_notes(experiment, n)?,
                None => match experiment {
                    Some(f) => sup.experiment(f)?,
                    None => sup.current_experiment()?.ok_or_else(|| anyhow!("no current experiment (use --experiment FOLDER)"))?,
                },
            };
            ctx.print(&e, || print!("{}", e.file.notes))?;
        }
        ExpCmd::History { device, experiment, query } => {
            let h = ctx.history(ctx.device(&device)?, experiment, query.query())?;
            print_history(ctx, &h)?;
        }
        ExpCmd::Name { device, name, clear } => {
            if name.is_none() && !clear {
                bail!("give a name or --clear");
            }
            let id = ctx.device(&device)?;
            ctx.sup()?.set_name(id, if clear { None } else { name })?;
        }
    }
    Ok(())
}

/// A device's keys under `prefix` from the manager's live state.
fn keys(ctx: &Ctx, device: &DeviceId, prefix: &str) -> Result<Vec<Entry>> {
    Ok(ctx.sup()?.state(Some(device.clone()), prefix.to_string())?)
}

fn reactor(ctx: &Ctx, device: &str, cmd: ReactorCmd) -> Result<bool> {
    let id = ctx.device(device)?;
    match cmd {
        ReactorCmd::Restart => ctx.sup()?.restart_reactor(id)?,
        ReactorCmd::History { experiment, query } => {
            let h = ctx.history(id, experiment, query.query())?;
            print_history(ctx, &h)?;
        }
        ReactorCmd::Records { experiment, after, limit, tail, follow, newest, before, kind, event, source } => {
            let filter = RecordFilter { kinds: kind, events: event, sources: source };
            let opts = RecordOpts { after, limit, tail, follow, newest, before };
            records(ctx, &id, experiment, opts, filter)?;
        }
        ReactorCmd::Status => {
            // Its `status/` keys, and the manager's join status: the
            // experiment of the run the manager confirmed (the reactor
            // sends no run keys, docs/datasink.md 2).
            let mut st = keys(ctx, &id, "status/")?;
            let join = ctx.sup()?.state(None, chibio_manager::live::join_key(&id))?;
            let run = join.iter().find_map(|e| match &e.value {
                Some(PlainValue::Map(m)) => m.get("experiment").map(|x| plain(&Some(x.clone()))),
                _ => None,
            });
            st.extend(join);
            ctx.print(&st, || {
                let paused = st.iter().find(|e| e.key == "status/paused" && e.value.is_some()).map(|e| plain(&e.value));
                match (run.as_deref(), paused) {
                    (Some(e), None) => println!("{id}: running in {e}"),
                    (Some(e), Some(r)) => println!("{id}: paused in {e} ({r})"),
                    (None, _) => println!("{id}: not in an experiment"),
                }
                print_entries(&st);
            })?;
        }
        ReactorCmd::Vars { all, prefix } => {
            let mut vars = keys(ctx, &id, &format!("var/{}", prefix.unwrap_or_default()))?;
            // A variable's sub-keys are not variables: `var/od.spread/meta.record`
            // qualifies `var/od.spread` (design.md 7.14). `record list` shows them.
            vars.retain(|v| keys::var_name(&v.key).is_some());
            ctx.print(&vars, || {
                for v in &vars {
                    let m = v.meta.as_ref();
                    let kind = m.and_then(|m| m.direction);
                    if !all && matches!(kind, Some(VarKind::Info | VarKind::RawConfig)) {
                        continue;
                    }
                    println!(
                        "{:<28} {:>12} {:<6} {:<10} {}",
                        &v.key[4..],
                        plain(&v.value),
                        m.and_then(|m| m.unit.as_deref()).unwrap_or(""),
                        kind.map(|k| format!("{k:?}").to_lowercase()).unwrap_or_default(),
                        m.and_then(|m| m.owner.as_ref()).map(|o| o.to_string()).unwrap_or_default()
                    );
                }
            })?;
        }
        ReactorCmd::Set { name, value, hold, session } => {
            let rc = ctx.reactor(device)?;
            let name = VarName::new(&name).map_err(|e| anyhow!("{name:?}: {e}"))?;
            let value = fmt::parse_value(&value);
            let key = chibio_api::stream::keys::var(&name);
            let meta = keys(ctx, &id, &key)?
                .into_iter()
                .find(|e| e.key == key)
                .ok_or_else(|| anyhow!("unknown variable {name}"))?
                .meta;
            if meta.and_then(|m| m.direction).is_some_and(manual::is_manual) {
                let session = match session {
                    Some(s) => ManualSession::new(&s).map_err(|e| anyhow!("--session: {e}"))?,
                    None => manual::new_session(),
                };
                let stop = hold.then(manual::interrupt_flag);
                let stored = rc.manual_set(&session, &name, value)?;
                ctx.print(&stored, || println!("{name} = {}", fmt::value(&stored)))?;
                match stop {
                    Some(stop) => {
                        eprintln!("holding manual session {session} (Ctrl-C releases)");
                        let held = manual::hold(&rc, &session, manual::KEEPALIVE_INTERVAL, stop, &|m| {
                            eprintln!("warning: {m}");
                        })?;
                        eprintln!("released {}", held.join(", "));
                    }
                    None => eprintln!(
                        "manual session {session}: the output goes safe about 10 s after \
                         the last renewal; use --hold to keep it"
                    ),
                }
            } else {
                if hold || session.is_some() {
                    bail!("--hold and --session only apply to raw (manual) variables");
                }
                let stored = rc.set_value(&key, PlainValue::from(value))?;
                ctx.print(&stored, || println!("{name} = {}", plain(&Some(stored.clone()))))?;
            }
        }
        ReactorCmd::Release { session, resource } => {
            let session = ManualSession::new(&session).map_err(|e| anyhow!("session: {e}"))?;
            ctx.reactor(device)?.release_manual(&session, &resource)?
        }
        ReactorCmd::Join { std, script, config } => {
            let mut cfg: Option<RunConfig> = match config {
                Some(p) => Some(
                    serde_json::from_slice(&std::fs::read(&p)?)
                        .with_context(|| p.display().to_string())?,
                ),
                None => None,
            };
            if std {
                cfg = Some(RunConfig::standard());
            }
            if !script.is_empty() {
                let c = cfg.get_or_insert_with(|| RunConfig { scripts: vec![] });
                for s in &script {
                    let (n, path) = s
                        .split_once('=')
                        .ok_or_else(|| anyhow!("--script {s:?}: expected NAME=PATH (a library path)"))?;
                    c.scripts.push(ScriptSpec { name: n.to_string(), path: path.to_string() });
                }
            }
            let cfg = cfg.unwrap_or_else(RunConfig::standard);
            ctx.sup()?.add_device(MemberSpec { device: id, scripts: cfg.scripts })?;
            println!("added; the manager joins it");
        }
        ReactorCmd::AddScript { path, name } => {
            let name = match name {
                Some(n) => n,
                None => Path::new(&path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .ok_or_else(|| anyhow!("{path:?}: no file name; give --name"))?
                    .to_string(),
            };
            ctx.sup()?.add_script(id, ScriptSpec { name: name.clone(), path })?;
            println!("added {name} (switched off)");
        }
        ReactorCmd::Activate { script } => {
            ctx.reactor(device)?.activate_script(&script)?;
            println!("activated {script}");
        }
        ReactorCmd::Deactivate { script } => {
            ctx.reactor(device)?.deactivate_script(&script)?;
            println!("deactivated {script}");
        }
        ReactorCmd::AllOff => {
            ctx.reactor(device)?.deactivate_all()?;
            println!("all scripts off");
        }
        ReactorCmd::Measure { what, n } => {
            let rc = ctx.reactor(device)?;
            let req = match what.as_str() {
                "temps" | "temperatures" => MeasureRequest::Temperatures,
                "od" => MeasureRequest::Od {
                    n: n.unwrap_or(chibio_api::control::OD_READINGS).clamp(1, 10),
                },
                other => bail!("measure {other:?}: expected temps | od [N]"),
            };
            let r = rc.measure(req)?;
            println!("{}", serde_json::to_string_pretty(&r)?);
        }
    }
    Ok(true)
}

fn hal(ctx: &Ctx, cmd: HalCmd) -> Result<()> {
    let hal = ctx.hal();
    match cmd {
        HalCmd::Devices => {
            let d = hal.devices()?;
            ctx.print(&d, || {
                for i in &d {
                    println!(
                        "{:<22} {:<4} {:<10} led {}",
                        i.device_id,
                        i.slot,
                        fmt::device_state(&i.state),
                        i.led_version.map_or("-".into(), |v| format!("{v:?}")),
                    );
                }
            })?;
        }
        HalCmd::Health => {
            // The HAL's health is the supervisor's: as it publishes it (the
            // system state's `hal/` keys).
            let v = ctx.sup()?.state(None, "hal/".into())?;
            ctx.print(&v, || print_entries(&v))?;
        }
        HalCmd::HalInfo => println!("{}", serde_json::to_string_pretty(&hal.hal_info()?)?),
        HalCmd::Scan => println!("{}", serde_json::to_string_pretty(&hal.scan()?)?),
        HalCmd::Info { device } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&hal.info(ctx.hal_device(&device)?)?)?
            )
        }
        HalCmd::Temps { device } => {
            let t = hal.read_temperatures(ctx.hal_device(&device)?)?;
            ctx.print(&t, || {
                println!("{}", serde_json::to_string(&t).unwrap_or_default())
            })?;
        }
        HalCmd::Reprobe { slot } => println!(
            "{}",
            serde_json::to_string_pretty(&hal.reprobe_slot(slot)?)?
        ),
        HalCmd::AllOff { device } => hal.all_off(ctx.hal_device(&device)?)?,
        HalCmd::ResetFault { device } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&hal.reset_fault(ctx.hal_device(&device)?)?)?
            )
        }
        HalCmd::ResetHeaterLock { device } => hal.reset_heater_lock(ctx.hal_device(&device)?)?,
    }
    Ok(())
}

/// The paging options of `reactor records`.
struct RecordOpts {
    after: u64,
    limit: u32,
    tail: bool,
    follow: bool,
    newest: bool,
    before: Option<u64>,
}

/// `reactor records`: the manager's `records`; `--follow` then the new
/// ones.
fn records(ctx: &Ctx, id: &DeviceId, experiment: Option<String>, o: RecordOpts, filter: RecordFilter) -> Result<()> {
    filter.validate().map_err(|e| anyhow!("{e}"))?;
    let limit = o.limit.clamp(1, 1000);
    let show = |r: &chibio_api::data::Record| -> Result<()> {
        if ctx.json {
            println!("{}", serde_json::to_string(r)?);
        } else {
            println!("{}", fmt::record_line(r));
        }
        Ok(())
    };
    let q = |after: u64, before: Option<u64>| RecordQuery { after_seq: after, before_seq: before, limit, filter: filter.clone() };
    if o.newest || o.before.is_some() {
        return ctx.records(id, &experiment, q(0, Some(o.before.unwrap_or(0))))?.records.iter().try_for_each(show);
    }
    let mut after = o.after;
    if o.tail {
        // The newest LIMIT (matches), oldest first.
        let newest = ctx.records(id, &experiment, q(0, Some(0)))?;
        after = newest.records.last().map_or(newest.last_seq, |r| r.seq - 1);
    }
    loop {
        let page = ctx.records(id, &experiment, q(after, None))?;
        page.records.iter().try_for_each(show)?;
        match page.records.last() {
            Some(r) => after = r.seq,
            None => break,
        }
    }
    if !o.follow {
        return Ok(());
    }
    // New records (the manager's `records` holds the uncommitted ones
    // too): asked again every second.
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let page = ctx.records(id, &experiment, q(after, None))?;
        page.records.iter().try_for_each(show)?;
        if let Some(r) = page.records.last() {
            after = r.seq;
        }
    }
}

/// `watch`.
fn watch(ctx: &Ctx, device: Vec<String>, prefix: String, once: bool) -> Result<()> {
    let devices = device.iter().map(|d| ctx.device(d)).collect::<Result<Vec<_>>>()?;
    let filter: Vec<WatchFilter> = devices.iter().map(|d| WatchFilter { device: d.clone(), prefix: prefix.clone() }).collect();
    let c = ctx.sup()?;
    let mut cursor = WatchCursor::default();
    loop {
        match c.watch_next(cursor.clone(), filter.clone(), Duration::from_secs(10))? {
            WatchReply::Items { items, cursor: next } => {
                cursor = next;
                for it in &items {
                    print_item(ctx, it, &prefix)?;
                }
                if once {
                    return Ok(());
                }
            }
            WatchReply::Reload { .. } => {
                println!("(reload: the stack restarted or this watch fell behind)");
                cursor = WatchCursor::default();
            }
        }
    }
}

fn print_item(ctx: &Ctx, it: &WatchItem, prefix: &str) -> Result<()> {
    if ctx.json {
        println!("{}", serde_json::to_string(it)?);
        return Ok(());
    }
    match it {
        WatchItem::State(s) => {
            println!("{} seq {}{}{}", s.device, s.seq, s.t_exp.map(|t| format!(" t={t:.1}s")).unwrap_or_default(), if s.full { " (full)" } else { "" });
            for e in &s.entries {
                println!("  {} = {}", e.key, plain(&e.value));
            }
        }
        WatchItem::System { full, entries } => {
            let shown: Vec<&Entry> = entries.iter().filter(|e| e.key.starts_with(prefix)).collect();
            if !shown.is_empty() {
                println!("system{}", if *full { " (full)" } else { "" });
                for e in shown {
                    println!("  {} = {}", e.key, plain(&e.value));
                }
            }
        }
        WatchItem::Records { device, records } => {
            for r in records {
                let d = device.as_ref().map(|d| d.as_str()).unwrap_or("system");
                println!("{d} {} {} {}", seq_label(r.seq), r.event, r.data);
            }
        }
        WatchItem::History { device, rows } => {
            for h in rows {
                let v = h.value.as_ref().map(fmt::value).unwrap_or_else(|| "null".into());
                println!("{device} {} {} = {v}", seq_label(h.seq), h.var);
            }
        }
        WatchItem::Committed { device, committed_seq } => println!("{device} committed up to {committed_seq}"),
        WatchItem::Connection { device, connected } => {
            println!("{device} {}", if *connected { "connected" } else { "not connected (state stale)" })
        }
        WatchItem::Presence { device, presence } => println!("{device} {presence:?}"),
        WatchItem::Datalogger { up } => println!("datalogger {}", if *up { "up" } else { "DOWN (state stale)" }),
    }
    Ok(())
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    /// `--names a,b` is two variables, like the web API's `names=a,b`
    /// (it used to be one variable called "a,b", with no points).
    #[test]
    fn history_names_comma_separated_and_repeated() {
        let cli = Cli::try_parse_from([
            "chibioctl", "reactor", "M0", "history", "--names", "hw.temp.ir,hw.heater.duty", "--names", "od.value",
        ])
        .unwrap();
        let Cmd::Reactor { cmd: ReactorCmd::History { query, .. }, .. } = cli.cmd else { panic!("not reactor history") };
        assert_eq!(query.query().names, ["hw.temp.ir", "hw.heater.duty", "od.value"]);
    }
}

