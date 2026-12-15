//! `chibioctl script test <file> --sim <duration>`: runs a script in-process
//! on `HalCore<SimBackend>` and a `VirtualClock` (no hardware, no other
//! process, no real waiting) and prints its records and failures.
//!
//! The whole reactor runtime is used (store, adapters, script host,
//! coordinator, storage in a temporary directory), with the default
//! safety limits and a trusted clock, so what passes here behaves the same in a
//! real run on the simulator.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chibio_api::control::{
    ReactorControl, RunConfig, ScriptSpec,
};
use chibio_api::data::{Record, RecordBody};
use chibio_api::hal::{Controller, HalConfig, WatchdogConfig};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::{Value, VarName};
use chibio_clock::{Clock, VirtualClock};
use chibio_control::coordinator::trust::FixedTrust;
use chibio_control::coordinator::datalink::LocalDatalogger;
use chibio_control::coordinator::{Coordinator, CoordinatorConfig};
use chibio_datalogger::{Datalogger, DataloggerConfig};
use chibio_control::library::ScriptLibrary;
use chibio_control::storage::{ExperimentStore, Io, Layout};
use chibio_hal_core::{HalCore, HalCoreOptions};
use chibio_sim::SimBuilder;

pub struct Options {
    pub file: PathBuf,
    pub name: Option<String>,
    pub duration: Duration,
    /// Attach the standard scripts too (from `script_dir`).
    pub with_std: bool,
    /// Further library scripts (`std/fluorescence.rhai`, …).
    pub libs: Vec<String>,
    pub script_dir: PathBuf,
    pub init: BTreeMap<VarName, Value>,
    pub temp_c: f64,
    pub seed: u64,
    /// Print at most this many records (the last ones); 0 = all.
    pub max_records: usize,
    pub json: bool,
}

/// Script name from a file name: `my-probe.rhai` → `my_probe`.
fn name_from_file(p: &std::path::Path) -> String {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut n: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if !n.starts_with(|c: char| c.is_ascii_lowercase()) {
        n.insert_str(0, "s_");
    }
    n
}

fn lib_name(path: &str) -> String {
    name_from_file(std::path::Path::new(path))
}

pub fn run(o: Options) -> Result<bool> {
    let code = std::fs::read_to_string(&o.file)
        .with_context(|| format!("reading {}", o.file.display()))?;
    let name = o.name.clone().unwrap_or_else(|| name_from_file(&o.file));
    let mut scripts = Vec::new();
    let mut libs = o.libs.clone();
    if o.with_std {
        let std = ["thermostat", "chemostat", "od", "turbidostat"];
        libs.splice(0..0, std.map(|n| format!("std/{n}.rhai")));
    }
    // A temporary library: the library scripts asked for and the file under
    // test (`test/<file name>`). The experiment is created from it as the
    // supervisor creates one (copied, hashed, described), and the reactor
    // reads the scripts from that copy: by path, as in a real run.
    let dir = tempfile::tempdir()?;
    let library = dir.path().join("library");
    for l in &libs {
        let to = library.join(l);
        std::fs::create_dir_all(to.parent().unwrap_or(&library))?;
        std::fs::copy(o.script_dir.join(l), &to).with_context(|| format!("library script {l}"))?;
        scripts.push(ScriptSpec { name: lib_name(l), path: l.clone() });
    }
    let file_name = o.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| format!("{name}.rhai"));
    std::fs::create_dir_all(library.join("test"))?;
    std::fs::write(library.join("test").join(&file_name), code)?;
    scripts.push(ScriptSpec { name: name.clone(), path: format!("test/{file_name}") });
    let names: Vec<String> = scripts.iter().map(|s| s.name.clone()).collect();
    let config = RunConfig { scripts };

    // Simulated world.
    let start_wall = chibio_clock::SystemClock.wall();
    let clock = VirtualClock::new(start_wall);
    clock.set_quiesce_timeout(Duration::from_secs(60));
    let c: Arc<dyn Clock> = clock.clone();
    let sim = SimBuilder::new(c.clone()).seed(o.seed).first_n(1).build();
    sim.set_temp(Slot::M0, o.temp_c);
    let hal_cfg = HalConfig {
        watchdog: WatchdogConfig {
            enabled: false,
            ..Default::default()
        },
        safety_tick: Duration::from_secs(1),
        ..HalConfig::default()
    };
    clock.set_auto_advance(true);
    let hal = HalCore::start(
        Arc::new(sim.clone()),
        c.clone(),
        hal_cfg,
        HalCoreOptions::default(),
    );
    clock.set_auto_advance(false);
    let hal = Arc::new(hal.context("starting the simulated HAL")?);
    let id = hal
        .devices()?
        .first()
        .map(|d| d.device_id.clone())
        .context("the simulator has no reactor")?;

    let exps = ExperimentStore::new(Layout::new(dir.path()), Io::new(), c.clone());
    let loader = ScriptLibrary::new(&library).map_err(|e| anyhow::anyhow!("script loader: {e}"))?;
    let e = exps.create_experiment(
        "script test",
        start_wall,
        ClockTrust::Synced,
        BTreeMap::new(),
        &[&library],
        &|root, path| loader.describe(root, path),
    )?;
    exps.set_current(&e.folder, start_wall)?;
    // The datalogger in this process: the coordinator sends its records
    // there, and the result is read back from the database it commits to.
    let ds = Datalogger::new(c.clone(), DataloggerConfig::new(dir.path()));
    ds.open_experiment(&e.folder).map_err(|e| anyhow::anyhow!("datalogger: {e}"))?;
    let db_path = exps.db_path(&e.folder);
    let cfg = CoordinatorConfig::new(id.clone(), dir.path());
    let coord = Coordinator::new(
        cfg,
        c.clone(),
        hal.clone(),
        FixedTrust::new(ClockTrust::Synced),
        Arc::new(LocalDatalogger(ds.clone())),
    )
    .map_err(|e| anyhow::anyhow!("coordinator: {e}"))?;
    coord
        .join_current()
        .map_err(|e| anyhow::anyhow!("join: {e}"))?;
    clock.advance(Duration::ZERO);

    // Join, set the options while the scripts are inactive, switch them on.
    let started = (|| {
        coord.join(config)?;
        // (Events, e.g. `--init od.calibrate=true`, only reach active scripts.)
        let vars = coord.variables()?.vars;
        let is_event =
            |k: &VarName| vars.iter().any(|v| v.meta.name == *k && v.meta.kind == chibio_api::vars::VarKind::Event);
        for (k, v) in o.init.iter().filter(|(k, _)| !is_event(k)) {
            coord.set_variable(k, v.clone())?;
        }
        for n in &names {
            coord.activate_script(n)?;
        }
        for (k, v) in o.init.iter().filter(|(k, _)| is_event(k)) {
            coord.set_variable(k, v.clone())?;
        }
        Ok::<(), chibio_api::control::ControlError>(())
    })();
    clock.advance(Duration::ZERO);
    if let Err(e) = started {
        shutdown(&clock, coord);
        bail!("the run did not start: {e}");
    }
    let target = clock.now() + o.duration;
    let reached = clock.run_until(target);
    let stalled = reached != target;

    let status = coord.status()?;
    let records = all_records(&coord, &ds, &db_path, &id)?;
    let vars = coord.variables()?;
    shutdown(&clock, coord);

    let failed: Vec<(String, String)> = status
        .scripts
        .iter()
        .filter_map(|s| s.last_error.as_ref().map(|e| (s.name.clone(), e.message.clone())))
        .collect();
    let shown: &[Record] = if o.max_records > 0 && records.len() > o.max_records {
        &records[records.len() - o.max_records..]
    } else {
        &records
    };
    if o.json {
        let exported: BTreeMap<String, Value> = vars
            .vars
            .iter()
            .filter(|v| v.meta.name.as_str().starts_with(&format!("{name}.")))
            .map(|v| (v.meta.name.to_string(), v.value.clone()))
            .collect();
        let out = serde_json::json!({
            "script": name,
            "simulated_s": o.duration.as_secs_f64(),
            "stalled": stalled,
            "records": shown,
            "record_count": records.len(),
            "scripts": status.scripts,
            "last_run_failed": failed,
            "variables": exported,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!(
            "simulated {:.0} s of script {name} (plus {} library script(s))",
            o.duration.as_secs_f64(),
            libs.len()
        );
        if stalled {
            println!(
                "WARNING: the simulation stalled (every thread blocked with nothing scheduled)"
            );
        }
        println!(
            "--- records ({} total{}) ---",
            records.len(),
            if shown.len() < records.len() {
                ", last shown"
            } else {
                ""
            }
        );
        for r in shown {
            println!("{}", crate::fmt::record_line(r));
        }
        println!("--- scripts ---");
        for s in &status.scripts {
            let err = s
                .last_error
                .as_ref()
                .map(|e| format!("  last error: {}", e.message))
                .unwrap_or_default();
            println!(
                "{:<12} {:<10} last run={}{err}",
                s.name,
                crate::fmt::script_state(&s.state),
                s.last_run
                    .as_ref()
                    .map(|r| if r.ok { "ok" } else { "failed" })
                    .unwrap_or("-"),
            );
        }
        println!("--- {name}.* ---");
        for v in vars
            .vars
            .iter()
            .filter(|v| v.meta.name.as_str().starts_with(&format!("{name}.")))
        {
            println!("{} = {}", v.meta.name, v.value);
        }
        for a in &status.alerts {
            println!("alert: {a}");
        }
    }
    let script_errors = records.iter().any(|r| {
        matches!(&r.body, RecordBody::Event { event, .. } if event == "script_error")
    });
    Ok(failed.is_empty() && !stalled && !script_errors)
}

fn shutdown(clock: &Arc<VirtualClock>, coord: Arc<Coordinator>) {
    // Clean shutdown on a helper thread while virtual time advances (a
    // script may be inside a `sleep` or a measurement).
    std::thread::scope(|s| {
        let h = s.spawn(move || {
            coord.shutdown();
            drop(coord);
        });
        while !h.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
            if !h.is_finished() {
                clock.advance(Duration::from_millis(100));
            }
        }
    });
    clock.set_auto_advance(true);
}

fn all_records(c: &Coordinator, ds: &Datalogger, db: &std::path::Path, id: &DeviceId) -> Result<Vec<Record>> {
    c.sync_data().map_err(|e| anyhow::anyhow!("datalogger: {e}"))?;
    ds.commit_now().map_err(|e| anyhow::anyhow!("commit: {e}"))?;
    chibio_store_read::DbReader::open(db)
        .and_then(|r| r.records(id, 0, None))
        .map_err(|e| anyhow::anyhow!("reading the records: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(
            name_from_file(std::path::Path::new("x/My-Probe.rhai")),
            "my_probe"
        );
        assert_eq!(name_from_file(std::path::Path::new("1st.rhai")), "s_1st");
        assert_eq!(lib_name("std/thermostat.rhai"), "thermostat");
    }

    #[test]
    fn a_probe_script_runs_for_ten_simulated_minutes() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("probe.rhai");
        std::fs::write(
            &f,
            r#"
export("n", #{ default: 0, record: true });
on(every(60.0), "tick");
state.n = 0;
fn tick(info) { state.n += 1; probe.n = state.n; }
"#,
        )
        .unwrap();
        let ok = run(Options {
            file: f,
            name: None,
            duration: Duration::from_secs(600),
            with_std: false,
            libs: vec![],
            script_dir: PathBuf::from("."),
            init: BTreeMap::new(),
            temp_c: 25.0,
            seed: 1,
            max_records: 0,
            json: true,
        })
        .unwrap();
        assert!(ok);
    }

    #[test]
    fn a_failing_script_is_reported() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("bad.rhai");
        std::fs::write(
            &f,
            "on(every(10.0), \"tick\");\nfn tick(info) { throw \"boom\"; }\n",
        )
        .unwrap();
        let ok = run(Options {
            file: f,
            name: None,
            duration: Duration::from_secs(120),
            with_std: false,
            libs: vec![],
            script_dir: PathBuf::from("."),
            init: BTreeMap::new(),
            temp_c: 25.0,
            seed: 1,
            max_records: 5,
            json: false,
        })
        .unwrap();
        assert!(!ok);
    }
}
