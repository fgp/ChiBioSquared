//! Tests of the storage layer above the database (experiments, the
//! current-experiment pointer with crash injection, CSV export).
//! The database itself is tested in `db::tests` and `db::crash_tests`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use chibio_api::data::{Record, RecordBody};
use chibio_api::ids::{DeviceId, Slot};
use chibio_api::time::ClockTrust;
use chibio_api::vars::Value;
use chibio_clock::{EpochMs, VirtualClock};

use super::*;

const T0: EpochMs = EpochMs(1_796_743_800_000); // 2026-12-08T15:30:00Z

fn dev(s: &str) -> DeviceId {
    DeviceId::new(s).unwrap()
}

fn vclock() -> Arc<VirtualClock> {
    VirtualClock::new(T0)
}

/// The source of the one script of the test library.
const CYCLE: &str = "fn x() {}";

/// A script library with one script, `std/cycle.rhai` (shared by the tests;
/// only read).
fn library() -> &'static Path {
    static LIB: std::sync::OnceLock<tempfile::TempDir> = std::sync::OnceLock::new();
    LIB.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join("std")).unwrap();
        fs::write(d.path().join("std/cycle.rhai"), CYCLE).unwrap();
        d
    })
    .path()
}

/// Writes `records` for `device` as the datalogger would from its stream,
/// with a key of the device's state (the datalogger's first write adds the
/// device).
fn write_dev(s: &ExperimentStore, folder: &str, device: &DeviceId, records: Vec<Record>) {
    write_dev_removing(s, folder, device, records, &[]);
}

/// [`write_dev`], plus a NULL history value (the variable was removed) for
/// each `(index into records, variable)` of `removed`.
fn write_dev_removing(s: &ExperimentStore, folder: &str, device: &DeviceId, records: Vec<Record>, removed: &[(usize, &str)]) {
    use chibio_api::stream::{KeyKind, Meta, PlainValue};
    use super::db::{DeviceWrite, ExperimentDb, Row, RowBody, RowTimes};
    let mut db = ExperimentDb::open(&s.db_path(folder)).unwrap();
    // The first time base row, as the datalogger's first open writes it.
    let created = chibio_store_read::DbReader::open(&s.db_path(folder)).unwrap().experiment().unwrap().created;
    db.boot_row("boot-1", 0.0, created).unwrap();
    let next = db.last_seqs().unwrap().get(device).map_or(0, |(s, _)| *s) + 1;
    let rows = records
        .into_iter()
        .enumerate()
        .map(|(i, r)| {
            let body = match r.body {
                RecordBody::Event { event, data } => RowBody::Event { source: r.source.clone(), event, data },
                RecordBody::Sample { values } => RowBody::History {
                    values: values
                        .into_iter()
                        .map(|(k, v)| (k, Some(v)))
                        .chain(removed.iter().filter(|(j, _)| *j == i).map(|(_, k)| (k.to_string(), None)))
                        .collect(),
                },
            };
            Row {
                seq: next + i as u64,
                times: RowTimes { t_exp: Some(r.t_exp), slot: r.slot.map(|s| s.to_string()), experiment: None },
                body,
            }
        })
        .collect();
    let w = DeviceWrite {
        device: device.clone(),
        upserts: vec![("status/hal_state".into(), Some(PlainValue::from("ready")), Some(Meta::new(KeyKind::Status)))],
        rows,
        commit: None,
    };
    db.commit(&[w], T0, false).unwrap();
}

fn event(name: &str, t_exp: f64) -> Record {
    Record {
        seq: 0,
        body: RecordBody::Event { event: name.into(), data: serde_json::json!({}) },
        source: "runtime".into(),
        slot: None,
        t_exp,
        t_real: None,
    }
}

// ---------------------------------------------------------------------------
// Experiments
// ---------------------------------------------------------------------------

fn estore(root: &Path, clock: &Arc<VirtualClock>) -> ExperimentStore {
    ExperimentStore::new(Layout::new(root), Io::new(), clock.clone())
}

#[test]
fn experiment_folders_and_metadata() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let names: BTreeMap<DeviceId, String> = [(dev("D1"), "R1".to_string())].into();
    let a = s.create_experiment(&super::NewExperiment { reactor_names: names.clone(), ..super::NewExperiment::named("glucose pulse", T0, ClockTrust::Synced) }, &[library()], &chibio_script::library::undescribed).unwrap();
    assert_eq!(a.folder, "2026-12-08T15-30-00_glucose-pulse");
    assert_eq!(a.name, "glucose pulse");
    let b = s.create_experiment(&super::NewExperiment::named("glucose pulse", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    let c = s.create_experiment(&super::NewExperiment::named("glucose pulse", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    assert_eq!(b.folder, "2026-12-08T15-30-00_glucose-pulse-2");
    assert_eq!(c.folder, "2026-12-08T15-30-00_glucose-pulse-3");
    let weird = s.create_experiment(&super::NewExperiment::named("../../etc/ä", T0, ClockTrust::Unconfirmed), &[library()], &chibio_script::library::undescribed).unwrap();
    assert_eq!(weird.folder, "2026-12-08T15-30-00_etc");
    assert_eq!(s.read_experiment(&a.folder).unwrap(), a);
    assert!(s.read_experiment("../x").is_err());
    assert_eq!(s.list_experiments().len(), 4);

    // A name does not join a device; its reactor's first commit does.
    assert!(s.read_experiment(&a.folder).unwrap().devices.is_empty());
    write_dev(&s, &a.folder, &dev("D1"), vec![]);
    write_dev(&s, &a.folder, &dev("D2"), vec![event("start", 0.0)]);
    let e = s.read_experiment(&a.folder).unwrap();
    assert_eq!(e.devices, [dev("D1"), dev("D2")]);
    s.set_reactor_name(&a.folder, &dev("D2"), Some("Second")).unwrap();
    let e = s.end_experiment(&a.folder, EpochMs(T0.0 + 5)).unwrap();
    assert_eq!(e.ended, Some(EpochMs(T0.0 + 5)));
    assert_eq!(s.end_experiment(&a.folder, EpochMs(T0.0 + 9)).unwrap().ended, Some(EpochMs(T0.0 + 5)));
    let e = s.read_experiment(&a.folder).unwrap();
    assert_eq!(e.reactor_names.len(), 2);
}

#[test]
fn current_experiment_pointer_is_read_as_it_is() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    assert_eq!(s.current_experiment().unwrap(), None);
    let a = s.create_experiment(&super::NewExperiment::named("a", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    let b = s.create_experiment(&super::NewExperiment::named("b", EpochMs(T0.0 + 60_000), ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    let pointer = t.path().join("state/current_experiment.json");
    // No pointer: no current experiment, nothing chosen or written.
    assert_eq!(s.current_experiment().unwrap(), None);
    assert!(!pointer.exists());
    s.set_current(&a.folder, T0).unwrap();
    assert_eq!(s.current_experiment().unwrap().unwrap().folder, a.folder);
    // Corrupt pointer: an error, not a scan.
    fs::write(&pointer, b"{ broken").unwrap();
    assert!(s.current_experiment().is_err());
    // Pointer naming a missing folder: an error.
    s.set_current("2020-01-01T00-00-00_gone", T0).unwrap();
    assert!(matches!(s.current_experiment(), Err(StorageError::NotFound(_))));
    // An ended experiment the pointer still names stays current (half-ended).
    s.set_current(&b.folder, T0).unwrap();
    s.set_ending(&b.folder, T0).unwrap();
    s.end_experiment(&b.folder, T0).unwrap();
    let cur = s.current_experiment().unwrap().unwrap();
    assert_eq!((cur.folder.as_str(), cur.experiment.ending, cur.experiment.ended), (b.folder.as_str(), Some(T0), Some(T0)));
    s.clear_current().unwrap();
    assert_eq!(s.current_experiment().unwrap(), None);
    assert!(!pointer.exists());
}

#[test]
fn pointer_write_is_atomic_at_every_step() {
    let t0 = tempfile::tempdir().unwrap();
    let clock = vclock();
    let io = Io::new();
    let s = ExperimentStore::new(Layout::new(t0.path()), io.clone(), clock.clone());
    s.set_current("2020-01-01T00-00-00_x", T0).unwrap();
    let total = io.steps();
    for k in 0..=total + 3 {
        let t = tempfile::tempdir().unwrap();
        let setup = estore(t.path(), &clock);
        let a = setup.create_experiment(&super::NewExperiment::named("old", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
        let b = setup.create_experiment(&super::NewExperiment::named("new", EpochMs(T0.0 + 1000), ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
        setup.set_current(&a.folder, T0).unwrap();
        let crashing = ExperimentStore::new(Layout::new(t.path()), Io::crash_after(k), clock.clone());
        let _ = crashing.set_current(&b.folder, T0);
        let cur = estore(t.path(), &clock).current_experiment().unwrap().unwrap();
        assert!(cur.folder == a.folder || cur.folder == b.folder, "k={k}");
    }
}

#[test]
fn members_ending_and_the_listing() {
    use chibio_api::control::{MemberSpec, ScriptSpec};
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let spec = |d: &str| MemberSpec {
        device: dev(d),
        scripts: vec![ScriptSpec { name: "cycle".into(), path: "std/cycle.rhai".into() }],
    };
    let new = super::NewExperiment { members: vec![spec("D2")], ..super::NewExperiment::named("m", T0, ClockTrust::Synced) };
    let e = s.create_experiment(&new, &[library()], &chibio_script::library::undescribed).unwrap();
    assert_eq!(e.devices, [dev("D2")]);
    let m = s.members(&e.folder).unwrap();
    assert_eq!(m[0].scripts[0].sha256, sha256_hex(CYCLE.as_bytes()));
    assert_eq!((m[0].added_at, m[0].joined_at), (T0, None), "not joined yet");
    // The manager's own record of the run (docs/datasink.md 2, 5.3): the
    // join, kept at its first time; the scripts, replaced by `add_script`.
    s.set_joined(&e.folder, &dev("D2"), EpochMs(T0.0 + 5)).unwrap();
    s.set_joined(&e.folder, &dev("D2"), EpochMs(T0.0 + 6)).unwrap();
    let mut scripts = m[0].scripts.clone();
    scripts.push(chibio_api::control::ScriptRow { name: "other".into(), path: "std/cycle.rhai".into(), sha256: "x".into() });
    s.set_member_scripts(&e.folder, &dev("D2"), &scripts).unwrap();
    let m = s.members(&e.folder).unwrap();
    assert_eq!(m[0].joined_at, Some(EpochMs(T0.0 + 5)));
    assert_eq!(m[0].scripts, scripts);
    assert!(matches!(s.set_joined(&e.folder, &dev("D9"), T0), Err(StorageError::Invalid(_))), "no member");
    assert!(matches!(s.set_member_scripts(&e.folder, &dev("D9"), &scripts), Err(StorageError::Invalid(_))));
    // A member is not added twice; a script outside the copy is refused.
    assert!(matches!(s.add_member(&e.folder, &spec("D2"), T0), Err(StorageError::Invalid(_))));
    let mut bad = spec("D3");
    bad.scripts[0].path = "std/none.rhai".into();
    assert!(matches!(s.add_member(&e.folder, &bad, T0), Err(StorageError::Invalid(_))));
    let e = s.add_member(&e.folder, &spec("D1"), EpochMs(T0.0 + 1)).unwrap();
    assert_eq!(e.devices, [dev("D2"), dev("D1")]);
    // A creation naming a script outside the copy leaves nothing behind.
    let bad = super::NewExperiment { members: vec![bad], ..super::NewExperiment::named("bad", T0, ClockTrust::Synced) };
    assert!(s.create_experiment(&bad, &[library()], &chibio_script::library::undescribed).is_err());
    assert_eq!(s.list_all().len(), 1);
    // The ending mark, kept by a second one.
    assert_eq!(s.set_ending(&e.folder, EpochMs(T0.0 + 7)).unwrap().ending, Some(EpochMs(T0.0 + 7)));
    assert_eq!(s.set_ending(&e.folder, EpochMs(T0.0 + 9)).unwrap().ending, Some(EpochMs(T0.0 + 7)));
    // A temporary folder is listed, and deleted like an experiment.
    fs::create_dir(t.path().join("experiments/2026-12-08T15-31-00_x.tmp")).unwrap();
    let all = s.list_all();
    assert_eq!(all.len(), 2);
    assert!(matches!(&all[1], super::Listed::Temporary { folder, .. } if folder == "2026-12-08T15-31-00_x.tmp"));
    assert_eq!(s.list_experiments().len(), 1);
    s.delete_experiment("2026-12-08T15-31-00_x.tmp").unwrap();
    assert_eq!(s.list_all().len(), 1);
}

#[test]
fn creation_copies_the_library_and_records_the_hashes() {
    let t = tempfile::tempdir().unwrap();
    let lib = t.path().join("lib");
    for (p, text) in [
        ("std/od.rhai", "// od"),
        ("std/thermostat.rhai", "// thermostat"),
        ("lab/deep/x/too_deep.rhai", "// below MAX_DEPTH: not a library script"),
        ("lab/mine.rhai", "describe(#{ title: \"Mine\" });\nneeds([\"od\"]);\nown([\"stir\"]);\n"),
        ("lab/notes.txt", "not a script"),
        (".hidden.rhai", "// hidden"),
        ("std/broken.rhai", "let x = ;"),
    ] {
        fs::create_dir_all(lib.join(p).parent().unwrap()).unwrap();
        fs::write(lib.join(p), text).unwrap();
    }
    let clock = vclock();
    let io = Io::new();
    let data = t.path().join("data");
    let s = ExperimentStore::new(Layout::new(&data), io.clone(), clock.clone());
    // The supervisor's loader, which `script_info` uses.
    let loader = chibio_script::library::ScriptLibrary::new(&lib);
    let describe = |root: &Path, p: &str| loader.describe(root, p);
    let e = s.create_experiment(&super::NewExperiment::named("x", T0, ClockTrust::Synced), &[&lib], &describe).unwrap();
    let copied = s.layout().scripts_dir(&e.folder);
    let expected = ["lab/mine.rhai", "std/broken.rhai", "std/od.rhai", "std/thermostat.rhai"];
    let hashes = s.script_hashes(&e.folder).unwrap();
    assert_eq!(hashes.keys().map(String::as_str).collect::<Vec<_>>(), expected);
    for p in expected {
        let text = fs::read(copied.join(p)).unwrap();
        assert_eq!(text, fs::read(lib.join(p)).unwrap());
        assert_eq!(hashes[p], sha256_hex(&text));
    }
    assert!(!copied.join("lab/notes.txt").exists() && !copied.join(".hidden.rhai").exists());
    // The declarations of each copied file, or why it does not load.
    let files = db::DbReader::open(&s.db_path(&e.folder)).unwrap().experiment_scripts().unwrap();
    assert_eq!(files.iter().map(|f| f.path.as_str()).collect::<Vec<_>>(), expected);
    let mine = files[0].info.as_ref().unwrap();
    assert_eq!((mine.title.as_str(), mine.needs.as_slice(), mine.owns.as_slice()), ("Mine", &["od".to_string()][..], &["stir".to_string()][..]));
    assert!(files[1].info.as_ref().is_err_and(|e| !e.is_empty()), "{:?}", files[1].info);
    assert_eq!(files[2].info.as_ref().unwrap().title, "od");
    // Every file is written and synced, then every directory synced.
    let steps = io.steps();
    assert!(steps >= 2 * expected.len() as u64 + 4, "{steps} steps");

    // A later change of the library does not reach the experiment.
    fs::write(lib.join("std/od.rhai"), "// edited").unwrap();
    fs::write(lib.join("std/new.rhai"), "// new").unwrap();
    assert_eq!(fs::read_to_string(copied.join("std/od.rhai")).unwrap(), "// od");
    assert_eq!(s.script_hashes(&e.folder).unwrap(), hashes);

    // Interrupted at any step: no experiment in place, at most the
    // temporary folder (half-created); never one with a partial copy.
    for k in 0..steps {
        let t = tempfile::tempdir().unwrap();
        let crashing = ExperimentStore::new(Layout::new(t.path()), Io::crash_after(k), clock.clone());
        let r = crashing.create_experiment(&super::NewExperiment::named("x", T0, ClockTrust::Synced), &[&lib], &chibio_script::library::undescribed);
        assert!(r.is_err(), "k={k}");
        let after = estore(t.path(), &clock);
        for l in after.list_all() {
            match l {
                super::Listed::Temporary { .. } => {}
                // Only the last step (the directory sync after the rename)
                // leaves it in place: whole.
                super::Listed::Experiment(e) => {
                    assert_eq!(k, steps - 1);
                    assert_eq!(after.script_hashes(&e.folder).unwrap(), hashes, "k={k}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Corrections and CSV export
// ---------------------------------------------------------------------------

fn sample_at(t_exp: f64, v: f64) -> Record {
    Record {
        seq: 0,
        body: RecordBody::Sample {
            values: [("cycle.od".to_string(), Value::Float(v)), ("hw.temp.ir".to_string(), Value::Float(37.0))].into(),
        },
        source: "cycle".into(),
        slot: Some(Slot::M2),
        t_exp,
        t_real: None,
    }
}

/// `device`'s file as the concatenated pages of `export_page`, `max_rows`
/// rows per page, and the number of pages.
fn paged(s: &ExperimentStore, folder: &str, device: &DeviceId, max_rows: usize) -> (String, String, usize) {
    let (mut csv, mut cursor, mut pages) = (String::new(), None, 0);
    loop {
        let page = export::export_page(s, folder, device, cursor.as_ref(), max_rows).unwrap();
        csv.push_str(&page.csv);
        pages += 1;
        match page.next {
            Some(c) => cursor = Some(c),
            None => return (page.file, csv, pages),
        }
    }
}

#[test]
fn csv_export() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let names: BTreeMap<DeviceId, String> =
        [(dev("D1"), "Reactor, \"A\"".to_string()), (dev("D2"), "Reactor/A".to_string())].into();
    let e = s.create_experiment(&super::NewExperiment { reactor_names: names, ..super::NewExperiment::named("exp", T0, ClockTrust::Synced) }, &[library()], &chibio_script::library::undescribed).unwrap();
    s.set_current(&e.folder, T0).unwrap();
    write_dev(&s, &e.folder, &dev("D1"), vec![sample_at(3600.0, 0.5), event("start", 0.0)]);
    // A reboot at 3600 s (the datalogger writes its row); its row anchored
    // at T0 + 10 000 s.
    let w = super::db::ExperimentDb::open(&s.db_path(&e.folder)).unwrap();
    let (row, _) = w.boot_row("boot-2", 0.0, T0).unwrap();
    assert_eq!(row.exp, 3600.0);
    w.anchor(row.segment, EpochMs(T0.0 + 10_000_000)).unwrap();
    write_dev(
        &s,
        &e.folder,
        &dev("D1"),
        vec![
            sample_at(7200.0, 0.6),
            sample_at(9000.0, 0.7),
            Record {
                seq: 0,
                body: RecordBody::Sample {
                    values: [
                        ("manual.note".to_string(), Value::String("a,b\"c".into())),
                        ("x.flag".to_string(), Value::Bool(true)),
                    ]
                    .into(),
                },
                source: "manual".into(),
                slot: None,
                t_exp: 9200.0,
                t_real: None,
            },
        ],
    );
    write_dev(&s, &e.folder, &dev("D2"), vec![sample_at(1.0, 9.0)]);
    write_dev(&s, &e.folder, &dev("D3"), vec![]);
    let whole = |d: &str| paged(&s, &e.folder, &dev(d), export::PAGE_ROWS);
    let (file, csv, pages) = whole("D1");
    assert_eq!((file.as_str(), pages), ("Reactor-A.csv", 1));
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(
        lines[0],
        "reactor,device_id,seq,time_utc,t_real_ms,t_exp_s,t_exp_h,slot,source,cycle.od,hw.temp.ir,manual.note,x.flag"
    );
    assert_eq!(lines.len(), 5, "{csv}");
    assert_eq!(
        lines[1],
        format!("\"Reactor, \"\"A\"\"\",D1,1,2026-12-08T16:30:00.000Z,{},3600,1,M2,reactor,0.5,37,,", T0.0 + 3_600_000)
    );
    // Both times: the real time from the anchored row of the second boot.
    assert!(lines[2].contains(&format!(",D1,3,2026-12-08T19:16:40.000Z,{},7200,2,M2,", T0.0 + 13_600_000)), "{}", lines[2]);
    assert!(lines[3].starts_with(&format!("\"Reactor, \"\"A\"\"\",D1,4,2026-12-08T19:46:40.000Z,{},9000,", T0.0 + 15_400_000)), "{}", lines[3]);
    assert!(lines[3].contains(",M2,reactor,0.7,37,,"));
    // History rows fill forward.
    assert!(lines[4].ends_with(",,reactor,0.7,37,\"a,b\"\"c\",true"), "{}", lines[4]);
    // D3 has no data: header only. D2 uses the sanitised readable name plus the id.
    let (file, d3, _) = whole("D3");
    assert_eq!((file.as_str(), d3.lines().count()), ("D3.csv", 1));
    let (file, d2, _) = whole("D2");
    assert_eq!((file.as_str(), d2.lines().count()), ("Reactor-A-D2.csv", 2));

    // Any page size: the same files.
    for device in ["D1", "D2", "D3"] {
        let (file, csv, _) = whole(device);
        for max_rows in [1, 2, 3, 100] {
            let (name, paged_csv, _) = paged(&s, &e.folder, &dev(device), max_rows);
            assert_eq!((name, paged_csv), (file.clone(), csv.clone()), "{device}, {max_rows} rows a page");
        }
    }

    // Unknown device and experiment are errors.
    assert!(export::export_page(&s, &e.folder, &dev("D9"), None, 10).is_err());
    assert!(export::export_page(&s, "nope", &dev("D1"), None, 10).is_err());
}

/// The export reads the history rows (`records` kind 0 with their
/// `sample_values`), fills each variable forward, and stops at the row that
/// removed it (a NULL value), as the history does.
#[test]
fn csv_export_fills_forward_until_a_removal() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let e = s.create_experiment(&super::NewExperiment::named("exp", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    s.set_current(&e.folder, T0).unwrap();
    let row = |t_exp: f64, values: &[(&str, f64)]| Record {
        body: RecordBody::Sample { values: values.iter().map(|(k, v)| (k.to_string(), Value::Float(*v))).collect() },
        ..sample_at(t_exp, 0.0)
    };
    write_dev_removing(
        &s,
        &e.folder,
        &dev("D1"),
        vec![row(1.0, &[("a.x", 1.0), ("a.y", 10.0)]), row(2.0, &[("a.x", 2.0)]), row(3.0, &[("a.x", 3.0)]), row(4.0, &[("a.x", 4.0), ("a.y", 40.0)])],
        &[(2, "a.y")],
    );
    let (_, csv, _) = paged(&s, &e.folder, &dev("D1"), export::PAGE_ROWS);
    assert_eq!(csv.lines().count(), 1 + 4);
    let cells: Vec<(String, String)> = csv
        .lines()
        .skip(1)
        .map(|l| {
            let c: Vec<&str> = l.rsplitn(3, ',').collect();
            (c[1].to_string(), c[0].to_string())
        })
        .collect();
    let want = [("1", "10"), ("2", "10"), ("3", ""), ("4", "40")];
    assert_eq!(cells, want.map(|(a, b)| (a.to_string(), b.to_string())), "{csv}");
    // In pages, the removal on a page boundary or inside a page.
    for max_rows in 1..=5 {
        let (_, paged_csv, pages) = paged(&s, &e.folder, &dev("D1"), max_rows);
        assert_eq!(paged_csv, csv, "{max_rows} rows a page");
        assert_eq!(pages, 4usize.div_ceil(max_rows), "no empty last page with {max_rows} rows a page");
    }
    // A filtered records query reads the row with the removal too.
    let filter = chibio_api::control::RecordFilter { kinds: vec!["sample".into()], ..Default::default() };
    let recs = super::db::DbReader::open(&s.db_path(&e.folder)).unwrap().query_records(&dev("D1"), 0, None, &filter, 100).unwrap();
    assert_eq!(recs.len(), 4);
    // The first page fixes the rows: one written later is not in the file.
    let first = export::export_page(&s, &e.folder, &dev("D1"), None, 2).unwrap();
    write_dev(&s, &e.folder, &dev("D1"), vec![row(5.0, &[("a.z", 5.0)])]);
    let mut rest = String::new();
    let mut cursor = first.next.clone();
    while let Some(c) = cursor {
        let page = export::export_page(&s, &e.folder, &dev("D1"), Some(&c), 2).unwrap();
        rest.push_str(&page.csv);
        cursor = page.next;
    }
    assert_eq!(first.csv + rest.as_str(), csv);
}

/// Owners stamp their own history rows (docs/datasink.md G7): `seq` order
/// is not time order. The export goes and fills forward in `t_exp` order,
/// ties by `seq`.
#[test]
fn csv_export_fills_forward_in_time_order() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let e = s.create_experiment(&super::NewExperiment::named("exp", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    s.set_current(&e.folder, T0).unwrap();
    let row = |t_exp: f64, values: &[(&str, f64)]| Record {
        body: RecordBody::Sample { values: values.iter().map(|(k, v)| (k.to_string(), Value::Float(*v))).collect() },
        ..sample_at(t_exp, 0.0)
    };
    write_dev(
        &s,
        &e.folder,
        &dev("D1"),
        vec![row(2.0, &[("a.x", 2.0)]), row(1.0, &[("a.y", 10.0)]), row(1.0, &[("a.x", 1.0)]), row(3.0, &[("a.y", 30.0)])],
    );
    let (_, csv, _) = paged(&s, &e.folder, &dev("D1"), export::PAGE_ROWS);
    let cells: Vec<(String, String, String)> = csv
        .lines()
        .skip(1)
        .map(|l| {
            let seq = l.split(',').nth(2).unwrap().to_string();
            let c: Vec<&str> = l.rsplitn(3, ',').collect();
            (seq, c[1].to_string(), c[0].to_string())
        })
        .collect();
    let want = [("2", "", "10"), ("3", "1", "10"), ("1", "2", "10"), ("4", "2", "30")];
    assert_eq!(cells, want.map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())), "{csv}");
    // In pages: the cursor follows the time order (a page ends on a row
    // with an earlier `seq` than rows still to come).
    for max_rows in 1..=5 {
        let (_, paged_csv, pages) = paged(&s, &e.folder, &dev("D1"), max_rows);
        assert_eq!(paged_csv, csv, "{max_rows} rows a page");
        assert_eq!(pages, 4usize.div_ceil(max_rows), "no empty last page with {max_rows} rows a page");
    }
}

/// `experiment_state` names a member's scripts from the manager's own
/// record (docs/datasink.md 2): none before its join is recorded, the
/// first start's and those added later after; null values are no values.
#[test]
fn saved_state_scripts_come_from_the_members() {
    use chibio_api::control::{MemberSpec, ScriptRow, ScriptSpec};
    use chibio_api::stream::{KeyKind, Meta, PlainValue};
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let spec = MemberSpec { device: dev("D2"), scripts: vec![ScriptSpec { name: "cycle".into(), path: "std/cycle.rhai".into() }] };
    let new = super::NewExperiment { members: vec![spec], ..super::NewExperiment::named("m", T0, ClockTrust::Synced) };
    let e = s.create_experiment(&new, &[library()], &chibio_script::library::undescribed).unwrap();
    let mut db = super::db::ExperimentDb::open(&s.db_path(&e.folder)).unwrap();
    let w = super::db::DeviceWrite {
        device: dev("D2"),
        upserts: vec![
            ("var/cycle.a".into(), Some(PlainValue::Float(1.5)), Some(Meta::new(KeyKind::Output { persist: true }))),
            ("var/cycle.b".into(), None, Some(Meta::new(KeyKind::Output { persist: true }))),
        ],
        rows: Vec::new(),
        commit: None,
    };
    db.commit(&[w], T0, false).unwrap();
    let st = || super::state::from_db(&s.db_path(&e.folder), &dev("D2")).unwrap();
    let names = |st: &chibio_api::control::ReactorSavedState| st.scripts.iter().map(|x| x.name.clone()).collect::<Vec<_>>();
    assert!(st().scripts.is_empty(), "no join recorded");
    s.set_joined(&e.folder, &dev("D2"), T0).unwrap();
    let saved = st();
    assert_eq!(names(&saved), ["cycle"]);
    let vars: Vec<&str> = saved.scripts[0].variables.iter().map(|v| v.name.as_str()).collect();
    assert_eq!(vars, ["cycle.a"], "the null is no value");
    let mut scripts = s.members(&e.folder).unwrap()[0].scripts.clone();
    scripts.push(ScriptRow { name: "added".into(), path: "std/cycle.rhai".into(), sha256: sha256_hex(CYCLE.as_bytes()) });
    s.set_member_scripts(&e.folder, &dev("D2"), &scripts).unwrap();
    assert_eq!(names(&st()), ["cycle", "added"]);
}

#[test]
fn an_experiment_is_deleted_with_its_data() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let mut folders = Vec::new();
    for name in ["keep", "drop"] {
        let e = s.create_experiment(&super::NewExperiment::named(name, T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
        write_dev(&s, &e.folder, &dev("D1"), vec![sample_at(1.0, 0.5)]);
        folders.push(e.folder);
    }
    s.set_notes(&folders[1], "open connection").unwrap();
    s.delete_experiment(&folders[1]).unwrap();
    assert!(!t.path().join("experiments").join(&folders[1]).exists());
    let left: Vec<String> = s.list_experiments().into_iter().map(|e| e.folder).collect();
    assert_eq!(left, [folders[0].clone()]);
    assert!(s.read_experiment(&folders[0]).is_ok());
    // Not twice, and nothing outside the experiments.
    assert!(matches!(s.delete_experiment(&folders[1]), Err(StorageError::NotFound(_))));
    for f in ["", ".", "..", "../state", "a/b"] {
        assert!(matches!(s.delete_experiment(f), Err(StorageError::Invalid(_))), "{f:?}");
    }
    assert!(s.read_experiment(&folders[0]).is_ok());
}

#[test]
fn notes_are_set_for_the_current_and_for_ended_experiments() {
    let t = tempfile::tempdir().unwrap();
    let clock = vclock();
    let s = estore(t.path(), &clock);
    let e = s.create_experiment(&super::NewExperiment::named("exp", T0, ClockTrust::Synced), &[library()], &chibio_script::library::undescribed).unwrap();
    assert_eq!(e.notes, "");
    s.set_current(&e.folder, T0).unwrap();
    write_dev(&s, &e.folder, &dev("D1"), vec![sample_at(1.0, 0.5)]);

    let n = s.set_notes(&e.folder, "strain A\nOD target 0.4 \u{fc}").unwrap();
    assert_eq!(n.notes, "strain A\nOD target 0.4 \u{fc}");
    assert_eq!(s.read_experiment(&e.folder).unwrap().notes, n.notes);
    assert_eq!(s.current_experiment().unwrap().unwrap().experiment.notes, n.notes);
    // Unknown folders.
    assert!(matches!(s.set_notes("nope", "x"), Err(StorageError::NotFound(_))));
    s.set_notes(&e.folder, "final, with \"quotes\"").unwrap();


    // After the end, by a fresh store (no cached connection).
    s.end_experiment(&e.folder, T0).unwrap();
    s.clear_current().unwrap();
    let s2 = estore(t.path(), &clock);
    let n = s2.set_notes(&e.folder, "after the end").unwrap();
    assert_eq!((n.notes.as_str(), n.ended), ("after the end", Some(T0)));
}

#[test]
fn iso_time_format() {
    use super::export::iso_utc;
    assert_eq!(iso_utc(EpochMs(0)), "1970-01-01T00:00:00.000Z");
    assert_eq!(iso_utc(EpochMs(T0.0 + 123)), "2026-12-08T15:30:00.123Z");
    assert_eq!(iso_utc(EpochMs(951_782_400_000)), "2000-02-29T00:00:00.000Z");
    assert_eq!(iso_utc(EpochMs(-1)), "1969-12-31T23:59:59.999Z");
}
