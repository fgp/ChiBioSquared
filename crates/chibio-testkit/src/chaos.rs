//! Seeded random fault schedules (the `chaos` set of docs/FAULT-TEST-PLAN.md
//! §6.3): a [`Scenario`] over hours of virtual time with the standard set
//! running, in which faults of the catalogue (§3.1-§3.4), option changes,
//! script toggles, culture jumps and reactor-process restarts happen at
//! random times. Everything derives from the seed (the generator's own
//! stream, independent of the simulator's), so a failing seed replays
//! exactly: [`describe`] lists what a seed does.
//!
//! The generator keeps to faults the standard set is expected to survive and
//! recover from. It leaves out what the plan knows to be unbounded (W1: an IR
//! sensor stuck *low* or offset by many degrees). After the last event there
//! is a quiet tail (`quiet_tail_min`) in which V10 judges the recovery.
//!
//! ```ignore
//! let cfg = ChaosConfig::new(7);
//! chibio_testkit::chaos::scenario(&cfg).run_in_proc().assert_ok();
//! ```

use std::time::Duration;

use chibio_api::backend::TempSensor;
use chibio_api::fault::{FailKind, FaultKind, OpKind, SensorFault, SpectrumFault};

use crate::Inv;
use crate::fault::Fault;
use crate::scenario::*;

/// A small, fast generator (splitmix64): enough for scheduling.
#[derive(Clone, Debug)]
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// Uniform in `[lo, hi)`.
    pub fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }
    /// Log-uniform in `[lo, hi)` (for durations spanning decades).
    pub fn log_range(&mut self, lo: f64, hi: f64) -> f64 {
        (lo.ln() + (hi.ln() - lo.ln()) * self.unit()).exp()
    }
    /// Uniform integer in `0..n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
    /// Exponentially distributed with the given mean.
    pub fn exp(&mut self, mean: f64) -> f64 {
        -mean * (1.0 - self.unit()).ln()
    }
}

/// What a chaos run looks like.
#[derive(Clone, Debug)]
pub struct ChaosConfig {
    pub seed: u64,
    /// Virtual hours in total (including the quiet tail).
    pub hours: f64,
    /// 1 or 2 reactors; faults hit a random one.
    pub reactors: usize,
    /// Mean minutes between events.
    pub event_every_min: f64,
    /// No event starts (or is still active) in the last this many minutes.
    pub quiet_tail_min: f64,
}

impl ChaosConfig {
    /// The default for a seed: odd seeds run two reactors (V13 watches the
    /// one a fault does not touch), even seeds one.
    pub fn new(seed: u64) -> ChaosConfig {
        ChaosConfig {
            seed,
            hours: 3.0,
            reactors: if seed % 2 == 1 { 2 } else { 1 },
            event_every_min: 9.0,
            quiet_tail_min: 40.0,
        }
    }

    pub fn hours(mut self, h: f64) -> Self {
        self.hours = h;
        self
    }
}

/// One generated step, for [`describe`].
#[derive(Clone, Debug)]
pub struct Event {
    pub t_s: f64,
    pub reactor: usize,
    pub what: String,
}

fn secs_f(s: f64) -> Duration {
    Duration::from_secs_f64(s)
}

/// A random fault of the catalogue with its duration (s).
fn random_fault(rng: &mut Rng) -> (Fault, f64) {
    let e = Fault::engine;
    let fail_kind = |rng: &mut Rng| *rng.pick(&[FailKind::Nack, FailKind::Bus, FailKind::Timeout]);
    // Weights follow how often each class is seen in the field (priority 1
    // entries of the catalogue first).
    match rng.below(100) {
        // B2: random transfer errors, 0.5-10 % of the transfers
        0..=11 => {
            let p = rng.log_range(0.005, 0.1);
            (
                e(FaultKind::Fail {
                    failure: fail_kind(rng),
                    only: None,
                })
                .with_probability(p),
                rng.range(60.0, 600.0),
            )
        }
        // B1: a few failed transfers in a row
        12..=15 => {
            let n = 1 + rng.below(6) as u32;
            (
                e(FaultKind::Fail {
                    failure: fail_kind(rng),
                    only: None,
                })
                .with_count(n),
                30.0,
            )
        }
        // B3: outage of one reactor, 1-60 s
        16..=23 => {
            let d = rng.log_range(1.0, 60.0);
            (
                e(FaultKind::Fail {
                    failure: fail_kind(rng),
                    only: None,
                }),
                d,
            )
        }
        // B3: flaky cable, bursts
        24..=26 => {
            let on = rng.range(1.0, 6.0);
            let off = rng.range(10.0, 40.0);
            (
                e(FaultKind::Fail {
                    failure: fail_kind(rng),
                    only: None,
                })
                .with_burst(secs_f(on), secs_f(off)),
                rng.range(120.0, 600.0),
            )
        }
        // B4: the multiplexer is unusable (whole bus)
        27..=29 => (e(FaultKind::BusUnusable), rng.log_range(1.0, 20.0)),
        // B6: a slot jams the bus
        30..=33 => (e(FaultKind::Jam), rng.range(3.0, 40.0)),
        // B7: slow bus (at most 60 ms; longer delays: tests/faults.rs b7_*), hung transfers
        34..=37 => (
            e(FaultKind::Slow {
                delay: secs_f(rng.range(0.01, 0.06)),
            }),
            rng.range(60.0, 300.0),
        ),
        38..=40 => (
            e(FaultKind::Hang {
                timeout: Some(secs_f(rng.range(1.0, 8.0))),
            }),
            rng.range(10.0, 90.0),
        ),
        // B9/R1: unplugged
        41..=44 => (e(FaultKind::Unplugged), rng.range(10.0, 120.0)),
        // R2: power cycle / brown-out
        45..=47 => (e(FaultKind::PowerCycle), 1.0),
        48..=50 => (e(FaultKind::Unpowered), rng.range(5.0, 60.0)),
        // S1/S2: IR glitches and failures
        51..=55 => {
            let f = match rng.below(3) {
                0 => SensorFault::Fail {
                    failure: fail_kind(rng),
                },
                1 => SensorFault::Fixed { value: 1000.0 },
                _ => SensorFault::Garbage {
                    min: -50.0,
                    max: 300.0,
                },
            };
            (
                e(FaultKind::Sensor {
                    sensor: TempSensor::Ir,
                    fault: f,
                }),
                rng.range(10.0, 180.0),
            )
        }
        // S3: small IR offset / noise (large ones are W1)
        56..=59 => {
            let f = if rng.chance(0.5) {
                SensorFault::Offset {
                    delta: rng.range(-1.5, 2.5),
                }
            } else {
                SensorFault::Noise {
                    sd: rng.range(0.2, 1.5),
                }
            };
            (
                e(FaultKind::Sensor {
                    sensor: TempSensor::Ir,
                    fault: f,
                }),
                rng.range(60.0, 600.0),
            )
        }
        // S4: external thermometer wrong
        60..=62 => {
            let f = match rng.below(3) {
                0 => SensorFault::Fail {
                    failure: fail_kind(rng),
                },
                1 => SensorFault::Fixed { value: 40.0 },
                _ => SensorFault::Fixed { value: 0.0 },
            };
            (
                e(FaultKind::Sensor {
                    sensor: TempSensor::External,
                    fault: f,
                }),
                rng.range(30.0, 300.0),
            )
        }
        // S5: spectrometer reads fail, once or for a while
        63..=70 => {
            let f = e(FaultKind::Spectrum {
                fault: SpectrumFault::Fail {
                    failure: fail_kind(rng),
                },
            });
            if rng.chance(0.3) {
                (f.with_count(1), 20.0)
            } else {
                (f, rng.range(20.0, 300.0))
            }
        }
        // S6: spectrometer data wrong
        71..=76 => {
            let f = match rng.below(5) {
                0 => SpectrumFault::Saturated,
                1 => SpectrumFault::Stuck {
                    counts: rng.range(0.0, 20000.0) as u16,
                },
                2 => SpectrumFault::Garbage,
                3 => SpectrumFault::Dark,
                _ => SpectrumFault::Scale {
                    factor: rng.range(0.3, 2.0),
                },
            };
            (e(FaultKind::Spectrum { fault: f }), rng.range(30.0, 240.0))
        }
        // A1/A3: writes fail
        77..=84 => {
            let only = *rng.pick(&[Some(OpKind::SetOutput), Some(OpKind::SetPump), None]);
            let p = if rng.chance(0.5) {
                1.0
            } else {
                rng.range(0.2, 0.8)
            };
            (
                e(FaultKind::Fail {
                    failure: fail_kind(rng),
                    only,
                })
                .with_probability(p),
                rng.range(5.0, 90.0),
            )
        }
        // A2: partial writes
        85..=92 => {
            let only = *rng.pick(&[Some(OpKind::SetOutput), Some(OpKind::SetPump), None]);
            let p = if rng.chance(0.5) {
                1.0
            } else {
                rng.range(0.2, 0.8)
            };
            (
                e(FaultKind::AppliedButFailed { only }).with_probability(p),
                rng.range(10.0, 120.0),
            )
        }
        // R4/R5: an unreadable ID chip, combined with a power cycle just after
        // (it only shows at a re-initialisation)
        93..=95 => (e(FaultKind::IdUnreadable), rng.range(10.0, 60.0)),
        // R5: ambiguous LED version
        _ => (e(FaultKind::LedAmbiguous), rng.range(10.0, 60.0)),
    }
}

/// The steps of a chaos run: `(time in s, reactor, action)`; faults carry
/// their duration in the action.
fn generate(cfg: &ChaosConfig) -> Vec<(f64, usize, Action, String)> {
    let mut rng = Rng::new(cfg.seed);
    let end = cfg.hours * 3600.0;
    let last_start = end - cfg.quiet_tail_min * 60.0;
    let mut out: Vec<(f64, usize, Action, String)> = Vec::new();
    let mut t = 300.0 + rng.exp(cfg.event_every_min * 60.0 * 0.5);
    // A script switched off by a toggle comes back; keep the toggles apart.
    let mut busy_until = [0.0f64; 8];
    // The API refuses writes and activations while a run is paused, and a
    // fault can pause it for up to ~15 minutes (a controlled power cycle):
    // user actions keep clear of faults, and faults of pending re-activations.
    let mut blocked_until = 0.0f64;
    let mut no_fault_until = 0.0f64;
    // Faults that can end in a power cycle are kept 40 minutes apart. (The HAL
    // no longer limits power cycles or makes slots manual-only, 2026-12-10;
    // the spacing is kept so that the seeds keep their meaning.)
    let mut power_free_at = 0.0f64;
    while t < last_start {
        let r = rng.below(cfg.reactors);
        let mut roll = rng.below(100);
        if roll >= 72 && t < blocked_until {
            roll = 0;
        }
        if roll <= 71 && t < no_fault_until {
            t += rng.exp(cfg.event_every_min * 60.0).max(5.0);
            continue;
        }
        match roll {
            // a fault (most events)
            0..=71 => {
                let (fault, dur) = random_fault(&mut rng);
                let power_risk = matches!(&fault, Fault::Engine(e) if matches!(e.kind,
                    FaultKind::PowerCycle | FaultKind::Unpowered | FaultKind::Jam | FaultKind::Hang { .. }
                    | FaultKind::IdUnreadable | FaultKind::BusUnusable));
                if power_risk && t < power_free_at {
                    t += rng.exp(cfg.event_every_min * 60.0).max(5.0);
                    continue;
                }
                if power_risk {
                    power_free_at = t + dur + 2400.0;
                }
                if t + dur + 1.0 < last_start {
                    let label = fault.label();
                    let id_unreadable = matches!(&fault, Fault::Engine(e) if matches!(e.kind, FaultKind::IdUnreadable));
                    let instant = fault.is_instant();
                    let action = (if instant {
                        inject(fault, None::<For>)
                    } else {
                        inject(fault, for_(secs_f(dur)))
                    })
                    .on(r);
                    out.push((t, r, action, format!("{label} for {dur:.0} s")));
                    blocked_until = blocked_until.max(t + dur + 900.0);
                    if id_unreadable {
                        out.push((
                            t + 1.0,
                            r,
                            inject(Fault::engine(FaultKind::PowerCycle), None::<For>).on(r),
                            "power-cycle (after id-unreadable)".into(),
                        ));
                    }
                }
            }
            // a change of an input
            72..=83 => {
                let (name, action): (String, Action) = match rng.below(4) {
                    0 => {
                        let v = (rng.range(0.3, 0.8) * 20.0).round() / 20.0;
                        (
                            format!("turbidostat.target = {v}"),
                            set("turbidostat.target", v).on(r),
                        )
                    }
                    1 => {
                        let v = (rng.range(28.0, 32.0) * 2.0).round() / 2.0;
                        (
                            format!("thermostat.target = {v}"),
                            set("thermostat.target", v).on(r),
                        )
                    }
                    2 => {
                        let v = (rng.range(0.2, 0.8) * 10.0).round() / 10.0;
                        (
                            format!("chemostat.stir_level = {v}"),
                            set("chemostat.stir_level", v).on(r),
                        )
                    }
                    _ => {
                        let v = rng.range(0.1, 1.2);
                        (format!("true OD := {v:.2}"), sim_od(v).on(r))
                    }
                };
                out.push((t, r, action, name));
            }
            // a script toggle: off for a while, then on again
            84..=91 => {
                let script = if rng.chance(0.7) {
                    *rng.pick(&CULTURE)
                } else {
                    "thermostat"
                };
                let dur = rng.range(20.0, 300.0);
                if t > busy_until[r] && t + dur + 5.0 < last_start {
                    busy_until[r] = t + dur + 10.0;
                    no_fault_until = t + dur + 5.0;
                    out.push((
                        t,
                        r,
                        deactivate(script).on(r),
                        format!("deactivate {script}"),
                    ));
                    out.push((
                        t + dur,
                        r,
                        activate(script).on(r),
                        format!("activate {script}"),
                    ));
                }
            }
            // a reactor-process restart
            _ => {
                if t > busy_until[r] {
                    busy_until[r] = t + 30.0;
                    no_fault_until = t + 60.0;
                    let how = if rng.chance(0.5) {
                        Restart::Crash
                    } else {
                        Restart::Clean
                    };
                    out.push((t, r, restart_reactor(how).on(r), format!("restart {how:?}")));
                }
            }
        }
        t += rng.exp(cfg.event_every_min * 60.0).max(5.0);
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out
}

/// The events of a seed, for the log of a failed run.
pub fn describe(cfg: &ChaosConfig) -> Vec<Event> {
    generate(cfg)
        .into_iter()
        .map(|(t_s, reactor, _, what)| Event { t_s, reactor, what })
        .collect()
}

/// The scenario of a seed: the standard set (thermostat 30 C, the calibrated
/// cycle on a culture above its target) with the random events. V7 allows the
/// error logs and handler errors that faults cause (a script that *fails* is
/// still a violation).
pub fn scenario(cfg: &ChaosConfig) -> Scenario {
    let mut sc = Scenario::new(&format!("chaos-seed-{}", cfg.seed))
        .seed(cfg.seed)
        .reactors(cfg.reactors)
        .scripts(Scripts::Std)
        .initial_temp(30.0)
        .set("thermostat.target", 30.0)
        .calibrated()
        .od(0.6)
        .watchdog_power_model(
            std::env::var("CHIBIO_CHAOS_WATCHDOG")
                .map(|v| v != "0")
                .unwrap_or(true),
        )
        .active(&CULTURE)
        .run_for(Duration::from_secs_f64(cfg.hours * 3600.0))
        .allow(log_errors(""))
        .allow(allow_event("script_error"))
        // V13: faults on one slot legitimately disturb its neighbours on the
        // shared bus (the controlled power cycle, docs/hal.md 7.5).
        .waive(Inv::V13)
        // pump1 stays in [0, 5] ml/min (the turbidostat's limit, and the generator's).
        .bound("chemostat.pump1_rate", 0.0, 5.0)
        // V10 judges the recovery in the quiet tail.
        .check_config(CheckConfig {
            recovery_window_s: cfg.quiet_tail_min * 60.0 - 120.0,
            ..CheckConfig::default()
        });
    if std::env::var("CHIBIO_CHAOS_TRACE").is_ok() {
        sc = sc.at(
            Duration::ZERO,
            always(cond("trace", |cx| {
                if cx.obs.t % 20.0 < 1.0 {
                    let o = &cx.obs.reactors[0];
                    let run = format!("{:?}", o.status.run_state);
                    let scripts: Vec<String> = o
                        .status
                        .scripts
                        .iter()
                        .map(|s| {
                            format!("{}:{:?}", s.name, s.state)
                                .chars()
                                .take(40)
                                .collect()
                        })
                        .collect();
                    let hal = o
                        .hal
                        .as_ref()
                        .map(|h| format!("{:?} e{}", h.state, h.boot_epoch))
                        .unwrap_or_default();
                    eprintln!(
                        "chaos t={:.0} run={} hal={} scripts={:?}",
                        cx.obs.t,
                        run.chars().take(40).collect::<String>(),
                        hal.chars().take(40).collect::<String>(),
                        scripts
                    );
                }
                true
            })),
        );
    }
    for (t, _, action, _) in generate(cfg) {
        sc = sc.at(Duration::from_secs_f64(t), action);
    }
    sc
}
