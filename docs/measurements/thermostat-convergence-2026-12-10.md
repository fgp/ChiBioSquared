# Thermostat convergence on the device, cold start to 35 °C (2026-12-10)

Standard `std/thermostat.rhai` with the legacy PI gains on M0 and M2,
heating from room temperature to 35 °C.

## Setup
- The HAL's test safety profile (35 °C cap, 36 °C cut-off). Only
  `thermostat` active, target 35 °C, activated at t = 0. Both reactors
  stirred at 0.5 (with the legacy spin-up) throughout; no pumping.
- An independent cut-off (IR > 36 °C, missing or stale IR readings, a
  75-min cap) never triggered. The run ended once both reactors had been
  thermalized for 15 min (t = 2523 s).
- Every ~10 s per reactor a fresh `measure temps` and all variables were
  logged: `thermostat-convergence-2026-12-10-M0.csv` and `-M2.csv`.
  `ir_meas`, `internal_meas` and `external_meas` come from the fresh
  measurement (the `temp.*` columns repeat them); `heater.duty` is the duty
  the thermostat last commanded (every 30 s).

## Results

| | M0 | M2 |
|---|---|---|
| Start IR / internal (ambient) | 25.9 / 27.2 °C | 25.5 / 26.2 °C |
| External sensor | 39.6 °C (implausible, see notes) | 39.6 °C |
| Duty at 1.0 (saturated) until | 241 s | 271 s |
| IR ≥ 34.0 °C | 241 s (4.0 min) | 361 s (6.0 min) |
| IR ≥ 34.5 °C | 351 s (5.9 min) | 411 s (6.9 min) |
| IR ≥ 34.8 °C | 351 s (5.9 min) | 531 s (8.9 min) |
| IR stays within 35 ± 0.5 (10-s samples) | 1502 s (25 min), single-sample spikes up to 35.6 until then | 431 s (7.2 min) |
| `thermalized` true (the rule of that day: ±0.5 °C held 300 s, unfiltered) | 1111 s (18.5 min). Lost at 1292 s on a 35.61 °C reading, true again from 1622 s (27 min) | 871 s (14.5 min), stayed true |
| Max IR (overshoot) | 35.63 °C (single readings; the trend overshoot is ≈ 0.1–0.2 °C) | 35.29 °C (single reading) |
| Last 15 min: IR mean ± sd | 35.05 ± 0.16 °C | 35.00 ± 0.10 °C |
| Last 15 min: duty mean (range) | 0.121 (0.03–0.17) | 0.126 (0.07–0.18) |
| Oscillation | none. The duty jitter (sd ≈ 0.04) is IR noise × Kp, and IR − 35 changes sign about every 2–3 samples | none, same |

The steady duty keeps falling slowly, from 0.15 at 15 min to about 0.10–0.12
at 40 min, because the housing warms up (internal 26 → 32 °C).

M0's IR thermometer is noisier than M2's:
- jumps of ±1 °C between 30-s readings during the ramp;
- 0.6 °C spikes at steady state.

These spikes, not the controller, delay and reset M0's `thermalized`. At
1292 s a single 35.61 °C reading drove the duty to 0.

## Plant model and tuning assessment

The model is first order plus dead time (FOPDT): `τ dT/dt = K·u(t−θ) − (T − T_amb)`,
with T_amb fixed to the start IR. It was fitted by least squares to the whole
logged run, using the commanded duty as input.

| | K (°C/duty) | τ (s) | θ (s) | Fit RMS / max error |
|---|---|---|---|---|
| M2 | 69.8 | 2336 | 0–15 | 0.15 / 0.47 °C |
| M0 | 61.6 | 2111 | 0–15 | 0.49 / 2.4 °C (dominated by IR noise) |

Fit quality:
- The fit is good for M2.
- The dead time is small. With the 30-s control period (sample and hold),
  the effective delay is θ_eff ≈ 30 s.
- K/τ ≈ 0.030 °C/s per unit duty: on a 30-min horizon the plant behaves
  almost like an integrator.
- The model misses a slow second mode, the warming housing. Measured from
  the end state, K_ss = (35 − T_amb)/duty ≈ 75 °C per unit duty, and fits
  restricted to the first 10 min give a smaller K and τ.
- For tuning, the FOPDT is adequate: the integral term tracks the slow
  drift.

**Verdict: close to optimal.**
- The legacy gains (Kp 0.25, Ki 0.0005/s, τI = 500 s) are essentially the
  SIMC tuning with a moderate closed-loop time constant τc ≈ 90–100 s
  (≈ 3θ).
- A tighter SIMC tuning (τc = 30–60 s) would reach `thermalized` only about
  1–2.5 min earlier in simulation.
- It would also amplify the IR noise into the duty 1.5–2.5× (duty sd
  0.06–0.09 against 0.04), with higher duty peaks (0.3–0.4) and slightly
  more overshoot.
- That is a poor trade on M0's noisy sensor.

The legacy structure behaves like a PI with conditional integration:
- The integral is frozen, and P = 0.5e, while |e| ≥ 2 °C.
- P = 0.5e saturates at 1 there anyway.

This is a sensible anti-windup, and the run shows no integral-windup
overshoot.

There is no derivative term. One is not advisable: the IR noise, ±0.6 °C
spikes on M0, would dominate it. The MPC feed-forward (`2.5·(IR −
external)·pump1.rate`) was inactive here (pump1.rate = 0). It was not
assessed.
