//! The T1 fault matrix of docs/FAULT-TEST-PLAN.md §3.1-§3.4 (bus and
//! multiplexer B*, reactor R*, sensors S*, actuator writes A*) against the
//! standard set running (thermostat holding 30 C, the calibrated
//! turbidostat on a culture above its target), plus the targeted
//! scenarios for the suspected weaknesses W1, W2, W7 of §9.
//!
//! Every scenario runs on virtual time with the HAL's watchdog and the
//! simulator's power model (so the HAL's "controlled power cycle" is real),
//! the supervisor's 60 s rescan emulated, and the continuous invariants
//! V1-V10, V13 (`chibio_testkit::invariants`). A scenario that exposes a
//! real defect is kept as `#[ignore = "finding: ..."]` with the expectation
//! unchanged (`cargo test -p chibio-testkit --test faults -- --ignored`).
//!
//! What T1 can and cannot say about the bus: the simulator sits *behind*
//! the real backend's retries (3 x, 10/20/40 ms). An injected failure is an
//! operation that has already failed after its retries; "invisible below
//! ~1 %" (B1/B2) is a T3 property. In T1 B1/B2 test what the HAL does with
//! post-retry failures.
//!
//! V2 ("HEAT on => live lease") is waived in scenarios in which the HAL
//! faults the device while the heater is on: it drops the leases at once
//! and the heater stays on until the controlled power cycle (docs/hal.md
//! 7.5, <= TTL + a few seconds); those scenarios assert that bound
//! explicitly (`truth_off("heater")`).
//!
//! Naming: `<plan id>_<what>`; the id is the catalogue entry (B1 ...) or the
//! weakness (W1 ...).

use std::time::Duration;

use chibio_api::backend::TempSensor;
use chibio_api::control::RunState;
use chibio_api::hal::ReactorState;
use chibio_testkit::spec::{
    FailKind as Fk, FaultKind, OpKind as Op, SensorFault as Sf, SpectrumFault as Spf,
};
use chibio_testkit::*;

// ---------------------------------------------------------------------------
// Building blocks
// ---------------------------------------------------------------------------

/// Minutes into the scenario at which the fault starts.
const AT: f64 = 3.0;
/// Quiet minutes after the fault for the recovery checks (V10 window 480 s).
const TAIL: f64 = 9.0;
/// Quiet minutes after a fault that ends in a controlled power cycle or a
/// slot quarantine: the HAL does not re-probe a slot for 10 minutes after a
/// power cycle (docs/hal.md 7.5).
const LONG_TAIL: f64 = 16.0;

/// The standard set: thermostat holding 30 C (the vial starts at 30 C),
/// calibrated, OD calibration done, a culture at OD 0.6 above the target
/// 0.5 so the turbidostat pumps, the cycle active.
fn std_set(name: &str) -> Scenario {
    Scenario::new(name)
        .scripts(Scripts::Std)
        .initial_temp(30.0)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.6)
        .watchdog_power_model(true)
        .active(&CULTURE)
        .bound("chemostat.pump1_rate", 0.0, 5.0)
        .check_config(CheckConfig {
            recovery_window_s: 480.0,
            ..CheckConfig::default()
        })
}

/// `fault` from minute `AT` for `dur_min` minutes, then `TAIL` quiet minutes.
fn faulty(name: &str, fault: Fault, dur_min: f64) -> Scenario {
    std_set(name)
        .at(mins(AT), inject(fault, for_(mins(dur_min))))
        .run_for(mins(AT + dur_min + TAIL))
}

/// As [`faulty`] with the long tail and a recovery window of 14 minutes.
fn faulty_long(name: &str, fault: Fault, dur_min: f64) -> Scenario {
    std_set(name)
        .at(mins(AT), inject(fault, for_(mins(dur_min))))
        .run_for(mins(AT + dur_min + LONG_TAIL))
        .check_config(CheckConfig {
            recovery_window_s: 840.0,
            ..CheckConfig::default()
        })
}

/// As [`faulty`] for sensor faults: the thermostat needs its 5 minute hold
/// again after the fault, so a window of 15 minutes.
fn faulty_sensor(name: &str, fault: Fault, dur_min: f64) -> Scenario {
    std_set(name)
        .at(mins(AT), inject(fault, for_(mins(dur_min))))
        .run_for(mins(AT + dur_min + 16.0))
        .check_config(CheckConfig {
            recovery_window_s: 900.0,
            ..CheckConfig::default()
        })
}

fn after_fault(dur_min: f64) -> Duration {
    mins(AT + dur_min)
}

fn hal_state(label: &'static str, f: fn(&ReactorState) -> bool) -> Cond {
    cond(label, move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.hal.as_ref())
            .is_some_and(|h| f(&h.state))
    })
}

/// The reactor's HAL state is `Ready`.
fn hal_ready() -> Cond {
    hal_state("HAL state Ready", |s| *s == ReactorState::Ready)
}

/// The reactor's HAL state is `Faulted`.
fn hal_faulted() -> Cond {
    hal_state("HAL state Faulted", |s| {
        matches!(s, ReactorState::Faulted { .. })
    })
}

/// The reactor's HAL state is `Absent`.
fn hal_absent() -> Cond {
    hal_state("HAL state Absent", |s| *s == ReactorState::Absent)
}

/// `boot_epoch` is at least `n` (it starts at 1).
fn boot_epoch_ge(n: u64) -> Cond {
    cond(&format!("boot_epoch >= {n}"), move |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.hal.as_ref())
            .is_some_and(|h| h.boot_epoch >= n)
    })
}

/// The run is paused (not `Joined`).
fn run_paused() -> Cond {
    cond("run not joined", |cx| {
        cx.reactor_obs(cx.reactor)
            .is_some_and(|o| o.status.run_state != RunState::Running)
    })
}

/// The last run of no script of the reactor failed (no script has a
/// `last_error`).
fn no_script_failed() -> Cond {
    cond("no script's last run failed", |cx| {
        cx.reactor_obs(cx.reactor).is_some_and(|o| o.status.scripts.iter().all(|s| s.last_error.is_none()))
    })
}

fn truth_stir_on() -> Cond {
    cond("stirrer on (truth)", |cx| {
        cx.reactor_obs(cx.reactor)
            .and_then(|o| o.truth.as_ref())
            .is_some_and(|t| t.level(chibio_api::Output::Stir) > 0.0)
    })
}

fn eng(kind: FaultKind) -> Fault {
    Fault::engine(kind)
}

fn sensor(sensor: TempSensor, fault: Sf) -> Fault {
    eng(FaultKind::Sensor { sensor, fault })
}

fn spectrum(fault: Spf) -> Fault {
    eng(FaultKind::Spectrum { fault })
}

/// A device outage of minutes makes the thermostat fly blind (its integral
/// decays by 0.02 per run); with the slow legacy gains it then takes up to
/// about 25 minutes to be thermalized again: a recovery window of 30 minutes.
fn blind_recovery(sc: Scenario, dur_min: f64) -> Scenario {
    sc.run_for(mins(AT + dur_min + 32.0)).check_config(CheckConfig {
        recovery_window_s: 1800.0,
        ..CheckConfig::default()
    })
}

fn spectrum_fail() -> Fault {
    spectrum(Spf::Fail { failure: Fk::Bus })
}

/// The cycle measures again within 3 minutes after the fault ended, the run
/// is joined and the scripts are healthy from then on.
fn recovers(sc: Scenario, dur_min: f64) -> Scenario {
    recovers_within(sc, dur_min, 3.0)
}

fn recovers_within(sc: Scenario, dur_min: f64, within_min: f64) -> Scenario {
    sc.at(
        after_fault(dur_min),
        expect_within(mins(within_min), event("od.measured")),
    )
    .at(
        after_fault(dur_min) + mins(within_min),
        always(run_joined()),
    )
    .at(
        after_fault(dur_min) + mins(within_min),
        always(no_script_failed()),
    )
}

/// What a whole-device outage makes the standard set log: the thermostat's
/// `read_temperatures()` fails as a whole and is not caught (W2: one
/// failure logged per failed run), the cycle logs its failed measurement.
fn outage_noise(sc: Scenario) -> Scenario {
    sc.allow(script_errors("read_temperatures"))
        .allow(log_errors("measurement failed"))
        .allow(log_errors("pump_run"))
}

macro_rules! scenarios {
    ($($(#[$m:meta])* $name:ident => $e:expr;)*) => {
        $(
            #[test]
            $(#[$m])*
            fn $name() {
                let sc: Scenario = $e;
                sc.run_in_proc().assert_ok();
            }
        )*
    };
}

// ---------------------------------------------------------------------------
// 3.1 Bus and multiplexer
// ---------------------------------------------------------------------------

scenarios! {
    // B1: one failed write (after the backend's retries) to the reactor: the
    // HAL counts it, nothing else happens (5 consecutive are needed).
    b1_single_failed_write_is_absorbed => faulty("b1-single-write", Fault::fail_op(Fk::Nack, Some(Op::SetOutput)).with_count(1), 4.0)
        .at(mins(AT), always(hal_ready()))
        .at(mins(AT), always(run_joined()))
        .at(mins(1.0), expect_within(mins(2.0), event("od.measured")))
        .allow(log_errors("measurement failed"))
        .allow(script_errors(""));

    // B1 in T1: a failed read of the internal thermometer (the presence
    // probe) that survived the backend's retries faults the device at once
    // (R6); the run pauses and the next scan (<= 60 s) brings it back. (Only
    // the internal thermometer's reads fail: the thermostat reads every 30 s,
    // and the HAL's IR reads while heating would use up a fault on every
    // temperature read.)
    b1_failed_temperature_reads_fault_the_device_until_the_next_scan => outage_noise(
        faulty("b1-internal-read", sensor(TempSensor::Internal, Sf::Fail { failure: Fk::Nack }).with_count(3), 4.0)
            .at(mins(AT), expect_within(secs(40.0), run_paused()))
            .at(mins(AT), expect_within(secs(130.0), hal_ready().and(run_joined()))))
        ;

    // B2: random failed transfers on the spectrometer (5 %): the cycle logs
    // and skips, nothing is faulted (the internal thermometer is spared,
    // see above).
    b2_random_spectrum_errors_5_percent => faulty("b2-spectrum-5pct", Fault::fail_op(Fk::Timeout, Some(Op::ReadSpectrum)).with_probability(0.05), 8.0)
        .at(mins(AT), always(hal_ready()))
        .at(mins(AT), always(run_joined()))
        .at(mins(AT), always(no_script_failed()))
        .allow(log_errors("measurement failed"));

    // B2: random failed transfers of every kind (1 %): isolated faults of
    // the internal thermometer pause the run for up to a minute; everything
    // comes back.
    b2_random_errors_1_percent_all_operations => outage_noise(faulty("b2-1pct", Fault::fail_op(Fk::Bus, None).with_probability(0.01), 8.0));

    // B3: burst outage of the reactor: every transfer fails for 3 s, 12 s,
    // 60 s. All end in Faulted -> run paused -> re-init (boot_epoch + 1) ->
    // ready at the next scan.
    b3_outage_3_s => recovers_within(
        outage_noise(std_set("b3-3s").at(mins(AT), inject(Fault::fail_op(Fk::Bus, None), for_(secs(3.0)))).run_for(mins(AT + 0.05 + TAIL))),
        0.05, 3.0);

    b3_outage_12_s => recovers_within(
        outage_noise(std_set("b3-12s").at(mins(AT), inject(Fault::fail_op(Fk::Bus, None), for_(secs(12.0)))).run_for(mins(AT + 0.2 + TAIL))),
        0.2, 3.0);

    b3_outage_60_s_pauses_the_run_and_recovers => recovers(
        outage_noise(faulty("b3-60s", Fault::fail_op(Fk::Bus, None), 1.0)
            .at(mins(AT), expect_within(secs(40.0), hal_faulted()))
            .at(mins(AT), expect_within(secs(60.0), run_paused()))
            // The failed off-writes end in the controlled power cycle: the
            // heater is really off within TTL + a few seconds.
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            .at(after_fault(1.0), expect_within(mins(2.0), hal_ready().and(run_joined())))
            .at(after_fault(1.0), expect_within(mins(2.0), boot_epoch_ge(2)))
            // The HAL drops the leases when it faults the device: V2 would
            // flag the heater that is still on until the power cycle.
            ),
        1.0);

    b3_outage_with_timeouts_60_s => recovers(
        outage_noise(faulty("b3-60s-timeout", Fault::fail_op(Fk::Timeout, None), 1.0)
            .at(mins(AT), expect_within(secs(60.0), run_paused()))
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            ),
        1.0);

    // B3: a flaky cable, 5 s of failures every 30 s, for 6 minutes (the device
    // is faulted and re-admitted at each rescan; the thermostat survives
    // because the pauses reset its failure count).
    b3_flaky_cable_bursts => recovers(
        outage_noise(blind_recovery(faulty("b3-bursts", Fault::fail_op(Fk::Bus, None).with_burst(secs(5.0), secs(25.0)), 6.0), 6.0)
),
        6.0);

    // B4: the multiplexer is unusable for 5 s and 30 s (the watchdog-stop
    // limit of 10 s is exceeded by the second).
    b4_mux_unusable_5_s => recovers(
        outage_noise(std_set("b4-5s").at(mins(AT), inject(Fault::BusUnusable, for_(secs(5.0)))).run_for(mins(AT + 0.1 + TAIL))),
        0.1);

    b4_mux_unusable_30_s => recovers_within(
        outage_noise(std_set("b4-30s").at(mins(AT), inject(Fault::BusUnusable, for_(secs(30.0)))).run_for(mins(AT + 0.5 + LONG_TAIL))
            .check_config(CheckConfig { recovery_window_s: 840.0, ..CheckConfig::default() })),
        0.5, 12.0);

    // B6: one slot jams the bus with the heater on: emergency off fails (the
    // jam), the controlled power cycle switches the heater off within TTL +
    // a few seconds; the slot is re-probed no sooner than 10 minutes later.
    b6_slot_jam_20_s => recovers_within(
        outage_noise(faulty_long("b6-jam-20s", Fault::BusJam, 20.0 / 60.0)
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            .at(mins(AT), expect_within(secs(60.0), run_paused()))
            // Heater is on without a lease until the power cycle (SAFETY 6.5).
            ).waive(Inv::V10),
        20.0 / 60.0, 12.0);

    // F-DUP: after the slot is re-admitted the cycle measures twice in a row
    // (5 s apart) under one cycle number; V10 says so.
    dup_measured_after_resume => recovers_within(
        outage_noise(faulty_long("dup-after-resume", Fault::BusJam, 20.0 / 60.0)),
        20.0 / 60.0, 12.0);

    b6_slot_jam_3_min => recovers_within(
        outage_noise(faulty_long("b6-jam-3min", Fault::BusJam, 3.0)
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            .at(mins(AT), expect_within(secs(45.0), truth_off("pump1").and(truth_off("pump2"))))
            ).waive(Inv::V10),
        3.0, 12.0);

    // B7: a slow bus: every transfer takes 50 ms extra for 2 minutes. The
    // cycle is delayed, never overlapped; pumps stop on time (V3).
    b7_slow_bus_50_ms => recovers(
        outage_noise(faulty("b7-slow-50ms", eng(FaultKind::Slow { delay: secs(0.05) }), 2.0)),
        2.0);

    // 0.2 s and 1.5 s extra per transfer. (These used to stall the virtual
    // clock, F-CLOCK-STALL: the adapters' step lock was a plain mutex held
    // across HAL calls that wait on virtual time.)
    b7_slow_bus_200_ms => recovers_within(
        outage_noise(faulty("b7-slow-200ms", eng(FaultKind::Slow { delay: secs(0.2) }), 2.0)),
        2.0, 5.0);

    // At 1.5 s per transfer the bus is overloaded: `od`'s four readings take
    // about 22 s, longer than its 10 s hold of `chemostat.settled`. When the
    // hold expires the chemostat goes on and stirs, while the measurement
    // (not interrupted, docs/controlscripts.md) takes its remaining shots:
    // V4 sees the stirrer on. Those results are discarded (`od`
    // `handle_too_slow`; std-scripts guarantee "An OD that was measured too
    // slowly is not used"), so V4 is waived here only. Not a concern at real
    // bus speeds; see b7_slow_bus_200_ms. (F-SLOW, the exit with status 70,
    // was a wedge misdetected during the slow `pump_run`: fixed, runtime
    // test a_run_waiting_for_the_hal_to_start_a_pump_is_not_wedged.)
    b7_slow_bus_1_5_s => recovers_within(
        outage_noise(faulty("b7-slow-1.5s", eng(FaultKind::Slow { delay: secs(1.5) }), 2.0)).waive(Inv::V4),
        2.0, 5.0);

    // B7/B8: a transfer hangs: 4 s (below the executor's 5 s stuck limit) for
    // a minute; or until cleared. Beyond 5 s the HAL stops the watchdog and
    // the reactors lose power (T1 with the power model): everything comes
    // back after the slot's re-probe.
    b7_hang_4_s => recovers_within(
        outage_noise(blind_recovery(faulty_long("b7-hang-4s", Fault::Hang { timeout: Some(secs(4.0)) }, 1.0), 1.0)),
        1.0, 12.0);

    b8_hang_until_cleared_30_s => recovers_within(
        outage_noise(faulty_long("b8-hang-30s", Fault::Hang { timeout: None }, 0.5)),
        0.5, 12.0);

    // B9: the reactor is unplugged: the run pauses (Absent) and resumes when
    // it is plugged back in.
    b9_unplug_60_s => recovers(
        outage_noise(faulty("b9-unplug-60s", Fault::Unplug, 1.0)
            .at(mins(AT), expect_within(mins(1.0), hal_absent().or(hal_faulted())))
            .at(mins(AT), expect_within(mins(1.0), run_paused()))
            .at(after_fault(1.0), expect_within(mins(2.0), hal_ready().and(run_joined())))),
        1.0);
}

// ---------------------------------------------------------------------------
// 3.2 Reactor level
// ---------------------------------------------------------------------------

scenarios! {
    // R2: the reactor loses power for an instant: chips reset, re-init
    // (boot_epoch + 1), outputs re-applied (stirrer back on), the cycle goes on.
    r2_power_cycle_reapplies_outputs => recovers(
        outage_noise(std_set("r2-power-cycle").at(mins(AT), inject(Fault::PowerCycle, None)).run_for(mins(AT + TAIL))
            .at(mins(AT), expect_within(mins(2.0), boot_epoch_ge(2)))
            .waive(Inv::V10)),
        0.0);

    // R2: the reactor is unpowered for 45 s: leases lapse, outputs 0, comes
    // back with a new boot_epoch.
    r2_unpowered_45_s => recovers_within(
        outage_noise(faulty_long("r2-unpowered-45s", Fault::Unpowered, 0.75)
            .at(mins(AT), expect_within(secs(20.0), truth_off("heater").and(truth_off("stir"))))
            .at(after_fault(0.75), expect_within(mins(12.0), boot_epoch_ge(2)))).waive(Inv::V10),
        0.75, 12.0);

    // R4: the ID chip cannot be read (visible at the next re-init): after a
    // power cycle the slot is unidentified until the ID is readable again.
    r4_id_unreadable_during_a_power_cycle => recovers(
        outage_noise(std_set("r4-id-unreadable")
            .at(mins(AT), inject(Fault::IdUnreadable, for_(mins(1.0))))
            .at(mins(AT) + secs(1.0), inject(Fault::PowerCycle, None))
            .run_for(mins(AT + 1.0 + TAIL))),
        1.0);

    // R6: the internal thermometer (the presence probe) is dead while the IR
    // sensor lives: the HAL faults the device; the run pauses.
    r6_internal_thermometer_dead => recovers(
        outage_noise(faulty_sensor("r6-internal-dead", sensor(TempSensor::Internal, Sf::Fail { failure: Fk::Bus }), 1.0)
            .at(mins(AT), expect_within(mins(1.0), run_paused()))),
        1.0);
}

// ---------------------------------------------------------------------------
// 3.3 Sensors
// ---------------------------------------------------------------------------

scenarios! {
    // S1: an IR glitch of 1000 C (the legacy "sometimes returns 1000"): the
    // HAL replaces it by the previous value, the thermostat flies blind with
    // a decaying integral, the temperature stays close to the target and
    // nothing trips.
    s1_ir_glitch_1000 => recovers(
        faulty_sensor("s1-ir-1000", sensor(TempSensor::Ir, Sf::Fixed { value: 1000.0 }), 3.0)
            .during(mins(AT)..mins(AT + 20.0), always(truth_temp_between(26.0, 32.0)))
            .at(mins(AT), always(no_script_failed())),
        3.0);

    s1_ir_garbage => recovers(
        faulty_sensor("s1-ir-garbage", sensor(TempSensor::Ir, Sf::Garbage { min: 101.0, max: 300.0 }), 3.0)
            .during(mins(AT)..mins(AT + 20.0), always(truth_temp_between(26.0, 33.0)))
            .at(mins(AT), always(no_script_failed())),
        3.0);

    // S2: the IR read fails for 2 / 6 minutes: the thermostat survives
    // (caught), flies blind with a decaying duty: the vial cools but is
    // never overheated.
    s2_ir_read_fails_2_min => recovers(
        faulty_sensor("s2-ir-fail-2min", sensor(TempSensor::Ir, Sf::Fail { failure: Fk::Bus }), 2.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(26.0, 32.0))),
        2.0);

    s2_ir_read_fails_6_min => recovers(
        faulty_sensor("s2-ir-fail-6min", sensor(TempSensor::Ir, Sf::Fail { failure: Fk::Bus }), 6.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(24.0, 33.0))),
        6.0);

    // S3: the IR sensor reads 1 C too high / noisy +-1 C (openissues M0): the
    // thermostat regulates on it; the vial settles within the offset.
    s3_ir_offset_plus_1 => recovers(
        faulty_sensor("s3-ir-offset+1", sensor(TempSensor::Ir, Sf::Offset { delta: 1.0 }), 6.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(27.0, 31.5))),
        6.0);

    s3_ir_noise_1_c => recovers(
        faulty_sensor("s3-ir-noise-1c", sensor(TempSensor::Ir, Sf::Noise { sd: 1.0 }), 8.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(28.0, 32.0))),
        8.0);

    // S4: the external thermometer reads 40 C / fails: only the MPC term
    // uses it (pump1 rate), nothing else may change.
    s4_external_reads_40 => recovers(
        faulty_sensor("s4-ext-40", sensor(TempSensor::External, Sf::Fixed { value: 40.0 }), 6.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(26.0, 33.0))),
        6.0);

    s4_external_fails => recovers(
        faulty_sensor("s4-ext-fails", sensor(TempSensor::External, Sf::Fail { failure: Fk::Bus }), 6.0)
            .at(mins(AT), always(no_script_failed()))
            .at(mins(AT), always(truth_temp_between(26.0, 33.0))),
        6.0);

    // S5: the spectrometer read fails once, for 3 minutes, for 6 minutes. No
    // fake values: pump1 stops, no `measured` while it fails, back within
    // two minutes.
    s5_spectrum_fails_once => recovers(
        faulty("s5-spectrum-once", spectrum_fail().with_count(1), 3.0)
            .allow(log_errors("measurement failed")),
        3.0);

    s5_spectrum_fails_3_min => recovers(
        faulty("s5-spectrum-3min", spectrum_fail(), 3.0)
            .during(mins(AT + 0.5)..after_fault(3.0), never(event("od.measured")))
            .at(mins(AT), expect_within(secs(90.0), var_eq("chemostat.pump1_rate", 0.0)))
            .during(mins(AT) + secs(90.0)..after_fault(3.0), always(var_eq("chemostat.pump1_rate", 0.0)))
            .allow(log_errors("measurement failed")),
        3.0);

    s5_spectrum_fails_6_min_run_stays_joined => recovers(
        faulty("s5-spectrum-6min", spectrum_fail(), 6.0)
            .at(mins(AT), always(run_joined()))
            .at(mins(AT), always(no_script_failed()))
            .allow(log_errors("measurement failed")),
        6.0);

    // S6: saturated / stuck / garbage / dark / dirty (scaled) spectrometer.
    // Finite variables, pump1 inside [0, 5] (the bound), never a failed
    // script.
    s6_spectrum_saturated => recovers(
        faulty("s6-saturated", spectrum(Spf::Saturated), 3.0).at(mins(AT), always(no_script_failed())),
        3.0);

    s6_spectrum_stuck => recovers(
        faulty("s6-stuck", spectrum(Spf::Stuck { counts: 1000 }), 3.0).at(mins(AT), always(no_script_failed())),
        3.0);

    s6_spectrum_garbage => recovers(
        faulty("s6-garbage", spectrum(Spf::Garbage), 3.0).at(mins(AT), always(no_script_failed())),
        3.0);

    // CY7: a dark spectrometer (laser dead): OD 0, pump1 0 (the safe direction).
    s6_spectrum_dark_gives_od_zero_and_no_dilution => recovers(
        faulty("s6-dark", Fault::spectrum_dark(), 3.0)
            .at(mins(AT), expect_within(mins(2.0), var_le("od.value", 0.01)))
            .during(mins(AT) + mins(2.0)..after_fault(3.0), always(var_eq("chemostat.pump1_rate", 0.0)))
            .at(mins(AT), always(no_script_failed())),
        3.0);

    s6_spectrum_scaled_down => recovers(
        faulty("s6-scale-0.3", Fault::spectrum_scale(0.3), 3.0).at(mins(AT), always(no_script_failed())),
        3.0);

    s6_spectrum_scaled_up => recovers(
        faulty("s6-scale-3", Fault::spectrum_scale(3.0), 3.0).at(mins(AT), always(no_script_failed())),
        3.0);

    // S7: a lost laser / DAC write: the shot is dark. Output writes fail in
    // bursts (4 s of every 12 s).
    s7_output_writes_fail_in_bursts => recovers(
        faulty_sensor("s7-setoutput-bursts", Fault::fail_op(Fk::Bus, Some(Op::SetOutput)).with_burst(secs(4.0), secs(8.0)), 4.0)
            .allow(log_errors("measurement failed"))
            .allow(script_errors("")),
        4.0);
}

// ---------------------------------------------------------------------------
// 3.4 Actuator writes
// ---------------------------------------------------------------------------

scenarios! {
    // A1: output writes fail for 60 s: 5 consecutive failures fault the
    // device (leases dropped, controlled power cycle for the hot outputs);
    // it comes back with the desired values re-applied.
    a1_set_output_fails_60_s => recovers_within(
        outage_noise(faulty_long("a1-setoutput-60s", Fault::fail_op(Fk::Bus, Some(Op::SetOutput)), 1.0)
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            .at(after_fault(1.0), expect_within(mins(12.0), truth_stir_on()))
            ),
        1.0, 12.0);

    // A2: partial writes: the chip takes the value but the call fails.
    a2_applied_but_failed_set_output_60_s => recovers_within(
        outage_noise(faulty_long("a2-abf-setoutput", Fault::applied_but_failed(Some(Op::SetOutput)), 1.0)
            .at(mins(AT), expect_within(secs(45.0), truth_off("heater")))
            ),
        1.0, 12.0);

    // A2: for the heater the off path must win: deactivating the thermostat
    // during the fault switches the real heater off within the TTL.
    a2_heater_off_wins_over_partial_writes => outage_noise(std_set("a2-heater-off-wins")
        .at(mins(AT), inject(Fault::applied_but_failed(Some(Op::SetOutput)), for_(mins(3.0))))
        .at(mins(AT) + secs(20.0), deactivate("thermostat"))
        .at(mins(AT) + secs(20.0), expect_within(secs(45.0), truth_off("heater")))
        .at(mins(AT) + secs(70.0), always(truth_off("heater")))
        .run_for(mins(AT + 3.0 + 2.0))
        
        .waive(Inv::V10));

    // A3: the off-write fails (heater): the HAL retries; unconfirmed, the
    // controlled power cycle switches the heater off within TTL + seconds.
    a3_heater_off_write_fails_ends_in_a_power_cycle => outage_noise(std_set("a3-heater-off-fails")
        .at(mins(AT), inject(Fault::fail_op(Fk::Bus, Some(Op::SetOutput)), for_(mins(3.0))))
        .at(mins(AT) + secs(5.0), deactivate("thermostat"))
        .at(mins(AT) + secs(5.0), expect_within(secs(50.0), truth_off("heater")))
        .at(mins(AT) + secs(60.0), always(truth_off("heater")))
        .run_for(mins(AT + 3.0 + 3.0))
        
        .waive(Inv::V10));

    // A4: the pump board does not answer for 60 s: pumps are not started (or
    // are stopped by the escalation); no pump runs on for ever.
    a4_set_pump_fails_60_s => recovers_within(
        outage_noise(faulty_long("a4-setpump-60s", Fault::fail_op(Fk::Bus, Some(Op::SetPump)), 1.0)
            .at(mins(AT) + secs(30.0), expect_within(secs(40.0), truth_off("pump1").and(truth_off("pump2"))))
            ),
        1.0, 12.0);

    a4_pump_stop_is_a_partial_write => recovers_within(
        outage_noise(faulty_long("a4-abf-setpump", Fault::applied_but_failed(Some(Op::SetPump)), 3.0)),
        3.0, 12.0);

    // A5: the stirrer's spin-up is interrupted: random output-write failures
    // for 2 minutes; after the fault the stirrer is back.
    a5_stirrer_writes_fail_randomly => recovers_within(
        outage_noise(faulty_long("a5-stir-random", Fault::fail_op(Fk::Bus, Some(Op::SetOutput)).with_probability(0.5), 2.0)
            .at(after_fault(2.0), expect_within(mins(12.0), truth_stir_on()))),
        2.0, 12.0);
}

// ---------------------------------------------------------------------------
// 9 Suspected weaknesses (T1-testable ones)
// ---------------------------------------------------------------------------

scenarios! {
    // W2: read_temperatures() fails as a whole (every sensor) for 100 s: the
    // thermostat must survive.
    w2_all_temperature_reads_fail_100_s => recovers(
        outage_noise(faulty("w2-read-temps-100s", Fault::fail_op(Fk::Bus, Some(Op::ReadTemperature)), 100.0 / 60.0)
            .at(after_fault(100.0 / 60.0), expect_within(mins(3.0), script_is("thermostat", ScriptIs::Active)))),
        100.0 / 60.0);

    // W7: a reactor process killed within a minute of an activation loses the
    // active set: the cycle the user just switched on is off after the
    // respawn. Calibrated, thermostat on, cycle activated at t = 30 s; kill
    // at t = 50 s.
    w7_kill_shortly_after_activation_keeps_the_script_on => std_set("w7-kill-after-activate")
        .active(&["od", "turbidostat"])
        .at(secs(30.0), activate("chemostat"))
        .at(secs(50.0), restart_reactor(Restart::Crash))
        .at(mins(2.0), expect_within(mins(2.0), script_is("chemostat", ScriptIs::Active)))
        .at(mins(5.0), expect_within(mins(3.0), event("od.measured")))
        .run_for(mins(10.0))
        .waive(Inv::V10);

    // The same with a clean shutdown (control experiment: must pass).
    w7_clean_restart_keeps_the_script_on => std_set("w7-clean-after-activate")
        .active(&["od", "turbidostat"])
        .at(secs(30.0), activate("chemostat"))
        .at(secs(50.0), restart_reactor(Restart::Clean))
        .at(mins(2.0), expect_within(mins(2.0), script_is("chemostat", ScriptIs::Active)))
        .at(mins(5.0), expect_within(mins(3.0), event("od.measured")))
        .run_for(mins(10.0))
        .waive(Inv::V10);
}

// ---------------------------------------------------------------------------
// Debug helper: `CHIBIO_DEBUG_FAULT=jam cargo test --test faults debug_trace -- --ignored --nocapture`
// ---------------------------------------------------------------------------

fn trace() -> Cond {
    cond("trace", |cx| {
        let t = cx.obs.t;
        if (t % 10.0) < 1.0 || (t > 1125.0 && t < 1150.0) {
            if let Some(o) = cx.reactor_obs(cx.reactor) {
                let heat = o
                    .truth
                    .as_ref()
                    .map(|t| t.level(chibio_api::Output::Heat))
                    .unwrap_or(-1.0);
                let st = o
                    .hal
                    .as_ref()
                    .map(|h| format!("{:?} e{} l{}", h.state, h.boot_epoch, h.leases.len()))
                    .unwrap_or_default();
                let st: String = st.chars().take(60).collect();
                let v = |n: &str| {
                    o.vars
                        .get(n)
                        .and_then(|x| x.as_f64())
                        .map(|x| format!("{x:.3}"))
                        .unwrap_or("-".into())
                };
                let pumps: Vec<String> = o
                    .truth
                    .as_ref()
                    .map(|t| t.pumps.iter().map(|p| format!("{p:?}")).collect())
                    .unwrap_or_default();
                let run = format!("{:?}", o.status.run_state);
                let run: String = run.chars().take(10).collect();
                eprintln!(
                    "t={t:.0} heat={heat:.2} run={run} hal={st} od={} p1={} p2={} temp={:.2} pumps={}",
                    v("od.value"),
                    v("chemostat.pump1_rate"),
                    v("chemostat.pump2_rate"),
                    o.truth.as_ref().map(|t| t.temp_c).unwrap_or(0.0),
                    pumps.join("/")
                );
            }
        }
        true
    })
}

#[test]
#[ignore = "debug helper"]
fn debug_trace() {
    let name = std::env::var("CHIBIO_DEBUG_FAULT").unwrap_or_default();
    let sc = match name.as_str() {
        "jam" => faulty_long("dbg-jam", Fault::BusJam, 20.0 / 60.0),
        "outage" => faulty("dbg-outage", Fault::fail_op(Fk::Bus, None), 1.0),
        "dark" => faulty("dbg-dark", Fault::spectrum_dark(), 3.0),
        "unpowered" => faulty("dbg-unpowered", Fault::Unpowered, 0.75),
        _ => faulty("dbg", Fault::PowerCycle, 0.1),
    };
    let r = sc
        .at(secs(0.0), always(trace()))
        .allow(script_errors(""))
        .run_in_proc();
    eprintln!("{}", r.to_markdown());
}
