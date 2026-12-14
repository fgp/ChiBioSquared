# Loose ends

Things from the development documents (plans, specifications, reviews; now
removed, see the git history of `docs/`) that are still relevant, are not
covered by [design.md](design.md), [hal.md](hal.md),
[controlscripts.md](controlscripts.md) or [usermanual.md](usermanual.md),
and are neither a suspected bug ([openissues.md](openissues.md)) nor a
planned enhancement ([todos.md](todos.md)).

## Control behaviour

### Control deviations from legacy
From the comparison of `app.py` on `legacy` with `scripts/std/*.rhai`, the
adapters and the HAL (post-merge review, 2026-12-10). Each entry is a
difference in control output or records that has no documented reason;
nothing was changed. The deviations with a documented, accepted reason are
in docs/controlscripts.md, "The standard scripts".

**Values legacy logged every cycle that we do not record.**
* Legacy CSV (app.py:1814-1855): the set-points of all LEDs, the laser and
  UV, `zigzag_target`, `media_vol`, `od_zero_setpoint`.
* Ours: `led_*.level`, `hw.laser.level` and `hw.uv.level` have `record: false`
  (`crates/chibio-control/src/adapters/vars.rs:114-143`); the zigzag target,
  the volume and the OD zero are exports without `record`.
* Effect: an analysis that needs the light levels over
  time cannot get them from the samples.

**Legacy features without a counterpart.**
* `CharacteriseDevice` (app.py:1351-1404): spectra of every LED at 20 power
  levels, written to a file. Not ported; it could be a script.
* OD from `LEDF` / `LEDA` instead of the laser (app.py:1568-1625,
  1660-1700): not ported. Legacy's `initialise` fixes
  `OD.device = 'LASER650'`, so this was reachable only by editing the code.
* Pump 3 and 4: raw variables exist, no script uses them.

### Pump dosing: flow, dilution rates, short doses
What legacy's pump settings mean physically (`legacy_control`). The flow has **not been measured**
for our reactors; the numbers assume the 1 ml/s the Chi.Bio paper gives as
the maximum (Steel et al. 2020, PLoS Biol 18:e3000794). A lower flow scales
the times up by the same factor. Still needed from the lab: the measured
flow of each pump with tubing connected (e.g. 30 s into a measuring
cylinder; not possible under the device test rules, which allow only a few
seconds without tubing), and the dilution rates actually used.

Pump 1 runs `63 s × p1` per 63 s period (legacy
`cycleTime × 1.05`); at 1 ml/s and 20 ml that is a dilution rate
D ≈ 189 × p1 per hour. Pump 2 runs once per cycle for
`63 s × (4·p1 + 0.07)`.

| Setting | p1 | pump 1 per cycle | D at 20 ml | pump 2 per cycle |
|---|---|---|---|---|
| chemostat, D = 0.1/h | 0.0005 | 0.03 s | 0.1/h | 4.5 s |
| chemostat, D = 0.5/h | 0.0026 | 0.17 s | 0.5/h | 5.1 s |
| chemostat, D = 1/h | 0.0053 | 0.33 s | 1/h | 5.7 s |
| chemostat, D = 2/h | 0.0106 | 0.67 s | 2/h | 7.1 s |
| turbidostat maximum (clamp 0.02) | 0.02 | 1.26 s | 3.8/h | 9.5 s |
| flush cycle (every fifth) | — | — | — | 15.8 s |
| `chemostat_p1` = 0.17 | 0.17 | 10.7 s | 32/h | 47.3 s |
| `chemostat_p1` = 1 (its maximum) | 1 | 63 s | 189/h | 63 s (clamped) |

* Typical maximum growth rates are 0.5–2 per hour, and a chemostat above
  the maximum growth rate washes out. Every setting with a long pump-out
  (p1 ≳ 0.1) means D ≳ 20/h at the nominal flow, and still several per
  hour at a quarter of it: not a useful operating point. The range
  [0, 1] of `chemostat_p1` is a duty cycle with no physical check.
* With realistic settings a whole cycle needs at most settle 5 s +
  measurement ≤ 12 s + pump-out ≤ 16.3 s ≈ 33 s; in turbidostat mode this
  holds for every setting. Measured on the simulator with hardware
  latencies, cycle start to record: 9.4 s without FP, 12.2 s with three
  FPs (four OD readings ≈ 4.4 s, each FP ≈ 0.9 s).
* The outflow rule `p2 = 4·p1 + 0.07` (and 0.25 every fifth cycle) is
  legacy and kept: the waste needle sets the volume, pump 2 only has to
  remove what pump 1 added, and the margin covers flow differences between
  the pumps and keeps the waste line clear. Above the needle it draws air,
  so the extra running costs nothing.
* Legacy stirred for what was left of the 60 s: about 39–43 s per cycle in
  turbidostat mode, about 18 s at chemostat p1 = 0.1, and from p1 ≈ 0.17
  only the 2.25 s spin-up burst (the cycle stretched to about 75 s). 
* Realistic chemostat doses are sub-second (table), so the precision of a
  pump stop matters more than its length. The HAL stops a pump at its own
  deadline, within milliseconds, with the 250 ms safety tick only as the
  backstop (`crates/chibio-hal-core/tests/precise_timing.rs`); a stop on
  the tick alone would over-dose a 0.17 s run by up to 150 %. A minimum
  pulse with accumulation over several cycles was considered and not
  done.
(Script-sleeps analysis §4 and §8, 2026-12-09; code facts re-checked
2026-12-10.)

### Legacy had no way to fail by being late
Legacy `app.py` had no protection against its own death (heater at its last
duty for ever, no pump cap beyond a sleeping thread) and almost no way to
fail by being late: a slow cycle printed "Experiment Cycle Time is too
short!!!" and carried on; a failed measurement produced a fake value or a
retry; only 20 failed multiplexer attempts ended the process. The rewrite
protects against death; ways to fail by being late are not required by its
goals and should be removed where they remain (a handler run over its 10 s, in which it only computes, is terminated and
only reported; the script stays active).
(Timing review section 2.6, 2026-12-09.)

## Timing and concurrency

### Why the timing constants are what they are (and which to leave alone)
The timing review went through every time-based constraint. Its result for
the ones that exist today:

| Constraint | Value | Basis | Cost of a false firing |
|---|---|---|---|
| Watchdog toggle | 50 ms high / 150 ms low | hardware, legacy; reactors drop out 1.5-1.9 s after the last toggle; measured period <= 221 ms under load (factor ~7) | all reactors lose power |
| `boot_wait` | 2 s | legacy | none |
| Heater / UV TTL | max 120 s; adapter uses min(max, 30 s), refreshed at every renewal (10 s) | generous against a thermal scale of minutes; expires only after three missed refreshes | off until the next refresh |
| Lease | 30 s, renewed every 10 s, retry 2 s | arbitrary, sensible: about five attempts before expiry | outputs of that owner off, stirrer spins up again |
| `max_pump_run` | 300 s | loose: about one vessel volume at ~4 ml/min | none (a cap) |
| Interlock read | every 2 s while heating | far tighter than the physics, cheap | delays the over-temperature check only |
| Safety tick | 250 ms | backstop for lease/TTL expiry; pump stops and spin-up steps have their own exact deadlines | none |
| Stuck executor | 5 s without a heartbeat | hung I2C call: TTLs cannot be enforced on that slot | all reactors power-cycled |
| Bus fault / recover | 10 s / 1 s | arbitrary | all reactors power-cycled, again every ~15 s while the fault lasts |
| Jam back-off | 30, 60, 300 s | arbitrary | none |
| Power cycle | 3 s off; no rate limit (re-probe back-off 30/60/300 s) | 3 s against the measured 1.5-1.9 s drop-out (1.1 s margin; 0.8 s against the watchdog chip's datasheet maximum of 2.24 s) | ~6 s global outage |
| Liveness poll | every 5 s, 6 failures, `ping` with 10 s | patience for a hung child | SIGTERM, then SIGKILL after 30 s |
| Ready timeouts | HAL 120 s, reactor 600 s | joining a long experiment reads its records first | kill + respawn |
| Respawn back-off | 1 s ... 60 s, reset after 60 s uptime | crash loops; all reactors are unpowered while the HAL is down | up to 60 s without the HAL |

These fail cheaply or are dictated by the hardware; the review recommends
leaving them alone. No cascade was found in which a timeout leaves an
output on: they all fail safe for the hardware and expensive for the
experiment. RPC deadlines are not a safety mechanism (the HAL keeps outputs
safe); they only free a caller from a hung peer, so they are few and
generous (30 s default) and must never fire on a peer that is merely slow.
(Timing review sections 1-4, 2026-12-09.)

### Stuck-executor rule: what counts as progress
A backend call that returns Ok, NoDevice or an ordinary bus error is a
heartbeat; one that ends in `BusJam`, `Mux` or `Timeout` gives no credit, so
a job that keeps selecting a jammed slot is still stuck. With jobs leaving
their loops on a jam, a jam costs one failed call plus the emergency-off
burst (about 2.5-3 s without a beat), below the 5 s limit. What is no longer
bounded is the total length of one job: front-of-queue safety passes of
that slot wait for the whole job, bounded only by the job's structure
(spectrum: <= 255 steps, about 0.9 s per shot). Legacy powered everything
down only after 20 failed multiplexer attempts, never because something was
slow.
(Timing review T11 and its fix review, 2026-12-09.)

### Scan confirmation: what holds during the delay
While a Ready reactor that did not answer a probe is being confirmed, the
device stays Ready with all its bookkeeping, so TTL, lease expiry, the
interlock and safety passes keep working (their failures feed the
five-failure fault path). The bookkeeping is dropped only afterwards, in
the same critical section as the "unconfirmed off" mark and the all-off
job; the escalation deadline is the remaining TTL from its absolute expiry
and does not move. `auto_scan` and the re-init scan sleep on the
maintenance thread, so `powercycle_tick` and bus recovery can be late by
<= 0.6 s plus two probes. Only periodic scans confirm; `reprobe_slot` is
immediate. The periodic scan is about 40 000 probes per reactor in four
weeks; the soak saw 0 transient errors in about 800.
(Timing review T16 and its fix review, 2026-12-09.)

### Kernel I2C timeout is the driver's
The HAL does not set `I2C_TIMEOUT` (`crates/chibio-hal/src/i2c.rs`); the
driver's own applies. The stock omap-i2c driver waits 1 s; the device's
kernel carries a Chi.Bio patch that cuts a failed transfer to about 50 ms
(according to the Chi.Bio forum, docs/hal.md 1.2; not measured by us). Every
select of a dead slot costs that plus a mux reset (>= 200 ms) with the
shared bus lock held, which is why jobs stop using a slot after the first
jam.
(Timing review, method notes and T11, 2026-12-09.)

### Watchdog thread and logging under the state lock
HAL threads log with `tracing` to stderr while holding the state lock, and
the watchdog's `gate()` takes that lock every cycle. If journald ever
blocked the pipe for more than a second, the watchdog would stall and the
reactors would lose power (the safe direction). Inferred, never observed;
the soak shows no sign of it.
(Timing review T1, 2026-12-09.)

### A hung HAL lives about a minute before it is replaced
Six failed `health` polls (30-90 s) plus the 30 s SIGTERM grace pass before
SIGKILL. In that time the outputs are bounded inside the HAL: leases (the
reactors cannot renew through a dead RPC side), heater/UV TTL, pump cap,
interlock, and the watchdog gate (a blocked state lock or a stuck executor
stops the toggling). On SIGTERM the HAL stops serving, runs all-off, then
stops the watchdog. A killed HAL leaves all reactors unpowered for the
respawn back-off; every adapter then gets `LeaseExpired`, re-acquires and
re-applies. With the watchdog disabled, a hung or failed all-off at
shutdown leaves outputs on.
(Timing fix review item 2; concurrency review section 4.3, 2026-12-09.)

### Pause
The run is paused after three failed HAL polls (3 s deadline each, every
2 s: about 15 s against a hung HAL) or at once on a refused connection.
Until then handlers keep starting and the adapters keep renewing; the HAL
bounds the outputs. A HAL restart inside
the debounce window (no pause) is still seen through `started_at` and
re-applied once.
(Timing fix review M2 and item 5, 2026-12-09.)

### Lock edges added after the lock inventory was written
Reactor process: `adapters.st -> view` (leaf, what `status()` reads);
`host.op -> host.inner`; `host.inner -> Store`
in `stop` and `start`; `Slot.timers -> ctx.state` (a handler's commit and
its `after` timers, and `snapshot`, are one critical section). Supervisor: `Coalescer.last`
replaces `scan_op` at the same rank; `end_experiment` holds `current`
across its two file writes. HAL: `Exec.state -> heart` (heartbeat), and the
clock is read under the state lock in the paused-write path. The adapter
thread still holds `adapters.st` across its HAL calls by design; nothing a
status or script path needs waits for it.
(Concurrency fix review section 2; timing fix review, 2026-12-09.)

### Virtual clock: deadline waits in the HAL use real time
`OneShot::wait_take_until` (`crates/chibio-hal-core/src/oneshot.rs:48-66`)
computes the time left from `Instant::now()` and waits on the injected
clock: request deadlines are real-time even on a `VirtualClock`. Production
is unaffected; tests that combine request deadlines with virtual time must
know it. Likewise work handed over by a non-participant thread (an RPC
thread pushing a job) is not synchronised with virtual time unless the
caller holds a `Hold`.
(Concurrency fix review, C4 row; concurrency review section 4.7,
2026-12-09.)

### `all_off` fails during a watchdog pause
While the HAL is paused (watchdog stopped, reactors being powered down)
`all_off` and `all_off_everywhere` return `Unavailable` instead of claiming
success; nothing can be written then. Only `chibioctl` calls them; the HAL's
own shutdown just logs the error.
(Concurrency fix review, C11 row, 2026-12-09.)

## Storage, time and measurements

### Flash writes: what was measured and why the design is as it is
eMMC writes per reactor and day, from `/sys/block/mmcblk1/stat` on the
device (idle system: ≈ 45 MB/day device-wide in one run, ≈ 160 in
another):

| Storage | MB/day per reactor |
|---|---|
| first design: checkpoint directory per minute + rewritten JSON packets | ≈ 700 (for ≈ 2.6 MB of payload) |
| SQLite, 4 synthetic writers, checkpoint in every commit, WAL checkpoint every minute | ≈ 190 |
| SQLite, real stack, checkpoint every 15 min (37 min soak) | ≈ 174 |
| current layout (below) | not measured on the device |

The volume is per commit and per page, not per byte: each reactor commit
touches about 13 pages of 4 KiB (`sample_values` 5.1, `records` 4.0, its
index 2.5, `checkpoints` 1.0, page 1 0.9), and every change of the WAL
makes ext4 commit its journal within 5 s whether we fsync or not. Decisions
that follow from it (user, 2026-12-09):
* one checkpoint row per device, zlib-compressed and overwritten in place:
  it fits in one page, so a checkpoint in every commit costs +1 page (+8 %);
* the WAL is checkpointed into the database every 15 min instead of every
  minute: 119 instead of 657 database pages per 15 min for four reactors
  (host measurement); in total 915 instead of 1417 pages per reactor-hour;
  the WAL holds ≈ 3.3 MB after 15 min with four reactors (alert at 64 MB);
* the page size stays 4096 (page cache, ext4 and the eMMC work in 4 KiB or
  more, so smaller SQLite pages would still cost whole 4 KiB writes);
* `STRICT` tables stay.
Alternatives measured on the development host (NVMe, not the eMMC; one 400 B
record and one 4 KB checkpoint per commit, 1440 commits per day):

| Option | fsyncs/commit | MB/day |
|---|---|---|
| JSONL append + one checkpoint file (tmp, fdatasync, rename) | 2–3 | 125–146 |
| SQLite WAL, `synchronous=NORMAL` | ≈ 0 | ≈ 32–60 |
| SQLite WAL, `synchronous=FULL` (page 1024) | 1 | ≈ 62 (42) |
| SQLite rollback journal, FULL | 4–5 | 172 |
| redb 2.6.4 / fjall 2.11.2 | 1 | 53 / 43 |
| one append-only log, 1 fdatasync | 1 | 48 |
| same, preallocated, pwrite + fdatasync | 1 | ≈ 13–22 |

The floor for an append that changes the file size is ≈ 28 KB per
fdatasync (ext4 journal). SQLite was chosen over the file log for its
maturity and standard tooling; redb and fjall have opaque formats and no
advantage; sled 1.0-alpha does not build for armv7 (64-bit `usize`
assumed). Binary cost of bundled SQLite: +1.2 MB. Crash safety is tested by
killing several writer processes at random
(`crates/chibio-control/src/storage/db/crash_tests.rs`); power loss is left
to SQLite and was not tested on the device. The benchmark program and
script used for these numbers (`sqlite_bench`, `sqlite-s0.sh`) are not in
the repository. Device results: docs/measurements/validation-2026-12-09.md,
"Flash write volume" and "SQLite storage soak". (Storage options research
and SQLite storage plan §14–16, 2026-12-09.)

### Flash writes: what the file-based storage taught
Measured before the move to SQLite: about 0.7 GB/day per reactor with a
checkpoint directory and a rewritten record packet every minute, and about
0.16 GB/day for the idle system. Only about a quarter of the per-reactor
volume was payload; the rest was attributed (inferred from the residual,
not measured) to journal and metadata writes of about 12 fsyncs, 8 inode
creations and 9 unlinks per minute, roughly 30 KB per fsync on ext4. The
lever is therefore the number of fsyncs, not the size of what is written;
compact JSON alone would have saved under 10 %. Going below about
0.1 GB/day per reactor has little value next to the idle volume.
(Independent review §5, 2026-12-09; figures not re-measured.)

### RPC cost on the device
`crates/chibio-rpc/tests/latency.rs` (release build, blocking facade, JSON
over a Unix socket, one caller; on the device:
`deploy/device-test.sh -p chibio-rpc --release -- --nocapture`):

| Call | Host median / p99 | BeagleBone median / p99 |
|---|---|---|
| unit-returning (`release`, `ping`) | 43 / 69 µs | 1.6 / 1.9 ms |
| `variables` (4) / `records` (4) | 66 / 93 µs | 2.3 / 2.6 ms |
| `devices` (8 reactors) | 126 / 177 µs | 3.5 / 4.0 ms |
| `status` (4 scripts) | 139 / 200 µs | 3.8 / 4.1 ms |
| throughput, 4 callers, one connection | ≈ 56 000 /s | ≈ 790 /s |

Most of the 1.6 ms is CPU time on the single 1 GHz core (client thread, two
runtime threads, blocking pool, JSON). A `chibioctl` call costs 155–175 ms,
mostly process start-up. A hand-rolled JSON RPC was planned as a fallback
in case tarpc did not work on armv7/musl; it was not needed. (RPC
specification §9–10, 2026-12-09.)

### What the device validation showed
Full results: docs/measurements/validation-2026-12-09.md. Points worth
knowing without reading it:
* the whole stack with two reactors uses ≈ 27 MB RSS and ≈ 2.4 % CPU; the
  reactor processes grow from 4 to 8 MB while their in-memory buffers fill,
  then stay flat;
* 6.7 h soak on two reactors: no bus error, no multiplexer reset, 4.99
  watchdog pulses per second;
* with a 35 °C target, single IR readings reached 35.69 °C during settling;
* all runs had pumping off.
(On-device validation, 2026-12-09.)

### Clock: details not covered elsewhere
* `systemd-timesyncd` saves the last known time
  (`/var/lib/systemd/timesync/clock`), so a time the user confirmed also
  improves the clock at the next boot without network.
* A script event for "the clock was confirmed, experiment time jumped by
  `gap`" was considered and not built; scripts see only the shifted time.
* Tests that set the device's clock must restore NTP afterwards
  (`timedatectl set-ntp true`).
(Refactoring plan §5.5, 2026-12-09.)

## Project

### Non-goals that still hold
* **No authentication.** `chibio-web` listens on `0.0.0.0:80`
  (`deploy/chibiosq-web.service`) and anyone on the network can actuate the
  reactors through it; the control sockets rely on file permissions
  (everything runs as root). The device is assumed not to be reachable from
  the internet.
* **No operating-system upgrade.** The device stays on Debian 10. One
  consequence: the experiment databases use `STRICT` tables, which need
  SQLite ≥ 3.37; the device's own `sqlite3` and Python (3.27) cannot read
  them. Use `chibioctl` (export, `checkpoint <device>`) on the device, or
  copy the database to a newer machine.
* **Control algorithms are ported, not improved**; suspected improvements
  are todos (CLAUDE.md, "Keep legacy quirks").
(Refactoring plan §1 and SQLite storage plan §14, 2026-12-09.)

### Risks that remain by design
* **The HAL is a single point of failure.** When it exits, the watchdog
  stops, every reactor loses power and is re-initialised afterwards
  (`boot_epoch`); the reactors' processes re-apply their outputs. Hence: the
  HAL is kept small, the supervisor restarts it, and state is persisted.
* **The trip time of the hardware watchdog circuit varies.** The reactors
  drop out after 1.5–1.9 s (measured); the chip's datasheet allows
  1.12–2.24 s (docs/hal.md 1.2). The legacy
  timing (50 ms high every ≈ 200 ms, 2 s wait at start) is reused; the
  design assumes that any HAL restart trips it. Measured jitter of our
  pulse: docs/measurements/validation-2026-12-09.md, "Watchdog timing".
* **A handler interrupted by a crash may run again from the top on resume**:
  its effects were not applied, but its measurements were taken, and a run
  that finished after the last checkpoint is forgotten. The standard scripts are written so that repeating a cycle is
  harmless; custom scripts must be too.
* **Records of the last flush interval are lost at a crash** (≤ 60 s), and
  their `seq` numbers are used again after the resume (seen in the device
  kill test). After a power cut the database may fall back to the last WAL
  checkpoint (up to 15 min: commits are not fsynced one by one); records
  and controller state stay consistent with each other.
(Refactoring plan §10 D9 and §11, SQLite storage plan §16, 2026-12-09.)

### Hardware dependency: the multiplexer reset line
Clearing a jammed slot needs the multiplexer's RESET on P8_15 (`gpio47`,
`crates/chibio-hal/src/gpio.rs:6, 20`), which exists only on control boards
V1.2 and later (recent Labmaker units). On those the multiplexer loses its
power with the reactors (inferred), so a reset has no effect while the power is cut;
nor does it help when the kernel's I2C driver has crashed (docs/hal.md 1.2,
7.6). The HAL neither detects nor is
configured with the board revision: on an older board the pulse has no
effect, the bus stays stuck and the HAL ends in the global bus fault (which
is the honest answer there). Operational mitigation from upstream for
moisture-induced reactor crashes: o-rings, disconnecting the top level
ring, lower humidity; per upstream this removes most triggers. See
docs/research/FORK-ROBUSTNESS.md. (Fork robustness research §6,
2026-12-09.)
