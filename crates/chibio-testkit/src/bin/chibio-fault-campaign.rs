//! `chibio-fault-campaign`: runs the device scenario sets of
//! docs/FAULT-TEST-PLAN.md §6.3 against a running stack.
//!
//! ```text
//! chibio-fault-campaign --list [--set device-h0,device-h1]
//! chibio-fault-campaign --set device-h0 --dry-run  ...   # default: plans only, never attaches
//! chibio-fault-campaign --set device-h0,device-h1 --execute --report-dir R
//! ```
//!
//! It refuses to run unless the HAL runs the backend the set needs. Exit status: 0 all scenarios passed, 1 some failed,
//! 2 refused (a rule of F8 does not hold).
//!
//! With `--execute` every scenario runs on its own stack, started and stopped
//! by the runner (`chibio_testkit::device_stack::StackDeviceRig` over
//! `StackRig`): nothing else may drive the bus meanwhile. The binaries
//! are taken from `--bin-dir` (default: the directory of this executable),
//! the script library from `--script-dir`. A dry run plans against a HAL
//! that is already running (`--socket-dir`; every hook unwired).

use std::path::PathBuf;

use chibio_testkit::device::{self, Abort, Campaign, Config, DeviceRig, Mode, RpcRig, Set};
use chibio_testkit::device_stack::{StackDeviceConfig, StackDeviceRig};
use chibio_testkit::strace::{self, Tools};
use clap::Parser;

#[derive(Parser)]
#[command(about = "Device fault campaign runner (docs/FAULT-TEST-PLAN.md §6.3)")]
struct Cli {
    /// Sets to run: device-sim, device-h0, device-h2, device-h1 (comma separated;
    /// run in that order, H2 before H1).
    #[arg(long, default_value = "device-h0")]
    set: String,
    /// List the scenarios of the sets and exit.
    #[arg(long)]
    list: bool,
    /// Plan only: validate every `strace` step against F1/F2/F4 and print the
    /// commands; on the real backend nothing else runs either. This is the default.
    #[arg(long, conflicts_with = "execute")]
    dry_run: bool,
    /// Really attach `strace`, send signals and run the steps.
    #[arg(long)]
    execute: bool,
    /// Socket directory of the HAL.
    #[arg(long, default_value = "/tmp/chibio")]
    socket_dir: PathBuf,
    /// Where `fault-report.md` / `.jsonl` are written.
    #[arg(long, default_value = "fault-campaign-report")]
    report_dir: PathBuf,
    /// Only scenarios whose name contains one of these (comma separated).
    #[arg(long)]
    only: Option<String>,
    /// Slots of the reactors under test, e.g. `M3,M4` (required to `--execute`
    /// a hardware set: all connected reactors).
    #[arg(long)]
    slots: Option<String>,
    /// Directory of the stack's binaries (`--execute`; default: this executable's).
    #[arg(long)]
    bin_dir: Option<PathBuf>,
    /// Script library for the reactors (`--execute`).
    #[arg(long)]
    script_dir: Option<PathBuf>,
    /// The file `strace -P` traces (the device's I2C bus).
    #[arg(long, default_value = strace::I2C_PATH)]
    trace_path: PathBuf,
}

fn main() {
    let cli = Cli::parse();
    let sets = match Set::parse_list(&cli.set) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    if let Some(l) = &cli.slots {
        if let Err(e) = device::set_slots(l) {
            eprintln!("{e}");
            std::process::exit(2);
        }
    } else if cli.execute && sets.iter().any(|s| s.backend_real()) {
        eprintln!("refused: the hardware sets need --slots");
        std::process::exit(2);
    }
    if cli.list {
        for s in &sets {
            for l in device::describe(*s) {
                println!("{l}");
            }
        }
        return;
    }
    let mode = if cli.execute { Mode::Execute } else { Mode::DryRun };
    if mode == Mode::Execute && sets.iter().any(|s| s.backend_real()) {
        if let Err(e) = strace::check_strace_installed("strace") {
            eprintln!("refused: {e}");
            std::process::exit(2);
        }
    }
    let cfg = Config {
        mode,
        tools: Tools { trace_path: cli.trace_path.clone(), ..Tools::default() },
        only: cli.only.clone(),
        report_dir: cli.report_dir.clone(),
        check_all_strace: true,
    };
    let mut rpc_rig;
    let mut stack_rig;
    let rig: &mut dyn DeviceRig = if mode == Mode::Execute {
        let sim = sets.contains(&Set::DeviceSim);
        if sim && sets.len() > 1 {
            eprintln!("refused: device-sim runs the stack on the simulator: run it separately from the hardware sets");
            std::process::exit(2);
        }
        let bin_dir = cli.bin_dir.clone().or_else(|| std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())));
        // SAFETY: single-threaded here; `StackRig` reads these when it starts a stack.
        unsafe {
            if let Some(d) = &bin_dir {
                std::env::set_var("CHIBIO_BIN_DIR", d);
            }
            if let Some(d) = &cli.script_dir {
                std::env::set_var("CHIBIO_SCRIPT_DIR", d);
            }
            // The stacks' data and logs live under the report directory (not /dev/shm).
            let tmp = cli.report_dir.join("stacks");
            let _ = std::fs::create_dir_all(&tmp);
            std::env::set_var("CHIBIO_STACK_TMP", &tmp);
        }
        stack_rig = StackDeviceRig::new(StackDeviceConfig { real: !sim, log_root: cli.report_dir.join("logs") });
        &mut stack_rig
    } else {
        rpc_rig = RpcRig::new(&cli.socket_dir);
        &mut rpc_rig
    };
    let mut campaign = Campaign::new(cfg, rig);
    let res = campaign.run_sets(&sets);
    let report = campaign.report.clone();
    print!("{}", report.to_markdown());
    match res {
        Err(Abort::Refused(r)) => {
            eprintln!("refused: {r}");
            std::process::exit(2);
        }
        Ok(()) => std::process::exit(if report.all_passed() { 0 } else { 1 }),
    }
}
