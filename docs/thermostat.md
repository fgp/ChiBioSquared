# The thermostat

How `std/thermostat.rhai` regulates the culture temperature today, a model
of the vial fitted to recorded data, what pumped medium does to the
temperature, and a proposed controller that handles it better. The
script's interface (its variables, how other scripts use `thermalized`) is in
[controlscripts.md §10.2](controlscripts.md#102-thermostat).

Sections 2–6 are an analysis. **Nothing in them has been tried on the
device**: the proposed controller exists only as a simulation (section 5).

## 1. The current controller

A port of legacy `Thermostat()` (`app.py:839-915` on `legacy`), run every
30 s (legacy `cycleTime`). Each run reads the temperatures (`measure`) and,
when the reading arrives, does one control step on the IR temperature
`hw.temp.ir`, with error `e = target − IR`:

- **Inside a ±2 °C band** (`|e| < 2`): P = 0.25·e, and the integral grows by
  0.0005/s · 30 s · e = 0.015·e per run.
- **Outside the band:** P = 0.5·e, and the integral is frozen.
- **Integral:** reset to 0 on a set-point jump above 2 °C, otherwise clamped
  to [0, 1].
- **Duty** = P + I, clamped to [0, 1], written to `hw.heater.duty` (the HAL
  derives the heater's on/off flag from it).

`persist` holds the integral and the last target; `state` the bookkeeping of
the IR readings and of `thermalized`.

The band is legacy's way of avoiding wind-up overshoot on warm-up: it is a
crude form of conditional integration. The gains are slow by design. From a
cold start to 35 °C the temperature is within 0.5 °C after 6–7 minutes on the
device, and `thermalized` after about 12–13 minutes
([measurements/thermostat-convergence-2026-12-10.md](measurements/thermostat-convergence-2026-12-10.md)).
For warm-up that study found the legacy gains close to a standard (SIMC)
tuning: a tighter tuning would gain 1–2.5 minutes.

**`thermalized`** is true once the smoothed IR temperature (first-order filter,
time constant 120 s) was within 0.5 °C of the target for 3 readings in a
row. It then stays true, even if the temperature wanders off, until the
target changes, there was no usable reading for 300 s, or the script is
switched off. After a change of the target that leaves the temperature within
the tolerance, it stays true. These are constants of the script.

| Deviation from legacy | Reason |
|---|---|
| The on/off switch (`Thermostat.ON`) is the activation; a deactivated script's heater goes to 0 | script system; replaces the legacy thread hand-over |
| No feed-forward for the cooling by incoming medium (legacy: `2.5·(IR − external)·pump1.target`, only with OD regulation on) | it uses the external temperature, which is not reliable (sections 2.4, 3.3) |
| Without a usable IR reading (no answer, a reading that fails or does not arrive within the period, or a glitch the HAL replaced by the previous value) the duty is the integral alone, lowered by 0.02 per run (0 within 50 runs, 25 min); no P. Logged at the first such run and when the duty reaches 0 | legacy regulated on the stale value and exited the whole program after 10 bus errors; here faults are handled by the HAL and the controller degrades in the safe direction |
| Targets up to 65 °C (legacy: 50 °C) | what we think the device can handle |
| `thermalized` and its filter | new; the OD calibration waits for it |
| The period is a constant; the duty is the only output | the HAL derives the heater's on/off from the duty |

## 2. A model of the vial

### 2.1 The model

Three effects matter on the time scales of the thermostat (minutes): the
heater warms the vial with a lag, the vial loses heat to its surroundings,
and medium pumped in cools it.

```
dH/dt = (u − H) / τ_h                         heater, lagged duty H
dT/dt = a·H − (T − T_amb)/τ_loss − b·q        culture temperature T
```

`u` is the commanded duty, `q` the medium inflow in ml/min. A dose is spread
over 20 s, the time the culture takes to mix it (which reproduces the
sawtooth within a dosing minute, section 3.1). In steady state without inflow
the duty is `u₀ = (T − T_amb)/(a·τ_loss)`; with inflow `q` it needs `b/a`
more per ml/min.

| Parameter | Value | From |
|---|---|---|
| heater gain `a` | 0.035 °C/s per unit duty (dosing fit); 0.029 (warm-up of M2, 2026-12-10) | fit of the dosing trains of 2026-12-18 on M0; the 2026-12-10 FOPDT fits gave K/τ ≈ 0.030 |
| heater lag `τ_h` | 30 s (M0), 10 s (M3) | fits of the dosing trains; 2026-12-10: dead time 0–15 s |
| loss time constant `τ_loss` | about 2300 s | 2026-12-10 FOPDT fits (2111–2336 s); hardly matters for dosing |
| inflow `b/a` | 0.20 duty per ml/min delivered (M0), 0.22 (M3) | fits of the dosing trains; recorded duty steps 0.23–0.24 per ml/min |
| IR noise | sd 0.10–0.13 °C per reading, plus rare ±1 °C jumps | section 2.3 |

The fits are least-squares fits of the closed loop (the model plus the exact
controller of section 1) to the train-averaged IR temperature. A regression of
the raw readings is useless here: in closed loop the duty follows the noise,
and such fits gave heater gains anywhere from −1 to 2. The doses are the
clean excitation: the turbidostat sets them from the OD, not from the
temperature.

### 2.2 How well it fits

Replaying the recorded doses of 2026-12-18 through the model and today's
controller reproduces the recorded IR temperature to 0.20 °C rms on M0 and
0.28 °C on M3 (60-s means, bias −0.04/−0.05 °C), and the duty to 0.06–0.07:

![Dosing: recorded vs model](figures/thermostat-dosing-model-vs-recorded.svg)

With the heater gain of the warm-up (0.029) the model also reproduces the
warm-up of M2 on 2026-12-10: duty saturated until 299 s (recorded 271 s),
within 0.5 °C from 427 s (recorded 431 s):

![Warm-up: recorded vs model](figures/thermostat-warmup.svg)

The model misses a slow second mode (the housing warms over hours) and the
fast sawtooth within each dosing minute is only roughly right. Neither
changes the comparisons below.

### 2.3 IR noise

From differences of consecutive 10-s readings while nothing was pumped
(9000–16000 s, 2026-12-18):

| Reactor | sd, robust (from the median) | sd, plain | steps > 0.6 °C |
|---|---|---|---|
| M0 | 0.105 °C | 0.136 °C | 0.3 % |
| M3 | 0.105 °C | 0.166 °C | 1.0 % |
| M4 | 0.105 °C | 0.249 °C | 0.9 % |
| M7 | 0.126 °C | 0.192 °C | 0.8 % |

The Gaussian core is the same on all reactors; they differ in rare jumps.
The noisy thermometer of 2026-12-10 (then in slot M0, now in M4) has the
heaviest tail: on 2026-12-10 it showed ±1 °C single-reading jumps during the
ramp and about 0.6 °C spikes at steady state. The HAL's only IR glitch rule is
legacy's (a raw value above 100 °C, `crates/chibio-hal-core/src/interlock.rs`),
so such readings reach the controller as good ones. `thermalized` is judged on
a smoothed temperature; the control step uses the single reading. Whether
the jumps come from that reactor's sensor hardware is not known.

### 2.4 The external thermometer is unreliable

`hw.temp.external` cannot stand in for the room or the medium. It is one
sensor for all reactors, the MCP9808 at 0x1b on the control board, next to
the BeagleBone (inferred from the published board files, [hal.md](hal.md)
1.2), and reads well above the room: 39.6–40.1 °C on 2026-12-10 (room about
26 °C), 37.0–37.8 °C on 2026-12-18. The driver decodes it exactly as legacy
does (`crates/chibio-hal/src/drivers/mcp9808.rs`, `app.py:1738-1742`), so
legacy would show the same values. Nothing in this document uses it.

### 2.5 The simulator's vial does not match

The simulator's thermal model (`crates/chibio-sim/src/physics.rs`:
`heater_max_rise_c` 25 °C, `thermal_tau_s` 300 s) needs a duty of 0.4 to hold
35 °C at 25 °C ambient; the device needs about 0.13 (about 70 °C per unit
duty, τ ≈ 2300 s, section 2.1). So the simulated thermostat leaves a larger P
offset and its time course does not match the device. Its gain should be
about 65–75 °C per unit duty with a matching time constant, and it has no
heater lag and no cooling by medium. The simulations in this document use
their own model (section 2.1), not the simulator.

## 3. Medium inflow

### 3.1 What a dose does

In the experiment of 2026-12-18 only M0 (10 dosing trains, 131 doses) and M3
(3 trains, 56 doses) pumped medium; M4 and M7 never did and held 37.0 ±
0.1 °C at duty 0.18–0.20. The turbidostat with zigzag doses in trains: about
one dose a minute for 7–27 minutes, then 10–20 minutes nothing.

| Reactor | delivered | dip (60-s mean) | extra duty during the train | overshoot after it |
|---|---|---|---|---|
| M0, 6 trains | 1.58 ml/min | −1.3 to −1.6 °C | +0.35 to +0.42 | +0.6 to +1.1 °C |
| M0, 2 trains | 1.0–1.1 ml/min | −0.8 to −1.1 °C | +0.12 to +0.27 | +0.9 to +1.1 °C |
| M3, 3 trains | 1.05 ml/min | −0.9 °C | +0.23 to +0.27 | +0.6 to +1.0 °C |

Delivered volumes are pump-1 run time × 1.05 ml/s, the throughput measured on
M0 (commit b7e905d); the same is assumed for M3.

Averaged over M0's trains: −0.5 °C one minute after the first dose, −1.1 °C
after 2–3 minutes, still −0.5 °C after 10 minutes; the duty rises from 0.17
to 0.50. After the last dose: +0.9 °C after 4 minutes, back to target after
about 12. Within each dosing minute there is an extra sawtooth of about
±0.2 °C (lowest about 20 s after the dose). The extra duty scales linearly
with the dose: 0.23–0.24 per ml/min on both reactors. Pump 4 (4 → 10 s per
cycle) had no visible effect on the heater.

### 3.2 Why

To deliver +0.35 duty with P = 0.25·e alone, the error must be 1.4 °C. The
integral grows by 0.015 per run per °C, so it needs about 20 minutes to take
over, and most trains are shorter. When the doses stop, the integral it has
built up (about +0.25) is surplus and unwinds just as slowly: the overshoot.

### 3.3 Legacy's feed-forward

Legacy added `2.5·(IR − external)·pump1.target` (`pump1.target` = run-time
fraction of the 63-s cycle) while OD regulation was on. The external
thermometer sits on the control board next to the BeagleBone and reads
37–40 °C (section 2.4), so on this hardware the term is
about 0 (2026-12-18: external 37–38 °C) or negative (2026-12-10: 40 °C). Even
with a true medium temperature of 22 °C its gain would be 2.5 × 15 °C / 63 s
≈ 0.6 per second of run time per minute, about 2.5× the 0.21 that this pump
needs. The rewrite dropped it; it is the structure the proposal brings back.

## 4. The proposed controller

Three changes. Without pumping, only the first two act.

1. **Anti-windup instead of the band.** One P gain everywhere. The integral
   (and `G`, below) is not changed in a run where the duty is saturated in
   the direction of the error (at 1 with `e > 0`, at 0 with `e < 0`), and it
   stays clamped to [0, 1]. The reset on set-point jumps above 2 °C stays.
2. **Retuned gains:** P = 0.5·e, I = 0.001/s, a run every 10 s (today 0.25,
   0.0005/s, 30 s).
3. **Learned feed-forward for the medium.** On the chemostat's
   `chemostat.pumping` event the thermostat takes this cycle's pump-1 run time
   per minute, `q` (s/min; from `chemostat.pump1_rate` / `chemostat.flow`).
   For the next 60 s the duty gets an extra `G·q`. While `q > 0`, the integral
   increment of each run goes to `G` (as `0.001·Δt·e / q`) instead of to `I`.
   `G` is clamped to [0, 0.6].

```
every 10 s, with a usable reading:
    e = target − IR
    q = pump-1 run time per minute of the current cycle (0 if none within 60 s)
    if not saturated in the direction of e:
        if q > 0:  G = clamp(G + 0.001·10·e / q, 0, 0.6)
        else:      I = clamp(I + 0.001·10·e, 0, 1)
    duty = clamp(0.5·e + I + G·q, 0, 1)
```

Why each part:

- **The feed-forward.** The pump event announces the disturbance exactly and
  without noise, before the temperature moves. Feedback only sees it after
  the culture has cooled, through a noisy sensor and a heater that takes
  about 30 s to act.
- **`G` as an integral.** No temperature needs to be known. `G` absorbs the
  medium temperature, the pump's throughput and the share of each dose that
  the waste line removes at once. When the doses stop, `G·q` drops out at
  once instead of unwinding slowly. Without pumping, `G` is never touched.
- **`q` as run time, not ml.** Then `G` does not depend on `chemostat.flow`,
  which is often wrong: legacy's 4 ml/s against the 1.05 ml/s actually
  moved on M0.
- **For one cycle.** The heat a dose takes away is fixed, so its compensation
  is too. Keeping it longer (70 s) raised M0's highest temperature from
  +0.54 to +0.62 °C in the simulation; front-loading it (twice as much for 30 s) cut
  the overshoot a little but doubled the duty noise.
- **P 0.5, not more.** The loop's delays limit the gain, not the IR noise.
  With a heater lag of 30–60 s and a dead time of 10–20 s (sample and hold,
  measurement), the phase margin is:

  | Dead time / heater lag | P 0.25 | P 0.5 | P 0.75 | P 1.0 | P 1.5 |
  |---|---|---|---|---|---|
  | 10 s / 30 s | 46° | 48° | 41° | 33° | 21° |
  | 10 s / 60 s | 33° | 34° | 28° | 23° | 14° |
  | 20 s / 30 s | 41° | 39° | 28° | 18° | 1° |
  | 20 s / 60 s | 28° | 27° | 18° | 11° | −1° |

  P 0.5 keeps about 27–48° over that range; P 0.75–1 falls below 30° in
  most of it. The noise core (0.1 °C) is the same on every reactor, so a gain
  set from a learned noise level would not differ much between reactors.
  The rare ±1 °C jumps matter more: with P 0.5 one jump moves the duty by 0.5
  for one 10-s run. A median of the last three readings would remove them,
  at the cost of about 10 s more delay.
- **A run every 10 s.** It shortens the sample-and-hold delay from 15 to 5 s.
  The IR is already read every 10 s by the other scripts' measurements.

Everything else stays: the blind mode without a usable reading,
`thermalized`, the targets up to 65 °C.

## 5. Simulated results

The simulations replay the recorded doses of 2026-12-18 through the model of
section 2: M0 from 15000 s (before its first dose at 16753 s), M3 from 23000
s, until 29820 s. IR noise is 0.15 °C (Gaussian); results are averaged over
3 noise seeds. "rms" is the culture's true temperature against the target;
"60-s extremes" the lowest and highest 60-s mean; "duty noise" the sd of the
duty around its 10-minute mean, the IR noise passed through P. In the rows
marked "learned", `G` starts at 0 and learns from the first train on.

**M0** (1.58 ml/min in most trains):

| Controller | rms °C | 60-s extremes °C | extremes (1 s) °C | duty noise |
|---|---|---|---|---|
| today (legacy gains, band) | 0.52 | −0.90 / +1.01 | −1.13 / +1.03 | 0.079 |
| retune + anti-windup, no feed-forward | 0.30 | −0.58 / +0.61 | −0.83 / +0.63 | 0.122 |
| legacy gains + learned feed-forward | 0.28 | −0.84 / +0.64 | −1.04 / +0.75 | 0.130 |
| **proposed:** retune + learned feed-forward | **0.18** | **−0.55 / +0.43** | −0.75 / +0.54 | 0.151 |
| proposed, `G` already learned | 0.17 | −0.37 / +0.43 | −0.66 / +0.55 | 0.153 |

**M3** (1.05 ml/min):

| Controller | rms °C | 60-s extremes °C | extremes (1 s) °C | duty noise |
|---|---|---|---|---|
| today (legacy gains, band) | 0.36 | −0.70 / +0.67 | −0.85 / +0.68 | 0.055 |
| retune + anti-windup, no feed-forward | 0.20 | −0.46 / +0.37 | −0.62 / +0.39 | 0.095 |
| legacy gains + learned feed-forward | 0.20 | −0.66 / +0.30 | −0.81 / +0.34 | 0.071 |
| **proposed:** retune + learned feed-forward | **0.13** | **−0.46 / +0.25** | −0.62 / +0.30 | 0.104 |
| proposed, `G` already learned | 0.10 | −0.27 / +0.27 | −0.43 / +0.31 | 0.107 |

The proposed controller cuts the rms error by about two thirds. What
remains is mostly the sawtooth within each dosing minute (a dose cools the
culture within about 20 s, faster than the heater can follow) and the first
train before `G` has learned. Both parts help on their own and add up.

![Zigzag dosing: today vs proposed, simulated](figures/thermostat-zigzag-simulated.svg)

`G` reaches its value (0.21–0.23 duty per s/min, the fitted 0.21) within the
first two trains, also when the dose size changes:

![Learning G, simulated](figures/thermostat-feedforward-learning.svg)

**Warm-up** from 25.5 °C to 35 °C (model, heater gain 0.029; 0.035 in
brackets):

| Controller | overshoot | within ±0.5 °C from | within ±0.2 °C from |
|---|---|---|---|
| today | +0.08 °C (+0.08) | 427 s (327 s) | 515 s (514 s) |
| proposed | +0.14 °C (+0.29) | 366 s (306 s) | 388 s (429 s) |

Anti-windup alone, with the legacy gains, would overshoot by +0.42 °C: at
P 0.25 the heater is saturated only while the error is above about 4 °C, so
the integral starts early. At P 0.5 the saturated zone reaches down to about
2 °C, and conditional integration suffices.

**Robustness** (M0, model parameters changed; rms / 60-s extremes):

| Change | today | proposed |
|---|---|---|
| heater lag 60 s | 0.59 / −1.09 +1.19 | 0.25 / −0.66 +0.76 |
| heater gain 0.029 | 0.51 / −0.85 +0.93 | 0.16 / −0.53 +0.36 |
| inflow 1.5× | 0.78 / −1.33 +1.45 | 0.27 / −0.81 +0.73 |
| IR noise 0.25 °C | 0.53 / −0.95 +1.09 | 0.19 / −0.58 +0.45 |

If the pump runs dry (an empty medium bottle), `G` decays back to 0 within
about three trains, with one overshoot of about +0.35 °C (simplified model).
A fixed feed-forward gain, set too high, would instead keep heating: at
twice the right gain +1.8 °C after every train.

## 6. Alternatives that were considered

| Idea | Result (simulated) | Verdict |
|---|---|---|
| A D term | Without noise, D 0.5–1 (duty per °C/min) lowers the extremes from ±0.95 to about ±0.55–0.65 °C. With 0.15 °C IR noise it barely helps (smoothed: ±0.8), makes the duty noise 3–6× larger, and adds nothing on top of the feed-forward. The overshoot is wind-up, not missing damping. | no |
| Freeze the integral while dosing | Dip −1.2 °C, overshoot +0.2 °C; with 5 more minutes frozen −1.3 / 0 °C | worse |
| Schedule doses relative to the thermostat runs | Touches only the ±0.2 °C sawtooth | not worth it |
| Estimate the medium temperature from the dips, then use legacy's term | Not separable from the heater power and the share of each dose the waste line removes. What can be learned is the gain itself, which is `G` | `G` instead |
| A fixed feed-forward gain | As good as `G` when right; ±0.5 °C at half the gain; +1.8 °C overshoot at twice the gain when the pump delivers nothing | `G` instead |
| Much higher gains (P 1–1.5) | Extremes ±0.4 °C, but duty noise 0.2–0.3 and a phase margin of 0–33° (section 4) | no |
| Learn all gains, or the whole transfer function, online | In closed loop the duty follows the noise, so the heater gain is not identifiable without an injected test signal; an estimator drifts in quiet periods and can detune the loop (a safety issue with a heater). The plant is described by a handful of near-constant numbers | no |
| Learn the IR noise level and set P from it | The noise core is about 0.1 °C on all reactors; the delays limit P anyway | no; filter the jumps instead |
| Measure the heater gain at each warm-up | Every warm-up is a free step test (duty at 1 for 4–5 min) | possible later, within bounds |

## 7. Open points

- **Not tried on the device.** All numbers are a model fitted to one
  experiment (2 reactors with doses) and one warm-up. A device trial counts
  as new heating code: the 1-second rule of the device rules applies until
  regulation is shown, and it needs its own plan and the user's go.
- **Departure from legacy.** Without pumping, the proposed controller still
  differs from legacy (one P gain, faster integral, 10-s period); with
  pumping it restores legacy's feed-forward structure with a learned gain.
  This needs the user's decision (CLAUDE.md: keep legacy behaviour unless
  decided otherwise).
- **The `q` signal.** The thermostat would read `chemostat.pump1_rate` and
  `chemostat.flow` at `chemostat.pumping`, or better, the chemostat would
  pass the run time with the event. With a chemostat cycle above 1 minute,
  `q` is the run time divided by the cycle, held for the whole cycle. Without
  a chemostat there is no feed-forward.
- **Keeping `G`.** In `persist`, so a restart keeps it. Whether a new
  experiment should start from the last one's value is open.
- **IR jumps.** Whether to filter them (median of 3), and whether that belongs
  in the HAL's glitch filter rather than in the script; whether they come from
  one reactor's sensor hardware (section 2.3).
- **The simulator's vial** (section 2.5): its heater gain, time constant,
  heater lag and the cooling by medium should match section 2.1, so that the
  thermostat can be tested in simulation.
- **Bus load.** A run every 10 s reads the temperatures 3× as often. The
  other scripts read them about every 10 s already; the thermostat could use
  those readings instead of starting its own.
- **M3's fit is weaker** (3 trains). The model underpredicts M3's recorded
  dip (−0.62 vs −0.9 °C in the replay's train averages).

## Reproducing the numbers

The scripts are in [figures/src/thermostat](figures/src/thermostat/) (Python 3,
standard library only). They need a copy of the experiment's database,
`experiments/2026-12-18T05-55-18_.../experiment.sqlite`, which is not in the
repository:

```bash
THERMO_DB=/path/to/experiment.sqlite python3 docs/figures/src/thermostat/figs.py
THERMO_DB=/path/to/experiment.sqlite python3 docs/figures/src/thermostat/tables.py
```

`figs.py` writes the figures into `docs/figures/`; `tables.py` prints the
tables of sections 2.3, 4 and 5. The numbers of section 3 and the
alternatives in section 6 come from the same model in exploratory runs. The
D-term and pump-dry numbers come from a simplified version: doses smeared over
the minute, no loss term.
