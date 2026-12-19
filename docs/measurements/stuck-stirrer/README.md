# Stuck stirrer: OD with the stirrer on and off

Question: does the OD reading differ between stirred and settled liquid, so
that a stuck stir bar shows up as "settled while it should be stirred"?


**The reactor that sticks:** M4, device ID `49163623021729157794` (slot M4
since 2026-12-10, before that M0). Every stuck bar in these runs except
a few single still phases on M3 and M7 was on this reactor.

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

## Run 3: level sweep, water, 2026-12-14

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

### Results, M0, M3, M4

Data: [`stir-sweep-water-2026-12-14.csv`](stir-sweep-water-2026-12-14.csv)
(all 165 cycles of M0, M3, M4; M7 follows separately). All measurements
took 4.53–4.72 s; no script errors. "SD" is the standard deviation of the 4
readings of one measurement, in raw counts; medians over the cycles.

| Level | M0 SD stirred / settled | M3 SD stirred / settled | M4 stuck (c ≤ 92) | M4 free (c ≥ 95) |
|---|---|---|---|---|
| 0.05 | 95 / 89 | 66 / 69 | 81 / 71 | 40 / 44 |
| 0.1 | 71 / 84 | 75 / 51 | 71 / 51 | 53 / 70 |
| 0.2 | 81 / 91 | 56 / 68 | 86 / 83 | 55 / 69 |
| 0.3 | 65 / 60 | 41 / 74 | 74 / 71 | 81 / 80 |
| 0.4 | 68 / 107 | 74 / 95 | 93 / 76 | 201 / 45 |
| 0.5 | 101 / 90 | 141 / 97 | 87 / 86 | 368 / 37 |
| 0.6 | 100 / 71 | 253 / 38 | 83 / 83 | 403 / 65 |
| 0.7 | 120 / 76 | 163 / 100 | 67 / 74 | 668 / 62 |
| 0.8 | 58 / 55 | 148 / 42 | 87 / 77 | 32 / 69 |
| 0.9 | 56 / 91 | 26 / 37 | 75 / 75 | 28 / 55 |
| 1.0 | 59 / 76 | 15 / 52 | 67 / 72 | 30 / 45 |

How often one stirred measurement has an SD above 200 (a stuck bar never
did: 0 of 92 stuck M4 measurements at any level; its maximum was 177):

| Level | M0 | M3 | M4 free |
|---|---|---|---|
| 0.5 | 4/15 | 3/15 | 4/6 |
| 0.6 | 7/15 | 10/15 | 6/7 |
| 0.7 | 4/15 | 7/15 | 7/7 |

Findings:

1. **A turning bar makes the stirred readings scatter, but only in a band
   of levels, about 0.4–0.7** (0.6 is the best single level on all three).
   Below 0.4 the vortex does not reach the beam (M7 shows the same, with
   the band starting higher, at 0.8). At 0.8–1.0 the stirred readings are
   *smoother* than the settled ones, on M0, M3 and free M4: either the bar
   loses the magnet at high speed, or the vortex becomes steady. Not seen
   directly.
2. **A stuck bar gives no scatter at any level**: stirred and settled are
   alike, SD 36–177.
3. **One measurement is not enough.** At 0.6, a turning bar exceeds SD 200
   in 47 % (M0), 67 % (M3) and 86 % (M4) of the measurements. A detector
   needs several: if the checks are independent, "no exceedance in 5
   checks" misses a turning bar on M0 with probability 0.53^5 ≈ 4 %, in 8
   checks ≈ 0.6 % (a false "stuck" alarm). More readings per measurement
   may separate better; not tested.
4. **The mean is not a usable signal.** Stirred minus settled is within
   ±0.7 % at most levels, with changing sign; only free M4 at 0.6–0.7
   reaches about +2 %.
5. Limits: water only; one stuck bar (M4), one run; M0 is the weakest of
   the turning reactors, and its hit rate varies between rounds. The SD
   threshold is in raw counts and depends on the light level (M0, M4 read
   ~22 000, M3 ~15 000); a relative threshold (SD / mean) is probably better.

## Run 4: level sweep with full spectra, 2026-12-14

**Optical layout.** The Chi.Bio paper (Steel et al., PLoS Biol 2020,
doi:10.1371/journal.pbio.3000794, Fig 2c) states that the LEDs are focused and
perpendicular to the spectrometer, for fluorescence; the 650 nm laser is the
OD source. So the spectrometer sees the laser in transmission and the LEDs
only by scatter (or fluorescence).

**Setup.** M0, M3, M4, M7, all with water at about 20 ml (the volume of a
culture) and the same kind of stir bar (set up by the user after run 3). M7
has its side plates moved aside (ambient light). LED board v1 on all four
(LEDs A–G).

**Script.** [`stir_toggle.rhai`](stir_toggle.rhai) with `spectra` on: each
measurement takes the 4 OD readings and then 11 bands under each of: nothing
(`dark`), LEDs A–G at 0.1 (gain index 10, legacy "x10"), laser at 0.5 (gain
1); 255 steps, as in legacy's `CharacteriseDevice2` and biofilm code. One
measurement takes ~22 s, a cycle ~56 s.

**Check (2 cycles at 0.6, 16:08–16:11 JST,
`2026-12-14T07-08-44_spectra-check-20ml-same-bars-2026-12-14`).**
* No band saturated (maximum 39 067, laser at nm620).
* The LED light reaching the sensor is ~1000× weaker than the laser's: up to
  ~27 000 counts at gain ×512, against 25 000–39 000 for the laser at ×1.
  Consistent with scatter, not transmission.
* LED spectra stirred and settled are equal within ~1 % on all four.
* Laser: only M0 showed the stirring (cycle 1 stirred OD readings 11 600 to
  23 500); M3, M4, M7 stirred ≈ settled at 0.6 with 20 ml.
* M7's dark reading (ambient light): ~1900 counts in CLEAR at ×512.

**Sweep:** `2026-12-14T07-14-16_spectra-sweep-20ml-same-bars-2026-12-14`,
from 16:14:17 JST, 165 cycles (levels 0.05–1.0 interleaved, 15 each).

**Earlier runs:** M7 in run 3 was stopped by the user's decision after
cycle 106 (16:03:49 JST). A first spectra check started at 16:03:58 JST was
stopped by the user after ~45 s (the user had asked to wait for their go);
not used.

**Interim results (cycles 1–89, ~8 per level).**
* With 20 ml the vortex reaches the optics only at high levels. At 0.5 no
  signal differs between stirred and settled on any reactor.
* Laser OD: stirred readings drop 80–90 % at 1.0 on all four, and at 0.9 on
  M3, M4, M7 (−19 % to −85 %).
* LED scatter (CLEAR band, dark-subtracted) sees the vortex one level
  earlier: from 0.7 on M4 and M7 (+2.5 % to +19 %), from 0.8 on M0 and M3
  (+1 % to +8 %); noise at low levels about ±0.5 %.
* LEDs A (395 nm), C (500 nm) and G (white) respond most on every reactor.
  The order doesn't follow the wavelength (C responds 2–5× more than D, 523
  nm), and within LED G all colour bands rise alike: reflection off the
  vortex surface, not wavelength-dependent scatter. CLEAR and NIR rise
  about twice as much as the colour bands.
* LED G is a real phosphor-white LED (blue peak at 440 nm, hump 510–620 nm)
  with some light at 410 nm. LED C has nothing measurable below 460 nm.

**Decision (user, 2026-12-14).** The stuck-stirrer check uses **LED C in
the CLEAR band** plus the normal OD measurement (laser, CLEAR). Shorter
wavelengths (A, B, and G with its blue) are avoided because they may be
mutagenic.

**A stuck bar does not move at all** (user, 2026-12-14, from many
observations with the legacy software). So a test that leaves the stirrer
off is a faithful stand-in for a stuck bar; the motor running under it
changes nothing the optics see.

**Stirring level for stuck-prone experiments: 0.9** (user, 2026-12-14).
Vigorous stirring has no downside; a turbulent vortex probably aerates
better. At 0.9 with 20 ml the vortex reaches the optics on all four
reactors (LED C on M0, M3, M7; the OD spread on M4), so the monitor has
something to learn; at the default 0.5 it has nothing.
The only reason to stir lower is chaotic behaviour at high levels, e.g.
the bar lifting off the floor; the vortex is then certainly huge (user).
Such a bar gives very variable stirred readings, which the monitor must
not mistake for a stuck one (its share `pi` of turning cycles that look
stuck covers occasional ones). Run 3 (full vials) showed stirred readings
smoother than settled at 0.8–1.0 on M0 and M3: not explained yet.

**Idea (user): stir slowly instead of stopping while measuring and pumping.**
In run 4 the readings at 0.05–0.3 equal settled ones (OD mean within
±0.2 %, same spread, LED C within 0.3 %), so for water 0.05 or 0.1 would do.
It would avoid the restarts, presumably when bars get stuck. Open: the
lowest level at which the bar reliably keeps turning (the user checks on
M7), since the HAL spins up only from 0, and a bar that stopped at the low
level would get 0.9 without a spin-up.

## A real stuck bar: M4 (2026-12-14)

**Run 4 already shows it.** The LED C ratio ln(stirred/settled) at 0.8–1.0
is ≈ 2.1 while M4's bar turns and 0.00 while it is stuck. M4 got stuck and
came free by itself (at the next start with the spin-up) several times:
stuck in cycles 53–55, 86–88, 97, 119–120 and 130, and for good from cycle
143 (level 1.0, about 18:35 JST) on. M7 had one stuck cycle (153, at 0.9);
M0 and M3 none.

**Consequence for the monitor.** M4 was stuck during both monitor runs at
0.9, from the start. The monitor learned the stuck bar as "turning": its
"spread only" signal on M4 was noise, and the faked-stuck test on M4 ran
against an already stuck bar. Learning from observation cannot know a bar
that is stuck while it learns; it then says "cannot tell" at best (as in
run 2, detectability 0.06). That is a limit to state, not to fix by a
fixed threshold (the media differ).

**Freeing it** (`monitor/unstick.rhai`, 20:41 JST): baseline with the
stirrer off, then attempts, each followed by a check (8 s at 0.9, 4 OD
readings; freed if the mean drops by 20 % or the spread grows 5×):

| Attempt | Check: OD mean / sd | Turns |
|---|---|---|
| baseline (off) | 23 330 / 77 | |
| none (just 0.9) | 23 522 / 127 | no |
| spin-up (1.0 for 4 s from rest), 3 × | 23 541–23 545 / 120–129 | no |
| pulses 1.0, 2 s on / 2 s off, 20 s | 23 442 / 156 | no |
| pulses 1 s, 20 s | 23 376 / 115 | no |
| pulses 0.5 s, 20 s | 23 335 / 81 | no |
| **pulses 0.25 s, 20 s** | **1 205 / 696** | **yes** |

One case only; whether the fast train or the accumulated shaking freed it
is open. Every pulse starts from 0, so the HAL's spin-up begins at each
and is cut short by the off.

## Stuck-bar events in the monitor runs (0.9, water, 20 ml)

Run 6 (10 s cycles, from 21:21 JST): the watcher runs `monitor/unstick.rhai`
(attempts in random order) when `stirring_stuck` > 0.9.

| When (JST) | Reactor | Stuck cycles before p > 0.9 | Order tried | Freed by | Check after: OD mean / sd |
|---|---|---|---|---|---|
| 20:41 (run 3, by hand) | M4 | (stuck since run 4) | fixed: spin-ups, 2, 1, 0.5 s | pulses 0.25 s (5th attempt) | 1 205 / 696 |
| 21:48 | M4 | 7 (≈ 3 min), plus one isolated stuck cycle 12 cycles earlier that freed itself | pulses 2 s first | **pulses 2 s (1st attempt)** | 1 955 / 885 |
| 22:04 | M4 | (watcher at 22:04:46) | spin-up first | spin-up: no; **pulses 0.05 s (2nd attempt)** | 2 219 / 1 233 |
| 22:20 | M4 | (watcher at 22:20:06) | irregular first | **irregular (1st attempt)** | 1 858 / – |

M4's turning LED ratio is ≈ 2.8, stuck 0.000–0.002: the detection was
clear-cut. Only M4 gets stuck (4 times since 20:41; M0, M3, M7 never in these runs).
The plain restart at 0.9 with the spin-up never freed it (4 of 4), a spin-up
of 4 s at 1.0 neither (3 + 1 tries); every pulse train or irregular train
tried first freed it (3 of 3), and in the first event the 0.25 s train after
three slower ones.

**Freeing: what the final version keeps (user, 2026-12-14).** Freeing need
not be gentle. The final version keeps several methods and tries them in a
random order, since other reactors and other bars may not behave like M4; it
drops steps that never seem to work, especially long ones. Dropped so far: the
steady spin-ups (0 of 4, and the plain restart at 0.9 at the start of each
event, 0 of 4). Unstick v2 (run 8 on) tries 4 s pulse trains (2, 0.5, 0.1,
0.05 s, irregular) in a random order, then 20 s ones: if the short ones work
as well, they free the bar sooner.

**Spin-up stays in the HAL (user, 2026-12-14).** No bypass for now: every
freeing pulse goes to 1.0 anyway. To revisit for "stir slowly instead of
stopping": the HAL spins up only from 0, so a rise from a low level back to
0.9 gets no spin-up.

**Wiggling (runs 9–10).** Run 8 (22:31, M4 stuck in the warm-up) and run 9
(22:54, 8 cycles to p > 0.9) were freed by unstick with 0.05 s pulses. From
run 10 (23:05 JST) the monitor asks for a wiggle as soon as one cycle looks
still. M4 in run 10:

| t (s) | What | LED ratio (first) | Evidence |
|---|---|---|---|
| 341 | one still cycle in the warm-up → 1 s wiggle | 0.001 | (warm-up) |
| 364 on | turning | 2.80 | |
| 881, 908 | two still cycles → p ≈ 0.03 → 5.3 s wiggle at 913 s | 0.000, 0.002 | +3.7, +3.5 |
| 931 on | turning (vortex at the first reading) | | −4.0 |

So the bar stuck for about a minute and came free with the first real wiggle,
without an alarm. Since 23:31 the design is binary (user): wiggle while
uncertain (at most 9 s, up to 3 trains of 3 s), stuck mode above 0.9 (the
stirring phase spent on random 3 s trains and checks). The monitor drives the
pulses through `chemostat.stir_override`; the chemostat only offers that and
the `stirring` condition.

**Runs 11 and 12 (2026-12-14/15).** Run 11 (23:33 JST): wiggle and stuck mode
with pulses through `chemostat.stir_override`. The first 20 minutes measured
nothing: `od` was not calibrated in the new experiment and published no raw
readings, so the monitor had no reference (since run 12 `od` publishes
`od.raw`/`od.spread` before the calibration too; user: small footprint and
orthogonal modules). After calibrating: all four watching, `armed` 1; M4 got
wiggles of 1, 5 and 9 s (1–3 trains) in its warm-up and one of 1 s after it,
M7 one of 1 s. Run 12 (00:08 JST): the readings of a phase scored together
([stirring_monitor.md](../../stirring_monitor.md) 4.2–4.3), `od` deliberately uncalibrated: warm-up passed on all four,
`detectable` 24 (M0), 49 (M3), ≥ 99 (M4, M7) nats per stuck phase, no errors.

**Pulse timing through `stir_override` (run 11).** Each pulse goes monitor →
`chemostat.stir_override` → the chemostat's handler → `hw.stir.level`, so
through two script threads. Measured at the chemostat's `hw.stir.level`
writes against the on-times the monitor planned (`pulses_on`), 102 on/off
segments of 7 wiggles on M4 and M7 (`monitor/pulsetiming.py` on the
experiment's database): median error +0.4 ms, 90 % within ±12 ms; 0.05 s
pulses come out at 48–56 ms; the first segment of a wiggle is 20–25 ms
short; outliers +78 ms and +155 ms (one each). Not included: the HAL's own
latency to the I2C write. The extra thread costs nothing that matters for
pulses of 50 ms or more.

**Run 13 (from 00:22 JST 2026-12-15): stuck mode on the hardware.** Same set-up
as run 12 (od uncalibrated), with the tick/override fixes. All four armed after
the warm-up (`detectable` 19 M0, 37 M3, ≥ 99 M4/M7). M7 faked stuck from 00:32
(`chemostat.fake_stuck`): wiggles of 1.1, 4.4 and 7.6 s as the belief rose
(0.0006, 0.03, 0.62), stuck mode at 00:34:47 (belief 0.99), 6 freeing rounds
within 72 s; `fake_stuck` off at 00:35:49, the next round saw the vortex and
the monitor was watching again at 00:36:19. The same as in the simulator.
M7's stirred LED C readings saturate (65535 at gain index 10; side plates off):
still far from the settled ones, so detection is unaffected. Statistics per
reactor: `monitor/fetchdb.sh <dir>` then `monitor/monstats.py <dir>/experiment.sqlite`.

**Does wiggling fix M4 sticking in the warm-up?** (Before wiggling, a bar
stuck from the start was learned as the normal state.) Runs 11–13, M4
(`monitor/warmup.py`): in every run M4 stuck during the warm-up; the still
cycles were not learned and wiggles freed it. Run 11: 2 still cycles, freed
after the 5 s wiggle; later 3 still cycles, freed after the 9 s one. Run 12:
three single still cycles, each freed by the 1 s wiggle. Run 13: 2 still
cycles, freed after the 5 s wiggle. All armed normally afterwards
(`detectable` ≥ 99 on M4).

## Run 16: cap 4.7, `armed` over 3 cycles, long run (from 00:57 JST, 2026-12-15)

Stirring 0.9 (10 s on, 10 s off), water, `od` uncalibrated. Warm-up done
at 01:07 on all four reactors (`armed` 0.9998, no errors). First 1.5 h
(`monitor/monstats.py`, per-phase details with `monitor/timeline.py`):

| Reactor | Wiggles after arming | Wiggle time | Stuck mode |
|---|---|---|---|
| M0 | 0 | 0 s/h | 0 |
| M3 | 1 (1.7 s) | 1 s/h | 0 |
| M4 | 14 (median 1.7 s, max 6.0 s) | 27 s/h | 2× |
| M7 | 0 | 0 s/h | 0 |

- **M4 sticks for real every 10–30 min.** Every still-looking phase of
  M4 had both kinds agreeing (OD about +40, LED +2·10⁴ to +1.3·10⁵ nats):
  a bar that doesn't turn, not a noisy turning phase. A single 1.65 s
  wiggle freed it in 7 of 11 episodes.
- **Stuck mode started on its own twice** (3 still cycles: wiggles 1.65
  and 5.5 s, or 1.65, 2.2 and 6.0 s when the bar turned once in between):
  - t = 1775 s: freed by the first 3 s round;
  - t = 3853 s: freed by the fourth round, 47 s after stuck mode began.
- **M3's first still phase** (t = 3480 s): all 8 readings still, both kinds
  agreeing (OD +16.5, LED +56); the 1.65 s wiggle freed it.
- **Which kind decides:** the LED decides every phase on its own on all
  four reactors. The OD alone decides on M3, M4 and M7 too, but carries no
  information on M0 (Λ_OD = 0 in all 256 turning phases).

**After 3.5 h (04:38 JST):** M0 no wiggles; M3 2 (1.7 s each); M7 1
(1.7 s; a real still phase, OD +97, LED +1.9·10⁵); M4 20 wiggles (57 s,
16 s/h, 6 of them ≥ 5 s) and stuck mode 4 times:

| Start (s) | Rounds | Freed after |
|---|---|---|
| 1775 | 1 | the first round |
| 3853 | 4 | 47 s |
| 6284 | 5 | 60 s |
| 8811 | > 280 | not freed (still stuck at 04:45, 80 min) |

The fourth episode is a hard one. M4's readings at 0.9: turning, OD
800–7600 and LED saturated at 65535; stuck, OD about 23 000 and LED about
4000, the same as with the stirrer off. Stuck mode's random 3 s trains
(one pulse time per 3 s round, log-uniform 0.05–2 s; about 3 s of pulses in each 11–12 s round, the rest steady 0.9 and readings) did nothing for 80 min, and neither did, by hand
with the chemostat paused (one manual session, each followed by 5 s at 0.9
and 4 OD readings, all about 23 000):
- A: 2 s on, 2 s off, 8 times, at 1.0;
- B: 0.5 s on, 0.5 s off, 15 times;
- C: 10 s at 1.0;
- D: 8 s at 0.3;
- E: 1 s at 1.0, 1 s at 0.3, 10 times.

The chemostat runs again and stuck mode keeps trying, to see whether it
ever frees a bar this stuck. PWM frequency changes (the user's last
resort) are not tried: the HAL forbids them, and they need the user's OK.
Stuck mode has no end and no alert beyond its status: an open question for
the final version (an alert after some minutes?).

## Run 17: pulse sweep frees the hard-stuck M4 (05:28 JST, 2026-12-15)

Run 16 ended at 05:28 with M4 still stuck (since 03:24, about 2 h). Run 17
has the same set-up, plus `monitor/sweep.rhai` on M4 (chemostat, `od` and
monitor inactive there): 1000 trains of 2 s at level 1.0, on = off, half-period
log-uniform from 0.02 s to 1 s; every 25 trains a check (6 s at 0.9, 4 OD
readings; turning if the mean drops below 0.8 × the reading with the stirrer
off, 22 763).

- Trains 0–249 (half-period 0.020–0.053 s): every check still (≈ 23 300).
- **Trains 250–274 (half-period 0.053–0.060 s, i.e. 8.3–9.4 Hz, 50 s in all)
  freed it:** the check at 05:40:04 read 11 578 ± 6516, a turning bar.

So a regular train of ≈ 0.055 s pulses held for tens of seconds freed a bar
that stuck mode's random 3 s trains (which include 0.05 s pulses, but only
briefly and mixed with others) had not freed in 2 h. It agrees with the
earlier episodes, where 0.05 s pulses freed M4 most often. One success only:
it may also have been the cumulative shaking. M4 rejoined the long run at
05:40 (chemostat, `od`, monitor). The PWM-frequency sweep
(`chibio-hal-diag pwm-sweep`) waits for the next hard-stuck bar.

## Fan and driver (research, 2026-12-15)

From the Chi.Bio manufacturing files (BOM13.zip at chi.bio: side-board BOM,
Altium print `Job1.PDF`; "Additional Materials.xlsx") and the fan's datasheet:
- **The stirrer is a 2-wire 5 V fan with its own commutation IC:** NMB
  1604KL-01W-B30-B00 (Digi-Key P15605-ND, now 04010KA-05L-AA-00), 40 × 10 mm,
  75 mA, 4500 rpm, "auto restart". No PWM input, no tach line.
- **Supply about 6.0 V** (TPS54427 buck, feedback 152k/22.1k), slightly above
  the fan's 4.5–5.5 V.
- **One low-side MOSFET** (AO3420, 4.99 Ω gate resistor, 10 kΩ pull-down),
  a DSS15U Schottky and 0.1 µF across the fan. The PWM (1526 Hz) is not
  smoothed (≈ 7 µs against the fan's ≈ 70 Ω): below duty 1 the fan's own IC is
  switched on and off at 1.5 kHz.
- **Lock protection:** this fan's timings are unpublished; typical fan ICs
  detect a locked rotor after ≈ 0.3–0.7 s and then switch off for ≈ 3–7 s.

What follows (not verified): a long drive at 1.0 against a held rotor may be
mostly "off"; full-power bursts may turn the field too fast for a decoupled
bar to catch; short pulses turn the rotor only a little (the 0.05 s pulses
that worked). The legacy spin-up (1.5 s at 1.0) may itself decouple a bar: a
question for later. Protocols tried next (`monitor/protocols.rhai`, joined
from run 18 on): "inching" (1.0 for 0.05 / 0.03 / 0.08 s, then 0.7 s off, for
30 s each) and "lock" (off 15 s, then 10 × 1.0 for 0.4 s and 5 s off). A
slow restart (a short kick, then a low level) cannot be done through the
HAL, whose spin-up runs 1.5 s at 1.0 on any start from standstill.

## Wiggle on-times (2026-12-15)

M4's wiggles in runs 11–21, by effort and longest on-time, counted as freed
when the next phase showed a vortex (`monitor/wigeff.py`):

| Effort | all on-times < 0.1 s | longest 0.1–0.5 s | longest ≥ 0.5 s |
|---|---|---|---|
| < 3 s (one train) | 18/18 | 20/34 | — |
| 3–7 s | 2/2 | 4/7 | 6/10 |
| ≥ 7 s | — | — | 5/5 |

The on-time is random, so within one effort this is a small randomized
comparison: short pulses did better (18/18 by chance would be about 0.4 %).
From run 22 wiggle on-times are log-uniform in 0.05–0.1 s whatever the
effort, and a train has as many whole pulses as fit (rounded down; user).

## Run 22: a second hard-stuck episode (2026-12-15)

M4 entered stuck mode at about 09:07 JST. The stuck-mode sweep (0.02–0.1 s,
30 × 1 s per round) ran 25 rounds (about 4 passes) in 17 min without a
vortex.

- **The long sweep that freed M4 in run 17** (`monitor/sweep.rhai`, 1000
  trains of 2 s, 0.02–1 s): 09:27–09:48, 445 trains up to 0.114 s, through
  the 0.053–0.060 s band that worked before. Still stuck at every check.
  Stopped early (longer pulses have never freed a bar).
- **PWM-frequency sweep** (`chibio-hal-diag pwm-sweep --slots M4`, stack
  stopped, everything but the stirrer off): 10:13–10:39, prescales 3–255
  (1526–24 Hz), duty 0.5 for 5 s each, a check at the legacy prescale every
  10. All 26 checks still (OD at 0.9 = 0.99–1.00 of the reading with the
  stirrer off, about 22 800). One transient bus timeout selecting M4
  (recovered), no failed bursts; prescale restored to 0x03.

So neither a regular sweep nor the PWM frequency frees a hard-stuck bar
reliably. After the stack restart all scripts had to be activated again
(an experiment's scripts do not resume when the stack restarts); M4's
monitor went straight back into stuck mode.

M4 came free at about 10:43 JST, in the stuck-mode round right after the
stack restart (half-periods 0.045–0.058 s), after about 1.5 h stuck. The
lab was busy at the time, so someone may have touched the reactor by
accident (user); this release does not count as evidence for the sweep.
Releases during lab hours are suspect in the same way.

**Run 22, third hard-stuck episode (2026-12-15).** M4 entered stuck mode at
about 13:58 JST, and 30 minutes of the 0.02–0.1 s sweep did not free it. The
protocols in `monitor/protocols.rhai` (inching at 0.05, 0.03 and 0.08 s, then
lock cycles) ran 14:30–14:34 and all failed (OD at 0.9 about 22 800, the same
as with the stirrer off). By a bug in my watcher, M4 then sat with its
stirrer off until 16:29; from 16:30 it is in stuck mode again. The user
checks on M4 in person later; a release before that is the software's.
The user tapped M4 at about 17:30 JST and felt the bar move; it was freed by
that tap (stuck mode from 16:30 had not freed it). So all three hard-stuck
episodes on M4 ended by hand or possibly by hand, never clearly by software.

**Vials swapped (2026-12-15, about 18:50 JST).** The user swapped the vials
(with their stir bars) of M4 and M7. If M7 now gets hard-stuck, the cause
travels with the vial or bar; if M4 still does, it is M4's fan or holder.

**Lowest level that keeps the bar turning (user, 2026-12-15).** With the stir bar used in these runs, in the user's
test on the device the stirrer keeps moving down to a level of 0.14; below
that it stops. Other bars may differ, so a real floor would have to be per bar (or found at run time). This is the floor for the idea of stirring slowly instead of
stopping during the settled measurement (see "Idea (user)" above). Whether the
OD at 0.14 still reads like settled medium is not yet measured; the earlier
level sweeps in water showed no OD effect at 0.05–0.1, but there the bar may
not have been turning.

## Run 23: idle stirring at 0.17 on every second stop (2026-12-15)

Experiment `2026-12-15T10-34-15_stirring-monitor-0.9-run-23-idle-0.17-on-every-second-stop`,
from 19:34 JST, M0, M3, M4, M7 (water, M4's and M7's vials swapped), the same
scripts and settings as run 22 (stir 0.9, `stir_s` 10) plus
`chemostat.stir_idle` 0.17: the test chemostat alternates a full stop (0) with
idling at 0.17 (0.14 is this bar's lowest turning level, plus a margin; the
level sweeps showed no vortex and settled-like readings at 0.05–0.3). The
recorded `hw.stir.level` tells which kind of stop preceded each stirring
phase. Question: do bars get stuck after idling as often as after full stops,
and does the trouble follow the swapped vial (M7) or stay with M4?

**State at 22:57 JST (3.4 h, about 270 phases of each kind per reactor):**
no stuck mode, no errors. Stirring phases in which the monitor saw a
still-looking bar, by the stop before them:

| Reactor | after a full stop | after idling at 0.17 |
|---|---|---|
| M0 | 0 / 271 | 0 / 271 |
| M3 | 1 / 270 | 0 / 271 |
| M4 | 6 / 270 | 0 / 270 |
| M7 | 4 / 270 | 0 / 267 |
| all | 11 / 1081 | 0 / 1079 |

If idling made no difference, all 11 landing after full stops would happen
with probability about 0.5^11 ≈ 0.0005. So far, idling at 0.17 avoids the
stuck starts entirely. The vial swap is not conclusive: M7 (now with M4's
old vial) and M4 both still stick after full stops.

**State at 05:50 JST (10.2 h):** no errors. Still-looking starts after a
full stop / after idling at 0.17: M0 0/846 – 0/846, M3 5/844 – 0/845,
M4 16/740 – 0/737, M7 15/843 – 0/835; all 36/3273 – 0/3263. M7 (with M4's
old vial) caught up with M4 after midnight (4 → 15). **M4 hard-stuck at
04:35 JST** after a full stop (stuck 0.93; every check since at the evidence
clip, 4.7: clearly still); the sweep has not freed it in 75 min. Left in
stuck mode for the user to check.

**State at 09:08 JST (13.6 h):** no errors. M4 still hard-stuck (since
04:35). Full stop / idle: M0 0/1120 – 0/1119, M3 8/1114 – **13/1114**,
M7 18/1115 – 0/1108. M3's first still-looking start after idling came at
06:54; since then 13 of its 15 came after idling (one every 5–10 min), all
freed by the first wiggle. Until 06:31 M3 had 6, all after full stops.
Guess: M3's bar no longer turns at 0.17 (0.14 was measured on one bar), so
its idle has become a stop; not checked.

**11:37 JST:** M3's `stir_idle` raised to 0.2 (user).
**Database size at 11:44 JST (16 h):** 385 MB, 306 MB of it sample values
(12 per record). M4's stuck mode wrote 891 k records (about 40 MB/h while
stuck: every edge of the pulse sweep, up to 25 a second, records a full
sample), the other reactors about 73 k each (about 1.5 MB/h). With 572 MB
free on the device, a long stuck episode fills the disk in about 12 h.
The cause is the runtime, not the monitor: every successful handler run
writes a sample of all recorded variables, and each pulse edge runs two
handlers (the monitor sets `chemostat.stir_override`, the chemostat sets
`hw.stir.level`). The user expects the RPC redesign to fix this; check
again with it before stuck mode goes into use.

**12:23 JST:** M4 switched off (all scripts off, stirrer 0) after 7.8 h hard-stuck (user), to spare the stalled fan.

**M3 hung from 11:12 to 12:29 JST** (stirring at 0.9 throughout, no phases,
no OD readings): the test chemostat's fast-cycle timer ran about 50 ms before
its computed `due`, and `handle_fast` dropped it as early without a new
timer. Restarted by deactivating and activating M3's chemostat (12:29).
Fixed in `monitor/chemostat_test.rhai` for later runs (an early timer waits
for the rest). The device was busy (load 4–5, another session's simulator
stack). M3's data at 0.2 starts at 12:29.

**15:35, run 23 ended** (device needed for the RPC hardware tests).
- All reactors were switched off and the experiment deleted (408 MB).
- Only the last 1000 records of M3 (about 13 min, idle 0.2) were saved first. They show no still-looking start, after either kind of stop. That is too short to say how M3 does at 0.2.

## Run 24: random wiggle lengths, off half 0 or idle (2026-12-17)

Experiment `2026-12-16T15-03-07_stirring-monitor-0.9-run-24-random-wiggles-0.3-9-s-off-half-0-or`,
from 00:03 JST, on M0, M3 and M7 (water; M4 stays off). The setup is that of run 23 (stirring 0.9, `stir_s` 10,
test chemostat with `stir_idle` on every second stop: 0.17, M3 0.2), with
the std monitor after stuck mode was dropped (01621a3), as the test copy
`monitor/stirring_monitor_test.rhai`:
- every wiggle below a belief of 0.9 lasts a random time, log-uniform 0.3–9 s;
- its off half is 0 or `stir_idle`, 50/50 (recorded as `wiggle_floor`);
- a bar believed stuck gets 9 s every cycle.

Questions: which wiggle lengths free a bar (a freed bar shows as a
turning phase right after the wiggle), and does the gentler off half work as
well as 0?

**00:14 JST, run 24 stopped after 11 min** (device needed for the RPC
tests). All reactors were still in the warm-up, with no wiggles. The experiment
was ended and kept (2.6 MB); restart run 24 from the start when the device is
free.

**From the restart on (user, 2026-12-17):** trains of at most 1 s (was 3 s),
0.5 s apart, easier on the fan and its driver; wiggles of at most 4 s (was
9 s), pauses included (none after the last train), so at most 3 trains; a
train needs at least 0.3 s. Random lengths are now 0.3–4 s, and a bar
believed stuck gets 4 s every cycle, giving up after 10 in a row. The same
in std, except that std's pauses and off halves are always 0 (the test
copy: the wiggle's off level, 0 or `stir_idle`).

## Run 25: the merged monitor, idle 0 / 0.2 / 0.25 (from 2026-12-17)

Experiment `2026-12-17T12-58-11_stirring-monitor-0.9-run-25-merged-idle-0-0.2-0.25`,
from 21:58 JST, on master 426d094 as deployed in production (the std
scripts from the library: thermostat, chemostat, od, stirring_monitor;
not the test copies). M0, M3, M7 (water; M4 not joined; M7 is now device
51211625181728357670). Stirring 0.9, cycle 1 min, no pumping (rates 0),
thermostat 26.5 °C (M7 27.5 °C). The idle level rotates every 2 h from
21:58 (user), so that each reactor runs each level in turn; the run goes
on until the user stops it (a real experiment is planned for 12-18):

| Period (2 h) | M0 | M3 | M7 |
|---|---|---|---|
| 0, 3, 6, … | 0 | 0.2 | 0.25 |
| 1, 4, 7, … | 0.2 | 0.25 | 0 |
| 2, 5, 8, … | 0.25 | 0 | 0.2 |

Questions: do the reduced wiggles (1 s trains, 0.5 s pauses, at most 4 s,
give-up after 10) free bars as well as before; any side effects (false
wiggles, give-ups, script errors); which idle level avoids still-looking
starts. The RPC session runs a simulated 8-reactor experiment on the device
in parallel (about half the CPU for 70 min, no hardware access).

**23:31 JST: M3 and M7 to 37 °C** (user: does the temperature change
anything?); M0 stays at 26.5 °C. Heat-up at duty 1.0 for about 5 min
(26.8 → 34.3 °C), then the thermostat backed off (duty 0.2–0.3) and crept
up to 36.9–37.0 °C by 23:50 without overshoot. The monitor stayed at rest
throughout (belief 9·10⁻⁸, no wiggles). The watcher's cut-off is now 38.5 °C.

**Status 12-18 09:07 JST (11 h, 5½ rotations):** 2 wiggles in all, both on
M3 during period 2 (idle 0, 37 °C): 02:05 and 03:36. Each time one cycle
looked still (belief 0.0011), the next too, then one wiggle of 1.24 s
(a single train of 0.088 / 0.096 s pulses); the following cycle turned
(belief back to 0). No give-ups, no script errors, no false alarms
elsewhere: M0 (26.5 °C) and M7 (37 °C) never wiggled, M7 also not at
idle 0 (periods 1 and 4).

**Ended 12-18 10:35 JST** (user): all scripts off, experiment ended (data
kept). Total 12.6 h: 2 wiggles (M3, idle 0, 37 °C), each freed the bar at
the first try with one 1.24 s train; no give-ups, no false alarms, no
script errors.

## The user's first experiment: idle stirring and the OD (2026-12-18)

Experiment `2026-12-18T05-55-18_First-proper-run-this-time-with-pumps-3-4-and-stirring-monitor`
(user's, from 14:55 JST; std scripts, stirring 1.0, 37 °C; M0, M4 idle 0.25,
M3, M7 idle 0). Watched read-only; the only intervention (user's permission):
M3 and M7 alternated between idle 0 and 0.25 hourly, 18:06–21:06.

- **OD:** idling at 0.25 changed neither the mean nor the noise of `od.raw`.
  Against the trend of the 10 min before, the readings in the 5 min after
  each switch moved by under 0.5 % (18:06, 20:06, 21:06; M3 from clear to
  OD 0.26). Noise per hour: M3 0.27–0.35 %, M7 0.31–0.40 %, either level.
  A 6.5 % step on M3 (1.2 % on M7) at 18:12, back to the level before the
  inoculation (17:24), did not reverse at idle 0 again: probably something in
  the light path (bubble, clump) freed by the turning bar, not the idling.
- **Wiggles:** M3 wiggled 11 times in its first hour at 0.25 (1–3 per hour at 0),
  each a single 1.24 s wiggle, turning again in the next cycle; M7 not at all.
  The monitor's learned gap stirred : settled is huge (OD ×0.14, LED C ×26 on
  M3), so a few-% shift of the settled readings cannot fake a stuck bar: the
  vortex was missing in two phases in a row. A likely cause is the bar slipping
  out of step when the field jumps from 0.25 to 1.0. Wiggles grew with the
  culture on M3 and M0 (M0 4 → 17 from 18:00 to 21:08, always idle 0.25);
  whether a turbid culture shrinks the stirred : settled gap is open.
- From 21:13 the user set idle 0.25 on all reactors.

**Watching ended 12-19 19:53 JST** (user; the experiment itself keeps
running, untouched). From 21:13 on all four reactors idled at 0.25. Totals
and ODs (watcher log, every 5 min):

| Time  | M0 OD | M0 wiggles | M3 OD | M3 wiggles | M4 OD | M4 wiggles | M7 OD | M7 wiggles |
|-------|-------|-----------|-------|-----------|-------|-----------|-------|-----------|
| 01:50 | 0.46  | 50        | 0.46  | 114       | ≈0    | 1         | ≈0    | 0         |
| 05:50 | 0.59  | 68        | 0.46  | 175       | ≈0    | 1         | ≈0    | 0         |
| 09:56 | 2.81  | 77        | 2.43  | 232       | 0.05  | 1         | 0.05  | 0         |
| 13:57 | 3.98  | 80        | 3.79  | 279       | 0.07  | 1         | 0.07  | 0         |
| 19:53 | 4.71  | 83        | 4.75  | 316       | 0.05  | 1         | 0.06  | 0         |

No give-ups, no failed OD readings, no script errors. Wiggles per hour on
M3 stayed at 13–16 from 01:50 to 11:56 while its OD rose from 0.5 to 3, then
fell to about 5–8; on M0 they fell from about 4–5 to 0–1. In the
stuck-looking phases (from the 8-s poll of M3 and M0) OD and LED both read
within about 0.06 log units of the settled culture, with a spread within the
phase of at most 0.03; of 134 phases, 99 showed the full vortex, 32 none, 3
in between. Whether those phases mean a missing vortex or a vortex that
wanders off the light path for the whole phase (the user has seen it move
chaotically, on a time scale like that of the readings) is open. The logs
and analysis scripts are in the session notes folder
(`stirring-monitor-experiment-2026-12-18/`).
