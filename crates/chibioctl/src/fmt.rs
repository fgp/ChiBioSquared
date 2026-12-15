//! Human-readable output and argument parsing helpers.

use chibio_api::control::{ProcessState, RunState, ScriptState};
use chibio_api::data::{Record, RecordBody};
use chibio_api::hal::{DeviceState, ReactorState};
use chibio_api::vars::Value;
use chibio_clock::EpochMs;

pub fn process(p: &ProcessState) -> String {
    match p {
        ProcessState::Starting => "starting".into(),
        ProcessState::Running { pid } => format!("running (pid {pid})"),
        ProcessState::Restarting {
            attempt,
            next_in_s,
            last_exit,
        } => {
            format!("restarting #{attempt} in {next_in_s:.0} s ({last_exit})")
        }
        ProcessState::Stopped => "stopped".into(),
    }
}

pub fn run_state(r: &RunState) -> String {
    match r {
        RunState::WaitingForReactor {
            resume_pending: true,
        } => "waiting (resume pending)".into(),
        RunState::WaitingForReactor { .. } => "waiting".into(),
        RunState::Idle { error: Some(e) } => format!("idle (error: {e})"),
        RunState::Idle { error: None } => "idle".into(),
        RunState::Joined => "joined".into(),
        RunState::Paused { reason } => format!("paused ({reason})"),
    }
}

pub fn hal_state(s: &ReactorState) -> String {
    match s {
        ReactorState::Ready => "ready".into(),
        ReactorState::Absent => "absent".into(),
        ReactorState::Faulted { reason } => format!(
            "faulted ({})",
            serde_json::to_string(reason).unwrap_or_default()
        ),
    }
}

pub fn device_state(s: &DeviceState) -> String {
    match s {
        DeviceState::Ready => "ready".into(),
        DeviceState::Absent => "absent".into(),
        DeviceState::Faulted => "faulted".into(),
    }
}

pub fn script_state(s: &ScriptState) -> String {
    match s {
        ScriptState::Loaded => "loaded".into(),
        ScriptState::Inactive => "inactive".into(),
        ScriptState::Idle => "active".into(),
        ScriptState::InHandler { handler, .. } => format!("in {handler}"),
    }
}

/// One line per record: `seq t_exp slot source kind payload`.
pub fn record_line(r: &Record) -> String {
    let payload = match &r.body {
        RecordBody::Sample { values } => values
            .iter()
            .map(|(k, v)| format!("{k}={}", value(v)))
            .collect::<Vec<_>>()
            .join(" "),
        other => {
            let v = serde_json::to_value(other).unwrap_or_default();
            let mut m = v.as_object().cloned().unwrap_or_default();
            m.remove("kind");
            serde_json::Value::Object(m).to_string()
        }
    };
    let kind = match &r.body {
        RecordBody::Event { event, .. } => format!("event:{event}"),
        _ => r.kind().to_string(),
    };
    format!(
        "{:>6} t={:>9.1}s {} {:<4} {:<10} {:<22} {payload}",
        r.seq,
        r.t_exp,
        iso(r.t_wall),
        r.slot.map(|s| s.to_string()).unwrap_or_else(|| "-".into()),
        r.source,
        kind
    )
}

pub fn value(v: &Value) -> String {
    match v {
        Value::Float(x) => format!("{x:.4}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string(),
        other => other.to_string(),
    }
}

/// `YYYY-MM-DDTHH:MM:SSZ`.
pub fn iso(t: EpochMs) -> String {
    let ts = chibio_api::time::folder_timestamp(t);
    // folder_timestamp uses dashes in the time part.
    let (d, tm) = ts.split_at(10);
    format!("{d}{}Z", tm.replace('-', ":"))
}

/// Parses a time: epoch milliseconds, or `YYYY-MM-DDTHH:MM:SS[.fff]Z` (UTC).
pub fn parse_time(s: &str) -> anyhow::Result<EpochMs> {
    if let Ok(ms) = s.parse::<i64>() {
        return Ok(EpochMs(ms));
    }
    let err = || anyhow::anyhow!("time {s:?}: expected epoch ms or YYYY-MM-DDTHH:MM:SS[.fff]Z");
    let s2 = s.strip_suffix('Z').ok_or_else(err)?;
    let (date, time) = s2.split_once('T').ok_or_else(err)?;
    let d: Vec<i64> = date
        .split('-')
        .map(|x| x.parse())
        .collect::<Result<_, _>>()
        .map_err(|_| err())?;
    let (hms, frac) = time.split_once('.').unwrap_or((time, "0"));
    let t: Vec<i64> = hms
        .split(':')
        .map(|x| x.parse())
        .collect::<Result<_, _>>()
        .map_err(|_| err())?;
    if d.len() != 3 || t.len() != 3 || !(1..=12).contains(&d[1]) || !(1..=31).contains(&d[2]) {
        return Err(err());
    }
    let ms_frac: i64 = format!("{:0<3}", &frac[..frac.len().min(3)])
        .parse()
        .map_err(|_| err())?;
    let days = days_from_civil(d[0], d[1], d[2]);
    Ok(EpochMs(
        ((days * 86_400 + t[0] * 3600 + t[1] * 60 + t[2]) * 1000) + ms_frac,
    ))
}

/// H. Hinnant's days_from_civil.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `true`/`false` → Bool, integer → Int, number → Float, else String
/// (surrounding quotes removed).
pub fn parse_value(s: &str) -> Value {
    match s {
        "true" => return Value::Bool(true),
        "false" => return Value::Bool(false),
        _ => {}
    }
    if let Ok(i) = s.parse::<i64>() {
        return Value::Int(i);
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() {
            return Value::Float(f);
        }
    }
    let t = s
        .strip_prefix('"')
        .and_then(|t| t.strip_suffix('"'))
        .unwrap_or(s);
    Value::String(t.to_string())
}

/// Durations like `90`, `90s`, `15m`, `2h`, `1.5h`, `1d`.
pub fn parse_duration(s: &str) -> anyhow::Result<std::time::Duration> {
    let (num, mult) = match s.chars().last() {
        Some('s') => (&s[..s.len() - 1], 1.0),
        Some('m') => (&s[..s.len() - 1], 60.0),
        Some('h') => (&s[..s.len() - 1], 3600.0),
        Some('d') => (&s[..s.len() - 1], 86_400.0),
        _ => (s, 1.0),
    };
    let v: f64 = num
        .parse()
        .map_err(|_| anyhow::anyhow!("duration {s:?}: expected e.g. 90s, 15m, 2h"))?;
    if !(v.is_finite() && v >= 0.0) {
        anyhow::bail!("duration {s:?} must be ≥ 0");
    }
    Ok(std::time::Duration::from_secs_f64(v * mult))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times() {
        assert_eq!(
            parse_time("1796743800000").unwrap(),
            EpochMs(1_796_743_800_000)
        );
        assert_eq!(
            parse_time("2026-12-08T15:30:00Z").unwrap(),
            EpochMs(1_796_743_800_000)
        );
        assert_eq!(
            parse_time("2026-12-08T15:30:00.25Z").unwrap(),
            EpochMs(1_796_743_800_250)
        );
        assert_eq!(
            parse_time("2000-02-29T00:00:00Z").unwrap(),
            EpochMs(951_782_400_000)
        );
        assert!(parse_time("2026-12-08 15:30").is_err());
        assert_eq!(iso(EpochMs(1_796_743_800_000)), "2026-12-08T15:30:00Z");
    }

    #[test]
    fn values_and_durations() {
        assert_eq!(parse_value("30"), Value::Int(30));
        assert_eq!(parse_value("30.5"), Value::Float(30.5));
        assert_eq!(parse_value("true"), Value::Bool(true));
        assert_eq!(parse_value("\"off\""), Value::String("off".into()));
        assert_eq!(parse_value("chemostat"), Value::String("chemostat".into()));
        assert_eq!(parse_duration("15m").unwrap().as_secs(), 900);
        assert_eq!(parse_duration("90").unwrap().as_secs(), 90);
        assert_eq!(parse_duration("1.5h").unwrap().as_secs(), 5400);
        assert!(parse_duration("x").is_err());
    }
}
