# Chi.Bio OS — on-device validation

> **Historical record** of a measurement on 2026-12-09, against the code of that
> day; names, paths and commands in it may no longer exist.

Results of running the Rust stack on the real device (BeagleBone Black,
reactors M0 `49163623021729157794` and M2 `12296622731729157794`). Tools are in
`tools/validation/` (they run on the device; see each script's header).
All runs used the HAL's **test** safety profile (35 °C cap, 36 °C cut-off).

## 1. Soak: standard runs on M0 and M2 (2026-12-09, 6.7 h)
Stack: `chibio-control.service` + `chibio-web.service` (binaries from `rust`
at 469fbd7). Experiment `wp6.1 soak`; both reactors ran the standard scripts
(`thermostat` at 30 °C, `cycle` with pumping off, stirring 0.5). An
independent monitor (`monitor.py`, 15 s period) would have stopped the stack
at IR > 33 °C or on missing/implausible IR readings; it never triggered.

**Regulation:** IR settled at 29.7–30.2 °C on both reactors with heater duty
≈ 0.01–0.08 (ambient ≈ 25–29 °C).

**Resources** (`stats.py`, 60 s period, 402 samples):

| Process | RSS start → max | CPU (avg) | Threads | FDs |
|---|---|---|---|---|
| chibio-supervisor | 3.7 → 3.8 MB | 0.49 % | 11 | 20 (flat) |
| chibio-hal | 2.9 → 3.0 MB | 0.93 % | 20 | 17 (flat) |
| chibio-reactor ×2 | 4.2 → 8.1 MB | 0.48 % each | 9 | 13 (flat) |
| chibio-web | 3.6 → 3.8 MB | ~0 % | 2 | 11–12 |

Total ≈ 27 MB RSS, ≈ 2.4 % CPU; MemAvailable stayed ≥ 405 MB of 483 MB; load
average ≤ 0.28. The reactor RSS growth is the in-memory record/history
buffers filling up to their bounds (it plateaus; no fd or thread growth).

**HAL:** bus `ok` throughout: 0 mux resets, 0 transient errors, 0 failed
bursts. 120 046 watchdog kicks in 24 045 s (4.99/s, nominal 5/s).

**Log noise:** none during the soak itself. The only WARN/ERROR lines come
from the deliberate kill test at the end (§3).

## 2. Flash write volume (D21)
eMMC sectors written (`/sys/block/mmcblk1/stat`), monitor logs subtracted:

| State | Write volume |
|---|---|
| Idle (only chibio-web running) | ≈ 0.16 GB/day |
| Soak, 2 reactors running | ≈ 1.58 GB/day |
| ⇒ attributable to the stack | **≈ 0.7 GB/day per reactor** |

The plan estimated ≈ 46 MB/day per reactor (packet rewrites alone). The
payload actually produced is small (≈ 2.6 MB of packets per reactor per
day). Where the writes come from, per reactor and minute:
* a **checkpoint every minute**: a new directory with 6 files
  (`history.json` alone is 78 KB, pretty-printed, and capped at 200 points),
  each `fsync`ed, plus directory `fsync`s, renames and deleting the
  third-newest checkpoint;
* **the current packet rewritten** on every 60 s flush (up to 64 KB, ≈ 32 KB
  on average), `fsync`, rename, directory `fsync`;
* ext4 journal commits for each of the ≈ 10 `fsync`s.

At this rate the 4 GB eMMC sees ≈ 1.4 GB/day for two reactors; with typical
eMMC endurance (a few thousand P/E cycles) that is years, not months, but it
is ~10× more than needed. **Open:** reduce it (see the review); candidates are
compact JSON, not rewriting `history.json` every checkpoint (it can be rebuilt
from the packets on resume), single-file checkpoints, and appending packets
instead of rewriting them.

## 3. Kill and adoption on the device
At the end of the soak the supervisor was killed with SIGKILL; systemd
restarted it, the new supervisor adopted the running HAL and reactors. The
adopted HAL then exited (respawned after 1 s); the reactors paused
("HAL unavailable"), re-applied their outputs after the HAL came back
("the HAL restarted: re-applying all desired outputs") and resumed. A clean
`systemctl stop` then stopped reactors (final checkpoints), then the HAL
(all-off, lock released) in order.

## 4. Watchdog timing (`wdjitter.py`, sampling the pin at ~1 ms)
Idle dev stack (no runs), 120 s:

| | min | p50 | p99 | max |
|---|---|---|---|---|
| high (ms) | 47.4 | 50.2 | 50.6 | 51.1 |
| low (ms) | 149.1 | 150.3 | 151.1 | 153.8 |
| period (ms) | 196.9 | 200.4 | 201.4 | 204.3 |

Under parallel `chibioctl` load (3 loops, load average ≈ 4), 240 s:

| | min | p50 | p99 | max |
|---|---|---|---|---|
| high (ms) | 48.6 | 50.4 | 51.9 | 52.7 |
| low (ms) | 148.3 | 150.4 | 152.1 | 152.9 |
| period (ms) | 197.9 | 200.5 | 202.7 | 203.1 |

The numbers include the sampler's own scheduling latency (max loop gap
10–17 ms), so they are upper bounds of the HAL's jitter. No risk to the
hardware watchdog.

## 5. Control-socket load (`ctlload.sh`)
3 parallel loops of `chibioctl` (status, reactor status/vars/records/history,
measure temps on both reactors), 5 min, idle reactors: 3 863 calls, **0
errors**; 155–175 ms average, ≤ 318 ms max per call (mostly process start-up
of `chibioctl` on the single-core CPU).

## 6. Web load (`webload.py`, on the device against a dev `chibio-web`)
*Measured with `/api/v1` and the legacy adapter, both since removed; the
same endpoints now live under `/api/v2`. `webload.py` and `ctlload.sh`
were removed later (2026-12-17; see git history).*

3 threads, 4 min, idle reactors (temperature reads on M0; one OD measurement
on M0 every 30 s per thread): 11 808 requests, **0 errors**.

| Endpoint | p50 | p95 | p99 | max (ms) |
|---|---|---|---|---|
| `/api/v1/reactors/<id>`, `/variables`, `/history`, `/time` | 47–52 | 71–76 | 84–93 | ≤ 123 |
| `/api/v1/reactors`, `/records`, `/health` | 55–65 | 84–100 | 103–114 | ≤ 206 |
| legacy `/getSysdata/` | 91 | 127 | 151 | 243 |
| measure temperatures | 74 | 122 | 913 | 1040 |
| measure OD (n = 1) | 1000 | 1017 | 1028 | 1028 |

Watchdog timing during this load (load average ≈ 2.8; sampler loop gap up to
35 ms): high 31–66 ms, low 139–171 ms, period 181–221 ms (p50 201 ms). The
watchdog is far from tripping, but the HAL watchdog thread is not isolated
from CPU contention on the single core (docs/design.md, "Concurrency and failure model"; real-time
priority would need permission).

## 6a. Clock trust on the device (2026-12-09)
`systemd-timesyncd` stopped and the clock stepped back 2 h (kernel
`NTPSynchronized=no`), then a fresh supervisor started:
* `time status` → `Unconfirmed`; `experiment create` was refused (“the clock
  is unconfirmed; confirm the time first”);
* `time confirm <UTC>` set the system clock (`delta_s = 7203.9`) →
  `UserConfirmed`; an experiment could then be created and ended;
* after `systemd-timesyncd` was started again, NTP corrected the confirmed
  time by −3.9 s: logged as `clock_discrepancy`, trust → `Synced`.
The clock was NTP-synchronised again afterwards.

## 6b. SQLite storage soak (S5, 2026-12-09, 37 min)
Stack from `claude/rust-wp-sqlite-storage-a12bb4` (rebased on `rust` at
80c2a93), started by hand from the branch's dev folder (sockets in
`/tmp/cs5`). Experiment `s5 sqlite soak`; M0 and M2 ran the standard scripts
(`thermostat` at **35 °C**, `cycle` with pumping off, stirring 0.5),
checkpoint interval 15 min, records committed every 60 s. `monitor.py` ran
with `CHIBIO_MONITOR_LIMIT=36` and never triggered. Ended early on the
user's request once the flash rate was steady.

* **Regulation:** heat-up from 26.5 °C at full duty, about 1 °C/min; duty
  backed off from 33.5 °C and both reactors settled at 34.8–35.1 °C (duty
  0.1–0.3). Highest IR reading 35.69 °C (one sample, M0, during the first
  settling, duty already 0.03). Note: with a 35 °C target, readings come
  within ≈ 0.3 °C of the test profile's 36 °C cut-off.
* **Flash writes** (`stats.py`, 28 min steady window, logs subtracted, idle
  baseline 44.7 MB/day from S0): ≈ 260 KB/min, ≈ 32 write I/Os/min
  ⇒ **≈ 174 MB/day per reactor** (packet storage, §2: ≈ 700). The database
  grows by only a few KB per minute; the volume is per-commit overhead
  (WAL pages, ext4 journal commits). See docs/design.md, "Writes and durability".
* **WAL** stayed ≤ 103 KB (the supervisor's tick works); after
  `experiment end` only `experiment.sqlite` is left (WAL truncated and
  removed).
* **Resources:** reactors 8.2 MB RSS and ≈ 0.6 % CPU each, supervisor 5.2 MB
  / 0.56 %, HAL 3.1 MB / 1.1 %. No WARN/ERROR in the log except the
  deliberate kill.
* **Kill test:** `kill -9` of M0's reactor process; the supervisor respawned
  it after 1 s and it resumed from checkpoint 3 (no fallback): records 1–158
  contiguous, new segment, `gap_s` 359 s since the checkpoint, so `t_exp`
  continued correctly (2159 s after a 2137 s run + 22 s downtime).
  The 2–3 records produced in the last seconds before the kill were not
  committed yet and are lost (≤ one flush interval, by design); their `seq`
  numbers were reused after the resume.
* **Export** while running: 286 rows, one CSV per reactor. **Clean stop**
  (SIGTERM to the supervisor): 2 s, reactors then HAL, outputs off, lock
  released.

## 7. Not yet done (needs the user)
* A short real run with water or medium (pumps connected).
* Supervised unplug tests and reactor crash tests on hardware.
* Cutover to production.
