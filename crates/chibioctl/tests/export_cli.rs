//! `chibioctl export` end to end: the `chibioctl` binary against an
//! in-process manager; the zip to a file and to stdout.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

fn ctl(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_chibioctl")).arg("--socket-dir").arg(dir).args(args).output().unwrap()
}

fn ok(dir: &Path, args: &[&str]) -> Vec<u8> {
    let o = ctl(dir, args);
    assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
    o.stdout
}

/// The zip's file names.
fn names(zip: &[u8]) -> Vec<String> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip)).unwrap();
    (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect()
}

#[test]
fn the_zip_goes_to_a_file_or_to_stdout() {
    let dir = tempfile::Builder::new().prefix("cbctl").tempdir_in("/tmp").unwrap();
    let d = dir.path();
    let std_scripts = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/std");
    std::fs::create_dir_all(d.join("scripts/std")).unwrap();
    for e in std::fs::read_dir(&std_scripts).unwrap() {
        let e = e.unwrap();
        std::fs::copy(e.path(), d.join("scripts/std").join(e.file_name())).unwrap();
    }
    // An experiment, made as the manager makes one (creating it through the
    // manager needs the supervisor's time status).
    use chibio_manager::storage::{ExperimentStore, Io, Layout, NewExperiment};
    let t0 = chibio_clock::EpochMs(1_796_743_800_000);
    let store = ExperimentStore::new(Layout::new(d.join("data")), Io::new(), chibio_clock::VirtualClock::new(t0));
    let new = NewExperiment::named("x", t0, chibio_api::time::ClockTrust::Synced);
    let folder = store.create_experiment(&new, &[d.join("scripts")], &chibio_script::library::undescribed).unwrap().folder;
    store.set_current(&folder, t0).unwrap();
    let _manager = chibio_manager::server::Manager::start(chibio_manager::server::ManagerConfig {
        socket_dir: d.to_path_buf(),
        local: chibio_manager::local::LocalConfig::new(d.join("data"), d.join("scripts"), None),
        workers: 1,
    })
    .unwrap();

    // To a file: the path and the rows on stdout.
    let file = d.join("out.zip");
    let said = String::from_utf8(ok(d, &["export", file.to_str().unwrap()])).unwrap();
    assert_eq!(said.trim(), format!("{}: 0 rows", file.display()));
    let zip = std::fs::read(&file).unwrap();
    let in_zip = names(&zip);
    assert_eq!(in_zip[0], format!("{folder}/settings.json"));
    assert!(in_zip.contains(&format!("{folder}/scripts/std/thermostat.rhai")), "{in_zip:?}");

    // To stdout: the same archive, nothing else.
    let out = ok(d, &["export", "-", "--experiment", &folder]);
    assert_eq!(names(&out), in_zip);
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(out)).unwrap();
    let mut settings = String::new();
    z.by_name(&format!("{folder}/settings.json")).unwrap().read_to_string(&mut settings).unwrap();
    assert!(settings.contains(&folder));

    // A reactor that is not part of the experiment: an error, no file left.
    let csv = d.join("r.csv");
    let o = ctl(d, &["export", csv.to_str().unwrap(), "--device", "12345678901234567890"]);
    assert!(!o.status.success());
    assert!(!csv.exists());
}
