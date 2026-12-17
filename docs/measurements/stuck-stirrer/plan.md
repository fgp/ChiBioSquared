# Stuck stirrer: plan and freeing options

Measurements and results are in [README.md](README.md). This file is the
plan for what is left, and the ways to free a stuck bar with their risks.

## Before merging into master (user, 2026-12-15)

- **Remove the extra logging** (done, 2026-12-16). The monitor records
  `stirring_stuck`, `armed` and, per wiggle, `wiggles`, `wiggle_s` and
  `wiggle_on`; `detectable` is advanced and not recorded. Since the RPC
  redesign history rows come only at checkpoints and only for changed
  values, so pulse handlers no longer write rows several times a second.
- **Re-enable CI** (done, 2026-12-17: the `branches-ignore` is reverted,
  clippy is clean).
- The measurement scripts under `monitor/` stay in `docs/measurements/`; the
  test chemostat is not part of `scripts/std`.

## What exists (branch `stirring-monitor`)

The design is in [docs/stirring_monitor.md](../../stirring_monitor.md).
In short:

- `chemostat` emits the condition `stirring` 5 s after the stirrer starts;
  holding it keeps the stirrer from stopping. While it is held, the
  chemostat applies `stir_override` (−1: none). That is all it does for the
  monitor.
- `od` publishes `raw` and `spread` every cycle, also when uncalibrated.
- `scripts/std/stirring_monitor.rhai` takes single OD and LED C readings in
  each stirring phase (at least 2 of each, up to 8, until the evidence is
  clear) and learns per reactor and stirring level how stirred readings
  differ from settled ones (mean and scatter). A two-state filter, capped
  at 4.7 nats per phase, gives `stirring_stuck`; `armed` is the chance to
  notice a stuck bar within 3 cycles.
- Response: a **wiggle** at the next stirring start after a still-looking
  phase (1–4 s of 1 s trains at 1.0, 0.5 s apart, on-times 0.05–0.1 s, longer the higher
  the belief); above 0.9 a 4 s wiggle every cycle until the bar turns, giving up
  after 10 in a row.
  Stuck mode (pulse sweeps with checks) was dropped (user, 2026-12-16): it
  ran 7.8 h on M4 in run 23 without freeing it.
- Tests in `crates/chibio-control/src/coordinator/tests/nextgen.rs`
  (`stirring_monitor_*`); the simulator can stick a bar.
- Device test scripts in `monitor/`: `chemostat_test.rhai` (can fake a
  stuck bar), `sweep.rhai` (the long pulse sweep), `protocols.rhai`
  (inching and lock-cycle attempts), analysis scripts (`monstats.py`,
  `wigeff.py`, `timeline.py`, …). `chibio-hal-diag pwm-sweep` swept the
  PWM frequency (diagnostics only, everything but the stirrer off; not in
  master, commit 7bdc0ec).

## What works and what does not (water, 20 ml)

- At 0.9 the vortex reaches the optics on all tested reactors. The LED
  decides every phase; the OD carries nothing on M0. No false stuck mode in
  many reactor-hours; single still-looking phases on M0, M3 and M7 cost a
  1–2 s wiggle about once every 1–2 h.
- At 0.5 (legacy default) nothing tells a stuck bar from a turning one.
  Stuck-prone experiments therefore stir at 0.9 (user).
- M4 sticks often (about 10 wiggles an hour, 25–30 s/h). Short wiggles free
  it most of the time. Hard-stuck episodes (about once every few hours)
  were not freed reliably by anything: stuck mode's pulse sweeps (dropped
  2026-12-16), the PWM-frequency sweep and the protocols failed; one bar
  stuck for 2 h came free during the long sweep at 0.053–0.060 s (run 17).
- A bar stuck during the warm-up is no longer learned as turning: the
  warm-up wiggles free it first.

## Plan

1. **Long device runs:** collect wiggle effort and how often bars stick.
   Run 24 (random wiggle lengths, to see which lengths free a bar) was
   stopped after 11 min for the RPC tests; next: a round with idle levels
   0, 0.2 and 0.25 and the reduced wiggles (at most 4 s, 1 s trains).
2. **If wiggles do not free a bar:** the protocols in
   `monitor/protocols.rhai`, then the PWM-frequency sweep (last resort;
   everything but the stirrer off, prescale restored). Neither is in the
   monitor. The monitor gives up after 10 wiggles in a row at 4 s, with a
   warning; whether that should raise an alert is open.
3. **Idle instead of stopping** (done: `chemostat.stir_idle`; run 23).
   Idling at 0.17 prevented still-looking starts on M0, M4 and M7 (0 of
   about 2900 after idles, 34 after full stops). M3 began to stick after
   idles too after 11 h; raised to 0.2 (result open). The lowest level at
   which a bar keeps turning differs between reactors and may drift.
4. **Auto-adjust the idle level** (user, 2026-12-16; waits for M3's
   result at 0.2): after every still-looking start that followed an idle,
   raise `chemostat.stir_idle` by 0.01; never above 0.25 (the level sweeps
   saw settled-like readings up to about 0.3); a still-looking start at the
   cap raises an alert (hardware). Never lowered within an experiment;
   each experiment starts at the configured level. The monitor owns
   `stir_idle` for this, as it owns `stir_override`. No down-step: with
   idling there are no full stops to compare the readings with, and a
   probe downwards costs stuck bars. Why it works (user): the magnets
   couple bar and motor so strongly that the bar never slips; when stuck,
   the *motor* stands still too. A pinned bar (static friction, pulled
   down hard) holds the motor; a turning one only needs sliding friction.
   So the bar can only stick when it stops, and a still-looking start after
   an idle means it stopped during the idle: a higher idle is the remedy.
5. **Before merging:** the checklist above (done; merged 2026-12-17).

## Freeing options and their risks

| Option | What it does | Risk / limit |
|---|---|---|
| Spin-up again (stop, legacy spin-up from rest) | the strongest start legacy uses | none; legacy does it at every start. Did not free M4 (3 tries) |
| Pulse trains at 1.0 (on/off 2 s … 0.05 s) | shakes the bar with the field switching on and off | fast switching is outside legacy's sequences (user asked for it); the HAL's spin-up starts at each pulse and is cut short. **0.25 s freed M4** (after 2, 1, 0.5 s had not) |
| Irregular pulses | as above, without a fixed rate | as above; random trains did not free a hard-stuck M4 in 2 h, a regular sweep did (run 17) |
| Higher level | more torque | 1.0 is the legacy maximum; M4 got stuck at 1.0 in run 4 |
| Reverse the stirrer | jolt the bar the other way | not possible: one low-side MOSFET, no H-bridge (Side board V1.3) |
| PWM frequency sweep | may hit a mechanical resonance of fan and bar | changes all channels of the board at once, chip sleeps briefly, unknown fan behaviour; the diagnostics tool `chibio-hal-diag pwm-sweep` did not free M4 (run 22) and was left out of master (user, 2026-12-17; commit 7bdc0ec on the branch); last resort (plan 2) |
| Move or tap the reactor | mechanical | needs a person; freed M4 once (run 3) |
| Never stop (idle level while measuring) | no starts from rest, where bars stick | `stir_idle`; prevented sticking in run 23 where the level was high enough (plan 3, 4) |
| Weaker coupling (spacer under the vial, larger gap) | the motor could slip and spin up, and the field catch the bar | hardware; untested idea |
