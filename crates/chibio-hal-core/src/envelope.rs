//! Argument validation: the actuator envelope and request shapes
//! (docs/hal.md, "Safety limits and actuator envelope"). Pure functions; nothing is ever clamped.

use std::collections::BTreeSet;
use std::time::Duration;

use chibio_api::hal::{HalError, OutputLevel, SpectrumRequest};
use chibio_api::safety::SafetyConfig;
use chibio_api::{Output, Resource};

/// Most bands per spectrometer shot (one per AS7341 ADC).
pub(crate) const BANDS_PER_SHOT: usize = 6;
/// Highest AS7341 gain index.
pub(crate) const MAX_GAIN: u8 = 10;

fn bad(msg: impl Into<String>) -> HalError {
    HalError::invalid(msg)
}

pub(crate) fn holder(h: &str) -> Result<(), HalError> {
    use chibio_api::limits::MAX_HOLDER_NAME;
    if h.is_empty() || h.len() > MAX_HOLDER_NAME || h.chars().any(|c| c.is_control()) {
        return Err(bad(format!("holder must be 1-{MAX_HOLDER_NAME} bytes of printable characters")));
    }
    Ok(())
}

pub(crate) fn resources(r: &[Resource]) -> Result<(), HalError> {
    if r.is_empty() {
        return Err(bad("no resources requested"));
    }
    let set: BTreeSet<_> = r.iter().collect();
    if set.len() != r.len() {
        return Err(bad("duplicate resources"));
    }
    Ok(())
}

pub(crate) fn lease_duration(cfg: &SafetyConfig, d: Duration) -> Result<(), HalError> {
    if d < cfg.min_lease || d > cfg.max_lease {
        return Err(bad(format!(
            "lease duration {:?} outside [{:?}, {:?}]",
            d, cfg.min_lease, cfg.max_lease
        )));
    }
    Ok(())
}

fn unit_level(what: &str, l: f64) -> Result<(), HalError> {
    if !l.is_finite() || !(0.0..=1.0).contains(&l) {
        return Err(bad(format!("{what} level {l} not in [0, 1]")));
    }
    Ok(())
}

/// `set_outputs` arguments (everything except lease/lock checks).
pub(crate) fn set_outputs(
    cfg: &SafetyConfig,
    levels: &[OutputLevel],
    ttl: Option<Duration>,
) -> Result<(), HalError> {
    if levels.is_empty() {
        return Err(bad("no outputs given"));
    }
    let set: BTreeSet<_> = levels.iter().map(|l| l.output).collect();
    if set.len() != levels.len() {
        return Err(bad("an output appears twice"));
    }
    if ttl == Some(Duration::ZERO) {
        return Err(bad("ttl must be > 0"));
    }
    for l in levels {
        unit_level(&l.output.to_string(), l.level)?;
        match l.output {
            Output::Heat if l.level > 0.0 => {
                if l.level > cfg.max_heater_duty {
                    return Err(bad(format!(
                        "HEAT {} exceeds max_heater_duty {}",
                        l.level, cfg.max_heater_duty
                    )));
                }
                match ttl {
                    None => return Err(bad("HEAT > 0 requires a ttl")),
                    Some(t) if t > cfg.max_heat_ttl => {
                        return Err(bad(format!(
                            "HEAT ttl {t:?} exceeds max_heat_ttl {:?}",
                            cfg.max_heat_ttl
                        )));
                    }
                    _ => {}
                }
            }
            Output::Uv if l.level > 0.0 => match ttl {
                None => return Err(bad("UV > 0 requires a ttl")),
                Some(t) if t > cfg.max_uv_ttl => {
                    return Err(bad(format!(
                        "UV ttl {t:?} exceeds max_uv_ttl {:?}",
                        cfg.max_uv_ttl
                    )));
                }
                _ => {}
            },
            Output::Stir if l.level > cfg.max_stir => {
                return Err(bad(format!(
                    "STIR {} exceeds max_stir {}",
                    l.level, cfg.max_stir
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

pub(crate) fn pump_duration(cfg: &SafetyConfig, d: Duration) -> Result<(), HalError> {
    if d > cfg.max_pump_run {
        return Err(bad(format!(
            "pump duration {d:?} exceeds max_pump_run {:?}",
            cfg.max_pump_run
        )));
    }
    Ok(())
}

/// `pulse` arguments: LED / UV / laser only, `0 < duration <= max_pulse`,
/// `0 < level <= 1`.
pub(crate) fn pulse(
    cfg: &SafetyConfig,
    output: Output,
    level: f64,
    duration: Duration,
) -> Result<(), HalError> {
    if !output.is_optical() {
        return Err(bad(format!("{output} cannot be pulsed (LED, UV and LASER650 only)")));
    }
    unit_level(&output.to_string(), level)?;
    if level <= 0.0 {
        return Err(bad("pulse level must be > 0"));
    }
    if duration.is_zero() {
        return Err(bad("pulse duration must be > 0"));
    }
    if duration > cfg.max_pulse {
        return Err(bad(format!("pulse duration {duration:?} exceeds max_pulse {:?}", cfg.max_pulse)));
    }
    Ok(())
}

/// `wait_events` argument.
pub(crate) fn event_wait(max_wait: Duration) -> Result<(), HalError> {
    if max_wait > chibio_api::hal::MAX_EVENT_WAIT {
        return Err(bad(format!(
            "max_wait {max_wait:?} exceeds {:?}",
            chibio_api::hal::MAX_EVENT_WAIT
        )));
    }
    Ok(())
}

pub(crate) fn spectrum(req: &SpectrumRequest) -> Result<(), HalError> {
    if req.bands.is_empty() || req.bands.len() > chibio_api::Band::ALL.len() {
        return Err(bad("bands: 1-11 distinct bands required"));
    }
    let set: BTreeSet<_> = req.bands.iter().collect();
    if set.len() != req.bands.len() {
        return Err(bad("bands must be distinct"));
    }
    if req.gain > MAX_GAIN {
        return Err(bad(format!("gain {} > {MAX_GAIN}", req.gain)));
    }
    let outs: BTreeSet<_> = req.illumination.iter().map(|l| l.output).collect();
    if outs.len() != req.illumination.len() {
        return Err(bad("illumination outputs must be distinct"));
    }
    for l in &req.illumination {
        if !l.output.is_illumination() {
            return Err(bad(format!(
                "{} cannot be used as illumination (LEDs and LASER650 only)",
                l.output
            )));
        }
        unit_level(&l.output.to_string(), l.level)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::{Band, Led, PumpId};

    fn ol(o: Output, l: f64) -> OutputLevel {
        OutputLevel::new(o, l)
    }

    #[test]
    fn output_levels() {
        let c = SafetyConfig::default();
        let s = Some(Duration::from_secs(10));
        assert!(set_outputs(&c, &[ol(Output::Led(Led::A), 0.5)], None).is_ok());
        for bad_level in [-0.1, 1.01, f64::NAN, f64::INFINITY] {
            assert!(
                set_outputs(&c, &[ol(Output::Led(Led::A), bad_level)], None).is_err(),
                "{bad_level}"
            );
        }
        assert!(
            set_outputs(&c, &[ol(Output::Heat, 0.5)], None).is_err(),
            "heat needs ttl"
        );
        assert!(
            set_outputs(&c, &[ol(Output::Heat, 0.5)], Some(Duration::from_secs(121))).is_err(),
            "heat ttl cap"
        );
        assert!(set_outputs(&c, &[ol(Output::Heat, 0.5)], s).is_ok());
        assert!(
            set_outputs(&c, &[ol(Output::Heat, 0.0)], None).is_ok(),
            "heat 0 needs no ttl"
        );
        assert!(set_outputs(&c, &[ol(Output::Uv, 0.5)], None).is_err());
        assert!(set_outputs(&c, &[ol(Output::Uv, 0.5)], Some(Duration::from_secs(121))).is_err());
        assert!(set_outputs(&c, &[ol(Output::Uv, 0.5)], s).is_ok());
        assert!(set_outputs(&c, &[ol(Output::Led(Led::A), 0.5)], Some(Duration::ZERO)).is_err());
        assert!(set_outputs(&c, &[ol(Output::Stir, 0.5), ol(Output::Stir, 0.6)], None).is_err());
        assert!(set_outputs(&c, &[], None).is_err());
        let mut c2 = c.clone();
        c2.max_heater_duty = 0.5;
        c2.max_stir = 0.6;
        assert!(set_outputs(&c2, &[ol(Output::Heat, 0.6)], s).is_err());
        assert!(set_outputs(&c2, &[ol(Output::Stir, 0.7)], None).is_err());
        assert!(set_outputs(&c2, &[ol(Output::Stir, 0.6)], None).is_ok());
    }

    #[test]
    fn leases_and_pumps() {
        let c = SafetyConfig::default();
        assert!(holder("").is_err());
        assert!(holder(&"x".repeat(65)).is_err());
        assert!(holder("a\nb").is_err());
        assert!(holder("dev/thermostat").is_ok());
        assert!(resources(&[]).is_err());
        let p = Resource::Pump(PumpId::P1);
        assert!(resources(&[p, p]).is_err());
        assert!(lease_duration(&c, Duration::from_millis(500)).is_err());
        assert!(lease_duration(&c, Duration::from_secs(121)).is_err());
        assert!(lease_duration(&c, Duration::from_secs(30)).is_ok());
        assert!(pump_duration(&c, Duration::from_secs(301)).is_err());
        assert!(pump_duration(&c, Duration::from_secs(300)).is_ok());
    }

    #[test]
    fn spectrum_requests() {
        let ok = SpectrumRequest {
            bands: vec![Band::ALL[0]],
            gain: 10,
            steps: 255,
            illumination: vec![ol(Output::Laser650, 0.5)],
            exclusive_optics: true,
        };
        assert!(spectrum(&ok).is_ok());
        let mut r = ok.clone();
        r.gain = 11;
        assert!(spectrum(&r).is_err());
        let mut r = ok.clone();
        r.bands = vec![];
        assert!(spectrum(&r).is_err());
        let mut r = ok.clone();
        r.bands = vec![Band::ALL[0], Band::ALL[0]];
        assert!(spectrum(&r).is_err());
        let mut r = ok.clone();
        r.illumination = vec![ol(Output::Uv, 0.5)];
        assert!(spectrum(&r).is_err());
        let mut r = ok.clone();
        r.illumination = vec![ol(Output::Led(Led::A), 1.5)];
        assert!(spectrum(&r).is_err());
        let mut r = ok;
        r.bands = Band::ALL.to_vec();
        assert!(spectrum(&r).is_ok());
    }
}
