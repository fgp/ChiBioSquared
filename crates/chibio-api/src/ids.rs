//! Identity and addressing types: devices, slots, outputs, resources, bands.
//!
//! String forms (used in JSON, CLI arguments and logs) are fixed here and are
//! part of the contract:
//!
//! | Type | String form(s) |
//! |---|---|
//! | [`DeviceId`] | the raw IR-thermometer ID, e.g. `"49163623021729157794"` |
//! | [`ManualSession`] | the raw id, 1-64 of `[0-9A-Za-z_-]` |
//! | [`ExperimentId`] | 16 lowercase hex digits (MessagePack: a `u64`) |
//! | [`Slot`] | `"M0"` … `"M7"` |
//! | [`Output`] | `"LEDA"` … `"LEDI"`, `"UV"`, `"LASER650"`, `"STIR"`, `"HEAT"` |
//! | [`Resource`] | an [`Output`] string, or `"PUMP1"` … `"PUMP4"` |
//! | [`PumpId`] | JSON integer `1` … `4`; string `"PUMP1"` … `"PUMP4"` |
//! | [`Band`] | `"nm410"`, `"nm440"`, `"nm470"`, `"nm510"`, `"nm550"`, `"nm583"`, `"nm620"`, `"nm670"`, `"CLEAR"`, `"NIR"`, `"DARK"` |

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::ParseError;

// ---------------------------------------------------------------------------
// DeviceId
// ---------------------------------------------------------------------------

/// A reactor's identity: the unique ID of its MLX90614 IR thermometer
/// (docs/design.md, "Reactor identity").
///
/// The real HAL reads four SMBus words (registers `0x3C`–`0x3F`) and
/// concatenates their **decimal** string forms without separators, exactly
/// like the legacy `GetID()`; e.g. the reactor on M0 is
/// `"49163623021729157794"`. The simulator uses IDs of the same shape.
/// The words are **not** zero-padded (legacy compatibility, so existing IDs
/// stay valid); in theory two different word tuples could give the same
/// string, which is accepted (a duplicate would surface as
/// `FaultReason::DuplicateId`).
///
/// Invariants (checked by [`DeviceId::new`] and on deserialisation): 1–64
/// characters from `[0-9A-Za-z_-]`, so an ID is always safe as a path
/// component (`experiments/<exp>/<device-id>/`) and in a socket file name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DeviceId(String);

impl DeviceId {
    /// Validates and wraps an ID.
    pub fn new(s: impl Into<String>) -> Result<Self, ParseError> {
        let s = s.into();
        let ok = !s.is_empty()
            && s.len() <= 64
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if ok { Ok(DeviceId(s)) } else { Err(ParseError::new("DeviceId", &s)) }
    }

    /// The raw ID string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for DeviceId {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        DeviceId::new(s)
    }
}

impl From<DeviceId> for String {
    fn from(d: DeviceId) -> String {
        d.0
    }
}

impl FromStr for DeviceId {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        DeviceId::new(s)
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// ManualSession
// ---------------------------------------------------------------------------

/// A manual-control session (docs/design.md, "Manual control"): an opaque id chosen by
/// the client (one per open page / per `chibioctl` command), created
/// implicitly by its first `manual_set`. Same character rules as
/// [`DeviceId`] (1-64 of `[0-9A-Za-z_-]`), so it is safe in owner strings,
/// holder names and logs. Clients should use random ids (e.g. a UUID without
/// braces); ids are not secret and not checked against any identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ManualSession(String);

impl ManualSession {
    /// Validates and wraps an id.
    pub fn new(s: impl Into<String>) -> Result<Self, ParseError> {
        let s = s.into();
        let ok = !s.is_empty()
            && s.len() <= 64
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if ok { Ok(ManualSession(s)) } else { Err(ParseError::new("ManualSession", &s)) }
    }

    /// The raw id string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ManualSession {
    type Error = ParseError;
    fn try_from(s: String) -> Result<Self, ParseError> {
        ManualSession::new(s)
    }
}

impl From<ManualSession> for String {
    fn from(d: ManualSession) -> String {
        d.0
    }
}

impl FromStr for ManualSession {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        ManualSession::new(s)
    }
}

impl fmt::Display for ManualSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// ExperimentId
// ---------------------------------------------------------------------------

/// An experiment's identity (docs/design.md 6.10, 7.2): 64 random bits,
/// drawn by the manager at the creation and written into the experiment
/// database (`experiment.experiment_id`). Folder names may repeat (a
/// deleted experiment's folder made again); the id does not.
///
/// Every value and event of the data stream carries the id of the
/// experiment it was written in (tagged by its writer; checkpoints carry
/// none): the datalogger stores it only if that is the open experiment's
/// id, and every value, history row and event of its live stream (and of
/// the manager's) carries the id it came with.
///
/// String form (JSON, logs, the database): 16 lowercase hex digits; in
/// MessagePack (the command queue) the plain `u64`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExperimentId(u64);

impl ExperimentId {
    /// The id of `bits` (the manager draws them from `/dev/urandom`).
    pub const fn from_bits(bits: u64) -> ExperimentId {
        ExperimentId(bits)
    }

    /// The bits.
    pub const fn bits(&self) -> u64 {
        self.0
    }
}

impl FromStr for ExperimentId {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let ok = s.len() == 16 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        match u64::from_str_radix(s, 16) {
            Ok(v) if ok => Ok(ExperimentId(v)),
            _ => Err(ParseError::new("ExperimentId", s)),
        }
    }
}

impl fmt::Display for ExperimentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:016x}", self.0)
    }
}

impl Serialize for ExperimentId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        // A JSON number would lose bits in a browser: text there.
        if s.is_human_readable() { s.collect_str(self) } else { s.serialize_u64(self.0) }
    }
}

impl<'de> Deserialize<'de> for ExperimentId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // Either form, whatever the format says it is: a flattened struct
        // is decoded through serde's buffer, which calls itself human
        // readable also for MessagePack.
        struct V;
        impl serde::de::Visitor<'_> for V {
            type Value = ExperimentId;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an experiment id (16 lowercase hex digits, or a u64)")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<ExperimentId, E> {
                Ok(ExperimentId(v))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<ExperimentId, E> {
                v.parse().map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

// ---------------------------------------------------------------------------
// Slot
// ---------------------------------------------------------------------------

/// A multiplexer channel (`M0`…`M7`): where a reactor is plugged in *now*.
///
/// Only the HAL addresses slots; every layer above routes by [`DeviceId`]
/// (docs/design.md, "Reactor identity"). The slot is recorded in every data record for provenance.
/// The multiplexer (TCA9548A-style at `0x74`) selects slot `Mi` by writing the
/// mask `1 << i`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Slot {
    M0,
    M1,
    M2,
    M3,
    M4,
    M5,
    M6,
    M7,
}

impl Slot {
    /// All slots in order.
    pub const ALL: [Slot; 8] = [Slot::M0, Slot::M1, Slot::M2, Slot::M3, Slot::M4, Slot::M5, Slot::M6, Slot::M7];

    /// 0…7.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Slot by index 0…7.
    pub fn from_index(i: usize) -> Option<Slot> {
        Slot::ALL.get(i).copied()
    }

    /// The multiplexer channel mask (`1 << index`).
    pub fn mux_mask(self) -> u8 {
        1u8 << self.index()
    }
}

impl fmt::Display for Slot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "M{}", self.index())
    }
}

impl FromStr for Slot {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let b = s.as_bytes();
        if b.len() == 2 && (b[0] == b'M' || b[0] == b'm') && (b'0'..=b'7').contains(&b[1]) {
            Ok(Slot::ALL[(b[1] - b'0') as usize])
        } else {
            Err(ParseError::new("Slot", s))
        }
    }
}

string_serde!(Slot);

// ---------------------------------------------------------------------------
// Outputs, pumps, resources
// ---------------------------------------------------------------------------

/// The nine LED channels of the reactor's PCA9685 (`0x60`).
///
/// Legacy wavelengths (nm): A 395, B 457, C 500, D 523, E 595, F 623,
/// G 6500 K white, H 600, I 550. Which LEDs are populated depends on the LED
/// board version ([`crate::hal::LedVersion`]); the HAL accepts all nine on
/// every board, as the legacy code did (an unpopulated channel is harmless).
/// The virtual white LED "LEDV" is not a hardware output; it is mixed from B
/// and I above the HAL (docs/controlscripts.md, "Raw variables").
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Led {
    A,
    B,
    C,
    D,
    E,
    F,
    G,
    H,
    I,
}

impl Led {
    /// All LEDs in order.
    pub const ALL: [Led; 9] = [Led::A, Led::B, Led::C, Led::D, Led::E, Led::F, Led::G, Led::H, Led::I];

    /// The letter, `'A'`…`'I'`.
    pub fn letter(self) -> char {
        (b'A' + self as u8) as char
    }

    /// LED by letter (case-insensitive).
    pub fn from_letter(c: char) -> Option<Led> {
        let u = c.to_ascii_uppercase();
        if ('A'..='I').contains(&u) { Some(Led::ALL[(u as u8 - b'A') as usize]) } else { None }
    }
}

/// A physical output of a reactor that takes a level in `[0, 1]`.
///
/// | Output | Hardware | Notes |
/// |---|---|---|
/// | `Led(x)` | PCA9685 `0x60`, LED channel | |
/// | `Uv` | PCA9685 `0x60` | TTL mandatory while > 0 |
/// | `Laser650` | DAC `0x48` | legacy scaling `sf = 0.303` applied in the driver, not bypassable |
/// | `Stir` | PCA9685 `0x60` | HAL applies the legacy spin-up when starting |
/// | `Heat` | PCA9685 `0x60` | TTL mandatory while > 0; thermal interlock |
///
/// Pumps are not outputs: see [`PumpId`] and `Reactor::run_pump`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Output {
    Led(Led),
    Uv,
    Laser650,
    Stir,
    Heat,
}

impl Output {
    /// All 13 outputs: LEDA…LEDI, UV, LASER650, STIR, HEAT.
    pub const ALL: [Output; 13] = [
        Output::Led(Led::A),
        Output::Led(Led::B),
        Output::Led(Led::C),
        Output::Led(Led::D),
        Output::Led(Led::E),
        Output::Led(Led::F),
        Output::Led(Led::G),
        Output::Led(Led::H),
        Output::Led(Led::I),
        Output::Uv,
        Output::Laser650,
        Output::Stir,
        Output::Heat,
    ];

    /// Light sources that can contaminate a spectrometer reading: all LEDs,
    /// UV and the laser. These are darkened by `exclusive_optics`.
    pub fn is_optical(self) -> bool {
        !matches!(self, Output::Stir | Output::Heat)
    }

    /// Outputs that may be used as measurement illumination
    /// (`SpectrumRequest::illumination`): the LEDs and the laser. UV is not
    /// allowed there (it is an actuator with a mandatory TTL).
    pub fn is_illumination(self) -> bool {
        matches!(self, Output::Led(_) | Output::Laser650)
    }
}

impl fmt::Display for Output {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Output::Led(l) => write!(f, "LED{}", l.letter()),
            Output::Uv => f.write_str("UV"),
            Output::Laser650 => f.write_str("LASER650"),
            Output::Stir => f.write_str("STIR"),
            Output::Heat => f.write_str("HEAT"),
        }
    }
}

impl FromStr for Output {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let u = s.to_ascii_uppercase();
        match u.as_str() {
            "UV" => Ok(Output::Uv),
            "LASER650" => Ok(Output::Laser650),
            "STIR" => Ok(Output::Stir),
            "HEAT" => Ok(Output::Heat),
            _ => {
                if let Some(rest) = u.strip_prefix("LED") {
                    let mut cs = rest.chars();
                    if let (Some(c), None) = (cs.next(), cs.next()) {
                        if let Some(l) = Led::from_letter(c) {
                            return Ok(Output::Led(l));
                        }
                    }
                }
                Err(ParseError::new("Output", s))
            }
        }
    }
}

string_serde!(Output);

/// One of the four pumps on the reactor's pump board (PCA9685 `0x61`, two
/// H-bridge inputs per pump).
///
/// JSON form: the integer `1`…`4`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PumpId {
    P1,
    P2,
    P3,
    P4,
}

impl PumpId {
    /// All pumps in order.
    pub const ALL: [PumpId; 4] = [PumpId::P1, PumpId::P2, PumpId::P3, PumpId::P4];

    /// 1…4.
    pub fn number(self) -> u8 {
        self as u8 + 1
    }

    /// Pump by number 1…4.
    pub fn from_number(n: u8) -> Option<PumpId> {
        if (1..=4).contains(&n) { Some(PumpId::ALL[(n - 1) as usize]) } else { None }
    }
}

impl fmt::Display for PumpId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PUMP{}", self.number())
    }
}

impl Serialize for PumpId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(self.number())
    }
}

impl<'de> Deserialize<'de> for PumpId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let n = u8::deserialize(d)?;
        PumpId::from_number(n).ok_or_else(|| serde::de::Error::custom(format!("invalid pump number {n} (1..=4)")))
    }
}

/// Pump direction. Legacy: forward = H-bridge `In1` on, `In2` off; reverse =
/// `In1` off, `In2` on. `hw.pumpN.dir` = 1 means forward.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Forward,
    Reverse,
}

/// A leasable actuator resource (docs/hal.md, "Leases"): every [`Output`], plus
/// each pump. Sensors are not resources (reads need no lease).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Resource {
    Output(Output),
    Pump(PumpId),
}

impl Resource {
    /// All 17 resources: the 13 outputs, then PUMP1…PUMP4.
    pub fn all() -> impl Iterator<Item = Resource> {
        Output::ALL.into_iter().map(Resource::Output).chain(PumpId::ALL.into_iter().map(Resource::Pump))
    }
}

impl From<Output> for Resource {
    fn from(o: Output) -> Self {
        Resource::Output(o)
    }
}

impl From<PumpId> for Resource {
    fn from(p: PumpId) -> Self {
        Resource::Pump(p)
    }
}

impl fmt::Display for Resource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Resource::Output(o) => o.fmt(f),
            Resource::Pump(p) => p.fmt(f),
        }
    }
}

impl FromStr for Resource {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        let u = s.to_ascii_uppercase();
        if let Some(n) = u.strip_prefix("PUMP") {
            return n
                .parse::<u8>()
                .ok()
                .and_then(PumpId::from_number)
                .map(Resource::Pump)
                .ok_or_else(|| ParseError::new("Resource", s));
        }
        Output::from_str(s).map(Resource::Output).map_err(|_| ParseError::new("Resource", s))
    }
}

string_serde!(Resource);

// ---------------------------------------------------------------------------
// Spectrometer bands
// ---------------------------------------------------------------------------

/// An AS7341 photodiode channel (legacy names).
///
/// The AS7341 has six ADCs, so one measurement "shot" reads at most six bands;
/// the HAL splits longer requests into several shots under the same
/// illumination (docs/hal.md, "Atomic measurements"). Flicker and the external
/// GPIO/INT channels of the legacy map are not exposed.
///
/// Legacy quirk (seen in the golden traces): the legacy SMUX writer skips addresses
/// `0x09` and `0x13`, so `NIR` was never routed to an ADC and always read 0.
/// The new driver routes `NIR` (SMUX `0x13`, nibble B) — a documented,
/// intended difference; legacy-compatible callers never request `NIR`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Band {
    #[serde(rename = "nm410")]
    Nm410,
    #[serde(rename = "nm440")]
    Nm440,
    #[serde(rename = "nm470")]
    Nm470,
    #[serde(rename = "nm510")]
    Nm510,
    #[serde(rename = "nm550")]
    Nm550,
    #[serde(rename = "nm583")]
    Nm583,
    #[serde(rename = "nm620")]
    Nm620,
    #[serde(rename = "nm670")]
    Nm670,
    #[serde(rename = "CLEAR")]
    Clear,
    #[serde(rename = "NIR")]
    Nir,
    #[serde(rename = "DARK")]
    Dark,
}

impl Band {
    /// All bands, in the order of the legacy full-spectrum measurement
    /// (`GetSpectrum`: two shots, the first six and the last five).
    pub const ALL: [Band; 11] = [
        Band::Nm410,
        Band::Nm440,
        Band::Nm470,
        Band::Nm510,
        Band::Nm550,
        Band::Nm583,
        Band::Nm620,
        Band::Nm670,
        Band::Clear,
        Band::Nir,
        Band::Dark,
    ];

    /// The legacy name, e.g. `"nm410"` or `"CLEAR"`.
    pub fn name(self) -> &'static str {
        match self {
            Band::Nm410 => "nm410",
            Band::Nm440 => "nm440",
            Band::Nm470 => "nm470",
            Band::Nm510 => "nm510",
            Band::Nm550 => "nm550",
            Band::Nm583 => "nm583",
            Band::Nm620 => "nm620",
            Band::Nm670 => "nm670",
            Band::Clear => "CLEAR",
            Band::Nir => "NIR",
            Band::Dark => "DARK",
        }
    }
}

impl fmt::Display for Band {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Band {
    type Err = ParseError;
    fn from_str(s: &str) -> Result<Self, ParseError> {
        Band::ALL
            .into_iter()
            .find(|b| b.name().eq_ignore_ascii_case(s))
            .ok_or_else(|| ParseError::new("Band", s))
    }
}

// ---------------------------------------------------------------------------
// Leases
// ---------------------------------------------------------------------------

/// Identifies a lease (docs/hal.md, "Leases"). Opaque.
///
/// Never reused within one HAL process, and the HAL seeds the counter from a
/// random value at start-up, so an id from before a HAL restart is (with
/// overwhelming probability) unknown afterwards and fails with
/// `HalError::LeaseExpired`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct LeaseId(pub u64);

impl fmt::Display for LeaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "lease-{:016x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_forms_round_trip() {
        for o in Output::ALL {
            assert_eq!(o.to_string().parse::<Output>().unwrap(), o);
        }
        for r in Resource::all() {
            let j = serde_json::to_string(&r).unwrap();
            assert_eq!(serde_json::from_str::<Resource>(&j).unwrap(), r);
        }
        for s in Slot::ALL {
            assert_eq!(s.to_string().parse::<Slot>().unwrap(), s);
        }
        for b in Band::ALL {
            assert_eq!(serde_json::to_string(&b).unwrap(), format!("\"{}\"", b.name()));
            assert_eq!(b.name().parse::<Band>().unwrap(), b);
        }
        assert_eq!(serde_json::to_string(&Resource::Pump(PumpId::P3)).unwrap(), "\"PUMP3\"");
        assert_eq!(serde_json::to_string(&PumpId::P3).unwrap(), "3");
        assert_eq!(serde_json::to_string(&Output::Led(Led::D)).unwrap(), "\"LEDD\"");
        assert_eq!(Slot::M3.mux_mask(), 0b0000_1000);
    }

    #[test]
    fn device_id_validation() {
        assert!(DeviceId::new("49163623021729157794").is_ok());
        assert!(DeviceId::new("").is_err());
        assert!(DeviceId::new("../etc").is_err());
        assert!(serde_json::from_str::<DeviceId>("\"a/b\"").is_err());
    }

    #[test]
    fn experiment_ids_are_hex_text_in_json() {
        let id = ExperimentId::from_bits(0x00ab_cdef_0123_4567);
        assert_eq!(id.to_string(), "00abcdef01234567");
        assert_eq!(serde_json::to_string(&id).unwrap(), "\"00abcdef01234567\"");
        assert_eq!(serde_json::from_str::<ExperimentId>("\"00abcdef01234567\"").unwrap(), id);
        assert!("abcdef01234567".parse::<ExperimentId>().is_err());
        assert!("00ABCDEF01234567".parse::<ExperimentId>().is_err());
    }
}
