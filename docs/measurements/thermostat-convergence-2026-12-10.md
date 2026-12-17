# Thermostat convergence on the device, cold start to 35 °C (2026-12-10)

> **Historical record** of a measurement on 2026-12-10, against the code of that
> day; names, paths and commands in it may no longer exist.

Standard `std/thermostat.rhai` with the legacy PI gains on M0 and M2,
heating from room temperature to 35 °C.

## Setup
- Software: `rust` at 95b4edb, built with `deploy/build.sh --workspace --exclude chibio-web`.
  Ran from `/root/chibio/dev/rust-thermo-measure/` as an ad-hoc supervisor stack.
  The HAL used the test safety profile (35 °C cap, 36 °C cut-off).
- Experiment `thermostat-convergence-35C`. Both reactors were joined with only
  `thermostat` (`--script thermostat=lib:std/thermostat.rhai`). Then
  `thermostat.target = 35` was set and the thermostat activated at
  00:32:04 JST (t = 0).
- Both reactors stirred at 0.5 (with the legacy spin-up) for the whole run,
  through `reactor <dev> set stir.level 0.5 --hold`.
- Logging and an independent cut-off ran on the device. Every ~10 s, per
  reactor, the logger took a fresh `measure temps` and read all variables.
  The cut-off triggered on IR > 36 °C, a missing IR reading in 3 polls in a
  row, `temp.ir` older than 60 s, a 75-min cap, or a 09:20 JST deadline. It
  never triggered. The run ended normally once both reactors had been
  thermalized for 15 min (t = 2523 s).
- Files: `thermostat-convergence-2026-12-10-M0.csv` and `-M2.csv`.
  - `ir_meas`, `internal_meas` and `external_meas` come from the fresh
    measurement.
  - The `temp.*` columns repeat them: `measure temps` updates those
    variables.
  - `heater.duty` is the duty the thermostat last commanded. It is updated
    every 30 s.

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
| `thermalized` true | 1111 s (18.5 min). Lost at 1292 s on a 35.61 °C reading, true again from 1622 s (27 min) | 871 s (14.5 min), stayed true |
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

### Comparison with the simulator
| | Simulator | M0 | M2 |
|---|---|---|---|
| IR at 10 min | 34.4 °C | ≈ 34.5 °C | ≈ 34.8 °C |
| IR at 20 min | 34.8 °C | ≈ 35.0 °C | ≈ 35.0 °C |
| IR at 35 min | ≈ 35.0 °C | 35.0 °C | 35.0 °C |
| `thermalized` | ≈ 20 min | 18.5 min (stable from 27 min) | 14.5 min |
| Steady duty | ≈ 0.4 | ≈ 0.12–0.15 | ≈ 0.13–0.15 |

The device converges faster than the simulator predicts:
- The real heater is about 2.5–3× stronger than in the simulator: a duty of
  about 0.13 holds 35 °C, against 0.4 in the simulator.
- The P term therefore leaves only about 0.5 °C of offset, instead of 1.6 °C.

The simulator's heater gain should be about K ≈ 65–75 °C per unit duty (see
below) if it is to match this hardware.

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

SIMC rules for a near-integrating plant: `Kc = 1/(k′(τc+θ))`, `τI = 4(τc+θ)`,
with `k′ = K/τ` = 0.030 and θ = 30 s:

| Tuning | Kp | Ki (1/s) | τI |
|---|---|---|---|
| Legacy | 0.25 | 0.00050 | 500 s |
| SIMC τc = 30 s (tight) | 0.56 | 0.0023 | 240 s |
| SIMC τc = 60 s | 0.37 | 0.0010 | 360 s |
| SIMC τc = 90 s | 0.28 | 0.00058 | 480 s |
| SIMC τc = 150 s | 0.19 | 0.00026 | 720 s |

Simulated on the M2 model:
- the thermostat's 30-s discrete loop;
- duty limited to [0, 1] (HAL test profile `max_heater_duty` = 1.0);
- the same `thermalized` rule (±0.5 °C for 300 s);
- with and without Gaussian IR noise of sd 0.15 °C (20 seeds, medians).

| Tuning | `thermalized`, no noise | `thermalized`, noise | Max IR (noise) | Peak duty after 10 min (noise) | Steady duty sd (noise) |
|---|---|---|---|---|---|
| Legacy | 12.5 min | 13.5 min | 35.13 | 0.25 | 0.040 |
| SIMC τc = 30 s | 11.0 | 11.0 | 35.32 | 0.39 | 0.094 |
| SIMC τc = 60 s | 11.0 | 11.5 | 35.21 | 0.30 | 0.061 |
| SIMC τc = 90 s | 12.0 | 12.0 | 35.21 | 0.26 | 0.045 |
| SIMC τc = 150 s | 13.5 | 13.5 | 35.27 | 0.22 | 0.029 |

The M0 model gives the same picture, about 0.5 min slower throughout.

Two things bound the time to `thermalized` from below, whatever the tuning:
- about 4–4.5 min at full duty (saturation);
- the 5-min hold.

Together these make about 10 min.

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

**Recommendation (not implemented):**
- Keep the legacy gains.
- If faster convergence is ever wanted, SIMC τc = 60 s (Kp ≈ 0.37, Ki ≈
  0.0010/s) is the most that is reasonable. It saves about 1.5 min to
  `thermalized`, at about 1.5× the duty noise.
- A larger gain in practice would come from making `thermalized` robust to
  single outlier IR readings (e.g. 2 consecutive out-of-band readings before
  resetting the hold). On M0 that alone would have given `thermalized` at
  18.5 min instead of 27 min.

## Notes
- External temperature read 39.6–40.1 °C on both reactors throughout, which
  is implausible for ambient. It affects only the MPC term, which is
  inactive without pumping.
- Analysis scripts (not committed): FOPDT fit, SIMC and the closed-loop
  simulation, in Python (numpy/scipy). They can be reproduced from the CSVs.
