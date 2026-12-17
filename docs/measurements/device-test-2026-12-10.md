# On-device test of the whole stack (2026-12-10)

> **Historical record** of a measurement on 2026-12-10, against the code of that
> day; names, paths and commands in it may no longer exist.

An end-to-end test of the Rust stack on the real device, used as a user
would (web API, `chibioctl`), plus robustness tests. Branch
`rust-wp-device-test` from `rust` at e03024c (new web UI and post-merge
review merged).

## Setup

* Built with `deploy/build.sh` (armv7 musl), deployed with
  `deploy/deploy.sh` to `/root/chibio/dev/rust-wp-device-test/bin/`;
  `scripts/` copied to `…/scripts/`.
* Ad-hoc stack: `chibio-supervisor --backend real --socket-dir /tmp/chibio-dt
  --data-dir …/data --script-dir …/scripts` (no `--hal-config`: **test
  safety profile**, confirmed in `HalHealth`: 35 °C cap, 36 °C cut-off) and
  `chibio-web --listen 0.0.0.0:5050 --socket-dir /tmp/chibio-dt`.
  The production units (`chibio-control`, `chibio-web` on port 5000) were
  not touched; `chibio-web.service` was running (against the stopped
  `/run/chibio`) before and after the test. Legacy `chibio.service`:
  inactive before and after.
* Independent heater cut-off on the device (`heat-guard.sh`): every 5 s a
  fresh `chibioctl hal temps` per reactor; cut (deactivate thermostat,
  reactor all-off, HAL all-off) on IR > 36 °C, on 3 missing/glitched IR
  readings in a row, and at test end. It never triggered (paused only while
  the whole stack was stopped on purpose; a stopped HAL switches everything
  off).
* Reactors M0 (49163623021729157794) and M2 (12296622731729157794), LED
  version V1. Vials as installed: raw laser readings (laser 0.5, CLEAR,
  gain 1) about 22 600 on M0 and 16 000–16 500 on M2. The content cannot be
  seen remotely; the readings are stable and in the range of a liquid-filled
  vial, so they were treated as blanks (`true_od` 0). No pumping into the
  vials (tubing unconnected).
* Noise limit (shared office): continuous stirring only before 10:00 JST;
  afterwards stirring bursts of ≤ about 2 min with long pauses.
* No browser was available to this session (the built-in browser needed an
  approval nobody could give), so the UI was checked over HTTP only: every
  file under `web/` is served (40/40 × 200), unknown files 404, and every
  API endpoint the UI uses was exercised with `curl`.

Stirring log (JST): 09:38:28–09:38:52 manual (M0); 09:42:58–09:58:53
`od_calibration` (both, before 10:00); 10:04:25–10:05:10 cycle with
`stir_on` (M0); 10:05:59–10:06:47 cycle after a reactor kill (M0, see
problem 1).

## Results

| # | Test | Result |
|---|---|---|
| 1 | Build (armv7), deploy, start supervisor + HAL + 2 reactors + web | **pass**. HAL ready 3.3 s after start, both reactors initialised, processes up 4.3 s after start |
| 2 | Web UI assets, `/api/v2` endpoints (health, reactors, reactor aggregate, variables, library, validate, join, scripts, script state, activate/deactivate, all_off, measure, restart, time, experiments, current, end, export, export.csv, history, state, stream) | **pass** (findings: minor 4, 5) |
| 2 | Create experiment and join M0, M2 with the standard set via the UI's calls (`library` → `validate` → `join`) | **pass**; `thermostat.target` default 37 is clamped to 35 by the test profile; 36 is refused (`out_of_range`) |
| 2 | Live stream (SSE): `session`, `snapshot`, `values`, `updates`, `reactor`, `system`, `clock`, `manual`, `vars` events | **pass**; one connection stayed open for 40 min across a web-server restart of another connection, a full stack restart (`clock.now = null`, errors in `system` while down, `updates` with `reset: true` after) and a new experiment |
| 3 | Thermostat 30 °C on M0 and M2 (web API) | **pass**, see below |
| 4 | OD calibration | **pass with changed options** (problem 2): with the defaults (stirring 0.5, `rel_tol` 0.003) it does not settle on this hardware |
| 5 | Cycle, mode `off` (no pumping), FP1 + FP2 (+ FP3 in run 2), stirring off except one burst | **pass** after fixes: FP values were not recorded, and a warning on every cycle (bugs 2, 3, fixed) |
| 6 | Manual control (B8): stirrer, LED A/B, laser, pumps 1, 3, 4 (≈ 1.9 s each), release, dead-man on stream close, script-owned outputs refused | **pass** (finding 3 about the manual heater) |
| 7 | Records, history API, `chibioctl records`/`history`, CSV export (web and `chibioctl export`) | **pass** after a `chibioctl` fix (bug 1); FP columns missing before bug 2 was fixed |
| 8 | `kill -9` of a reactor process mid-experiment | resumes from the checkpoint, thermostat continues, no stuck actuators — **but user changes of the last minute are lost** (problem 1) |
| 8 | Clean reactor restart (`POST /reactors/{id}/restart`) | **pass**, nothing lost (gap 0.5 s) |
| 8 | Web server restart | **pass** |
| 8 | Whole stack restart (SIGTERM to the supervisor, start again) | **pass**: clean shutdown in 0.4 s (checkpoints, HAL all-off, lock released), resume 12 s gap, thermostat and cycle continue |
| 8 | All-off (web), end experiment (web) | **pass**; all scripts inactive, all outputs off, no leases |
| 9 | `chibioctl` status, reactors, health, time, vars, set, records, history, export, experiment create/current/list/end, join `--std`, activate | **pass** (findings: bug 1; `reactors` lags after an end, known) |

### Thermostat (run 1, target 30 °C, from 25.5 °C)

| | M0 | M2 |
|---|---|---|
| Start IR | 25.6 °C | 25.5 °C |
| Duty 1.0 (saturated) | first 2 runs (60 s) | first 2 runs (60 s) |
| IR ≥ 29.5 °C | 90 s after activation | 330 s |
| `thermalized` | 09:53 (14 min) | 09:52 (13 min) |
| IR after 13 min (thermostat samples) | 29.89–30.57, mean 30.21 | 29.71–30.53, mean 30.16 |

Regulation stayed within ± 0.6 °C of the target through the reactor kills,
the stack restart, the start and end of stirring, and the second
experiment (run 2). `thermalized` stays true across a restart (its hold
time `in_since` is in the persisted script state). The IR never exceeded
30.6 °C; the guard never cut.

### OD calibration

Defaults (stirring 0.5 between readings, `interval_s` 30, `n_min` 10,
`rel_tol` 0.003), 09:52–09:58, both reactors thermalized:

* M2 raw readings 15 168 – 16 625: standard error 0.9 % of the mean
  ("readings too noisy"), never settles; M0 22 322 – 23 425 (similar).
* Readings came 35 s apart instead of 30 (bug 4, fixed).

Without stirring (`stir_level` 0, `interval_s` 10, `rel_tol` 0.01), from
09:59: the readings are much quieter (M2: 16 513 → 16 238 over 2.5 min,
sd ≈ 0.4 %, but drifting down after the stirring stopped). M0 settled at
10:01:46 (zero 22 627), M2 at 10:02:46 (zero 16 291), i.e. 3–4 min.
With these zeros the cycle reads OD 0.002 ± 0.005 (M0) and −0.006 ± 0.003
(M2).

### Cycle

* 60 s period exactly (cycle start to start), OD + FP1/FP2 measurement,
  `mode off`: pump1 0 and no pump2 run (no pump action at all in the HAL).
* `cycle.stir_on` true → stirring (with the legacy spin-up) after the next
  pump-out, off again for each measurement; FP and OD readings were not
  disturbed by a manual LED B + laser held at 0.1 (exclusive optics).
* Cycle activation before calibration is refused ("OD not calibrated in
  this experiment").
* Each completed handler run writes a sample of all `record` variables
  (docs/design.md): the cycle's 5 s tick alone gives 17 280 samples/day per
  reactor. Database after 37 min, 2 reactors: 0.44 MB + 0.3 MB WAL, i.e.
  ≈ 20 MB/day — acceptable (1.2 GB free), but see finding 6.

### Manual control (B8, web)

* A write without an open stream session: 409 `no_session`.
* `stir.level` 0.5, `led_a` 0.1, `led_b` 0.1, `laser` 0.1, `pump1/3` 0.03
  and `pump4` −0.03 (with `pump.period` 63 s: one ≈ 1.9 s run each,
  verified in `hal info`: remaining 1.44 s → 0.47 s → done): applied,
  leases held by `manual-<session>`.
* Explicit release: output off at once; `manual_released {by: "user"}`.
* Closing the stream: everything released 10 s later
  (`manual_released {by: "expired"}`), outputs off, no leases.
* `heater.duty` and `pump1.rate` while the thermostat / cycle own them:
  409 `resource_busy` naming the script.
* Out-of-range value (`stir.level` 1.5): 400 `out_of_range`.

## Bugs fixed (branch `rust-wp-device-test`)

1. **`chibioctl … history --names a,b`** asked for one variable called
   "a,b" and printed 0 points; the web API's `names` is comma-separated.
   Now comma-separated and/or repeated (`value_delimiter`), with a parse
   test. (1c0f909)
2. **`std/cycle`: FP values never recorded.** `add_fp_fields(row, k)`
   changed a copy of the record row (Rhai passes arguments by value), so
   `cycle.fpN_*` were missing from the records, the history and the CSV
   export (only the live exports had them). Fixed (the function returns
   the row); test `cycle_with_three_fp_channels_records_them_without_warnings`.
   (737e06b)
3. **`std/cycle`: a warning on every cycle with 2+ FP channels**
   ("measure_fp() after cycle.fp1_base … in the same handler"): the script
   wrote FP1's exports before measuring FP2. Now all channels are measured
   first, then written. Same test. (737e06b)
4. **`std/od_calibration`: interval 30 s became 35 s** (10 → 15): the
   5 s tick that should start the next measurement ran a few ms "early"
   relative to the previous one and waited another tick. Now half a tick of
   slack, as `cycle` has. (022ddfe)

Verified on the device in a second experiment ("device test 2 (fixes)",
created/joined/configured entirely with `chibioctl`): see "Run 2" below.

Host: `cargo clippy --workspace --all-targets -- -D warnings` clean;
`cargo test --workspace` passes.

## Problems found, not fixed (most serious first)

1. **A reactor crash rolls back the user's last minute, including
   deactivations.** By design (docs/design.md) a crash resumes from the last
   commit (≤ 60 s old), and API writes and (de)activations only mark the
   checkpoint dirty. Seen on the device:
   * `cycle.stir_on` set to false at 10:05:13, reactor killed at 10:05:46:
     after the resume `stir_on` was true again and M0 stirred for ~50 s
     (the API had answered 200; the `variable_set` record is gone too).
   * `cycle` deactivated on M2 at 10:07:07, reactor killed at 10:07:12:
     after the resume the cycle was **active** and measuring again.

   With the thermostat or a pumping cycle this is a safety issue: a user
   who switches a controller off (or lowers a set-point) can have it switched
   back on by a crash in the next minute. Proposal (contract change,
   docs/design.md, needs sign-off): commit at once (forced checkpoint, like
   join/resume) after every API write, activation, deactivation and
   all-off. Clean restarts are not affected (forced checkpoint).
2. **`od_calibration` defaults do not settle on this hardware.** With
   stirring 0.5 between readings and `rel_tol` 0.003 the window's standard
   error was 0.9 % (raw readings ± 4 %, the stirred liquid settles in 5 s
   only partly); it would run forever, stirring. Without stirring the
   readings are quiet but drift for a few minutes after stirring stops.
   Options: a longer settle time before a reading (legacy `CalibrateOD`
   took a single reading), or a larger default `rel_tol`; check against a
   real medium vial and against legacy before changing (docs/todos.md
   material).
3. **Manual heater control through the web API.** `PUT
   /reactors/{id}/manual/heater.duty` is accepted with any duty in [0, 1]
   (tested only with 0) while the page is open; only the HAL's cut-off
   (36 °C test, 50 °C+ production) limits it. The UI has no heater control
   (decided), and `chibioctl` refuses heater writes, but the API allows it.
   Consider refusing manual writes to `heater` (and `uv`) in `chibio-web`
   or the reactor, or limiting them to a short TTL.
4. **`cycle.stir_on` changes take effect only with the cycle**: switching
   it on starts stirring after the next pump-out (up to ~60 s), switching
   it off stops stirring only at the next cycle start (up to ~55 s).
   Legacy's stirring switch acted at once. A `on(changed("cycle.stir_on"))`
   handler calling `restore_stir()` outside the measurement would fix it.
5. **Axum's JSON body rejections are plain text** (e.g. 422 "Failed to
   deserialize the JSON body…: unknown variant `temps`"), not the API's
   `{"error": {kind, message}}` shape. The UI copes (it falls back to the
   text); a client parsing errors does not.
6. **One sample of all recorded variables per handler run** (docs/design.md):
   the cycle's 5 s tick and the 10 s calibration tick record unchanged
   values (`heater.duty`, `pump*.rate`, `temp.*`, set-points) every time.
   ≈ 20 MB/day for two reactors; worth reconsidering (record only on change,
   or only runs that wrote something).
7. Known already (docs/openissues.md): external temperature reads ≈ 40 °C
   (seen again: 39.6–40.3 °C); `chibioctl reactors` shows `joined` for a
   few seconds after `experiment end`.
8. `chibioctl time status` shows "newest checkpoint 01:12:41Z" after newer
   checkpoints in a new experiment (01:17); probably only refreshed by the
   supervisor's own reads. Cosmetic.

Not tested on purpose: killing the HAL (`kill -9`; the watchdog stops and
the reactors lose power — covered by `full_stack` on the simulator, not
worth a wedged bus here), heater or UV through manual control, pumping
through the cycle (turbidostat pump2 runs would last 4–16 s), the
production units, a browser session.

## Run 2 (after the fixes)

Experiment "device test 2 (fixes)" (10:17–10:29 JST), with the fixed
scripts in the script directory and the fixed `chibioctl`, set up entirely
with `chibioctl` (`experiment create`, `reactor <dev> join --std`, `set`
for the options, `activate`):

* Thermostat 30 °C again (vials still warm, ~29.7 °C): thermalized after
  ~6 min (M0 10:23:36, M2 10:24:06).
* `od_calibration` (`stir_level` 0, `interval_s` 10, `rel_tol` 0.01):
  readings exactly 10 s apart (346.6, 356.6 … 436.6 s; bug 4 fixed),
  settled with the first full window (M0 zero 22 725, M2 16 585; run 1:
  22 627 and 16 291).
* Cycle with FP1, FP2 and FP3: the records carry `cycle.fp1_*` …
  `cycle.fp3_*` (bug 2 fixed; 9 FP columns in the CSV export), no
  `script_log` warning (bug 3 fixed), `chibioctl reactor M0 history
  --names cycle.od,cycle.fp1_base` returns both series (bug 1 fixed).
  OD 0.002–0.004 (M0), 0.006–0.009 (M2); FP1 base 18 205–18 230 (M0).
* `chibioctl experiment end`: all scripts stopped, outputs off, no
  leases.

## Device state at the end

Stack stopped with SIGTERM (reactors checkpointed, HAL all-off, watchdog
stopped, lock released), dev `chibio-web` (port 5050) and the heater guard
stopped, `/tmp/chibio-dt` removed. Heater, stirrer, pumps and LEDs off.
Legacy `chibio.service` inactive and `chibio-control.service` inactive, as
found; `chibio-web.service` (port 5000, production binaries) still running,
as found. Clock NTP-synchronised. Test data stays in
`/root/chibio/dev/rust-wp-device-test/data/` (two ended experiments, CSV
exports) with logs in `…/logs/`.
