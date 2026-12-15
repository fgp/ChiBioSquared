//! A standard-like experiment (thermostat + OD cycle) over 48 h of simulated
//! time: records, checkpoint rate, CSV export.

use super::*;
use chibio_api::control::ExportRequest;
use chibio_api::ids::Output;

use crate::storage::export_csv;

#[test]
fn standard_experiment_48h() {
    let hours = 48.0;
    let rig = Rig::with_poll(Duration::from_secs(10));
    let c = rig.coordinator();
    assert!(matches!(
        c.status().unwrap().run_state,
        RunState::Idle { .. }
    ));
    rig.start(&c, &[("thermostat", THERMOSTAT), ("cycle", CYCLE)]);
    assert!(running(&c));
    let st = c.status().unwrap();
    assert!(st.joined);
    assert_eq!(st.segment, Some(0));

    // Simulate in one-hour steps, watching the temperature.
    let mut max_temp: f64 = 0.0;
    for _ in 0..hours as usize {
        rig.run_for(3600.0);
        let t = rig.sim.snapshot(Slot::M0).unwrap().temp_c;
        max_temp = max_temp.max(t);
        assert!(t < 35.5, "temperature {t} too high");
    }
    assert!(max_temp > 30.0, "the thermostat heated ({max_temp})");
    rig.run_for(10.0); // past the cycle's settling pause
    assert!(rig.sim.output_level(Slot::M0, Output::Stir).unwrap() > 0.0);

    // The state is one row per key, overwritten: the stored one is the
    // latest.
    let st = db_state(&rig);
    assert_eq!(st["var/thermostat.target"], chibio_api::stream::PlainValue::Float(33.0));
    let rc = crate::storage::db::DbReader::open(&rig.exps.db_path(&rig.exp.folder))
        .unwrap()
        .run_config(&rig.id)
        .unwrap()
        .unwrap();
    assert_eq!(rc.scripts.len(), 2);

    rig.stop(&c);
    assert_eq!(c.status().unwrap().run_state, RunState::Joined);

    // Data: every record, contiguous, with slot and segment.
    let recs = all_records(&rig, &c);
    assert_gaps_marked(&recs);
    assert_eq!(recs[0].seq, 1);
    // (Wall times stay tentative: no supervisor publishes `system/time`.)
    let odd: Vec<_> = recs.iter().filter(|r| !(r.slot == Some(Slot::M0) && r.segment == 0)).collect();
    assert!(odd.is_empty(), "{:?}", &odd[..odd.len().min(5)]);
    // History rows for the `record` variables when they change: the
    // temperature at most at every thermostat run (every 30 s; a reading
    // equal to the last one writes no row), the OD every cycle.
    let temp = history(&recs, "thermostat.temp");
    let od = history(&recs, "cycle.od");
    let expect_t = (hours * 120.0) as usize;
    let expect_c = (hours * 60.0) as usize;
    assert!(temp.len() <= expect_t + 2 && temp.len() >= expect_t * 3 / 4, "{} temperature rows", temp.len());
    assert!(od.len().abs_diff(expect_c) <= 6, "{} OD rows", od.len());
    assert!(od.last().unwrap().1.as_f64().unwrap() > 0.0);
    assert_eq!(events(&recs, "joined").len(), 1);
    assert_eq!(events(&recs, "script_activated").len(), 2);
    assert_eq!(events(&recs, "script_deactivated").len(), 2);
    // t_exp of the last OD row ≈ 48 h.
    let t_last = od.last().unwrap().0;
    assert!((t_last - hours * 3600.0).abs() < 120.0, "t_exp {t_last}");
    // History stays bounded.
    let h = chibio_store_read::history_with(
        &rig.exps.db_path(&rig.exp.folder),
        &rig.id,
        &chibio_api::control::HistoryQuery { names: vec!["cycle.od".into()], max_points: 200, ..Default::default() },
        &[],
    )
    .unwrap();
    assert!(!h.series[0].points.is_empty() && h.series[0].points.len() <= 200);

    // Leaving the experiment flushes everything and writes the final
    // checkpoint (no script active).
    rig.drive(|| c.leave_experiment().unwrap());
    assert!(!db_state(&rig).keys().any(|k| k.starts_with("run/active/")));

    // The database has every record (plus the end-of-experiment ones).
    assert!(db_records(&rig).starts_with(&recs));

    // CSV export (joined devices are listed in the experiment database).
    rig.exps
        .set_reactor_name(&rig.exp.folder, &rig.id, Some("R1"))
        .unwrap();
    let res = export_csv(
        &rig.exps,
        &ExportRequest {
            experiment: None,
            devices: None,
        },
    )
    .unwrap();
    assert_eq!(res.files.len(), 1);
    assert_eq!(res.rows as usize, samples(&db_records(&rig)).len());
    let csv = std::fs::read_to_string(&res.files[0]).unwrap();
    let mut lines = csv.lines();
    let header = lines.next().unwrap();
    for col in [
        "reactor",
        "device_id",
        "seq",
        "slot",
        "cycle.od",
        "thermostat.temp",
        "hw.heater.duty",
        "hw.temp.ir",
        "hw.temp.internal",
        "hw.temp.external",
    ] {
        assert!(
            header.split(',').any(|h| h == col),
            "{col} missing in {header}"
        );
    }
    assert!(lines.next().unwrap().starts_with("R1,"));
    assert!(res.files[0].ends_with("/R1.csv"));
}
