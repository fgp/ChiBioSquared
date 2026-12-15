//! The request of `measure(request, "handler")` (docs/controlscripts.md,
//! "Measurements"): parsed and checked in the handler run. The reactor's
//! runtime carries it out once the run has committed.

use chibio_api::hal::OutputLevel;
use chibio_api::ids::{Band, Output};
use rhai::{Array, Dynamic, EvalAltResult, Map};

use crate::convert::num;
use crate::engine::{bands_of, rt, small_int};

type RResult<T> = Result<T, Box<EvalAltResult>>;

/// A `measure` call.
#[derive(Clone, Debug)]
pub struct Request {
    /// The handler that gets the result: `handler(info, result)`.
    pub handler: String,
    /// OD readings to average.
    pub od: Option<u32>,
    pub temperatures: bool,
    /// By name, in the order of the names.
    pub fp: Vec<(String, Fp)>,
    pub spectra: Vec<(String, SpectrumSpec)>,
}

#[derive(Clone, Debug)]
pub struct Fp {
    pub led: Output,
    pub bands: Vec<Band>,
    pub gain: u8,
    pub level: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct SpectrumSpec {
    pub bands: Vec<Band>,
    pub gain: u8,
    pub steps: u8,
    pub light: Vec<OutputLevel>,
}

// ---- the request ---------------------------------------------------------------

fn bad(msg: impl std::fmt::Display) -> Box<EvalAltResult> {
    rt(format!("measure: {msg}"))
}

fn map_of(v: Dynamic, what: &str) -> RResult<Map> {
    let t = v.type_name();
    v.try_cast::<Map>().ok_or_else(|| bad(format!("{what} must be a map, not {t}")))
}

fn int_of(v: &Dynamic, what: &str) -> RResult<i64> {
    v.as_int().map_err(|t| bad(format!("{what} must be an integer, not {t}")))
}

fn bands(v: Dynamic, what: &str) -> RResult<Vec<Band>> {
    let t = v.type_name();
    let a = v
        .try_cast::<Array>()
        .ok_or_else(|| bad(format!("{what}: bands must be an array, not {t}")))?;
    let b = bands_of(&a)?;
    if b.is_empty() {
        return Err(bad(format!("{what}: no bands")));
    }
    Ok(b)
}

fn gain(v: &Dynamic, what: &str) -> RResult<u8> {
    let g = int_of(v, &format!("{what}: gain"))?;
    if !(0..=10).contains(&g) {
        return Err(bad(format!("{what}: gain = {g} not in 0..=10")));
    }
    small_int(g, "gain")
}

fn level(v: &Dynamic, what: &str) -> RResult<f64> {
    num(v)
        .filter(|l| (0.0..=1.0).contains(l))
        .ok_or_else(|| bad(format!("{what}: level must be a number in [0, 1], got {v}")))
}

/// Takes a key out of a map; an error if it is not there.
fn need(m: &mut Map, key: &str, what: &str) -> RResult<Dynamic> {
    m.remove(key).ok_or_else(|| bad(format!("{what}: '{key}' is required")))
}

/// What is left in a map after all known keys were taken out.
fn no_more(m: &Map, what: &str) -> RResult<()> {
    match m.keys().next() {
        Some(k) => Err(bad(format!("{what}: unknown key '{k}'"))),
        None => Ok(()),
    }
}

impl Fp {
    fn parse(name: &str, v: Dynamic) -> RResult<Fp> {
        let what = format!("fp.{name}");
        let mut m = map_of(v, &what)?;
        let led = need(&mut m, "led", &what)?.to_string();
        let led: Output = led
            .parse()
            .ok()
            .filter(|o: &Output| o.is_illumination())
            .ok_or_else(|| bad(format!("{what}: '{led}' is not an LED or the laser")))?;
        let b = bands(need(&mut m, "bands", &what)?, &what)?;
        if b.len() > 3 {
            return Err(bad(format!("{what}: 1 to 3 bands")));
        }
        let g = gain(&need(&mut m, "gain", &what)?, &what)?;
        let l = m.remove("level").map(|l| level(&l, &what)).transpose()?;
        no_more(&m, &what)?;
        Ok(Fp { led, bands: b, gain: g, level: l })
    }
}

impl SpectrumSpec {
    fn parse(name: &str, v: Dynamic) -> RResult<SpectrumSpec> {
        let what = format!("spectra.{name}");
        let mut m = map_of(v, &what)?;
        let b = bands(need(&mut m, "bands", &what)?, &what)?;
        let g = gain(&need(&mut m, "gain", &what)?, &what)?;
        let steps = small_int(int_of(&need(&mut m, "steps", &what)?, &format!("{what}: steps"))?, "steps")?;
        let mut light = Vec::new();
        if let Some(l) = m.remove("light") {
            for (k, v) in map_of(l, &format!("{what}.light"))? {
                let o: Output = k
                    .parse()
                    .ok()
                    .filter(|o: &Output| o.is_illumination())
                    .ok_or_else(|| bad(format!("{what}: '{k}' is not an LED or the laser")))?;
                light.push(OutputLevel::new(o, level(&v, &what)?));
            }
        }
        no_more(&m, &what)?;
        Ok(SpectrumSpec { bands: b, gain: g, steps, light })
    }
}

impl Request {
    pub fn parse(mut m: Map, handler: &str) -> RResult<Request> {
        let od = match m.remove("od") {
            None => None,
            Some(v) => {
                let n = int_of(&v, "od")?;
                if !(1..=16).contains(&n) {
                    return Err(bad(format!("od = {n} not in 1..=16")));
                }
                u32::try_from(n).ok()
            }
        };
        let temperatures = match m.remove("temperatures") {
            None => false,
            Some(v) => v.as_bool().map_err(|t| bad(format!("temperatures must be a bool, not {t}")))?,
        };
        let mut fp = Vec::new();
        if let Some(v) = m.remove("fp") {
            for (k, v) in map_of(v, "fp")? {
                fp.push((k.to_string(), Fp::parse(&k, v)?));
            }
        }
        let mut spectra = Vec::new();
        if let Some(v) = m.remove("spectra") {
            for (k, v) in map_of(v, "spectra")? {
                spectra.push((k.to_string(), SpectrumSpec::parse(&k, v)?));
            }
        }
        no_more(&m, "the request")?;
        if od.is_none() && !temperatures && fp.is_empty() && spectra.is_empty() {
            return Err(bad("nothing to measure"));
        }
        Ok(Request { handler: handler.to_string(), od, temperatures, fp, spectra })
    }
}
