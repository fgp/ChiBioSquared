# Stuck stirrer: plan and freeing options

Measurements and results are in [README.md](README.md). This file is the
plan for what is left, and the ways to free a stuck bar with their risks.

## Before merging into master (user, 2026-12-15)

- **Remove the extra logging.** The version on master must not inflate the
  recorded data: drop the analysis-only `record(..)`s of
  `std/stirring_monitor.rhai` (every single reading: `kind`, `d`, `raw`,
  `t_read`; per phase: `reads`, `first_o`, `first_c`, `sum`, `n_o`, `n_c`,
  `lam_o`, `lam_c`, the model parameters `mu_*`, `w*`, `c*`). Keep at most
  what a user needs: the exports `stirring_stuck`, `armed` and `status`, and
  one record per wiggle or stuck-mode round. `detectable` (expected evidence
  of a stuck phase, nats) is a diagnostic that `armed` already turns into the
  user-facing number: don't record it; drop the export, or keep it only
  unrecorded and advanced (the status still uses it internally). Also check how
  often the exports are written: on the device the monitor recorded
  `stirring_stuck`/`armed`/`detectable` several times a second during
  pulses; write them only when they change, or once per phase.
- **Fix and re-enable CI.** CI is off for this branch (`branches-ignore:
  [stirring-monitor]` in `.github/workflows/ci.yml`, commit db483d4): revert
  that, fix what fails (at least the clippy warning in the monitor tests,
  `nextgen.rs:825`), and merge only once CI passes on the branch.
- The measurement scripts under `monitor/` stay in `docs/measurements/`; the
  test chemostat is not part of `scripts/std`.

## What exists (branch `stirring-monitor`)

- `chemostat` emits the condition `chemostat.stirring` while the stirrer
  still runs; whoever holds it gets a measurement of the stirred culture,
  and the stirrer stops when nobody holds it any more.
- `od` exports `raw` (mean of the 4 readings) and `spread` (their SD).
- `scripts/std/stirring_monitor.rhai` learns, per reactor and stirring
  level, how the stirred culture differs from the settled one (OD spread
  ratio; LED C scatter ratio in the CLEAR band) and exports
  `stirring_stuck` (0–1), `detectable` and a status. Two-state filter;
  learning pauses while it believes the bar is stuck. Section 10.7a of
  docs/controlscripts.md.
- The simulator can stick a bar (`set_stir_stuck`); two tests cover
  detection, release and "cannot tell".
- Test scripts for the device: `monitor/chemostat_test.rhai` (fakes a
  stuck bar by not switching the stirrer on), `monitor/unstick.rhai`
  (freeing attempts, see below).

## What works and what does not (water, 20 ml)

- At 0.9 the vortex reaches the optics on all tested reactors; a stuck bar
  is believed within about 5–10 cycles where LED C sees the vortex (M0,
  M3, M7), with no false alarm in several reactor-hours so far.
- At 0.5 (legacy default) nothing tells a stuck bar from a turning one.
  Stuck-prone experiments therefore stir at 0.9 (user).
- A bar that is stuck while the monitor learns is learned as "turning"
  (M4). The monitor then says "cannot tell" at best.

## Plan

1. **Long device test** (running): all four reactors at 0.9 under the
   monitor; a watcher runs `unstick` when the monitor says stuck. Collect
   false alarms per reactor-day, detection delay, and which freeing
   attempt works.
2. **Freeing in the monitor** (after 1): once `stirring_stuck` > 0.9, the
   reactor goes into a stuck state in which freeing takes precedence:
   pause the chemostat's cycle (hold a condition it waits for), run the
   attempts that worked in 1, gentlest first, with a check after each;
   on success resume and let the filter release; on failure raise an
   alert and retry after a back-off (e.g. 10 min, then hourly). Each
   attempt and its outcome is recorded.
3. **PWM frequency attempt** (last resort, needs a HAL change and the
   user's sign-off): the PCA9685's frequency is one setting for the whole
   reactor board (LEDs, UV, heater MOSFET, stirrer). The attempt switches
   everything else off, sweeps the prescale for 10 s at a fixed duty,
   restores 0x03 (also when it fails partway), and switches back on what
   was on before. Only between measurements; heater off throughout.
4. **Stuck during learning:** the status "cannot tell" should ask the
   user to look at the bar. Optional: a learned value from another
   reactor or an earlier experiment with the same medium as a prior.
5. **Stir slowly instead of stopping** (user's idea, open): the user
   finds the lowest level at which the bar reliably keeps turning; then
   compare measuring at that level with stopping. Needs a spin-up when
   going up from the low level (HAL or chemostat).

## Freeing options and their risks

| Option | What it does | Risk / limit |
|---|---|---|
| Spin-up again (stop, legacy spin-up from rest) | the strongest start legacy uses | none; legacy does it at every start. Did not free M4 (3 tries) |
| Pulse trains at 1.0 (on/off 2 s … 0.05 s) | shakes the bar with the field switching on and off | fast switching is outside legacy's sequences (user asked for it); the HAL's spin-up starts at each pulse and is cut short. **0.25 s freed M4** (after 2, 1, 0.5 s had not) |
| Irregular pulses | as above, without a fixed rate | as above; untested on a real stuck bar |
| Higher level | more torque | 1.0 is the legacy maximum; M4 got stuck at 1.0 in run 4 |
| Reverse the stirrer | jolt the bar the other way | not possible: one low-side MOSFET, no H-bridge (Side board V1.3) |
| PWM frequency sweep | may hit a mechanical resonance of fan and bar | changes all channels of the board at once, chip sleeps briefly, unknown fan behaviour; needs a HAL change; last resort (plan 3) |
| Move or tap the reactor | mechanical | needs a person; freed M4 once (run 3) |
| Never stop (low level while measuring) | fewer starts from rest, where bars presumably stick | open (plan 5) |
