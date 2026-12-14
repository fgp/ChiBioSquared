# Stuck stirrer: OD with the stirrer on and off

Question: does the OD reading differ between stirred and settled liquid, so
that a stuck stir bar shows up as "settled while it should be stirred"?

## How the OD is measured

* Legacy (`app.py`, `runExperiment`): stirrer off, 5 s settle, then 4 ×
  `MeasureOD` 0.25 s apart (laser 650 nm, AS7341 `CLEAR`, gain 1, 255
  steps, integration wait `(255+1)·2.8 ms + 0.2 s` = 0.92 s each). In an
  experiment legacy never measures with the stirrer on; only the manual
  "Measure OD" button does.
* Rewrite: `measure(#{ od: 4 })` is the same protocol. `std/od.rhai`
  measures only in `chemostat.settled`, 5 s after the stirrer stopped. The
  HAL does not touch the stirrer during a measurement.
* Measured on the device: 4 readings take **4.5 s** (`took`), so a reading
  every ~1.13 s.

## Run 1: water, 2026-12-14

* Script [`stir_toggle.rhai`](stir_toggle.rhai) on M0, M3, M4, through the
  stack (`chibioctl experiment create`, `join --script`, `activate`),
  experiment `2026-12-14T04-30-09_stir-toggle-water-2026-12-14`.
* All three vials: water, full, stir bar in. 15 cycles of 10 s at stirring
  level 0.5 (each start with the HAL's legacy spin-up) and 10 s still. OD
  measured 3 s into each phase (4 readings, 3.0–7.5 s into the phase).
* Data: [`stir-toggle-water-2026-12-14.csv`](stir-toggle-water-2026-12-14.csv)
  (raw readings r0–r3, their mean and standard deviation per measurement).

| Reactor | mean on | mean off | on − off | SD of the means (on / off) | SD within a measurement, median (on / off) |
|---|---|---|---|---|---|
| M0 | 22 022 | 22 122 | −100 (−0.5 %) | 292 / 663 | 192 / 66 |
| M3 | 14 785 | 14 648 | +137 (+0.9 %) | 1908 / 1860 (slow drift, see below) | 139 / 82 |
| M4 | 22 064 | 22 059 | +5 | 98 / 98 | 101 / 107 |

Findings:

1. **The mean raw OD does not differ** between stirred and settled water
   beyond the noise. The difference is not a usable signal, at least in
   water (nothing to keep suspended).
2. **The scatter within one measurement does**, on M0 and M3: stirred
   water gives readings that jump by several hundred counts from one
   reading to the next (the vortex or the bar moving through the beam);
   settled water gives smooth readings, often a slow monotonic drift (the
   liquid still coming to rest 3–7 s after the stop). Median SD of the 4
   readings is 2–3 × higher when stirred. A single 4-reading measurement does
   not separate the two reliably (the distributions overlap: on M0 the
   lowest "on" SDs are 42 and 54, both in the first two cycles), so a
   detector would need more readings per measurement or a few cycles.
3. **M4 shows no difference at all**: same mean, same scatter, and the same
   pattern of the 4 readings (first one higher) with the stirrer on and off.
   Either its water did not move (bar stuck or not turning) or its beam does
   not pass through the moving part of the liquid. Needs a look at the
   reactor.
4. M3 drifted slowly from 17 300 to 11 800 and back to 17 600 over the 5
   minutes, equally in both phases (bubbles on the vial wall?). That is
   common-mode and does not affect the within-measurement scatter.

Open: a run with more readings per measurement (8–16, which needs longer
phases), a run with a stir bar known to be stuck, and runs in medium and in
culture.
