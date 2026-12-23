//! The physics of one simulated reactor: growth, dilution, optics, heat.
//!
//! The model is evaluated *lazily*: a [`ReactorState`] is brought up to the
//! current clock time (`advance`) whenever something touches it, integrating
//! with the inputs (heater level, pump drive) that were set at the previous
//! touch. Inputs only change through backend operations, so this is exact up
//! to the integration step.

use chibio_api::backend::{PumpDrive, SpectrumShot};
use chibio_api::hal::LedVersion;
use chibio_api::ids::{Band, Led, Output, PumpId};
use chibio_clock::MonoTime;

use crate::rng::Rng;

/// What a pump does to the culture vessel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PumpRole {
    /// Adds sterile medium when driven forward (removes liquid in reverse).
    Inflow,
    /// Removes culture when driven forward (adds sterile liquid in reverse).
    Outflow,
}

/// Parameters of one reactor's physics. `Default` gives a plausible
/// *E. coli*-like culture in a 20 ml vial at 25 °C ambient.
#[derive(Clone, Debug)]
pub struct PhysicsParams {
    // --- growth ---
    /// Maximum specific growth rate (1/h) at `t_opt_c`.
    pub mu_max_per_h: f64,
    /// Optimum temperature (°C).
    pub t_opt_c: f64,
    /// Half width of the growth-vs-temperature parabola (°C): growth is zero
    /// at `t_opt_c ± t_width_c`.
    pub t_width_c: f64,
    /// Carrying capacity (OD units) of the logistic growth.
    pub carrying_capacity_od: f64,
    /// Stirring off slows growth (oxygen limitation) when `true`.
    pub stir_affects_growth: bool,
    /// Growth factor with the stirrer off (only if `stir_affects_growth`).
    pub no_stir_growth_factor: f64,
    // --- fluidics ---
    /// Initial culture volume (ml).
    pub volume_ml: f64,
    /// What the vial holds (ml): anything above overflows (spills), which
    /// is logged and counted in [`ReactorState::overflow_ml`].
    pub capacity_ml: f64,
    /// The level (ml) of the waste tube's end: a forward-driven outflow pump
    /// removes culture only down to it (below, it draws air), so it cannot
    /// empty the vessel. Liquid leaves through it only while that pump runs.
    pub waste_level_ml: f64,
    /// Per-pump flow at full drive (ml/s), indexed P1..P4 (4: as legacy assumes).
    pub pump_flow_ml_s: [f64; 4],
    /// Per-pump role, indexed P1..P4 (legacy: P1 medium in, P2 waste out).
    pub pump_roles: [PumpRole; 4],
    /// Scatter of the delivered volume from one pump run to the next: each
    /// run's flow is multiplied by `exp(N(0, σ))` with this σ (0: none).
    pub pump_flow_jitter_rel: f64,
    /// Slow drift of each pump's flow: the log of a factor on the flow follows
    /// an Ornstein-Uhlenbeck process with this stationary σ (0: none) ...
    pub pump_flow_drift_rel: f64,
    /// ... and this correlation time (s).
    pub pump_flow_drift_tau_s: f64,
    /// Scatter of a pump run's effective *duration* (σ, s): each run delivers
    /// `flow * (T + N(0, σ))` instead of `flow * T`. This is where a peristaltic
    /// pump's error really sits --- starting and stopping is what is imprecise,
    /// not the flow while it turns --- so short runs are relatively far less
    /// accurate than long ones (0: none).
    pub pump_run_time_jitter_s: f64,
    // --- thermal ---
    /// Ambient temperature (°C).
    pub ambient_c: f64,
    /// Time constant of the vial (s).
    pub thermal_tau_s: f64,
    /// Steady-state temperature rise at heater level 1 (K).
    pub heater_max_rise_c: f64,
    /// Time constant (s) of the heater itself: the heat reaching the culture
    /// follows the duty with this first-order lag (0: no lag).
    pub heater_lag_s: f64,
    /// Temperature (°C) of the medium that inflow pumps add (`None`: the
    /// ambient temperature). The added medium mixes with the culture at once.
    pub medium_c: Option<f64>,
    /// Time constant of the board thermometer (internal MCP9808) (s).
    pub board_tau_s: f64,
    /// Fraction of the vial's excess temperature seen by the board.
    pub board_coupling: f64,
    /// Time constant of the external MCP9808 (s).
    pub ext_tau_s: f64,
    /// Fraction of the vial's excess temperature seen by the external sensor.
    pub ext_coupling: f64,
    /// Noise (σ, °C) of the IR thermometer.
    pub ir_noise_c: f64,
    /// Noise (σ, °C) of the MCP9808 thermometers.
    pub mcp_noise_c: f64,
    // --- optics ---
    /// Laser counts through a blank (`OD0` raw of the legacy calibration) at
    /// laser level 1, CLEAR band, gain 1, 255 steps.
    pub od0_counts: f64,
    /// Legacy calibration `LASERa` (quadratic term).
    pub laser_a: f64,
    /// Legacy calibration `LASERb` (linear term).
    pub laser_b: f64,
    /// Counts of a populated LED at level 1 in its main band (gain 1, 255
    /// steps, blank). The LEDs shine across the vial, at right angles to the
    /// sensor, which sees only their scatter: on the device LED C at 0.1 and
    /// gain index 10 gives 4000 to 8000 counts in CLEAR in water, LED G
    /// about 8000 in nm583
    /// (docs/measurements/stuck-stirrer/, run 4).
    pub led_full_scale_counts: f64,
    /// Fluorescence counts per OD unit at full excitation (gain 1, 255 steps).
    pub fluor_counts_per_od: f64,
    /// Dark counts (offset) of every channel.
    pub dark_counts: f64,
    /// Relative noise (σ) of spectrometer counts.
    pub count_noise_rel: f64,
    /// Absolute noise (σ, counts) of the spectrometer.
    pub count_noise_abs: f64,
    // --- stirring as the optics see it ---
    /// The stirring level from which the vortex reaches the optics, while
    /// the bar turns (measured on the device with 20 ml of water: 0.7 to
    /// 0.9, full vials 0.4; docs/measurements/stuck-stirrer/).
    pub vortex_level: f64,
    /// Relative noise (σ) the vortex adds to every spectrometer count.
    pub vortex_noise_rel: f64,
    /// How much more LED light the vortex scatters into the sensor (0.3:
    /// 30 % more).
    pub vortex_led_gain: f64,
}

impl Default for PhysicsParams {
    fn default() -> Self {
        PhysicsParams {
            mu_max_per_h: 1.2,
            t_opt_c: 37.0,
            t_width_c: 22.0,
            carrying_capacity_od: 4.0,
            stir_affects_growth: false,
            no_stir_growth_factor: 0.6,
            volume_ml: 20.0,
            capacity_ml: 25.0,
            waste_level_ml: 20.0,
            pump_flow_ml_s: [4.0; 4],
            pump_roles: [PumpRole::Inflow, PumpRole::Outflow, PumpRole::Inflow, PumpRole::Inflow],
            pump_flow_jitter_rel: 0.0,
            pump_run_time_jitter_s: 0.0,
            pump_flow_drift_rel: 0.0,
            pump_flow_drift_tau_s: 7200.0,
            ambient_c: 25.0,
            // Fitted on the device (docs/measurements/thermostat-convergence-2026-12-10.md:
            // K 62-75 C per unit duty, tau 2100-2340 s; ~30 s heater lag in the dosing data).
            thermal_tau_s: 2200.0,
            heater_max_rise_c: 70.0,
            heater_lag_s: 30.0,
            medium_c: None,
            board_tau_s: 900.0,
            board_coupling: 0.35,
            ext_tau_s: 600.0,
            ext_coupling: 0.15,
            ir_noise_c: 0.05,
            mcp_noise_c: 0.03,
            od0_counts: 40_000.0,
            laser_a: 0.226,
            laser_b: 1.833,
            led_full_scale_counts: 150.0,
            fluor_counts_per_od: 800.0,
            dark_counts: 4.0,
            count_noise_rel: 0.003,
            count_noise_abs: 3.0,
            vortex_level: 0.4,
            vortex_noise_rel: 0.02,
            vortex_led_gain: 0.3,
        }
    }
}

impl PhysicsParams {
    /// Laser counts for a culture of `od` (true, calibrated OD) at laser
    /// `level`, CLEAR band, gain 1, 255 steps, no noise: the inverse of the
    /// legacy `MeasureOD`, `OD = r·b + r²·a` with `r = log10(OD0 / counts)`.
    pub fn laser_counts(&self, od: f64, level: f64) -> f64 {
        self.od0_counts * level * 10f64.powf(-self.laser_r(od))
    }

    /// `r = log10(OD0 / counts)` for a given OD (positive root of
    /// `a·r² + b·r = od`).
    fn laser_r(&self, od: f64) -> f64 {
        let (a, b) = (self.laser_a, self.laser_b);
        let od = od.max(0.0);
        if a.abs() < 1e-12 { od / b } else { (-b + (b * b + 4.0 * a * od).sqrt()) / (2.0 * a) }
    }

    /// The legacy calibrated OD for a raw laser reading (what a controller
    /// computes): `r = log10(OD0 / counts)`, `OD = r·b + r²·a`. `od0` is the
    /// controller's blank reading (the legacy `OD0['target']`).
    pub fn od_from_counts(&self, counts: f64, od0: f64) -> f64 {
        if counts.abs() <= 0.001 {
            return 0.0;
        }
        let r = (od0 / counts).log10();
        r * self.laser_b + r * r * self.laser_a
    }
}

/// Which LEDs are populated on a board version.
pub fn led_populated(version: LedVersion, led: Led) -> bool {
    match led {
        Led::A | Led::B | Led::C | Led::D | Led::E | Led::F => true,
        Led::G => version == LedVersion::V1,
        Led::H | Led::I => version == LedVersion::V2,
    }
}

/// Spectral weights of a light source into the AS7341 bands (the `Clear` and
/// `Nir` channels are derived separately).
fn emission(out: Output) -> &'static [(Band, f64)] {
    use Band::*;
    match out {
        Output::Led(Led::A) => &[(Nm410, 1.0)],
        Output::Led(Led::B) => &[(Nm440, 0.7), (Nm470, 1.0)],
        Output::Led(Led::C) => &[(Nm470, 0.3), (Nm510, 1.0)],
        Output::Led(Led::D) => &[(Nm510, 0.6), (Nm550, 1.0)],
        Output::Led(Led::E) => &[(Nm550, 0.2), (Nm583, 1.0), (Nm620, 0.3)],
        Output::Led(Led::F) => &[(Nm620, 1.0), (Nm670, 0.2)],
        Output::Led(Led::G) => {
            &[(Nm410, 0.5), (Nm440, 0.6), (Nm470, 0.6), (Nm510, 0.7), (Nm550, 0.8), (Nm583, 0.8), (Nm620, 0.7), (Nm670, 0.4)]
        }
        Output::Led(Led::H) => &[(Nm583, 0.8), (Nm620, 0.6)],
        Output::Led(Led::I) => &[(Nm550, 1.0), (Nm583, 0.3)],
        Output::Uv => &[(Nm410, 0.5)],
        Output::Laser650 => &[(Nm620, 0.25), (Nm670, 0.8)],
        Output::Stir | Output::Heat => &[],
    }
}

/// Index of an output in [`Output::ALL`].
pub fn output_index(o: Output) -> usize {
    Output::ALL.iter().position(|x| *x == o).unwrap_or(0)
}

/// The simulated state of one reactor's vessel and electronics.
#[derive(Clone, Debug)]
pub struct ReactorState {
    /// True culture density (calibrated OD units).
    pub od: f64,
    /// Culture volume (ml).
    pub volume_ml: f64,
    /// Vial / culture temperature (°C), what the IR thermometer sees.
    pub temp_c: f64,
    /// Board temperature (°C), the internal MCP9808.
    pub board_c: f64,
    /// External MCP9808 temperature (°C).
    pub ext_c: f64,
    /// Ambient temperature (°C).
    pub ambient_c: f64,
    /// The heater's effective level in `[0, 1]`: the duty after the heater's
    /// lag (`heater_lag_s`).
    pub heater_eff: f64,
    /// Raw register value per output (`OFF` count for PWM, DAC code for the
    /// laser), indexed like [`Output::ALL`].
    pub raw: [u16; 13],
    /// Pump drive, indexed P1..P4.
    pub pumps: [PumpDrive; 4],
    /// Total time each pump has been driven (either direction), seconds.
    pub pump_on_s: [f64; 4],
    /// Factor on each pump's flow for its current run (jitter and drift).
    pub pump_factor: [f64; 4],
    /// This run's duration error (s), drawn when the pump starts. A positive
    /// error is settled as a slug of `flow * eps` when the run stops; a negative
    /// one is a dead time at the start of the run, during which the pump turns
    /// without moving liquid. Both make the run deliver `flow * (T + eps)`;
    /// neither ever moves liquid the wrong way.
    pump_run_eps: [f64; 4],
    /// What is left of a negative error's dead time (s).
    pump_dead_s: [f64; 4],
    /// Log of each pump's slow drift factor, and when it was last updated.
    pump_drift: [(f64, Option<MonoTime>); 4],
    /// Total volume (ml) that overflowed (spilled out of the vial).
    pub overflow_ml: f64,
    /// What the logs call this reactor.
    pub name: String,
    /// The stir bar is stuck: the stirrer runs, but the liquid stays still.
    pub stir_stuck: bool,
    /// The volume of the overflow going on (`None`: none).
    spilling: Option<f64>,
    last_update: MonoTime,
}

impl ReactorState {
    /// A reactor at rest at `now`.
    pub fn new(p: &PhysicsParams, od: f64, temp_c: Option<f64>, now: MonoTime) -> Self {
        let t = temp_c.unwrap_or(p.ambient_c);
        ReactorState {
            od,
            volume_ml: p.volume_ml,
            temp_c: t,
            board_c: p.ambient_c + p.board_coupling * (t - p.ambient_c),
            ext_c: p.ambient_c + p.ext_coupling * (t - p.ambient_c),
            ambient_c: p.ambient_c,
            heater_eff: 0.0,
            raw: [0; 13],
            pumps: [PumpDrive::Off; 4],
            pump_on_s: [0.0; 4],
            pump_factor: [1.0; 4],
            pump_run_eps: [0.0; 4],
            pump_dead_s: [0.0; 4],
            pump_drift: [(0.0, None); 4],
            overflow_ml: 0.0,
            name: String::new(),
            stir_stuck: false,
            spilling: None,
            last_update: now,
        }
    }

    /// Effective output level in `[0, 1]` (undoing the register quantisation
    /// and, for the laser, the `sf = 0.303` DAC scaling).
    pub fn level(&self, o: Output) -> f64 {
        let raw = self.raw[output_index(o)] as f64;
        match o {
            Output::Laser650 => (raw / (0.303 * 4095.9)).min(1.0),
            _ => raw / 4096.0,
        }
    }

    /// The bar turns fast enough for its vortex to reach the optics.
    pub fn vortex(&self, p: &PhysicsParams) -> bool {
        !self.stir_stuck && self.level(Output::Stir) > 0.0 && self.level(Output::Stir) >= p.vortex_level
    }

    /// Everything off (outputs 0, pumps off); the physics continues.
    pub fn switch_off(&mut self) {
        self.raw = [0; 13];
        self.pumps = [PumpDrive::Off; 4];
    }

    /// Stores a level as the chip would (legacy `setPWM` / DAC scaling).
    pub fn set_level(&mut self, o: Output, level: f64) {
        let level = level.clamp(0.0, 1.0);
        self.raw[output_index(o)] = match o {
            Output::Laser650 => (level * 0.303 * 4095.9) as u16,
            _ => (level * 4095.99) as u16,
        };
    }

    /// Sets a pump's drive (after `advance` to now). A run that starts draws
    /// its flow factor: the pump's slow drift times this run's scatter.
    pub fn set_pump(&mut self, p: &PhysicsParams, i: usize, drive: PumpDrive, rng: &mut Rng) {
        if drive != PumpDrive::Off && self.pumps[i] == PumpDrive::Off {
            let (mut log_drift, last) = self.pump_drift[i];
            if p.pump_flow_drift_rel > 0.0 {
                let r = match last {
                    // Stationary start.
                    None => 0.0,
                    Some(t) => {
                        let dt = self.last_update.saturating_duration_since(t).as_secs_f64();
                        (-dt / p.pump_flow_drift_tau_s.max(1.0)).exp()
                    }
                };
                log_drift = log_drift * r + rng.noise(p.pump_flow_drift_rel * (1.0 - r * r).sqrt());
            }
            self.pump_drift[i] = (log_drift, Some(self.last_update));
            self.pump_factor[i] = (log_drift + rng.noise(p.pump_flow_jitter_rel)).exp();
            self.pump_run_eps[i] = if p.pump_run_time_jitter_s > 0.0 { rng.noise(p.pump_run_time_jitter_s) } else { 0.0 };
            self.pump_dead_s[i] = (-self.pump_run_eps[i]).max(0.0);
        }
        if drive == PumpDrive::Off && self.pumps[i] != PumpDrive::Off {
            // The run ends: settle its duration error as a slug, positive or
            // negative, in the direction the pump was running.
            // What is left of a dead time the run was too short to use up is a
            // shortfall that nothing can settle: the run simply delivered less.
            let eps = std::mem::take(&mut self.pump_run_eps[i]) + std::mem::take(&mut self.pump_dead_s[i]);
            if eps > 0.0 {
                let sign = if self.pumps[i] == PumpDrive::Reverse { -1.0 } else { 1.0 };
                self.transfer(p, i, sign * p.pump_flow_ml_s[i] * self.pump_factor[i] * eps);
            }
        }
        self.pumps[i] = drive;
    }

    /// Moves `v` ml through pump `i` at once (negative: the other way), with the
    /// same effect on OD, volume and temperature as running it would have had.
    fn transfer(&mut self, p: &PhysicsParams, i: usize, v: f64) {
        let (mut add, mut rem) = (0.0, 0.0);
        match p.pump_roles[i] {
            PumpRole::Inflow => {
                if v > 0.0 { add = v } else { rem = -v }
            }
            PumpRole::Outflow => {
                // A waste pump never puts anything back into the vial: its line is a
                // standpipe into the culture and its other end sits above the liquid in
                // the waste container, so driving it backwards moves air. Nothing
                // reaches the vial, whatever the direction or the duration.
                if v > 0.0 {
                    rem = v
                }
            }
        }
        if add > 0.0 {
            let v1 = self.volume_ml + add;
            self.od *= self.volume_ml / v1;
            let medium = p.medium_c.unwrap_or(self.ambient_c);
            self.temp_c = (self.temp_c * self.volume_ml + medium * add) / v1;
            self.volume_ml = v1;
        }
        if rem > 0.0 {
            self.volume_ml = (self.volume_ml - rem).max(p.waste_level_ml.min(self.volume_ml)).max(0.0);
        }
    }

    /// Integrates the physics up to `now`.
    pub fn advance(&mut self, p: &PhysicsParams, now: MonoTime) {
        let total = now.saturating_duration_since(self.last_update).as_secs_f64();
        self.last_update = self.last_update.max(now);
        if total <= 0.0 {
            return;
        }
        let max_step = if self.pumps.iter().any(|d| *d != PumpDrive::Off) { 1.0 } else { 10.0 };
        let n = (total / max_step).ceil().max(1.0);
        let dt = total / n;
        for _ in 0..n as u64 {
            self.step(p, dt);
        }
    }

    fn step(&mut self, p: &PhysicsParams, dt: f64) {
        // --- fluidics ---
        let (mut add, mut rem) = (0.0, 0.0);
        for (i, d) in self.pumps.iter().enumerate() {
            let sign = match d {
                PumpDrive::Off => continue,
                PumpDrive::Forward => 1.0,
                PumpDrive::Reverse => -1.0,
            };
            self.pump_on_s[i] += dt;
            // A negative duration error is a dead time at the start of the run:
            // the pump turns without moving liquid.
            let dead = self.pump_dead_s[i].min(dt);
            self.pump_dead_s[i] -= dead;
            let moving = dt - dead;
            if moving <= 0.0 {
                continue;
            }
            let flow = sign * p.pump_flow_ml_s[i] * self.pump_factor[i] * moving / dt;
            match p.pump_roles[i] {
                PumpRole::Inflow => {
                    if flow > 0.0 { add += flow } else { rem -= flow }
                }
                PumpRole::Outflow => {
                    // Backwards it moves air, never waste: see the other outflow branch.
                    if flow > 0.0 { rem += flow }
                }
            }
        }
        // Whatever comes in first, so that a waste pump running at the same
        // time takes it away again.
        if add > 0.0 {
            let v1 = self.volume_ml + add * dt;
            self.od *= self.volume_ml / v1; // sterile medium dilutes the cells
            // ... and mixes in at its own temperature.
            let medium = p.medium_c.unwrap_or(self.ambient_c);
            self.temp_c = (self.temp_c * self.volume_ml + medium * add * dt) / v1;
            self.volume_ml = v1;
        }
        if rem > 0.0 {
            // The waste tube's end: removal stops there.
            self.volume_ml = (self.volume_ml - rem * dt).max(p.waste_level_ml.min(self.volume_ml)).max(0.0);
        }
        let spilt = self.volume_ml - p.capacity_ml;
        if spilt > 0.0 {
            self.volume_ml = p.capacity_ml;
            self.overflow_ml += spilt;
            match &mut self.spilling {
                Some(v) => *v += spilt,
                None => {
                    tracing::warn!(reactor = %self.name, capacity_ml = p.capacity_ml, "simulated reactor overflows");
                    self.spilling = Some(spilt);
                }
            }
        } else if let Some(v) = self.spilling.take() {
            tracing::warn!(reactor = %self.name, spilt_ml = v, total_ml = self.overflow_ml, "simulated reactor no longer overflows");
        }

        // --- growth (exact logistic step) ---
        let f_temp = (1.0 - ((self.temp_c - p.t_opt_c) / p.t_width_c).powi(2)).max(0.0);
        let f_stir = if p.stir_affects_growth && self.level(Output::Stir) <= 0.0 { p.no_stir_growth_factor } else { 1.0 };
        let mu = p.mu_max_per_h / 3600.0 * f_temp * f_stir;
        if self.od > 0.0 && mu > 0.0 {
            let k = p.carrying_capacity_od;
            self.od = k / (1.0 + (k / self.od - 1.0) * (-mu * dt).exp());
        }

        // --- heat ---
        let duty = self.level(Output::Heat);
        // The vial sees the heater's mean level over the step (exact for the
        // lag; the vial's own time constant is far longer than a step).
        let mean = if p.heater_lag_s > 0.0 {
            let decay = (-dt / p.heater_lag_s).exp();
            let mean = duty + (self.heater_eff - duty) * p.heater_lag_s / dt * (1.0 - decay);
            self.heater_eff = duty + (self.heater_eff - duty) * decay;
            mean
        } else {
            self.heater_eff = duty;
            duty
        };
        let t_inf = self.ambient_c + p.heater_max_rise_c * mean;
        self.temp_c = t_inf + (self.temp_c - t_inf) * (-dt / p.thermal_tau_s).exp();
        let board_target = self.ambient_c + p.board_coupling * (self.temp_c - self.ambient_c);
        self.board_c = board_target + (self.board_c - board_target) * (-dt / p.board_tau_s).exp();
        let ext_target = self.ambient_c + p.ext_coupling * (self.temp_c - self.ambient_c);
        self.ext_c = ext_target + (self.ext_c - ext_target) * (-dt / p.ext_tau_s).exp();
    }

    /// Noise-free expected counts for each band of `shot` with the current
    /// illumination (call after `advance`). Returns un-clamped floats.
    pub fn expected_counts(&self, p: &PhysicsParams, version: LedVersion, shot: &SpectrumShot) -> Vec<f64> {
        let gain_factor = 2f64.powi(shot.gain as i32 - 1);
        let int_factor = (shot.steps as f64 + 1.0) / 256.0;
        let scale = gain_factor * int_factor;
        let led_att = 10f64.powf(-0.8 * self.od) * if self.vortex(p) { 1.0 + p.vortex_led_gain } else { 1.0 };
        let laser_t = 10f64.powf(-p.laser_r(self.od));

        let mut bands = [0.0f64; 11]; // indexed like Band::ALL
        let idx = |b: Band| Band::ALL.iter().position(|x| *x == b).unwrap_or(0);
        for out in Output::ALL {
            let level = self.level(out);
            if level <= 0.0 {
                continue;
            }
            if let Output::Led(l) = out {
                if !led_populated(version, l) {
                    continue;
                }
            }
            let (full, att) = match out {
                Output::Laser650 => (p.od0_counts, laser_t),
                _ => (p.led_full_scale_counts, led_att),
            };
            let mut clear = 0.0;
            for (b, w) in emission(out) {
                let c = full * level * att * w;
                bands[idx(*b)] += c;
                clear += c;
            }
            if out == Output::Laser650 {
                bands[idx(Band::Clear)] += full * level * att;
                bands[idx(Band::Nir)] += 0.05 * full * level * att;
            } else {
                bands[idx(Band::Clear)] += 0.8 * clear;
                bands[idx(Band::Nir)] += 0.02 * clear;
            }
        }
        // Fluorescence (GFP-like): blue/UV excitation, green emission.
        let exc = self.level(Output::Led(Led::B)) * f64::from(led_populated(version, Led::B))
            + 0.6 * self.level(Output::Led(Led::A))
            + 0.6 * self.level(Output::Uv);
        if exc > 0.0 {
            let f = p.fluor_counts_per_od * self.od * exc;
            bands[idx(Band::Nm510)] += 0.6 * f;
            bands[idx(Band::Nm550)] += f;
            bands[idx(Band::Nm583)] += 0.3 * f;
            bands[idx(Band::Clear)] += 0.8 * 1.9 * f;
        }
        shot.bands
            .iter()
            .map(|b| if *b == Band::Dark { 0.0 } else { bands[idx(*b)] * scale })
            .collect()
    }

    /// One noisy, clamped reading for `expected`; the flag is "saturated".
    pub fn noisy_counts(p: &PhysicsParams, rng: &mut Rng, expected: &[f64]) -> (Vec<u16>, bool) {
        let mut sat = false;
        let v = expected
            .iter()
            .map(|e| {
                let mean = e + p.dark_counts;
                let sigma = (p.count_noise_abs.powi(2) + (p.count_noise_rel * mean).powi(2)).sqrt();
                let x = (mean + rng.noise(sigma)).round().clamp(0.0, 65535.0);
                if x >= 65535.0 {
                    sat = true;
                }
                x as u16
            })
            .collect();
        (v, sat)
    }
}

/// Convenience: the pump's index.
pub fn pump_index(p: PumpId) -> usize {
    p.number() as usize - 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use chibio_api::ids::Band;
    use std::time::Duration;

    fn t(s: u64) -> MonoTime {
        MonoTime::ZERO + Duration::from_secs(s)
    }

    #[test]
    fn calibration_roundtrip() {
        let p = PhysicsParams::default();
        for od in [0.0, 0.05, 0.3, 0.8, 1.5, 3.0] {
            let c = p.laser_counts(od, 1.0);
            let back = p.od_from_counts(c, p.od0_counts);
            assert!((back - od).abs() < 1e-9, "{od} -> {c} -> {back}");
        }
    }

    #[test]
    fn heater_warms_and_cools() {
        let p = PhysicsParams::default();
        let mut s = ReactorState::new(&p, 0.1, None, t(0));
        s.set_level(Output::Heat, 0.15);
        s.advance(&p, t(8 * 2200));
        // Steady state = 25 + 0.15*70 = 35.5 (8 time constants).
        assert!((s.temp_c - 35.5).abs() < 0.05, "{}", s.temp_c);
        assert!(s.board_c > 25.5 && s.board_c < s.temp_c);
        s.set_level(Output::Heat, 0.0);
        s.advance(&p, t(16 * 2200));
        assert!((s.temp_c - 25.0).abs() < 0.05);
    }

    #[test]
    fn heater_lags_the_duty() {
        let lagged = PhysicsParams::default();
        let prompt = PhysicsParams { heater_lag_s: 0.0, ..PhysicsParams::default() };
        let rise = |p: &PhysicsParams, secs: u64| {
            let mut s = ReactorState::new(p, 0.1, None, t(0));
            s.set_level(Output::Heat, 1.0);
            s.advance(p, t(secs));
            (s.temp_c - 25.0, s.heater_eff)
        };
        // 30 s at full duty: without the lag about 70/2200*30 = 0.95 K; with
        // a 30 s lag about e^-1 = 37 % of that.
        let (r0, h0) = rise(&prompt, 30);
        let (r1, h1) = rise(&lagged, 30);
        assert!((r0 - 0.95).abs() < 0.03, "{r0}");
        assert!(r1 > 0.30 * r0 && r1 < 0.45 * r0, "{r1} vs {r0}");
        assert!((h0 - 1.0).abs() < 1e-3, "{h0}");
        assert!((h1 - (1.0 - (-1.0f64).exp())).abs() < 0.01, "{h1}");
        // Long after, the lag no longer matters.
        let (r0, _) = rise(&prompt, 3000);
        let (r1, _) = rise(&lagged, 3000);
        assert!((r0 - r1).abs() < 0.03 * r0, "{r1} vs {r0}");
    }

    /// Volumes (ml) of `n` one-second runs of the medium pump, one per minute.
    fn run_volumes(p: &PhysicsParams, n: u64) -> Vec<f64> {
        let mut s = ReactorState::new(p, 0.5, None, t(0));
        let mut rng = crate::rng::Rng::new(3);
        (0..n)
            .map(|k| {
                s.advance(p, t(60 * k));
                let before = s.volume_ml + s.overflow_ml;
                s.set_pump(p, 0, PumpDrive::Forward, &mut rng);
                s.advance(p, t(60 * k + 1));
                s.set_pump(p, 0, PumpDrive::Off, &mut rng);
                let v = s.volume_ml + s.overflow_ml - before;
                s.volume_ml = p.volume_ml; // keep the level, so that nothing spills
                s.overflow_ml = 0.0;
                v
            })
            .collect()
    }

    #[test]
    fn pump_flow_scatters_and_drifts() {
        let exact = run_volumes(&PhysicsParams::default(), 5);
        assert!(exact.iter().all(|v| (v - 4.0).abs() < 1e-9), "{exact:?}");
        let jitter = PhysicsParams { pump_flow_jitter_rel: 0.2, ..PhysicsParams::default() };
        let v = run_volumes(&jitter, 400);
        let logs: Vec<f64> = v.iter().map(|x| (x / 4.0).ln()).collect();
        let mean = logs.iter().sum::<f64>() / logs.len() as f64;
        let sd = (logs.iter().map(|l| (l - mean).powi(2)).sum::<f64>() / logs.len() as f64).sqrt();
        assert!(mean.abs() < 0.04 && (sd - 0.2).abs() < 0.03, "mean {mean}, sd {sd}");
        // Drift alone: successive runs are alike, runs hours apart are not.
        let drift = PhysicsParams { pump_flow_drift_rel: 0.3, pump_flow_drift_tau_s: 3600.0, ..PhysicsParams::default() };
        let v = run_volumes(&drift, 600);
        let step: f64 = v.windows(2).map(|w| (w[1] / w[0]).ln().abs()).sum::<f64>() / 599.0;
        let spread = v.iter().map(|x| (x / 4.0).ln().abs()).fold(0.0, f64::max);
        assert!(step < 0.06 && spread > 0.2, "step {step}, spread {spread}");
    }

    #[test]
    fn inflow_mixes_in_at_the_medium_temperature() {
        let p = PhysicsParams { medium_c: Some(20.0), ..PhysicsParams::default() };
        let mut s = ReactorState::new(&p, 0.5, Some(37.0), t(0));
        // 1 s of medium: 4 ml at 20 C into 20 ml at 37 C.
        s.pumps = [PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off, PumpDrive::Off];
        s.advance(&p, t(1));
        let mixed = (37.0 * 20.0 + 20.0 * 4.0) / 24.0;
        assert!((s.temp_c - mixed).abs() < 0.02, "{} vs {mixed}", s.temp_c);
        // The waste pump takes culture out at its own temperature: no change.
        s.pumps = [PumpDrive::Off, PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off];
        let before = s.temp_c;
        s.advance(&p, t(2));
        assert!((s.temp_c - before).abs() < 0.02, "{} vs {before}", s.temp_c);
        // Without `medium_c` the medium is at the ambient temperature.
        let p = PhysicsParams::default();
        let mut s = ReactorState::new(&p, 0.5, Some(37.0), t(0));
        s.pumps = [PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off, PumpDrive::Off];
        s.advance(&p, t(1));
        let mixed = (37.0 * 20.0 + 25.0 * 4.0) / 24.0;
        assert!((s.temp_c - mixed).abs() < 0.02, "{} vs {mixed}", s.temp_c);
    }

    #[test]
    fn dilution_follows_flow() {
        let p = PhysicsParams::default();
        let mut s = ReactorState::new(&p, 1.0, None, t(0));
        s.od = 1.0;
        // Both pumps for 1 s: 4 ml in, culture replaced partially.
        s.pumps = [PumpDrive::Forward, PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off];
        s.advance(&p, t(1));
        assert!(s.od < 1.0 && s.od > 0.5, "{}", s.od);
        assert!((s.volume_ml - 20.0).abs() < 1e-9, "{}", s.volume_ml);
        assert_eq!(s.overflow_ml, 0.0);
    }

    // The waste line is a standpipe into the culture whose far end is above the liquid
    // in the waste container, so the hardware cannot put waste back however the pump is
    // driven. Reversing it moves air: the vial keeps its volume, its culture and its
    // temperature. Nothing in the tree drives a pump backwards, which is why this went
    // unnoticed once; the test is here so it cannot return.
    #[test]
    fn a_reversed_waste_pump_puts_nothing_back() {
        // Against an idle reactor, so that growth and the vial's own cooling -- which
        // happen either way -- are not mistaken for the pump doing something.
        let p = PhysicsParams { medium_c: Some(10.0), ..PhysicsParams::default() };
        let mut back = ReactorState::new(&p, 1.0, None, t(0));
        let mut idle = ReactorState::new(&p, 1.0, None, t(0));
        back.pumps = [PumpDrive::Off, PumpDrive::Reverse, PumpDrive::Off, PumpDrive::Off];
        back.advance(&p, t(5));
        idle.advance(&p, t(5));
        assert!((back.volume_ml - idle.volume_ml).abs() < 1e-9, "volume {}", back.volume_ml);
        assert!((back.od - idle.od).abs() < 1e-12, "od {} vs {}", back.od, idle.od);
        assert!((back.temp_c - idle.temp_c).abs() < 1e-12, "temp {} vs {}", back.temp_c, idle.temp_c);
        assert_eq!(back.overflow_ml, 0.0);
    }

    #[test]
    fn inflow_alone_fills_the_vial_and_then_overflows() {
        let p = PhysicsParams::default();
        let mut s = ReactorState::new(&p, 0.5, None, t(0));
        s.pumps = [PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off, PumpDrive::Off];
        s.advance(&p, t(1));
        assert!((s.volume_ml - 24.0).abs() < 1e-9, "{}", s.volume_ml);
        assert_eq!(s.overflow_ml, 0.0);
        s.advance(&p, t(3));
        assert!((s.volume_ml - 25.0).abs() < 1e-9, "{}", s.volume_ml);
        assert!((s.overflow_ml - 7.0).abs() < 1e-9, "{}", s.overflow_ml);
        // The waste pump alone takes it down to the tube's end, not below.
        s.pumps = [PumpDrive::Off, PumpDrive::Forward, PumpDrive::Off, PumpDrive::Off];
        s.advance(&p, t(10));
        assert!((s.volume_ml - 20.0).abs() < 1e-9, "{}", s.volume_ml);
        assert!((s.overflow_ml - 7.0).abs() < 1e-9);
    }

    #[test]
    fn spectrum_has_laser_in_clear_and_leds_by_version() {
        let p = PhysicsParams::default();
        let mut s = ReactorState::new(&p, 0.0, None, t(0));
        let shot = SpectrumShot { bands: vec![Band::Clear, Band::Nm583], gain: 1, steps: 255 };
        s.set_level(Output::Laser650, 1.0);
        let e = s.expected_counts(&p, LedVersion::V1, &shot);
        assert!((e[0] - p.od0_counts).abs() / p.od0_counts < 0.01, "{e:?}");
        // The LEDs only by their scatter: much weaker, read at a high gain.
        let shot = SpectrumShot { gain: 10, ..shot };
        s.switch_off();
        s.set_level(Output::Led(Led::G), 0.1);
        assert!(s.expected_counts(&p, LedVersion::V1, &shot)[1] > 1000.0);
        assert_eq!(s.expected_counts(&p, LedVersion::V2, &shot)[1], 0.0);
        s.switch_off();
        s.set_level(Output::Led(Led::H), 0.1);
        assert!(s.expected_counts(&p, LedVersion::V2, &shot)[1] > 1000.0);
        assert_eq!(s.expected_counts(&p, LedVersion::V1, &shot)[1], 0.0);
    }
}
