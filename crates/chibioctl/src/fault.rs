//! `chibioctl fault inject|clear|list` and `chibioctl sim snapshot`: the
//! CLI over the simulator-only `HalAdmin` calls (`fault_inject`,
//! `fault_clear`, `fault_list`, `sim_snapshot`; docs/hal.md section 2.5).
//!
//! `fault inject` takes a compact form (`fault inject M0 sensor ir fixed
//! 1000 --count 3`) or the whole spec as JSON (`--json-spec`).

use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use chibio_api::backend::TempSensor;
use chibio_api::fault::{
    ActiveFault, Burst, FailKind, FaultKind, FaultSpec, FaultTarget, OpKind, Schedule, SensorFault, SimSnapshot,
    SpectrumFault,
};
use chibio_api::hal::HalError;
use chibio_api::ids::{DeviceId, Slot};

use crate::fmt::parse_duration;

/// The words of the compact kind syntax, for `--help`.
pub const KIND_HELP: &str = "\
Fault kinds (the words after the target):
  fail [nack|bus|timeout] [OP]     matching operations fail (default: bus; OP: only that operation kind)
  jam                              the slot jams the bus
  slow DELAY                       every operation takes DELAY extra (e.g. 0.5s)
  hang [TIMEOUT]                   operations block until cleared (or until TIMEOUT, then fail)
  applied-but-failed [OP]          the operation takes effect but is reported as failed
  bus-unusable                     the multiplexer is unusable (target: bus)
  sensor <internal|external|ir> stuck | fixed V | garbage MIN MAX | fail [FAILURE] | offset D | noise SD
  spectrum stuck COUNTS | saturated | garbage | fail [FAILURE] | scale F | dark
  power-cycle | unpowered | unplugged | id-unreadable | led-ambiguous   (target: slot or device)
Targets: bus, a slot (M0), or device:ID (follows the reactor when it moves).
OP: probe read_id init power_lost set_output set_pump read_temperature read_spectrum all_off emergency_off
Schedule options apply to every kind; --json-spec takes the whole FaultSpec instead.";

fn norm(s: &str) -> String {
    s.to_ascii_lowercase().replace('-', "_")
}

fn from_word<T: serde::de::DeserializeOwned>(s: &str, what: &str) -> Result<T> {
    serde_json::from_value(serde_json::Value::String(norm(s))).map_err(|_| anyhow!("{s:?}: not a {what}"))
}

fn parse_op(s: &str) -> Result<OpKind> {
    from_word(s, "operation kind (probe, set_output, read_temperature, ...)")
}

fn parse_failure(s: &str) -> Result<FailKind> {
    from_word(s, "failure (nack, bus, timeout)")
}

fn parse_sensor(s: &str) -> Result<TempSensor> {
    from_word(s, "sensor (internal, external, ir)")
}

fn num(s: &str, what: &str) -> Result<f64> {
    s.parse::<f64>().map_err(|_| anyhow!("{what}: {s:?} is not a number"))
}

/// `bus`, a slot (`M0`), or `device:ID`.
pub fn parse_target(s: &str) -> Result<FaultTarget> {
    if s.eq_ignore_ascii_case("bus") {
        return Ok(FaultTarget::Bus);
    }
    if let Ok(slot) = s.parse::<Slot>() {
        return Ok(FaultTarget::Slot { slot });
    }
    if let Some(id) = s.strip_prefix("device:") {
        let device = DeviceId::new(id).map_err(|e| anyhow!("{id:?}: {e}"))?;
        return Ok(FaultTarget::Device { device });
    }
    bail!("target {s:?}: expected `bus`, a slot (M0..M7) or `device:ID`")
}

/// Parses the words of a fault kind (see [`KIND_HELP`]).
pub fn parse_kind(words: &[String]) -> Result<FaultKind> {
    let w: Vec<&str> = words.iter().map(|s| s.as_str()).collect();
    let Some((&head, rest)) = w.split_first() else { bail!("no fault kind given\n{KIND_HELP}") };
    let none = |k: FaultKind| -> Result<FaultKind> {
        if rest.is_empty() { Ok(k) } else { bail!("{head}: unexpected arguments {rest:?}") }
    };
    // Optional FAILURE and OP words for `fail` / `applied-but-failed`.
    let fail_args = |allow_failure: bool| -> Result<(FailKind, Option<OpKind>)> {
        let (mut failure, mut only) = (None, None);
        for a in rest {
            if allow_failure && failure.is_none() && parse_failure(a).is_ok() {
                failure = parse_failure(a).ok();
            } else if only.is_none() {
                only = Some(parse_op(a)?);
            } else {
                bail!("unexpected argument {a:?}");
            }
        }
        Ok((failure.unwrap_or(FailKind::Bus), only))
    };
    match norm(head).as_str() {
        "fail" => {
            let (failure, only) = fail_args(true)?;
            Ok(FaultKind::Fail { failure, only })
        }
        "jam" => none(FaultKind::Jam),
        "slow" => match rest {
            [d] => Ok(FaultKind::Slow { delay: parse_duration(d)? }),
            _ => bail!("slow: expected DELAY (e.g. 2s)"),
        },
        "hang" => match rest {
            [] => Ok(FaultKind::Hang { timeout: None }),
            [d] => Ok(FaultKind::Hang { timeout: Some(parse_duration(d)?) }),
            _ => bail!("hang: expected at most TIMEOUT"),
        },
        "applied_but_failed" => {
            let (_, only) = fail_args(false)?;
            Ok(FaultKind::AppliedButFailed { only })
        }
        "bus_unusable" => none(FaultKind::BusUnusable),
        "power_cycle" => none(FaultKind::PowerCycle),
        "unpowered" => none(FaultKind::Unpowered),
        "unplugged" => none(FaultKind::Unplugged),
        "id_unreadable" => none(FaultKind::IdUnreadable),
        "led_ambiguous" => none(FaultKind::LedAmbiguous),
        "sensor" => {
            let [sensor, mode, args @ ..] = rest else {
                bail!("sensor: expected <internal|external|ir> <stuck|fixed V|garbage MIN MAX|fail [FAILURE]|offset D|noise SD>")
            };
            let fault = match (norm(mode).as_str(), args) {
                ("stuck", []) => SensorFault::Stuck,
                ("fixed", [v]) => SensorFault::Fixed { value: num(v, "value")? },
                ("garbage", [a, b]) => SensorFault::Garbage { min: num(a, "min")?, max: num(b, "max")? },
                ("fail", []) => SensorFault::Fail { failure: FailKind::Bus },
                ("fail", [f]) => SensorFault::Fail { failure: parse_failure(f)? },
                ("offset", [d]) => SensorFault::Offset { delta: num(d, "delta")? },
                ("noise", [sd]) => SensorFault::Noise { sd: num(sd, "sd")? },
                _ => bail!("sensor {mode}: wrong arguments {args:?}"),
            };
            Ok(FaultKind::Sensor { sensor: parse_sensor(sensor)?, fault })
        }
        "spectrum" => {
            let [mode, args @ ..] = rest else {
                bail!("spectrum: expected stuck COUNTS|saturated|garbage|fail [FAILURE]|scale F|dark")
            };
            let fault = match (norm(mode).as_str(), args) {
                ("stuck", [c]) => SpectrumFault::Stuck {
                    counts: c.parse().map_err(|_| anyhow!("counts: {c:?} is not 0..=65535"))?,
                },
                ("saturated", []) => SpectrumFault::Saturated,
                ("garbage", []) => SpectrumFault::Garbage,
                ("fail", []) => SpectrumFault::Fail { failure: FailKind::Bus },
                ("fail", [f]) => SpectrumFault::Fail { failure: parse_failure(f)? },
                ("scale", [f]) => SpectrumFault::Scale { factor: num(f, "factor")? },
                ("dark", []) => SpectrumFault::Dark,
                _ => bail!("spectrum {mode}: wrong arguments {args:?}"),
            };
            Ok(FaultKind::Spectrum { fault })
        }
        _ => bail!("unknown fault kind {head:?}\n{KIND_HELP}"),
    }
}

/// Schedule options as given on the command line.
#[derive(clap::Args, Default, Debug)]
pub struct ScheduleArgs {
    /// Delay from installation until the fault becomes active (e.g. 30s).
    #[arg(long, value_name = "DUR")]
    pub start_after: Option<String>,
    /// How long the fault stays active (default: until cleared).
    #[arg(long, value_name = "DUR")]
    pub duration: Option<String>,
    /// On/off pattern inside the window, e.g. 5s/10s.
    #[arg(long, value_name = "ON/OFF")]
    pub burst: Option<String>,
    /// Probability (0..=1) that a matching operation is hit.
    #[arg(long, value_name = "P")]
    pub probability: Option<f64>,
    /// At most this many hits; the fault is then finished.
    #[arg(long, value_name = "N")]
    pub count: Option<u32>,
}

impl ScheduleArgs {
    pub fn is_empty(&self) -> bool {
        self.start_after.is_none()
            && self.duration.is_none()
            && self.burst.is_none()
            && self.probability.is_none()
            && self.count.is_none()
    }

    pub fn schedule(&self) -> Result<Schedule> {
        let mut s = Schedule::always();
        if let Some(d) = &self.start_after {
            s.start_after = parse_duration(d)?;
        }
        if let Some(d) = &self.duration {
            s.duration = Some(parse_duration(d)?);
        }
        if let Some(b) = &self.burst {
            let (on, off) = b.split_once('/').ok_or_else(|| anyhow!("burst {b:?}: expected ON/OFF, e.g. 5s/10s"))?;
            s.burst = Some(Burst { on: parse_duration(on)?, off: parse_duration(off)? });
        }
        if let Some(p) = self.probability {
            s.probability = p;
        }
        s.count = self.count;
        Ok(s)
    }
}

/// Builds the spec of `fault inject` from either form.
pub fn build_spec(
    json: Option<&str>,
    target: Option<&str>,
    kind: &[String],
    schedule: &ScheduleArgs,
) -> Result<FaultSpec> {
    let spec = match json {
        Some(j) => {
            if target.is_some() || !kind.is_empty() || !schedule.is_empty() {
                bail!("--json-spec replaces the target, the kind and the schedule options");
            }
            serde_json::from_str::<FaultSpec>(j).map_err(|e| anyhow!("--json-spec: {e}"))?
        }
        None => {
            let target = target.ok_or_else(|| anyhow!("fault inject: give TARGET and KIND, or --json-spec"))?;
            FaultSpec::new(parse_target(target)?, parse_kind(kind)?).with_schedule(schedule.schedule()?)
        }
    };
    spec.validate().map_err(|e| anyhow!("invalid fault: {e}"))?;
    Ok(spec)
}

/// Makes the refusal of the real HAL clear.
pub fn sim_only(what: &str, e: HalError) -> anyhow::Error {
    match e {
        HalError::InvalidArgument { message } => anyhow!(
            "{what}: refused by the HAL: {message} (this call works only against the simulator, \
             `chibio-hal --backend sim`; the real HAL always answers InvalidArgument)"
        ),
        e => anyhow!("{what}: {e}"),
    }
}

fn secs(d: Duration) -> String {
    format!("{}s", d.as_secs_f64())
}

fn schedule_text(s: &Schedule) -> String {
    if s.is_always() {
        return "always".into();
    }
    let mut v = vec![];
    if !s.start_after.is_zero() {
        v.push(format!("start-after {}", secs(s.start_after)));
    }
    if let Some(d) = s.duration {
        v.push(format!("duration {}", secs(d)));
    }
    if let Some(b) = s.burst {
        v.push(format!("burst {}/{}", secs(b.on), secs(b.off)));
    }
    if s.probability != 1.0 {
        v.push(format!("p={}", s.probability));
    }
    if let Some(c) = s.count {
        v.push(format!("count {c}"));
    }
    v.join(", ")
}

/// One line per fault: id, phase, hits, target, kind, schedule.
pub fn print_faults(list: &[ActiveFault]) {
    if list.is_empty() {
        println!("no faults installed");
        return;
    }
    for f in list {
        let target = match &f.spec.target {
            FaultTarget::Bus => "bus".to_string(),
            FaultTarget::Slot { slot } => slot.to_string(),
            FaultTarget::Device { device } => format!("device:{device}"),
        };
        let kind = serde_json::to_string(&f.spec.fault).unwrap_or_default();
        let phase = serde_json::to_string(&f.phase).unwrap_or_default();
        println!(
            "{:<8} {:<9} hits {:<4} {:<10} {}  [{}]",
            f.id.to_string(),
            phase.trim_matches('"'),
            f.hits,
            target,
            kind,
            schedule_text(&f.spec.schedule)
        );
    }
}

pub fn print_snapshot(s: &SimSnapshot) {
    println!("{} in {}: {}", s.device, s.slot, if s.powered { "powered" } else { "UNPOWERED" });
    println!(
        "  OD {:.4}  volume {:.2} ml  overflowed {:.2} ml  vial {:.2} C  board {:.2} C  external {:.2} C  ambient {:.2} C",
        s.od, s.volume_ml, s.overflow_ml, s.temp_c, s.board_c, s.ext_c, s.ambient_c
    );
    let outs: Vec<String> =
        s.outputs.iter().filter(|o| o.level > 0.0).map(|o| format!("{}={:.3}", o.output, o.level)).collect();
    println!("  outputs on: {}", if outs.is_empty() { "none".into() } else { outs.join(" ") });
    for p in &s.pumps {
        println!("  pump {:?}: {:?}, on for {:.1} s in total", p.pump, p.drive, p.on_total_s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn kind(s: &str) -> Result<FaultKind> {
        parse_kind(&words(s))
    }

    #[test]
    fn targets() {
        assert_eq!(parse_target("bus").unwrap(), FaultTarget::Bus);
        assert_eq!(parse_target("M2").unwrap(), FaultTarget::Slot { slot: Slot::M2 });
        assert!(matches!(parse_target("device:abc123").unwrap(), FaultTarget::Device { .. }));
        assert!(parse_target("M9").is_err());
    }

    #[test]
    fn kinds() {
        assert_eq!(kind("fail").unwrap(), FaultKind::Fail { failure: FailKind::Bus, only: None });
        assert_eq!(
            kind("fail timeout set-output").unwrap(),
            FaultKind::Fail { failure: FailKind::Timeout, only: Some(OpKind::SetOutput) }
        );
        assert_eq!(kind("jam").unwrap(), FaultKind::Jam);
        assert_eq!(kind("slow 2s").unwrap(), FaultKind::Slow { delay: Duration::from_secs(2) });
        assert_eq!(kind("hang").unwrap(), FaultKind::Hang { timeout: None });
        assert_eq!(kind("hang 1m").unwrap(), FaultKind::Hang { timeout: Some(Duration::from_secs(60)) });
        assert_eq!(
            kind("applied-but-failed set_pump").unwrap(),
            FaultKind::AppliedButFailed { only: Some(OpKind::SetPump) }
        );
        assert_eq!(
            kind("sensor ir fixed -40").unwrap(),
            FaultKind::Sensor { sensor: TempSensor::Ir, fault: SensorFault::Fixed { value: -40.0 } }
        );
        assert_eq!(
            kind("sensor internal garbage 0 100").unwrap(),
            FaultKind::Sensor { sensor: TempSensor::Internal, fault: SensorFault::Garbage { min: 0.0, max: 100.0 } }
        );
        assert_eq!(
            kind("sensor external fail nack").unwrap(),
            FaultKind::Sensor { sensor: TempSensor::External, fault: SensorFault::Fail { failure: FailKind::Nack } }
        );
        assert_eq!(kind("spectrum saturated").unwrap(), FaultKind::Spectrum { fault: SpectrumFault::Saturated });
        assert_eq!(
            kind("spectrum stuck 1234").unwrap(),
            FaultKind::Spectrum { fault: SpectrumFault::Stuck { counts: 1234 } }
        );
        assert_eq!(kind("power-cycle").unwrap(), FaultKind::PowerCycle);
        assert_eq!(kind("unplugged").unwrap(), FaultKind::Unplugged);
    }

    #[test]
    fn bad_kinds() {
        assert!(kind("").is_err());
        assert!(kind("explode").is_err());
        assert!(kind("jam now").is_err());
        assert!(kind("sensor ir fixed").is_err());
        assert!(kind("sensor probe stuck").is_err());
        assert!(kind("fail nack bogus").is_err());
        assert!(kind("spectrum stuck 70000").is_err());
    }

    #[test]
    fn schedule_options() {
        let a = ScheduleArgs {
            start_after: Some("30s".into()),
            duration: Some("2m".into()),
            burst: Some("5s/10s".into()),
            probability: Some(0.5),
            count: Some(3),
        };
        let s = a.schedule().unwrap();
        assert_eq!(s.start_after, Duration::from_secs(30));
        assert_eq!(s.duration, Some(Duration::from_secs(120)));
        assert_eq!(s.burst, Some(Burst { on: Duration::from_secs(5), off: Duration::from_secs(10) }));
        assert_eq!((s.probability, s.count), (0.5, Some(3)));
        assert!(ScheduleArgs { burst: Some("5s".into()), ..Default::default() }.schedule().is_err());
    }

    #[test]
    fn spec_from_both_forms() {
        let count2 = ScheduleArgs { count: Some(2), ..Default::default() };
        let a = build_spec(None, Some("M0"), &words("jam"), &count2).unwrap();
        let j = build_spec(
            Some(r#"{"target":{"kind":"slot","slot":"M0"},"fault":{"kind":"jam"},"schedule":{"count":2}}"#),
            None,
            &[],
            &ScheduleArgs::default(),
        )
        .unwrap();
        assert_eq!(a, j);
        let none = ScheduleArgs::default();
        // Validation: reactor-level fault on the bus; bus_unusable on a slot; mixing forms.
        assert!(build_spec(None, Some("bus"), &words("unpowered"), &none).is_err());
        assert!(build_spec(None, Some("M0"), &words("bus-unusable"), &none).is_err());
        let p2 = ScheduleArgs { probability: Some(2.0), ..Default::default() };
        assert!(build_spec(None, Some("M0"), &words("jam"), &p2).is_err());
        assert!(build_spec(Some("{}"), Some("M0"), &[], &none).is_err());
        assert!(build_spec(None, None, &[], &none).is_err());
    }
}
