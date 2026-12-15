//! `chibioctl` — the command-line tool of the Chi.Bio stack, for
//! users and agents. It talks to the supervisor (`ControlService`), the
//! reactor processes (`ReactorControl`) and, for diagnostics, the HAL, and
//! runs scripts on an in-process simulator (`script test`). Records,
//! history and updates come from the experiment database plus the
//! datalogger, `watch` prints the datalogger's stream ([`data`]).
//!
//! A device (`<DEV>`) is a slot name (`M0`), a device ID, or a readable name
//! from the current experiment. `--json` prints machine-readable output.

mod data;
mod fault;
mod fmt;
mod manual;
mod scripttest;

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow, bail};
use chibio_api::control::{
    ControlService, CreateExperiment, ExportRequest, HistoryQuery, MeasureRequest, ReactorControl,
    RecordFilter, RunConfig, ScriptSpec,
};
use chibio_api::hal::{Controller, HalAdmin, Reactor};
use chibio_api::ids::{DeviceId, ManualSession, Slot};
use chibio_api::vars::{Value, VarName};
use chibio_cq::services::hal::HalClient;
use chibio_cq::services::reactor::{self as reactor_wire, ReactorClient};
use chibio_cq::services::supervisor::{self as supervisor_wire, SupervisorClient};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "chibioctl", version, about = "Chi.Bio command-line tool")]
struct Cli {
    /// Socket directory (default: $CHIBIO_SOCKET_DIR or /run/chibio).
    #[arg(long, global = true)]
    socket_dir: Option<PathBuf>,
    /// Machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Overview: HAL, clock, experiment, reactors.
    Status,
    /// The reactors known to the supervisor.
    Reactors,
    /// Full system health (JSON).
    Health,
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
    /// CSV export (one file per device under `<experiment>/export/`).
    Export {
        /// Experiment folder (default: the current one, else the newest).
        #[arg(long)]
        experiment: Option<String>,
        /// Export offline from this data root (no supervisor; devices by ID).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Only these devices (repeatable; slot, ID or name).
        #[arg(long)]
        device: Vec<String>,
    },
    /// Print a device's stored controller checkpoint as JSON (the database
    /// holds it compressed, so it is not readable with sqlite3). Reads the
    /// database directly (read-only); no supervisor needed.
    Checkpoint {
        /// Device ID (or slot, readable name when the supervisor is up).
        device: String,
        /// Experiment folder (default: the current one, else the newest).
        #[arg(long)]
        experiment: Option<String>,
        /// Data root (default: $CHIBIO_DATA_DIR or /var/lib/chibiosq).
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// HAL-level diagnostics (direct to the HAL).
    Hal {
        #[command(subcommand)]
        cmd: HalCmd,
    },
    /// Simulator control (direct to the HAL; fails against real hardware).
    /// Fault injection into the simulated hardware (simulator HAL only).
    Fault {
        #[command(subcommand)]
        cmd: FaultCmd,
    },
    Sim {
        #[command(subcommand)]
        cmd: SimCmd,
    },
    /// Scripts.
    Script {
        #[command(subcommand)]
        cmd: ScriptCmd,
    },
    /// Print the datalogger's live stream: records, state, the supervisor's
    /// health and reactor list, commits, connections (until Ctrl-C).
    Watch {
        /// Only these devices (slot, ID or name; default: all).
        device: Vec<String>,
        /// Also the state (variables, status, script states) and the
        /// supervisor's health.
        #[arg(long)]
        state: bool,
        /// Print what the datalogger holds (its backlog), then exit.
        #[arg(long)]
        once: bool,
    },
}

/// Where a data command reads (default: the current experiment, found
/// through the supervisor).
#[derive(clap::Args, Clone, Default)]
struct DataArgs {
    /// Experiment folder (default: the current one).
    #[arg(long)]
    experiment: Option<String>,
    /// Read this data root directly (no supervisor needed; default without
    /// a supervisor: $CHIBIO_DATA_DIR or /root/chibio).
    #[arg(long)]
    data_dir: Option<PathBuf>,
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
                    "  t={:>9.1}s mean={:.4} min={:.4} max={:.4} n={}{}",
                    p.t_exp,
                    p.mean,
                    p.min,
                    p.max,
                    p.n,
                    if p.unresolved { " unresolved" } else if p.tentative { " tentative" } else { "" }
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
    /// one): the database, and for the current experiment the records the
    /// datalogger holds.
    History {
        device: String,
        #[command(flatten)]
        data: DataArgs,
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
    /// Run state, scripts, alerts.
    Status,
    /// Variables (with --all also info/config ones).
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
    /// inactive afterwards).
    Join {
        /// The standard scripts (thermostat, chemostat, od, turbidostat).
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
    /// Switch a script on (its options are set before: `reactor set`).
    Activate { script: String },
    /// Switch a script off.
    Deactivate { script: String },
    /// Switch every script off (the reactor stays in the experiment).
    AllOff,
    /// Records of the data stream (the database plus the datalogger).
    Records {
        #[command(flatten)]
        data: DataArgs,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Show the last LIMIT records.
        #[arg(long)]
        tail: bool,
        /// Then print new records as they arrive (the datalogger's stream;
        /// current experiment only).
        #[arg(long)]
        follow: bool,
        /// Newest first: the LIMIT newest records (older than --before).
        #[arg(long)]
        newest: bool,
        /// Newest first, only records with seq < BEFORE (implies --newest).
        #[arg(long)]
        before: Option<u64>,
        /// Only these record kinds (sample, event, clock_confirmed,
        /// clock_unresolved); repeatable.
        #[arg(long)]
        kind: Vec<String>,
        /// Only these events (script_error, ...); repeatable.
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
        #[command(flatten)]
        data: DataArgs,
        #[command(flatten)]
        query: HistoryArgs,
    },
    /// The recorded values (samples) after a `seq`.
    Updates {
        #[command(flatten)]
        data: DataArgs,
        #[arg(long, default_value_t = 0)]
        after: u64,
        /// Only these variables (default: all); repeatable.
        #[arg(long)]
        names: Vec<String>,
        #[arg(long, default_value_t = 100)]
        limit: u32,
    },
    /// The committed state of a script.
    ScriptState { script: String },
    /// A manual measurement: temps | od [N].
    Measure { what: String, n: Option<u32> },
    /// Restart the process (through the supervisor).
    Restart,
}

#[derive(Subcommand)]
enum HalCmd {
    Devices,
    /// The HAL's health, every page.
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
enum ScriptCmd {
    /// Run a script on the in-process simulator (virtual time) and print its
    /// records and failures. Exit code 1 if a run failed.
    Test {
        file: PathBuf,
        /// Simulated duration (e.g. 90s, 30m, 6h).
        #[arg(long)]
        sim: String,
        /// Script name (default: from the file name).
        #[arg(long)]
        name: Option<String>,
        /// Attach the standard scripts too.
        #[arg(long)]
        with_std: bool,
        /// Further library scripts (e.g. std/fluorescence.rhai); repeatable.
        #[arg(long)]
        lib: Vec<String>,
        /// Script library (default: $CHIBIO_SCRIPT_DIR or ./scripts).
        #[arg(long)]
        script_dir: Option<PathBuf>,
        #[arg(long)]
        init: Vec<String>,
        /// Initial culture temperature, °C.
        #[arg(long, default_value_t = 25.0)]
        temp: f64,
        #[arg(long, default_value_t = 1)]
        seed: u64,
        /// Show only the last N records (0 = all).
        #[arg(long, default_value_t = 40)]
        records: usize,
    },
}

struct Ctx {
    socket_dir: PathBuf,
    json: bool,
}

impl Ctx {
    fn sup(&self) -> SupervisorClient {
        SupervisorClient::new(supervisor_wire::ext_socket_path(&self.socket_dir), "chibioctl")
    }
    fn hal(&self) -> HalClient {
        HalClient::new(chibio_cq::services::hal::ext_socket_path(&self.socket_dir), "chibioctl")
    }
    fn datalogger_socket(&self) -> PathBuf {
        chibio_cq::services::datalogger::socket_path(&self.socket_dir)
    }

    /// Resolves a device argument through the supervisor (slot, ID, name),
    /// falling back to the HAL, then to taking it as a device ID.
    fn device(&self, s: &str) -> Result<DeviceId> {
        if let Ok(list) = self.sup().list_reactors() {
            let slot: Option<Slot> = s.parse().ok();
            for r in &list {
                if r.device_id.as_str() == s
                    || r.name.as_deref() == Some(s)
                    || (slot.is_some() && r.slot == slot)
                {
                    return Ok(r.device_id.clone());
                }
            }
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

    fn reactor(&self, s: &str) -> Result<ReactorClient> {
        let id = self.device(s)?;
        Ok(ReactorClient::new(reactor_wire::ext_socket_path(&self.socket_dir, &id), "chibioctl"))
    }

    fn print<T: serde::Serialize>(&self, v: &T, human: impl FnOnce()) -> Result<()> {
        if self.json {
            println!("{}", serde_json::to_string_pretty(v)?);
        } else {
            human();
        }
        Ok(())
    }
}

fn parse_assign(s: &str) -> Result<(VarName, Value)> {
    let (k, v) = s
        .split_once('=')
        .ok_or_else(|| anyhow!("{s:?}: expected VAR=VALUE"))?;
    Ok((
        VarName::new(k.trim()).map_err(|e| anyhow!("{k:?}: {e}"))?,
        fmt::parse_value(v.trim()),
    ))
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
        socket_dir: chibio_rpc::socket_dir_or(cli.socket_dir.as_deref(), chibio_rpc::SERVICE_SOCKET_DIR),
        json: cli.json,
    };
    match cli.cmd {
        Cmd::Status => status(&ctx)?,
        Cmd::Reactors => {
            let list = ctx.sup().list_reactors()?;
            ctx.print(&list, || reactor_table(&list))?;
        }
        Cmd::Health => println!("{}", serde_json::to_string_pretty(&ctx.sup().health()?)?),
        Cmd::Rescan => {
            let r = ctx.sup().rescan()?;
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
                TimeCmd::Status => ctx.sup().time_status()?,
                TimeCmd::Confirm { time } => ctx.sup().confirm_time(fmt::parse_time(&time)?)?,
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
                if let Some(c) = s.newest_commit_wall {
                    println!("newest checkpoint: {}", fmt::iso(c));
                }
            })?;
        }
        Cmd::Experiment { cmd } => experiment(&ctx, cmd)?,
        Cmd::Reactor { device, cmd } => return reactor(&ctx, &device, cmd),
        Cmd::Export {
            experiment,
            device,
            data_dir,
        } => {
            let devices = if device.is_empty() {
                None
            } else if data_dir.is_some() {
                Some(
                    device
                        .iter()
                        .map(|d| DeviceId::new(d.as_str()).map_err(|e| anyhow!("{d:?}: {e}")))
                        .collect::<Result<Vec<_>>>()?,
                )
            } else {
                Some(
                    device
                        .iter()
                        .map(|d| ctx.device(d))
                        .collect::<Result<Vec<_>>>()?,
                )
            };
            let r = match data_dir {
                // Offline: read the data root directly (no supervisor needed).
                Some(root) => {
                    let store = chibio_control::storage::ExperimentStore::new(
                        chibio_control::storage::Layout::new(&root),
                        chibio_control::storage::Io::new(),
                        chibio_clock::SystemClock::shared(),
                    );
                    let experiment = match experiment {
                        Some(e) => e,
                        None => store
                            .list_experiments()
                            .pop()
                            .map(|e| e.folder)
                            .ok_or_else(|| anyhow!("no experiment under {}", root.display()))?,
                    };
                    chibio_control::storage::export_csv(
                        &store,
                        &ExportRequest {
                            experiment: Some(experiment),
                            devices,
                        },
                    )?
                }
                None => {
                    // Default: the current experiment, else the newest one.
                    let sup = ctx.sup();
                    let experiment = match experiment {
                        Some(e) => Some(e),
                        None if sup.current_experiment()?.is_none() => sup
                            .list_experiments()?
                            .first()
                            .map(|e| e.file.folder.clone()),
                        None => None,
                    };
                    sup.export_csv(ExportRequest {
                        experiment,
                        devices,
                    })?
                }
            };
            ctx.print(&r, || {
                for f in &r.files {
                    println!("{f}");
                }
                println!("{} rows", r.rows);
            })?;
        }
        Cmd::Checkpoint {
            device,
            experiment,
            data_dir,
        } => checkpoint(&ctx, &device, experiment, data_dir)?,
        Cmd::Hal { cmd } => hal(&ctx, cmd)?,
        Cmd::Sim { cmd: SimCmd::Inoculate { device, od } } => {
            ctx.hal().sim_set_od(&ctx.hal_device(&device)?, od)?;
            println!("{device}: OD set to {od}");
        }
        Cmd::Sim { cmd: SimCmd::Snapshot { device } } => {
            let s = ctx
                .hal()
                .sim_snapshot(&ctx.hal_device(&device)?)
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
        Cmd::Watch { device, state, once } => watch(&ctx, device, state, once)?,
        Cmd::Script {
            cmd:
                ScriptCmd::Test {
                    file,
                    sim,
                    name,
                    with_std,
                    lib,
                    script_dir,
                    init,
                    temp,
                    seed,
                    records,
                },
        } => {
            let script_dir = script_dir
                .or_else(|| std::env::var_os("CHIBIO_SCRIPT_DIR").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("scripts"));
            let init = init
                .iter()
                .map(|s| parse_assign(s))
                .collect::<Result<BTreeMap<_, _>>>()?;
            return scripttest::run(scripttest::Options {
                file,
                name,
                duration: fmt::parse_duration(&sim)?,
                with_std,
                libs: lib,
                script_dir,
                init,
                temp_c: temp,
                seed,
                max_records: records,
                json: ctx.json,
            });
        }
    }
    Ok(true)
}

fn opt_slot(s: Option<Slot>) -> String {
    s.map(|s| s.to_string()).unwrap_or_else(|| "-".into())
}

fn reactor_table(list: &[chibio_api::control::ReactorEntry]) {
    println!(
        "{:<22} {:<4} {:<10} {:<8} {:<26} RUN",
        "DEVICE", "SLOT", "NAME", "HAL", "PROCESS"
    );
    for r in list {
        println!(
            "{:<22} {:<4} {:<10} {:<8} {:<26} {}",
            r.device_id,
            opt_slot(r.slot),
            r.name.as_deref().unwrap_or("-"),
            fmt::device_state(&r.hal_state),
            fmt::process(&r.process),
            r.run_state
                .as_ref()
                .map(fmt::run_state)
                .unwrap_or_else(|| "-".into())
        );
    }
}

fn status(ctx: &Ctx) -> Result<()> {
    let h = ctx.sup().health()?;
    ctx.print(&h, || {
        println!("supervisor {} up {:.0} s", h.version, h.supervisor_uptime_s);
        match &h.hal {
            Some(hh) => println!(
                "HAL: {} ({:?}, healthy: {}, bus {:?})",
                fmt::process(&h.hal_process),
                h.hal_info.as_ref().map(|i| i.backend),
                hh.healthy,
                hh.bus.as_ref().map(|b| b.state)
            ),
            None => println!("HAL: {} (unreachable)", fmt::process(&h.hal_process)),
        }
        println!(
            "clock: {:?} (NTP synchronised: {}), now {}",
            h.time.trust,
            h.time.ntp_synchronized,
            fmt::iso(h.time.now)
        );
        match &h.experiment {
            Some(e) => println!(
                "experiment: {} ({:?}), {} device(s) joined",
                e.file.folder,
                e.file.name,
                e.file.devices.len()
            ),
            None => println!("experiment: none"),
        }
        reactor_table(&h.reactors);
    })
}

/// `chibioctl checkpoint`: the decoded checkpoint of one device, as JSON.
fn checkpoint(
    ctx: &Ctx,
    device: &str,
    experiment: Option<String>,
    data_dir: Option<PathBuf>,
) -> Result<()> {
    use chibio_control::storage::db::DbReader;
    let root = data_dir
        .or_else(|| std::env::var_os("CHIBIO_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(chibio_control::storage::DEFAULT_DATA_DIR));
    let store = chibio_control::storage::ExperimentStore::new(
        chibio_control::storage::Layout::new(&root),
        chibio_control::storage::Io::new(),
        chibio_clock::SystemClock::shared(),
    );
    let folder = match experiment {
        Some(e) => e,
        None => match store.peek_current_experiment() {
            Ok(Some(c)) => c.folder,
            _ => store
                .list_experiments()
                .pop()
                .map(|e| e.folder)
                .ok_or_else(|| anyhow!("no experiment under {}", root.display()))?,
        },
    };
    // An ID needs no supervisor; a slot or name does.
    let id = match DeviceId::new(device) {
        Ok(id) if device.parse::<Slot>().is_err() => id,
        _ => ctx.device(device)?,
    };
    let reader = DbReader::open(&store.db_path(&folder))?;
    let ck = reader
        .checkpoint(&id)?
        .ok_or_else(|| anyhow!("{id} has no checkpoint in {folder}"))?;
    let out = serde_json::json!({
        "experiment": folder,
        "device_id": id.as_str(),
        "written_at": ck.written_at.0,
        "last_record_seq": ck.last_record_seq,
        "data": ck.data,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn experiment(ctx: &Ctx, cmd: ExpCmd) -> Result<()> {
    let sup = ctx.sup();
    let show = |e: &chibio_api::control::ExperimentInfo| {
        println!(
            "{}{}  {:?}  created {}{}  devices: {}",
            e.file.folder,
            if e.current { " (current)" } else { "" },
            e.file.name,
            fmt::iso(e.file.created),
            e.file
                .ended
                .map(|t| format!(", ended {}", fmt::iso(t)))
                .unwrap_or_default(),
            e.file
                .devices
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        if !e.file.reactor_names.is_empty() {
            for (d, n) in &e.file.reactor_names {
                println!("    {d} = {n:?}");
            }
        }
    };
    match cmd {
        ExpCmd::Create { name, confirm_time } => {
            let confirm_time = confirm_time.map(|t| fmt::parse_time(&t)).transpose()?;
            let e = sup.create_experiment(CreateExperiment { name, confirm_time, default_config: None })?;
            ctx.print(&e, || show(&e))?;
        }
        ExpCmd::Current => {
            let e = sup.current_experiment()?;
            ctx.print(&e, || match &e {
                Some(e) => show(e),
                None => println!("no current experiment"),
            })?;
        }
        ExpCmd::List => {
            let v = sup.list_experiments()?;
            ctx.print(&v, || v.iter().for_each(show))?;
        }
        ExpCmd::End => {
            let e = sup.end_experiment()?;
            ctx.print(&e, || show(&e))?;
        }
        ExpCmd::Notes {
            text,
            file,
            clear,
            experiment,
        } => {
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
                Some(n) => sup.set_experiment_notes(experiment, n)?,
                None => match experiment {
                    Some(f) => sup
                        .list_experiments()?
                        .into_iter()
                        .find(|e| e.file.folder == f)
                        .ok_or_else(|| anyhow!("no experiment {f:?}"))?,
                    None => sup
                        .current_experiment()?
                        .ok_or_else(|| anyhow!("no current experiment (use --experiment FOLDER)"))?,
                },
            };
            ctx.print(&e, || print!("{}", e.file.notes))?;
        }
        ExpCmd::History { device, data, query } => history(ctx, &device, data, query)?,
        ExpCmd::Name {
            device,
            name,
            clear,
        } => {
            if name.is_none() && !clear {
                bail!("give a name or --clear");
            }
            let id = ctx.device(&device)?;
            sup.set_reactor_name(&id, if clear { None } else { name })?;
        }
    }
    Ok(())
}

fn reactor(ctx: &Ctx, device: &str, cmd: ReactorCmd) -> Result<bool> {
    let cmd = match cmd {
        ReactorCmd::Restart => {
            let id = ctx.device(device)?;
            ctx.sup().restart_reactor(&id)?;
            return Ok(true);
        }
        // From the database and the datalogger: no reactor call.
        ReactorCmd::History { data, query } => {
            history(ctx, device, data, query)?;
            return Ok(true);
        }
        ReactorCmd::Records { data, after, limit, tail, follow, newest, before, kind, event, source } => {
            let filter = RecordFilter { kinds: kind, events: event, sources: source };
            let opts = RecordOpts { after, limit, tail, follow, newest, before };
            records(ctx, device, data, opts, filter)?;
            return Ok(true);
        }
        ReactorCmd::Updates { data, after, names, limit } => {
            let id = ctx.device(device)?;
            let exp = data::locate(ctx, data.experiment, data.data_dir)?;
            let u = data::Records::open(ctx, &exp, &id)?.updates(after, &names, limit.clamp(1, 1000) as usize)?;
            ctx.print(&u, || {
                for x in &u.updates {
                    println!("seq={} t={:.1}s {}={}", x.seq, x.t_exp, x.name, fmt::value(&x.value));
                }
                println!("last_seq={}", u.last_seq);
            })?;
            return Ok(true);
        }
        cmd => cmd,
    };
    let rc = ctx.reactor(device)?;
    match cmd {
        ReactorCmd::Status => {
            let s = rc.status()?;
            ctx.print(&s, || {
                println!(
                    "device {} slot {} name {}",
                    s.device_id,
                    opt_slot(s.slot),
                    s.name.as_deref().unwrap_or("-")
                );
                println!(
                    "run: {}  joined: {}  experiment: {}",
                    fmt::run_state(&s.run_state),
                    s.joined,
                    s.experiment
                        .as_ref()
                        .map(|e| e.folder.as_str())
                        .unwrap_or("-")
                );
                println!(
                    "HAL: {}  boot_epoch {}  t_exp {}  segment {}{}",
                    s.hal_state
                        .as_ref()
                        .map(fmt::hal_state)
                        .unwrap_or_else(|| "?".into()),
                    s.boot_epoch,
                    s.t_exp
                        .map(|t| format!("{t:.1} s"))
                        .unwrap_or_else(|| "-".into()),
                    s.segment
                        .map(|x| x.to_string())
                        .unwrap_or_else(|| "-".into()),
                    if s.t_tentative { " (tentative)" } else { "" }
                );
                if let Some(c) = &s.last_checkpoint {
                    println!(
                        "last checkpoint: #{} at {}; flushed seq {}",
                        c.seq,
                        fmt::iso(c.at),
                        s.last_flushed_seq
                    );
                }
                if let Some(l) = &s.heater_lock {
                    println!("HEATER LOCK: {l:?}");
                }
                for sc in &s.scripts {
                    println!(
                        "  script {:<12} {:<12}{}",
                        sc.name,
                        fmt::script_state(&sc.state),
                        sc.last_error
                            .as_ref()
                            .map(|e| format!("  LAST RUN FAILED: {}", e.message))
                            .unwrap_or_default()
                    );
                }
                for a in &s.alerts {
                    println!("  alert: {a}");
                }
            })?;
        }
        ReactorCmd::Vars { all, prefix } => {
            let snap = rc.variables()?;
            ctx.print(&snap, || {
                for v in &snap.vars {
                    use chibio_api::vars::VarKind::*;
                    if !all && matches!(v.meta.kind, Info | RawConfig) {
                        continue;
                    }
                    if prefix
                        .as_ref()
                        .is_some_and(|p| !v.meta.name.as_str().starts_with(p.as_str()))
                    {
                        continue;
                    }
                    println!(
                        "{:<28} {:>12} {:<6} {:<10} {}",
                        v.meta.name.as_str(),
                        fmt::value(&v.value),
                        v.meta.unit.as_deref().unwrap_or(""),
                        format!("{:?}", v.meta.kind).to_lowercase(),
                        v.meta.owner
                    );
                }
            })?;
        }
        ReactorCmd::Set {
            name,
            value,
            hold,
            session,
        } => {
            let name = VarName::new(&name).map_err(|e| anyhow!("{name:?}: {e}"))?;
            let value = fmt::parse_value(&value);
            let snap = rc.variables()?;
            let entry = snap
                .vars
                .iter()
                .find(|v| v.meta.name == name)
                .ok_or_else(|| anyhow!("unknown variable {name}"))?;
            if manual::is_manual(entry.meta.kind) {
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
                let stored = rc.set_variable(&name, value)?;
                ctx.print(&stored, || println!("{name} = {}", fmt::value(&stored)))?;
            }
        }
        ReactorCmd::Release { session, resource } => {
            let session = ManualSession::new(&session).map_err(|e| anyhow!("session: {e}"))?;
            rc.release_manual(&session, &resource)?
        }
        ReactorCmd::Join {
            std,
            script,
            config,
        } => {
            let status = rc.status()?;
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
            if status.joined {
                bail!("the reactor has already joined the experiment");
            }
            rc.join(cfg)?;
            println!("joined");
        }
        ReactorCmd::Activate { script } => {
            rc.activate_script(&script)?;
            println!("activated {script}");
        }
        ReactorCmd::Deactivate { script } => {
            rc.deactivate_script(&script)?;
            println!("deactivated {script}");
        }
        ReactorCmd::AllOff => {
            rc.deactivate_all()?;
            println!("all scripts off");
        }
        ReactorCmd::ScriptState { script } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&rc.script_state(&script)?)?
            );
        }
        ReactorCmd::Measure { what, n } => {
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
        ReactorCmd::Restart | ReactorCmd::History { .. } | ReactorCmd::Records { .. } | ReactorCmd::Updates { .. } => {
            unreachable!("handled above")
        }
    }
    // A finished `start`/`stop` reports the state it reached.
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
            let mut from = None;
            loop {
                let page = hal.health(from)?;
                println!("{}", serde_json::to_string_pretty(&page)?);
                match page.next {
                    Some(s) => from = Some(s),
                    None => break,
                }
            }
        }
        HalCmd::HalInfo => println!("{}", serde_json::to_string_pretty(&hal.hal_info()?)?),
        HalCmd::Scan => println!("{}", serde_json::to_string_pretty(&hal.scan()?)?),
        HalCmd::Info { device } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&hal.device(&ctx.hal_device(&device)?).info()?)?
            )
        }
        HalCmd::Temps { device } => {
            let t = hal.device(&ctx.hal_device(&device)?).read_temperatures()?;
            ctx.print(&t, || {
                println!("{}", serde_json::to_string(&t).unwrap_or_default())
            })?;
        }
        HalCmd::Reprobe { slot } => println!(
            "{}",
            serde_json::to_string_pretty(&hal.reprobe_slot(slot)?)?
        ),
        HalCmd::AllOff { device } => hal.all_off(&ctx.hal_device(&device)?)?,
        HalCmd::ResetFault { device } => {
            println!(
                "{}",
                serde_json::to_string_pretty(&hal.reset_fault(&ctx.hal_device(&device)?)?)?
            )
        }
        HalCmd::ResetHeaterLock { device } => hal.reset_heater_lock(&ctx.hal_device(&device)?)?,
    }
    Ok(())
}

/// A device argument for a data command: a device ID as is (works without
/// the supervisor), else resolved (slot, name).
fn data_device(ctx: &Ctx, s: &str) -> Result<DeviceId> {
    match DeviceId::new(s) {
        Ok(id) if s.parse::<Slot>().is_err() => Ok(id),
        _ => ctx.device(s),
    }
}

/// `experiment history`, `reactor history`.
fn history(ctx: &Ctx, device: &str, data: DataArgs, query: HistoryArgs) -> Result<()> {
    let id = data_device(ctx, device)?;
    let exp = data::locate(ctx, data.experiment, data.data_dir)?;
    let h = data::Records::open(ctx, &exp, &id)?.history(&query.query())?;
    print_history(ctx, &h)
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

/// `reactor records`: the database plus the datalogger; `--follow` then
/// prints the datalogger's stream.
fn records(ctx: &Ctx, device: &str, data: DataArgs, o: RecordOpts, filter: RecordFilter) -> Result<()> {
    filter.validate().map_err(|e| anyhow!("{e}"))?;
    let id = data_device(ctx, device)?;
    let exp = data::locate(ctx, data.experiment, data.data_dir)?;
    if o.follow && !exp.current {
        bail!("--follow: {} is not the current experiment", exp.folder);
    }
    let src = data::Records::open(ctx, &exp, &id)?;
    let limit = o.limit.clamp(1, 1000) as usize;
    let show = |r: &chibio_api::data::Record| -> Result<()> {
        if ctx.json {
            println!("{}", serde_json::to_string(r)?);
        } else {
            println!("{}", fmt::record_line(r));
        }
        Ok(())
    };
    if o.newest || o.before.is_some() {
        return src.before(o.before.unwrap_or(0), limit, &filter)?.iter().try_for_each(show);
    }
    let mut after = o.after;
    if o.tail && filter.is_empty() {
        after = src.last_seq().saturating_sub(limit as u64);
    } else if o.tail {
        // With a filter "the last LIMIT" means the newest matches.
        after = src.before(0, limit, &filter)?.last().map_or(0, |r| r.seq - 1);
    }
    loop {
        let page = src.after(after, limit, &filter)?;
        page.iter().try_for_each(show)?;
        match page.last() {
            Some(r) if o.follow => after = r.seq,
            _ => break,
        }
    }
    if !o.follow {
        return Ok(());
    }
    let after = BTreeMap::from([(id.clone(), after.max(src.last_seq()))]);
    data::watch(&ctx.datalogger_socket(), Some(vec![id]), false, false, after, |item| {
        if let chibio_store_read::StreamItem::Records { records, .. } = item {
            records.iter().filter(|r| filter.matches(r)).try_for_each(show)?;
        }
        Ok(())
    })
}

/// `watch`.
fn watch(ctx: &Ctx, device: Vec<String>, state: bool, once: bool) -> Result<()> {
    use chibio_store_read::StreamItem;
    let devices = if device.is_empty() {
        None
    } else {
        Some(device.iter().map(|d| data_device(ctx, d)).collect::<Result<Vec<_>>>()?)
    };
    data::watch(&ctx.datalogger_socket(), devices, state, once, BTreeMap::new(), |item| {
        if ctx.json {
            println!("{}", serde_json::to_string(item)?);
            return Ok(());
        }
        match item {
            StreamItem::Start { incarnation, devices } => {
                println!("start: incarnation {incarnation}");
                for d in devices {
                    println!(
                        "  {} seq {}..={} committed {}{}{}",
                        d.device,
                        d.first_seq_held,
                        d.last_seq,
                        d.committed_seq,
                        if d.connected { "" } else { " (not connected)" },
                        if d.covered { "" } else { " (not covered: read the database first)" }
                    );
                }
            }
            StreamItem::Records { device, records } => {
                for r in records {
                    println!("{device} {}", fmt::record_line(r));
                }
            }
            StreamItem::State(s) => {
                let vars: Vec<String> = s.variables.iter().map(|v| format!("{}={}", v.meta.name, fmt::value(&v.value))).collect();
                println!(
                    "{} state v{}{}{}: {}",
                    s.device,
                    s.version,
                    if s.full { " (full)" } else { "" },
                    s.status.as_ref().map(|st| format!(" run {}", fmt::run_state(&st.run_state))).unwrap_or_default(),
                    vars.join(" ")
                );
            }
            StreamItem::System(s) => {
                println!("system: supervisor {} up {:.0} s, {} reactor(s)", s.health.version, s.health.supervisor_uptime_s, s.reactors.len());
            }
            StreamItem::Committed { device, committed_seq } => println!("{device} committed up to {committed_seq}"),
            StreamItem::Connection { device, connected } => {
                println!("{device} {}", if *connected { "connected" } else { "not connected (state stale)" })
            }
            StreamItem::Gone { device } => println!("{device} gone"),
        }
        Ok(())
    })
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
