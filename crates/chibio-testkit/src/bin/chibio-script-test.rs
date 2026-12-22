//! `chibio-script-test <file> --sim <duration>` (also `chibioctl script
//! test …`): runs a script on the in-process simulator ([`InProcRig`]: the
//! simulated HAL, a reactor, the datalogger, on a virtual clock; no
//! hardware, no other process, no real waiting) and prints its records, the
//! scripts' log lines and failures. Exit code 1 if a run failed (in the
//! log, or still at the end) or the simulation stalled.
//!
//! The whole reactor runtime is used, with the default safety limits and a
//! trusted clock, so what passes here behaves the same in a real run on the
//! simulator.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use chibio_api::control::{ReactorControl, ScriptState};
use chibio_api::data::{Record, RecordBody};
use chibio_api::stream::{PlainValue, keys};
use chibio_api::vars::{Value, VarKind, VarName};
use chibio_clock::Clock;
use chibio_testkit::{InProcRig, Scenario, Scripts};
use clap::Parser;

#[derive(Parser)]
#[command(name = "chibio-script-test", about = "Run a control script on the in-process simulator (virtual time)")]
struct Options {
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
    /// VAR=VALUE set before the scripts are switched on (events after);
    /// repeatable.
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
    /// Machine-readable JSON output.
    #[arg(long)]
    json: bool,
}

/// Script name from a file name: `my-probe.rhai` → `my_probe`.
fn name_from_file(p: &Path) -> String {
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut n: String = stem
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    if !n.starts_with(|c: char| c.is_ascii_lowercase()) {
        n.insert_str(0, "s_");
    }
    n
}

fn parse_value(s: &str) -> Value {
    match s {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::Int(i);
    }
    if let Ok(f) = s.parse::<f64>()
        && f.is_finite()
    {
        return Value::Float(f);
    }
    Value::String(s.strip_prefix('"').and_then(|t| t.strip_suffix('"')).unwrap_or(s).to_string())
}

fn parse_duration(s: &str) -> Result<Duration> {
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1.0),
        Some('m') => (&s[..s.len() - 1], 60.0),
        Some('h') => (&s[..s.len() - 1], 3600.0),
        Some('d') => (&s[..s.len() - 1], 86_400.0),
        _ => (s, 1.0),
    };
    let v: f64 = num.parse().map_err(|_| anyhow!("duration {s:?}: expected e.g. 90s, 15m, 2h"))?;
    if !(v.is_finite() && v >= 0.0) {
        bail!("duration {s:?} must be ≥ 0");
    }
    Ok(Duration::from_secs_f64(v * mult))
}

fn record_line(r: &Record) -> String {
    let payload = match &r.body {
        RecordBody::Sample { values } => values.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" "),
        other => {
            let mut m = serde_json::to_value(other).unwrap_or_default().as_object().cloned().unwrap_or_default();
            m.remove("kind");
            serde_json::Value::Object(m).to_string()
        }
    };
    let kind = match &r.body {
        RecordBody::Event { event, .. } => format!("event:{event}"),
        _ => r.kind().to_string(),
    };
    format!("{:>6} t={:>9.1}s {:<10} {kind:<22} {payload}", r.seq, r.t_exp, r.source)
}

fn script_state(s: &ScriptState) -> String {
    match s {
        ScriptState::Loaded => "loaded".into(),
        ScriptState::Inactive => "inactive".into(),
        ScriptState::Idle => "active".into(),
        ScriptState::InHandler { handler, .. } => format!("in {handler}"),
    }
}

fn main() {
    let o = Options::parse();
    match run(o) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("chibio-script-test: {e:#}");
            std::process::exit(1);
        }
    }
}

fn run(o: Options) -> Result<bool> {
    let duration = parse_duration(&o.sim)?;
    let code = std::fs::read_to_string(&o.file).with_context(|| format!("reading {}", o.file.display()))?;
    let name = o.name.clone().unwrap_or_else(|| name_from_file(&o.file));
    let script_dir = o
        .script_dir
        .clone()
        .or_else(|| std::env::var_os("CHIBIO_SCRIPT_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("scripts"));
    let mut libs = o.lib.clone();
    if o.with_std {
        libs.splice(0..0, ["thermostat", "chemostat", "od", "turbidostat"].map(|n| format!("std/{n}.rhai")));
    }
    // The library scripts and the file under test, as the rig's scripts
    // (it writes them into the experiment's library: read by path, as in a
    // real run).
    let mut scripts = Vec::new();
    for l in &libs {
        let src = std::fs::read_to_string(script_dir.join(l)).with_context(|| format!("library script {l}"))?;
        scripts.push((name_from_file(Path::new(l)), src));
    }
    scripts.push((name.clone(), code));
    let names: Vec<String> = scripts.iter().map(|(n, _)| n.clone()).collect();
    let init = o
        .init
        .iter()
        .map(|s| {
            let (k, v) = s.split_once('=').ok_or_else(|| anyhow!("--init {s:?}: expected VAR=VALUE"))?;
            Ok((VarName::new(k.trim()).map_err(|e| anyhow!("{k:?}: {e}"))?, parse_value(v.trim())))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;

    let mut sc = Scenario::new("script test").seed(o.seed).reactors(1).scripts(Scripts::Inline(scripts));
    sc.initial_temp_c = Some(o.temp);
    let rig = InProcRig::for_scenario(&sc);
    let reactor = rig.reactor(0).clone();
    let clock = rig.clock().clone();

    // Set the options while the scripts are inactive, switch them on.
    // (Events, e.g. `--init od.calibrate=true`, only reach active scripts.)
    let started = (|| {
        let vars = reactor.variables()?.vars;
        let is_event = |k: &VarName| vars.iter().any(|v| v.meta.name == *k && v.meta.kind == VarKind::Event);
        let set = |k: &VarName, v: &Value| reactor.set_value(&keys::var(k), PlainValue::from(v.clone())).map(|_| ());
        for (k, v) in init.iter().filter(|(k, _)| !is_event(k)) {
            set(k, v)?;
        }
        for n in &names {
            reactor.activate_script(n)?;
        }
        for (k, v) in init.iter().filter(|(k, _)| is_event(k)) {
            set(k, v)?;
        }
        Ok::<(), chibio_api::control::ControlError>(())
    })();
    clock.advance(Duration::ZERO);
    if let Err(e) = started {
        bail!("the run did not start: {e}");
    }
    let target = clock.now() + duration;
    let stalled = clock.run_until(target) != target;

    let status = reactor.status()?;
    let vars = reactor.variables()?;
    let records = rig.records_after(0, 0);
    // The scripts' log lines (log, log_warn, log_error) and failed runs.
    let log: Vec<_> = rig
        .logs()
        .into_iter()
        .filter(|r| r.target == chibio_script::LOG_TARGET || r.target == chibio_control::runtime::FAILURE_TARGET)
        .collect();
    drop(reactor);
    drop(rig);

    let failed: Vec<(String, String)> = status
        .scripts
        .iter()
        .filter_map(|s| s.last_error.as_ref().map(|e| (s.name.clone(), e.message.clone())))
        .collect();
    let shown: &[Record] =
        if o.records > 0 && records.len() > o.records { &records[records.len() - o.records..] } else { &records };
    let own = |n: &VarName| n.as_str().starts_with(&format!("{name}."));
    if o.json {
        let exported: BTreeMap<String, Value> =
            vars.vars.iter().filter(|v| own(&v.meta.name)).map(|v| (v.meta.name.to_string(), v.value.clone())).collect();
        let out = serde_json::json!({
            "script": name,
            "simulated_s": duration.as_secs_f64(),
            "stalled": stalled,
            "records": shown,
            "record_count": records.len(),
            "log": log.iter().map(|r| serde_json::json!({
                "level": r.level.to_string(),
                "failure": r.target == chibio_control::runtime::FAILURE_TARGET,
                "fields": r.fields.iter().cloned().collect::<BTreeMap<String, String>>(),
                "message": r.message,
            })).collect::<Vec<_>>(),
            "scripts": status.scripts,
            "last_run_failed": failed,
            "variables": exported,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("simulated {:.0} s of script {name} (plus {} library script(s))", duration.as_secs_f64(), libs.len());
        if stalled {
            println!("WARNING: the simulation stalled (every thread blocked with nothing scheduled)");
        }
        println!(
            "--- records ({} total{}) ---",
            records.len(),
            if shown.len() < records.len() { ", last shown" } else { "" }
        );
        for r in shown {
            println!("{}", record_line(r));
        }
        println!("--- log ({} lines) ---", log.len());
        for r in &log {
            println!("{:>5} {}: {}", r.level, r.field("script").unwrap_or("?"), r.message);
        }
        println!("--- scripts ---");
        for s in &status.scripts {
            let err = s.last_error.as_ref().map(|e| format!("  last error: {}", e.message)).unwrap_or_default();
            println!(
                "{:<12} {:<10} last run={}{err}",
                s.name,
                script_state(&s.state),
                s.last_run.as_ref().map(|r| if r.ok { "ok" } else { "failed" }).unwrap_or("-"),
            );
        }
        println!("--- {name}.* ---");
        for v in vars.vars.iter().filter(|v| own(&v.meta.name)) {
            println!("{} = {}", v.meta.name, v.value);
        }
        for a in &status.alerts {
            println!("alert: {a}");
        }
    }
    let run_failed = log.iter().any(|r| r.target == chibio_control::runtime::FAILURE_TARGET);
    Ok(failed.is_empty() && !stalled && !run_failed)
}
