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

    // The checkpoint rides in the records' commit (every minute while
    // dirty) and is one row, overwritten: the stored one is the latest.
    let st = c.status().unwrap();
    let last = st.last_checkpoint.as_ref().unwrap();
    let kept = db_checkpoints(&rig);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0].0, last.seq);
    let newest = db_records(&rig).last().unwrap().seq;
    assert!(newest - kept[0].0 < 40, "the checkpoint is at most a flush old: {} vs {newest}", kept[0].0);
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
    assert!(
        recs.iter()
            .all(|r| r.slot == Some(Slot::M0) && r.segment == 0 && !r.t_tentative)
    );
    let thermo = samples(&recs, "thermostat");
    let cycle = samples(&recs, "cycle");
    // A row per handler run: the tick and the measurement's result; the cycle also settles.
    let expect_t = (hours * 120.0) as usize * 2;
    let expect_c = (hours * 60.0) as usize * 3;
    assert!(
        thermo.len().abs_diff(expect_t) <= 4,
        "{} thermostat samples",
        thermo.len()
    );
    assert!(
        cycle.len().abs_diff(expect_c) <= 6,
        "{} cycle samples",
        cycle.len()
    );
    assert!(f(cycle.last().unwrap(), "cycle.od") > 0.0);
    // Temperatures are recorded at the source: every sample, of any script, has them.
    for s in thermo.iter().chain(cycle.iter()) {
        assert!(f(s, "hw.temp.ir") > 0.0, "hw.temp.ir missing in a {} sample", s.source);
    }
    assert_eq!(events(&recs, "joined").len(), 1);
    assert_eq!(events(&recs, "script_activated").len(), 2);
    assert_eq!(events(&recs, "script_deactivated").len(), 2);
    // t_exp of the last sample ≈ 48 h.
    let t_last = cycle.last().unwrap().t_exp;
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
    let (_, last_seq, run) = db_checkpoints(&rig).pop().unwrap();
    assert_eq!(last_seq, db_records(&rig).last().unwrap().seq);
    assert!(run.active.is_empty());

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
    assert_eq!(res.rows as usize, thermo.len() + cycle.len());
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
