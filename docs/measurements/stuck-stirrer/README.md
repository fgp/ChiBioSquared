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

## Run 3: level sweep, water, 2026-12-14 (in progress)

* Experiment `2026-12-14T05-40-26_stir-sweep-15x11-water-2026-12-14`,
  [`stir_toggle.rhai`](stir_toggle.rhai) with `sweep` on: levels 0.05, 0.1,
  0.2 … 1.0 interleaved, 15 cycles per level (165 cycles). Each cycle: stir
  10 s, measure (4 readings, ~4.5 s, still stirring), stirrer off once the
  measurement is done, 5 s settle, measure, next cycle once that is done
  (~24.1 s per cycle). (Run 2, the same sweep with the old fixed 10 s/10 s
  timing, was stopped after ~2 min and is not used.)
* M0, M3, M4 from 05:40:27Z (14:40:27 JST) to about 15:47 JST; M7 from
  15:21:15 JST to about 16:27 JST. All vials water, full.

Observations by the user during the run:

* **M0 and M3:** the bars turn.
* **M4:** the bar did not turn (stuck). The user moved the reactor at about
  15:17–15:18 JST, which freed it. Its first stirred measurement after that
  (cycle 95, level 0.6, 15:18:26 JST) has an SD of 164, against 36–79 at all
  levels before. Moving it also shifted its mean raw OD in steps (21 150 →
  21 355 → 23 811 → 22 048 between 15:17 and 15:18:35). Its mean had already
  dropped from ~22 060 (run 1) to ~21 150 before 15:14. So M4 has a stuck
  phase (cycles 1–92) and a turning phase (cycles 95–165).
* **M7:** connected during the run (device `51211625181728357670`), its side
  plates moved aside so the liquid can be seen; room light therefore reaches
  the sensor. The user did not remove the other vials, so M7's stir bar may
  not be the same kind as theirs: treat M7's numbers with caution and don't
  pool them with M0, M3, M4.
* **M7, level 0.8: the vortex reaches into the laser path** (seen by the
  user, cycle 9, stirring 15:24:27–15:24:42 JST). The measurement shows it:
  stirred mean 19 166, readings 18 049 / 20 634 / 16 839 / 21 142 (SD 2059),
  against settled 25 088 (SD 296): −24 %. At 0.05–0.7, stirred and settled
  were alike in M7 (cycles 1–8). The user said "the level that just ran";
  from the timing and the data that is 0.8, not 0.9.
