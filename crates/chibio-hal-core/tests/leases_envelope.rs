//! Leases, TTLs, pumps, the actuator envelope and the stirrer spin-up
//! (docs/hal.md, "Leases and TTLs" and "Safety limits and actuator envelope").

mod common;

use std::time::{Duration, Instant};

use chibio_api::backend::PumpDrive;
use chibio_api::hal::{DEFAULT_START_DEADLINE, Controller, HalAdmin, HalError, OutputLevel};
use chibio_api::{Direction, Led, Output, PumpId, Resource, Slot};
use common::*;

const LEDA: Output = Output::Led(Led::A);
const LEDB: Output = Output::Led(Led::B);

fn lv(o: Output, l: f64) -> OutputLevel {
    OutputLevel::new(o, l)
}

#[test]
fn lease_conflict_no_partial_grant_and_holder_reported() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let a = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(5))
        .unwrap();
    assert_eq!(a.boot_epoch, 1);
    let e = rx
        .acquire(
            "dev/b",
            &[Resource::Output(LEDB), Resource::Output(LEDA)],
            Duration::from_secs(5),
        )
        .unwrap_err();
    assert_eq!(
        e,
        HalError::LeaseConflict {
            resource: Resource::Output(LEDA),
            holder: "dev/a".into()
        }
    );
    // No partial grant: LEDB is still free.
    rx.acquire("dev/c", &[Resource::Output(LEDB)], Duration::from_secs(5))
        .unwrap();
    // Argument checks.
    assert!(matches!(
        rx.acquire("", &[Resource::Output(Output::Uv)], Duration::from_secs(5)),
        Err(HalError::InvalidArgument { .. })
    ));
    assert!(matches!(
        rx.acquire("x", &[], Duration::from_secs(5)),
        Err(HalError::InvalidArgument { .. })
    ));
    assert!(matches!(
        rx.acquire(
            "x",
            &[Resource::Output(Output::Uv)],
            Duration::from_secs(121)
        ),
        Err(HalError::InvalidArgument { .. })
    ));
    let info = rx.info().unwrap();
    assert_eq!(info.leases.len(), 2);
    assert!(info.leases.iter().any(|l| l.holder == "dev/a"));
}

#[test]
fn lease_expiry_safes_outputs_and_pumps() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(LEDA), Resource::Pump(PumpId::P2)],
            ms(300),
        )
        .unwrap();
    rx.set_outputs(g.lease, &[lv(LEDA, 0.5)], None).unwrap();
    rx.run_pump(
        g.lease,
        PumpId::P2,
        Direction::Reverse,
        Duration::from_secs(10),
        None,
        DEFAULT_START_DEADLINE,
    )
    .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.5);
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P2), PumpDrive::Reverse);
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).out(LEDA) == 0.0
        && r.w().r(Slot::M0).pump(PumpId::P2) == PumpDrive::Off));
    let info = rx.info().unwrap();
    assert!(info.leases.is_empty() && info.outputs.is_empty() && info.pumps.is_empty());
    assert_eq!(
        rx.set_outputs(g.lease, &[lv(LEDA, 0.5)], None),
        Err(HalError::LeaseExpired { lease: g.lease })
    );
    assert!(matches!(
        rx.renew(g.lease, ms(300)),
        Err(HalError::LeaseExpired { .. })
    ));
    // Resource free again.
    rx.acquire("dev/b", &[Resource::Output(LEDA)], ms(300))
        .unwrap();
}

#[test]
fn renew_keeps_lease_alive() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], ms(200))
        .unwrap();
    rx.set_outputs(g.lease, &[lv(LEDA, 0.5)], None).unwrap();
    for _ in 0..6 {
        std::thread::sleep(ms(70));
        rx.renew(g.lease, ms(200)).unwrap();
    }
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.5);
}

#[test]
fn release_and_force_release_safe_resources() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire("dev/a", &[Resource::Output(LEDA)], Duration::from_secs(5))
        .unwrap();
    rx.set_outputs(g.lease, &[lv(LEDA, 0.7)], None).unwrap();
    rx.release(g.lease).unwrap();
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0, "release is synchronous");
    assert_eq!(
        rx.release(g.lease),
        Err(HalError::LeaseExpired { lease: g.lease })
    );

    let a = rx
        .acquire(
            "dev/script1",
            &[Resource::Output(LEDA)],
            Duration::from_secs(5),
        )
        .unwrap();
    let b = rx
        .acquire("other/x", &[Resource::Output(LEDB)], Duration::from_secs(5))
        .unwrap();
    rx.set_outputs(a.lease, &[lv(LEDA, 0.4)], None).unwrap();
    rx.set_outputs(b.lease, &[lv(LEDB, 0.4)], None).unwrap();
    assert_eq!(r.hal.force_release(&id(ID0), Some("dev/")).unwrap(), 1);
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.0);
    assert_eq!(r.w().r(Slot::M0).out(LEDB), 0.4);
    assert_eq!(r.hal.force_release(&id(ID0), None).unwrap(), 1);
    assert_eq!(r.w().r(Slot::M0).out(LEDB), 0.0);
}

#[test]
fn ttl_expiry_switches_output_off_lease_stays() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(LEDA), Resource::Output(Output::Uv)],
            Duration::from_secs(5),
        )
        .unwrap();
    rx.set_outputs(
        g.lease,
        &[lv(LEDA, 0.5), lv(Output::Uv, 0.2)],
        Some(ms(150)),
    )
    .unwrap();
    let info = rx.info().unwrap();
    assert!(info.outputs.iter().all(|o| o.ttl_remaining.is_some()));
    assert!(eventually(ms(800), || {
        let w = r.w();
        let x = &w.reactors[&Slot::M0];
        x.out(LEDA) == 0.0 && x.out(Output::Uv) == 0.0
    }));
    assert_eq!(
        rx.info().unwrap().leases.len(),
        1,
        "lease survives a TTL expiry"
    );
    // Re-setting replaces the TTL; level 0 clears it; no TTL = indefinite.
    rx.set_outputs(g.lease, &[lv(LEDA, 0.5)], Some(ms(100)))
        .unwrap();
    rx.set_outputs(g.lease, &[lv(LEDA, 0.6)], None).unwrap();
    std::thread::sleep(ms(300));
    assert_eq!(r.w().r(Slot::M0).out(LEDA), 0.6);
}

#[test]
fn heat_and_uv_need_capped_ttl() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(Output::Heat), Resource::Output(Output::Uv)],
            Duration::from_secs(5),
        )
        .unwrap();
    let bad = |l: &[OutputLevel], ttl| {
        matches!(
            rx.set_outputs(g.lease, l, ttl),
            Err(HalError::InvalidArgument { .. })
        )
    };
    assert!(bad(&[lv(Output::Heat, 0.1)], None));
    assert!(
        bad(&[lv(Output::Heat, 0.1)], Some(Duration::from_secs(121))),
        "the heater TTL is capped"
    );
    assert!(bad(&[lv(Output::Uv, 0.1)], None));
    assert!(bad(&[lv(Output::Uv, 0.1)], Some(Duration::from_secs(121))));
    assert!(
        r.w()
            .calls(Slot::M0)
            .iter()
            .all(|c| !matches!(c, common::Call::SetOutput(Output::Heat | Output::Uv, _)))
    );
    rx.set_outputs(g.lease, &[lv(Output::Heat, 0.0)], None)
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Heat, 0.1)], Some(ms(200)))
        .unwrap();
    assert!(
        eventually(ms(800), || r.w().r(Slot::M0).out(Output::Heat) == 0.0),
        "heater TTL"
    );
}

#[test]
fn envelope_rejects_out_of_range_and_unleased() {
    let mut cfg = fast_config();
    cfg.safety.max_heater_duty = 0.5;
    let r = rig_with(vec![(Slot::M0, MockReactor::new(ID0))], cfg, fast_options());
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[
                Resource::Output(LEDA),
                Resource::Output(Output::Heat),
                Resource::Output(Output::Stir),
            ],
            Duration::from_secs(5),
        )
        .unwrap();
    for (l, ttl) in [
        (vec![lv(LEDA, 1.5)], None),
        (vec![lv(LEDA, -0.1)], None),
        (vec![lv(LEDA, f64::NAN)], None),
        (vec![lv(LEDA, f64::INFINITY)], None),
        (vec![lv(Output::Heat, 0.6)], Some(ms(500))),
        (vec![lv(Output::Stir, 1.01)], None),
        (vec![lv(LEDA, 0.5), lv(LEDA, 0.2)], None),
        (vec![lv(LEDA, 0.2), lv(Output::Heat, 0.9)], Some(ms(500))),
    ] {
        assert!(
            matches!(
                rx.set_outputs(g.lease, &l, ttl),
                Err(HalError::InvalidArgument { .. })
            ),
            "{l:?}"
        );
    }
    // NotLeased: nothing of the call applied.
    assert_eq!(
        rx.set_outputs(g.lease, &[lv(LEDA, 0.3), lv(LEDB, 0.3)], None),
        Err(HalError::NotLeased {
            lease: g.lease,
            resource: Resource::Output(LEDB)
        })
    );
    assert!(
        r.w()
            .calls(Slot::M0)
            .iter()
            .all(|c| !matches!(c, common::Call::SetOutput(..))),
        "nothing written"
    );
    // Pumps: duration cap and lease.
    assert!(matches!(
        rx.run_pump(
            g.lease,
            PumpId::P1,
            Direction::Forward,
            Duration::from_secs(301),
            None,
            DEFAULT_START_DEADLINE
        ),
        Err(HalError::InvalidArgument { .. })
    ));
    assert!(matches!(
        rx.run_pump(g.lease, PumpId::P1, Direction::Forward, ms(100), None, DEFAULT_START_DEADLINE),
        Err(HalError::NotLeased { .. })
    ));
}

#[test]
fn pump_runs_for_duration_and_stops() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Pump(PumpId::P1), Resource::Pump(PumpId::P3)],
            Duration::from_secs(5),
        )
        .unwrap();
    let t0 = Instant::now();
    rx.run_pump(g.lease, PumpId::P1, Direction::Forward, ms(200), None, DEFAULT_START_DEADLINE)
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Forward);
    assert_eq!(rx.info().unwrap().pumps.len(), 1);
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).pump(PumpId::P1)
        == PumpDrive::Off));
    assert!(t0.elapsed() >= ms(190));
    // Replace direction; duration 0 stops at once.
    rx.run_pump(
        g.lease,
        PumpId::P1,
        Direction::Forward,
        Duration::from_secs(5),
        None,
        DEFAULT_START_DEADLINE,
    )
    .unwrap();
    rx.run_pump(
        g.lease,
        PumpId::P1,
        Direction::Reverse,
        Duration::from_secs(5),
        None,
        DEFAULT_START_DEADLINE,
    )
    .unwrap();
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Reverse);
    rx.run_pump(g.lease, PumpId::P1, Direction::Reverse, Duration::ZERO, None, DEFAULT_START_DEADLINE)
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).pump(PumpId::P1), PumpDrive::Off);
    // stop_pumps stops every pump of the lease.
    rx.run_pump(
        g.lease,
        PumpId::P1,
        Direction::Forward,
        Duration::from_secs(5),
        None,
        DEFAULT_START_DEADLINE,
    )
    .unwrap();
    rx.run_pump(
        g.lease,
        PumpId::P3,
        Direction::Forward,
        Duration::from_secs(5),
        None,
        DEFAULT_START_DEADLINE,
    )
    .unwrap();
    rx.stop_pumps(g.lease).unwrap();
    let w = r.w();
    assert_eq!(
        (
            w.reactors[&Slot::M0].pump(PumpId::P1),
            w.reactors[&Slot::M0].pump(PumpId::P3)
        ),
        (PumpDrive::Off, PumpDrive::Off)
    );
}

#[test]
fn stir_spinup_follows_legacy_sequence() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(Output::Stir)],
            Duration::from_secs(10),
        )
        .unwrap();
    let t0 = Instant::now();
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.5)], None)
        .unwrap();
    assert_eq!(
        r.w().r(Slot::M0).out(Output::Stir),
        1.0,
        "first step applied before returning"
    );
    let info = rx.info().unwrap();
    assert_eq!(
        (info.outputs[0].level, info.outputs[0].spinning_up),
        (0.5, true)
    );
    assert!(eventually(ms(8000), || !rx.info().unwrap().outputs[0].spinning_up));
    let elapsed = t0.elapsed();
    // Lower bounds only: under load the steps may come late, never early.
    assert!(elapsed >= ms(2250), "1.5 s + 0.75 s, got {elapsed:?}");
    let stir_writes = || -> Vec<(Instant, f64)> {
        r.w()
            .log
            .iter()
            .filter_map(|(t, _, c)| {
                if let common::Call::SetOutput(Output::Stir, v) = c {
                    Some((*t, *v))
                } else {
                    None
                }
            })
            .collect()
    };
    // `spinning_up` is cleared before the executor logs the final write:
    // wait for the write rather than reading the log at once.
    assert!(eventually(ms(4000), || stir_writes().len() >= 3), "{:?}", stir_writes());
    let stir = stir_writes();
    let levels: Vec<f64> = stir.iter().map(|x| x.1).collect();
    assert_eq!(levels, vec![1.0, 0.5, 0.5]);
    let kick = stir[1].0 - stir[0].0;
    assert!(kick >= ms(1500), "kick {kick:?}");

    // Running stirrer: direct change, no spin-up.
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.3)], None)
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(Output::Stir), 0.3);
    assert!(!rx.info().unwrap().outputs[0].spinning_up);

    // 0 during spin-up stops at once and cancels the sequence.
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.0)], None)
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.9)], None)
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(Output::Stir), 1.0);
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.0)], None)
        .unwrap();
    assert_eq!(r.w().r(Slot::M0).out(Output::Stir), 0.0);
    std::thread::sleep(ms(1800));
    assert_eq!(
        r.w().r(Slot::M0).out(Output::Stir),
        0.0,
        "cancelled sequence does not resume"
    );

    // Lease expiry during spin-up cancels it (→ 0).
    rx.release(g.lease).unwrap();
    let g2 = rx
        .acquire("dev/b", &[Resource::Output(Output::Stir)], ms(300))
        .unwrap();
    rx.set_outputs(g2.lease, &[lv(Output::Stir, 0.9)], None)
        .unwrap();
    assert!(eventually(ms(1000), || r.w().r(Slot::M0).out(Output::Stir) == 0.0));
    std::thread::sleep(ms(1500));
    assert_eq!(r.w().r(Slot::M0).out(Output::Stir), 0.0);
}

#[test]
fn stir_spinup_to_high_target_has_three_steps() {
    let r = rig(vec![(Slot::M0, MockReactor::new(ID0))]);
    let rx = r.hal.reactor(&id(ID0));
    let g = rx
        .acquire(
            "dev/a",
            &[Resource::Output(Output::Stir)],
            Duration::from_secs(10),
        )
        .unwrap();
    rx.set_outputs(g.lease, &[lv(Output::Stir, 0.9)], None)
        .unwrap();
    let levels = || -> Vec<f64> {
        r.w()
            .calls(Slot::M0)
            .into_iter()
            .filter_map(|c| {
                if let common::Call::SetOutput(Output::Stir, v) = c {
                    Some(v)
                } else {
                    None
                }
            })
            .collect()
    };
    assert!(eventually(ms(4500), || !rx.info().unwrap().outputs[0].spinning_up));
    // The flag clears when the last step is due; its write follows.
    assert!(eventually(ms(1000), || levels().len() >= 4));
    assert_eq!(levels(), vec![1.0, 0.5, 0.7, 0.9]);
}
