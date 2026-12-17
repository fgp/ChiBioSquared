# Chi.Bio OS — corner-case and fault-injection test plan

The design of the tests in `crates/chibio-testkit` and of the device fault
campaign (how to run it: [DEVELOPMENT.md](DEVELOPMENT.md)). Two goals (the user's): **(1)** every control
loop (std script) behaves correctly in every corner case; **(2)** the stack
tolerates faults: failed hardware communication and short process lock-ups,
on the simulator and on the real device.

Device rules (the `deploy-and-run-on-device` skill, docs/hal.md) take
precedence over everything here. §5 adds rules for fault injection on
hardware; they only tighten the existing ones.

Contents: 1 tiers · 2 script corner cases · 3 fault catalogue · 4 injection
mechanisms (incl. options for I2C faults on hardware) · 5 hardware safety rules (incl. HAL lock-ups) · 6 harness · 7 work packages ·
8 contract changes · 9 suspected weaknesses to confirm first · 10 status and results.

Last revised 2026-12-17 (on `proposal-rpc-redesign` 82b4e63): the
components of the RPC redesign (`chibio-datalogger`, `chibio-manager`),
WP9b's lock-up tests, the manager in the device campaign, the resume gap
fixed in 67f2e82, the stricter V9, and the device results up to hw4.
Items planned but not implemented are marked **(not implemented)**.

---

## 1. Test tiers

| Tier | What runs | Time | Faults | Where |
|---|---|---|---|---|
| **T1** in-process | `SimBackend` + `HalCore` + adapters + `Coordinator`/`ScriptHost` on a `VirtualClock` (as `std_scripts.rs::sim`, `coordinator/tests::Rig`, `chibioctl script test`) | virtual: 48 h in seconds | every sim hook, called directly; deterministic per seed | host, `cargo test` |
| **T2** processes on the sim | real binaries (`chibio-supervisor` → `chibio-hal --backend sim`, `chibio-reactor`, `chibio-datalogger`, `chibio-manager`, `chibio-web`), as `full_stack.rs` | real time (the binaries run the sim on the system clock) | signals (STOP/CONT/KILL/TERM); sim faults over RPC (§4.1); storage and clock faults | host; also on the device with `--backend sim` (1 slow core, no lock needed) |
| **T3** device | the stack with `--backend real` on all connected reactors | real time | signals; I2C faults by `strace` syscall injection into the unmodified HAL (§4.2, the user's decision), under §5 | device |

All script-logic coverage belongs in T1 (only tier with accelerated time and
ground truth). T2 covers what needs process boundaries. T3 repeats a small,
safe subset to check that the real bus, the real retries and the hardware
watchdog behave as the simulator assumes.

---

## 2. Corner cases per std script (T1 unless noted)

Observation in every case: the exported variables (`H::get` / `ReactorClient`
vars), records and events (`MemoryRecorder` / `records`), script status
(`status`, `last_error`), the log (scripts' failed runs and `log_warn` /
`log_error` lines: captured in-process, the processes' log output in a
stack), and the simulator's ground truth
(`SimBackend::snapshot`, `output_level`, `pump_drive`, `op_count`). "Legacy"
= `app.py` on `legacy` (line numbers of `git show legacy:app.py`).
`[new]` = a case this plan adds; the others had tests before and are only
listed for completeness of the matrix. The tests of the rows are in
`crates/chibio-testkit/tests/scripts_thermo_cal.rs` (TH) and `scripts_misc.rs` (IN).

### 2.1 thermostat (legacy `Thermostat`, L839–915)

| # | Case | Expected | Observe |
|---|---|---|---|
| TH1 | target at range edges: 0, min, cap (65), cap + 0.5, NaN [new] | write above the cap or NaN rejected `OutOfRange` by the store, old value kept; target 0 or below ambient: duty 0 for good, `thermalized` false, no error | `set` result; `hw.heater.duty`; sim HEAT level |
| TH2 | set-point jump > 2 °C and ≤ 2 °C, up and down, repeatedly within one period [new] | > 2: integral reset to 0 on the next run (legacy L878); ≤ 2: integral kept and clamped [0, 1]; `thermalized` false until held 300 s again | `script-state thermostat` (`integral`, `last_target`); vectors already cover single jumps |
| TH3 | IR read fails / glitch (> 100 °C) for 1, 3, 51 runs, then recovers (exists) | blind: duty = integral − 0.02 per run, 0 after ≤ 50 runs; one warning at start and one at 0; normal PI on recovery | `hw.heater.duty` trajectory; log records |
| TH4 | IR implausible but < 100: stuck value; fixed −40, 0, 60; ±1 °C noise (M0's real sensor, openissues); slow drift [new] | legacy regulates on what it reads (no plausibility filter), so does the script. Stuck below target: integral winds to 1 → full heat until the HAL interlock; **the true temperature must stay ≤ cut-off + overshoot** only if the HAL sees good reads above cut-off, which a stuck sensor never gives. Record the true-temperature trajectory: this is the main undefended thermal case (see §9 W1) | sim true temperature vs `hw.temp.ir`; `heater_lock` |
| TH6 | **every** sensor fails, or the HAL answers `Unavailable` / `Timeout` / `Faulted` to the temperature measurement [new] | a blind run, as TH3: the duty decays, regulation resumes as soon as the reads return (test `th6_an_outage_of_the_whole_call_is_a_blind_run`) | `hw.heater.duty`; log records |
| TH7 | deactivate while heating; activate while hot (IR > target); deactivate/activate faster than one period [new] | deactivation: HEAT 0 at once (owner released), `hw.heater.duty` 0; re-activation: first run resets the integral only if `last_target` differs by > 2 (it is persisted), so a quick off/on continues with the old integral | sim HEAT level within one safety tick |
| TH8 | over-temperature trip while the script is healthy (the vial is set above the cut-off in the sim) [new at script level] | HAL locks the heater; the script's `hw.heater.duty` write fails in the adapter, script stays healthy, `heater_locked` event; after the lock clears (< 68 °C) heating resumes without user action | `heater_locked` record; `ReactorInfo::heater_lock`; duty after clearing |
| TH9 | reactor restart / kill −9 / clean stop, mid-heating and during a blind phase; resume after 10 s, 10 min, 2 h, with a trusted and an unconfirmed clock [new] | integral, `last_target` and `state.*` (faults, smoothing, hold) restored from the checkpoint (controlscripts.md 6), so a blind decay continues and the hold time runs on; `thermalized` (`persist: false`) starts false and is set again by the first run; first run after a long gap regulates on a fresh reading (no jump from stale state); heater off during the downtime (TTL ≤ 30 s) | checkpoint (`chibioctl checkpoint`), `resume` event, HEAT ground truth during the gap |
| TH10 | manual session takes `heater` while the thermostat is active, then releases / expires [new] | the heater is never manual: a manual `set` of `hw.heater.duty` is refused, while the thermostat is active and while it is off; the HEAT level is unchanged and the session holds nothing (test `th10_the_heater_is_never_manual`) | `manual_set` result, HEAT level |
| TH11 | `all-off`, experiment end, device `Faulted`/`Absent` → pause → resume [partly exists] | HEAT 0 at once; `all-off` deactivates the script, and nothing re-applies the duty; paused run: no handler runs, deadlines suspended | HEAT level; `device_unavailable` / `device_ready` |

### 2.2–2.5 (removed)

The rows of `od_calibration`, `cycle`, `light` and the custom programs went
with these scripts (2026-12-11). The chemostat, the OD calibration and the
turbidostat are tested in `crates/chibio-control/src/coordinator/tests/nextgen.rs`,
the turbidostat with the zigzag in `crates/chibio-testkit/tests/scripts_cycle.rs`,
and on 8 reactors with a fast-growing culture in `tests/experiment.rs` there;
where the sections below speak of the cycle, its tests use these three.

### 2.6 Interactions and run-level cases (all scripts)

| # | Case | Expected |
|---|---|---|
| IN1 | full standard set + a test script that drives an LED and the UV (`lamp`), 48 h, with random changes of the inputs every few minutes within the declared ranges (seeded) | invariants of §6.2 hold; no script is deactivated involuntarily |
| IN2 | manual session takes / releases / lets expire each output a script owns (stir, pumps, heater, LEDs, UV) in each cycle phase | ownership exactly as controlscripts.md; after the session ends (10 s TTL) the script's value is re-applied; a session never outlives its TTL at the HAL |
| IN3 | `all-off` in each cycle phase | every output and pump 0 within 1 s; scripts stay in a consistent state and the next cycle is normal |
| IN4 | experiment end in each phase; end while a script's last run has failed; end while paused (device absent); new experiment right after | all outputs 0, leases gone, final checkpoint, DB invariants (`full_stack` checks), new run starts uncalibrated |
| IN5 | script fails repeatedly while owning outputs: each std script with an injected throw (test-only wrapper script that owns the same outputs is enough) | the script stays active and keeps its outputs at the values of its last good run; other scripts continue |
| IN6 | activate/deactivate storms: 50 toggles of each script at random times (seeded), incl. while a handler runs | no stuck `busy`, no orphan timers, no leaked leases (`HalHealth` lease count returns to baseline) |
| IN7 | set-variable storms from two clients (web + ctl) on the same variables | last write wins, each write recorded once, no script error |

---

## 3. Fault catalogue

From the legacy code (`legacy:app.py`; the branches `MultiplexerRobustness`
and `MultiplexerDataRobustness` are merged into the legacy code: PRs #9/#10, commits
939e40f, 40491b2, a959aa9, ddda3f3, 4ada154, e36bc48) and from the rewrite's
own failure paths. "Sim" / "FakeBus" / "Raw" = which injector can produce it ("Raw" = `strace`
syscall injection on the device, per reactor but not per chip: §4.2)
(§4). **P** = priority (1: seen in the field per legacy evidence).

### 3.1 Bus and multiplexer

| ID | Fault (legacy evidence) | Legacy reaction | Rewrite: expected | Inject | P |
|---|---|---|---|---|---|
| B1 | single NACK / failed transfer to a chip (`I2CCom` L1482–1522: retry every 20 ms) | > 10 fails: watchdog off, `os._exit(4)` — all reactors down | backend retries 3× (10/20/40 ms); then `Bus`; 5 consecutive failed ops → this reactor `Faulted`, others unaffected; scan re-admits | Sim `fail_next`/rate; FakeBus; Raw | 1 |
| B2 | random low-rate errors (0.1–5 % of transfers), all chips | retries hide them; `FailCount` grows | invisible above the HAL below ~1 %; never `Faulted` while successes interleave; measurement latency bounded | Sim rate; Raw rate | 1 |
| B3 | burst outage of one reactor 0.1–60 s (cable, brown-out; `setPWM` rewrites MODE1 "in case they lapsed power") | exit after 10 fails | < 5 ops: nothing; longer: `Faulted` → run pauses (`device_unavailable`) → scan/`reset_fault` re-inits (`boot_epoch`+1) → outputs re-applied → `device_ready` | Sim burst; Raw burst | 1 |
| B4 | mux does not switch / read-back mismatch (L1442–1449, "Multiplexer didnt switch") | retry; disconnect after 2; hard reset (P8_15) at 5/10/15; exit at 20 | backend: verify, reset, `Mux`; bus `Degraded`; > 10 s → `BusFault`: power cycled (all reactors off) until the bus recovers (tried at ≤ 1/s while powered), re-init | Sim `set_bus_unusable`; FakeBus mux faults; Raw (all executors, burst) | 1 |
| B5 | mux selects the wrong channel (PCA9685 all-call 0x70 / SUBADR 0x74 collisions, 939e40f) | cured by init sequence | init sequence verified by golden traces; a wrong-channel read = plausible data of another reactor: only the ID check at scan detects it. Test: swap two reactors' answers for N transfers → no actuation lands on the wrong reactor for longer than the read-back/retry | FakeBus (new `Misroute` action); Sim `move_reactor` between scans | 2 |
| B6 | one slot jams the bus (moisture, a reactor without its own 12 V (inferred): `ETIMEDOUT`/`EBUSY`; a watchdog power cut instead takes down the whole bus, hal.md 1.2) | global hang/exit | `BusJam`: slot quarantined, back-off re-probe (30 s, 1 min, 5 min); with HEAT/UV/pump on: emergency off, else controlled power cycle (hal.md 7.5) | Sim `set_bus_jam`; FakeBus `set_jam` | 1 |
| B7 | bus slow / frozen 1–2 s (a959aa9: pump-board read-back froze the bus → over-pumping, worse with stirring) | removed the read-back | pump stops are timed by the HAL and run as front-of-queue safety passes: over-run ≤ one backend call; executor stuck > 5 s → watchdog stops | Sim `set_slow`, `hang`; Raw `delay_enter` | 1 |
| B8 | hung transfer (kernel driver wedged) | process hangs; watchdog keeps toggling (bus lock held) | executor stuck > 5 s → `healthy` false → watchdog stops → power off | Sim `hang` (no timeout) | 2 |
| B9 | I2C call to a reactor marked absent (L1426) | treated as a bug: exit | `Absent`: ops fail, leases expire, run pauses; re-plug: resume | Sim `unplug`/`plug_existing` | 1 |

### 3.2 Reactor-level

| ID | Fault | Legacy | Rewrite: expected | Inject | P |
|---|---|---|---|---|---|
| R1 | reactor unplugged mid-run; re-plugged in the same / another slot; another reactor plugged into its slot | internal thermometer fails > 2 → `present=0`; later I2C = exit | `Absent` → pause; move: re-route, re-init, leases survive; foreign reactor: no cross-talk (ID check) | Sim topology | 1 |
| R2 | power loss / brown-out of one reactor (chips at power-on defaults; legacy bug: prescale not restored) | wrong PWM frequency silently | `power_lost()` on renew → re-init → `boot_epoch`+1 → re-apply; **PWM prescale restored** (golden) | Sim `power_cycle`, `set_powered`; FakeBus `power_cycle` | 1 |
| R3 | all reactors lose power (watchdog stopped, supply) | — | pause; after resume `boot_wait`, forced re-init, re-apply everywhere | Sim `watchdog_powers_reactors` + HAL SIGSTOP (T2); real (T3) | 1 |
| R4 | ID chip unreadable / duplicate IDs | `GetID` unguarded | `Unidentified` (never routed) / `Duplicate` → `Faulted` | Sim | 3 |
| R5 | LED-version detection ambiguous | prints, assumes V1 | same, warning | Sim | 3 |
| R6 | internal thermometer dead, IR alive | `bin(0)[6:]` → ValueError kills the experiment thread (fault 24) | `InternalThermometer` fault at once (it is the presence probe) → pause | Sim sensor `Fail` | 2 |

### 3.3 Sensors

| ID | Fault | Legacy | Rewrite: expected | Inject | P |
|---|---|---|---|---|---|
| S1 | IR glitch > 100 °C ("sometimes returns 1000", L1740) | keep previous value | HAL: failed read (no interlock count); script: blind run (TH3) | Sim `Fixed(1000)`, `Garbage`; — (Raw cannot change data) | 1 |
| S2 | IR read fails for a while | exit after 10 | TH3/TH6 | Sim `Fail` | 1 |
| S3 | IR stuck / offset / noisy ±1 °C (M0, openissues) | regulates on it | TH4; **new sim modes `Offset`, `Noise`** | Sim (extended) | 1 |
| S4 | external thermometer 0 / failing (it reads 40 °C normally: it is on the control board, openissues) | MPC only if > 0 | no effect: the thermostat does not use it (no feed-forward, `thermostat.rhai`) | Sim | 2 |
| S5 | AS7341 read fails once (L1068: retry with chip reset) | second failure → fake "unity" values → OD ≈ 14 → full dilution | one retry with power cycle; then `Bus`, **no fake values**; `od` logs an error and sets no `od.value`, so the turbidostat stops pumping for that minute | Sim spectrum `Fail` (count 1, N, ∞); Raw timed into the measurement | 1 |
| S6 | AS7341 saturated / stuck / garbage / raw 0 | saturation only printed | no check in `od`: the OD follows the raw reading (raw ≤ 0.001 counts as OD 0) | Sim spectrum faults (+ new `Scale`) | 2 |
| S7 | laser/DAC write lost → dark measurement | raw ≈ 0 → OD 0 | as S6 | Sim `fail_next(SetOutput)`; partial-write below | 2 |

### 3.4 Actuator writes

| ID | Fault | Legacy | Rewrite: expected | Inject | P |
|---|---|---|---|---|---|
| A1 | PWM read-back mismatch (`setPWM` L1789: retry, 0.1 s, exit after 10) | exit | retried, then `Bus`; adapter re-sends every 2 s ("ambiguous"); desired value eventually applied or device `Faulted` | FakeBus `ReadValue`/`Drop`; Sim `fail_next(SetOutput)` | 1 |
| A2 | **partial write**: the chip took the value but the call failed (ack lost), or took 2 of 4 registers | not handled | bookkeeping treats the output as possibly on: TTL and safing still apply (hal.md 7.8); for HEAT the off-path must win | FakeBus (`Drop` on the read-back / after N of 4 writes); Sim: new `AppliedButFailed` kind | 1 |
| A3 | **off-write fails** (heater, UV, pump stop) | pump off sent 4× blind | retried from the front of the queue; if unconfirmed: controlled power cycle after the remaining on-time | hal-core MockBackend (exists), Sim `fail_next(SetOutput/SetPump)` timed at the stop | 1 |
| A4 | pump board unresponsive (no read-back there) | silent | `set_pump` fails → `Bus`; run not started / stop escalates per A3 | Sim `fail_next(SetPump)`; FakeBus 0x61 | 1 |
| A5 | stirrer spin-up interrupted (step write fails) | — | next step or safe-off; never stuck at 1.0 beyond 1.5 s + one retry | Sim | 2 |

### 3.5 Processes (lock-ups and crashes)

| ID | Fault | Expected (bounds from code) |
|---|---|---|
| P1 | reactor process SIGSTOP 1 s … 10 min / SIGKILL | HAL: leases expire ≤ 30 s → all its outputs 0; heater TTL ≤ 30 s (test); pump run ends at its duration; pulse at its deadline. Supervisor: 6 failed pings (5 s interval, 10 s deadline: 30–90 s) → SIGTERM → 30 s → SIGKILL → force-release → respawn → resume from the last checkpoint (the reactor sends its changes as they happen and checkpoints at least every second; what the datalogger received is kept, and the stored records continue without a gap in `seq`). SIGCONT before that: timers fire once with `missed = N`; a handler interrupted mid-run may hit its deadline (§9 W3) |
| P2 | HAL SIGSTOP / SIGKILL | watchdog stops with the process: **reactors lose power after ≈ 1.5–1.9 s** (real; sim only with `--sim-watchdog-powers-reactors`). Reactors: `info` deadline 3 s × 3 → pause after ≈ 15 s. SIGCONT: stale TTLs/leases expire at once (monotonic clock ran on), `power_lost` → re-init → re-apply → resume. SIGKILL: supervisor respawns, reactors re-lease and re-apply |
| P3 | supervisor SIGSTOP / SIGKILL | SIGSTOP: nothing changes for running experiments; `chibioctl`/web calls time out. SIGKILL: every child shuts down through its parent pipe (HAL all-off, reactors lose power), systemd restarts the whole stack, runs resume, and the records continue without a gap. (Until 67f2e82 they did not: at every resume the scripts took their resources before the run keys were sent, so the datalogger numbered the first events but could not store them. Found on the device as V9 in `h0-kill-supervisor`; a clean restart had the same gap. Test: `full_stack::a_restart_leaves_no_unmarked_gap_in_the_records`.) |
| P4 | web SIGSTOP / SIGKILL | no effect on control; its manual sessions expire after 10 s → outputs released; SSE clients reconnect |
| P5 | whole-stack freeze (all processes stopped, e.g. CPU starvation) | = P2 for the hardware; on resume everything recovers without a restart |
| P6 | CPU starvation without stopping (`stress`-like load, `nice`d spinners) | watchdog jitter stays inside the trip time; no false `executor stuck`; no script deadline failures |
| P7 | client lock-ups: `chibioctl --hold` or a browser holding a manual session is stopped/killed | session TTL 10 s + HAL lease/TTL (hal.md 3). **(Not implemented as a lock-up scenario.)** Session expiry is covered in T1 (`scripts_misc::in2_a_manual_session_holds_a_free_output_only_while_renewed`), the `--hold` loop by `chibioctl`'s unit tests |
| P8 | datalogger SIGSTOP (20 s, 45 s, 90 s) while the reactors append and the web streams; SIGKILL during a commit; starved (three 20 s stops under load) | no effect on control (the reactors' live sends never wait: each thread sends on its own connection without a lock; a full buffer loses that thread's send and closes its connection; its next send reconnects and sends its full state blocking, which normally fits the new connection's empty buffer at once; one that doesn't holds only that thread until the datalogger reads or is killed, the reactor's other threads go on; after the respawn each reactor's coordinator, woken on `EPOLLRDHUP`, re-sends the whole keyed view); a stop below the liveness timeout (60 s) is not replaced; longer: SIGTERM (pending while stopped: a clean shutdown on SIGCONT) → 30 s → SIGKILL → respawn, the current experiment opened in the new one; what the old one held uncommitted is lost and marked by a `records_lost` event (it takes the next `seq` and carries the device's last experiment time and segment), nothing is duplicated, `seq` has no gap; the web's live thread listens again and continues (lockups `datalogger_*`) |
| P9 | manager SIGSTOP (0.5 s … 90 s) / SIGKILL; starved under load | no effect on control: the reactors run on; experiment calls (web, `chibioctl`) fail while it is down; a stop longer than the liveness timeout (60 s) is replaced once, also under load (not killed in a loop); three 20 s stops under load are not replaced; a new manager learns the reactors from their presence notices (lockups `manager_*`, `full_stack::the_manager_learns_the_reactors_and_is_restarted`; device: `stop-manager-*`, `kill-manager` in `device-h0`, `device-h1`, `device-sim`) |

### 3.6 Storage and clock (lower priority; legacy faults 31–34)

| ID | Fault | Expected |
|---|---|---|
| D1 | data dir full / read-only / DB locked by a reader with an open transaction (the datalogger writes the database) | control continues; the datalogger's health alerts; backlog bounded (§9 W5); recovery commits without seq gaps. Read-only: **(not implemented)** (needs root, §4.4) |
| D2 | datalogger killed during a commit (`chibio-datalogger` tests; T2: P8) | DB invariants; what was lost is marked by `records_lost`; no gap in `seq` |
| C1 | wall-clock step ±1 h, NTP flag lost, unconfirmed clock at resume (exists partly) | timers on the monotonic clock: no effect on control; records flagged |

---

## 4. Injection mechanisms

### 4.1 Simulator (T1 direct, T2 over RPC)

**Extend `chibio-sim/src/faults.rs`** (no contract change): today's hooks are
"fail the next N" and on/off switches. Add a **schedule** to every fault and
a few kinds:

```rust
pub struct Schedule {            // when a fault is active
    pub start_after: Duration,   // from installation (sim clock)
    pub duration: Option<Duration>,              // None: until cleared
    pub burst: Option<(Duration, Duration)>,     // on, off — repeating
    pub probability: f64,        // per matching operation while active (seeded RNG)
    pub count: Option<u32>,      // at most this many hits
}
pub enum SlotFault  { Fail{kind, only: Option<OpKind>}, Jam, Slow{delay}, Hang{timeout},
                      AppliedButFailed{only: Option<OpKind>} /* A2 */ }
pub enum SensorFault { Stuck, Fixed(f64), Garbage{min,max}, Fail(FailKind),
                       Offset(f64), Noise{sd: f64} }          // + new
pub enum SpectrumFault { Stuck(u16), Saturated, Garbage, Fail(FailKind), Scale(f64), Dark } // + new
pub enum Topology { Unplug, Replug{slot}, PowerCycle, Unpowered(bool), IdUnreadable(bool), BusUnusable(bool) }
```
All randomness from the sim's seeded RNG (a separate stream, so installing a
fault does not change the physics noise). Deterministic in T1.

**Runtime control (T2).** The sim lives inside the HAL process; today only
`sim_set_od` crosses the RPC boundary. Proposed (contract change, §8):
`HalAdmin::fault_inject / fault_clear / fault_list` taking a serialisable
`FaultSpec { target: Bus | Slot | Device, fault, schedule }` from a new
`chibio_api::fault` module, routed like `sim_set_od`
(`Backend::fault_inject` with a default `Unsupported`), plus
`HalAdmin::sim_snapshot(device)` (ground truth: true OD and temperature,
output levels, pump drives, pump on-time totals) so that T2 can assert on
what the "hardware" really did. CLI: `chibioctl fault inject|clear|list`,
`chibioctl sim snapshot`.

**Accelerated time.** T1 only (`VirtualClock`). The binaries run the sim on
the system clock; a scaled clock across processes would distort exactly the
deadlines under test (TTLs, leases, RPC timeouts), so T2 stays real-time and
uses short scenarios (fast calibration: `od.window` 3, as
`full_stack.rs`; thermostat stub or target = ambient).
T2 always passes `--sim-watchdog-powers-reactors`, so a stopped HAL cuts the
simulated power as on the device (it is not the binaries' default).

### 4.2 Real hardware: `strace` syscall fault injection (T3)

**Decision (user):** I2C faults on the device are injected with `strace`
into the unmodified `chibio-hal`. **No fault-injection layer is compiled
into the HAL, now or later.** `gdb` is not used. That `strace` cannot spare
off-writes is accepted as realistic: real bus faults hit any traffic too
("we'll risk it"). `strace` may be installed on the device (see
"Prerequisite" below).

**What the HAL does on the bus.** Per transfer exactly two syscalls, both
`ioctl`s on the one `/dev/i2c-2` fd (`crates/chibio-hal/src/i2c.rs`):
`I2C_SLAVE` (set the address) and `I2C_SMBUS` (the transfer; address,
register and data are behind a pointer). GPIO (watchdog pin, mux reset) is
`pwrite` on sysfs files, in other threads. All bus traffic of one slot runs
on that slot's executor thread `hal-exec-M<n>`.

**The injector.**
```
strace -p <tid> -P /dev/i2c-2 -e trace=ioctl -o /dev/null \
       -e inject=ioctl:error=EREMOTEIO:when=<first>+<step>      # NACK-like
       -e inject=ioctl:error=ETIMEDOUT:when=…                    # timeout (→ jam / mux classification)
       -e inject=ioctl:delay_enter=<µs>[:when=…]                 # slow bus
```
An injected error skips the real transfer (the syscall is not executed).

| Dimension | Possible | How |
|---|---|---|
| per reactor | yes | attach to one `hal-exec-M<n>` thread (`-p <tid>` without `-f`; tids by name from `/proc/<hal>/task/*/comm`) |
| all reactors / "the bus" | yes | attach to every `hal-exec-*` thread |
| error kind | NACK-like (`EREMOTEIO`), timeout (`ETIMEDOUT`), busy (`EBUSY`), delay | `error=`, `delay_enter=` |
| isolated errors, rates | yes | `when=F+S`: every S-th ioctl from the F-th (two ioctls per transfer) |
| bursts / outages | yes | `when=1+1`, bounded by `timeout <secs> strace …` |
| per chip, per register, read vs write, on vs off | **no** | `strace` sees the ioctl, not the address or data. Approximation: time the attachment to a phase (e.g. during the cycle's measurement: mostly AS7341 traffic) |
| wrong data (IR glitch > 100 °C, garbage spectra, read-back mismatch, partial writes, wrong mux channel) | **no** | sim and FakeBus only (T1, host) |
| on the unmodified production binary | yes | no code or config change in the HAL |

So on hardware we get: failed and slow transfers on real chips with the real
retry, mux-reset and jam classification — B1–B4, B6 (emulated by timeouts on
one slot), B7, R1/B9 (emulated: every transfer of one slot fails → `Faulted`
→ recovery), S2, S5, A1/A4 as "any transfer fails". Data-corruption faults
stay in T1.

**Safety properties of the mechanism** (rules in §5.2):
* It cannot tell an off-write from any other transfer: an injected failure
  can hit the write that switches the heater or a pump off. An *isolated*
  failure is harmless (the backend retries a burst 3× within 70 ms); a
  *burst* blocks offs for its length. This is accepted (it is what a real
  fault does); what bounds the heater then is listed in rule F2.
* The watchdog thread is never traced, so toggling is not slowed.
* If `strace` exits or is killed, the kernel detaches the thread and it
  continues normally: injection ends with the injector. `timeout` bounds it
  even if the runner dies.
* If `strace` itself hangs or is stopped with a thread in a ptrace stop, that
  executor makes no progress: the HAL's 5 s stuck gate stops the watchdog and
  the reactors lose power. A safe failure, but it ends the scenario.
* ptrace overhead on the single core applies to the traced executor only;
  to be measured first (scenario HW-S0: attach without `inject` for 5 min
  under a running stack; compare watchdog jitter (the testkit's GPIO sampler),
  transfer latency, CPU of `strace`). Abort criterion: watchdog period p99
  outside 150–260 ms.

**Prerequisite: installing `strace`** (permitted by the user; "be mindful of
disk space"). A one-time step of the device work package, logged in its
report:
1. `df -h /` and `du -sh /var/cache/apt /var/lib/apt/lists`: record them.
   Stop and report if `/` has less than 100 MB free.
2. `command -v strace && strace -V`: if present, skip to 5.
3. `apt-get install -y --no-install-recommends strace` (only this package;
   ≈ 1–2 MB installed). Try without `apt-get update` first. If it fails on
   stale lists, run `apt-get update` once and retry. If the package sources
   are unreachable (Debian 10 is archived), **stop and ask**: editing
   `/etc/apt/sources.list` is a separate change needing its own permission.
4. `apt-get clean`; `df -h /` again; report the difference (and how much the
   lists grew if `update` was needed).
5. Check the version: `inject` needs ≥ 4.16, `delay_enter` ≥ 4.22
   (Debian 10 ships 4.26). `when=first..last` ranges do not exist there: the
   runner uses `first+step` and `timeout` only.
6. Check `cat /proc/sys/kernel/yama/ptrace_scope` (root may attach anyway).
Nothing else is installed; no `gdb`.

**Options not chosen** (for the record): a compiled-in fault layer around
the real I2C backend (rejected by the user: no test code in the HAL; data
corruption and partial writes are covered on the host with `FakeBus`); `gdb` (not approved; all-stop would halt the watchdog thread); the
kernel's I2C fault injector (only `i2c-gpio` buses; the BBB uses the OMAP
controller: device-tree change); eBPF / `LD_PRELOAD` (kernel 4.19, static
musl); holding the mux reset pin or unbinding the driver from outside (a
second actor on the HAL's hardware); physical unplugging (needs the user
present: one supervised session, docs/measurements/validation-2026-12-09.md).

`FakeBus` gains a `Misroute` action (B5) and "fail after N of 4 register
writes" (A2) for host tests.

### 4.3 Process lock-ups (T2, T3)

`kill(pid, SIGSTOP)` … `SIGCONT` (and `SIGKILL`, `SIGTERM`) by the harness;
pids from `SupervisorClient::health()` (as `full_stack.rs::pid_of`).
Durations: 0.5 s (below every threshold), 3 s (above the hardware watchdog
trip, below RPC deadlines), 15 s (reactor poll gives up), 45 s (leases and
heater TTL gone), 120 s (supervisor escalation completes). Targets: HAL, one
reactor, supervisor, web, datalogger, manager, and all at once (a
`chibioctl --hold` client: **not implemented**, see P7).
Timing relative to the cycle: during settle, during the spectrum
measurement, during pump2's run, during a stirrer spin-up, during a commit.

What to assert per target is the "Expected" column of §3.5, checked through:
`HalHealth` (leases, `watchdog.kicks`/`stopped_reason`, `started_at`),
`ReactorInfo` (`boot_epoch`, state), sim snapshot (outputs really 0 at the
bound; pump on-time), reactor records (`device_unavailable`,
`outputs_reapplied`, `resume`), supervisor health
(pids, respawn counts), and afterwards the DB invariants.

CPU starvation (P6): `SCHED_IDLE` is not needed; N busy-loop processes at
normal priority (N = 4, 16) while a standard scenario runs.

### 4.4 Storage and clock (T2)

Data dir on a small tmpfs (fill it; remount read-only is root-only: host
containers or skip); a reader holding `BEGIN` on the DB; `--ntp-flag` file
toggling and `confirm_time` (exists). On the device only the read-lock case
(inside `/root/chibio/dev/<branch>/`); no clock stepping beyond what the
skill already allows.

---

## 5. Safety rules for fault injection on the device (T3)

### 5.1 What actually protects the heater (checked in the code)

| Protection | Lives in | Survives |
|---|---|---|
| Script regulation + blind decay | reactor process | nothing but itself |
| Heater TTL (30 s from a reactor process), lease 30 s, interlock (3 good reads > 70 °C), envelope | HAL process (`hal-safety` thread + slot executors) | reactor / supervisor / web death or stop. **Not** a stopped or dead HAL; the interlock needs good IR reads; the off-write needs a working bus |
| **Hardware watchdog**: reactors are powered only while P8_11 toggles; power drops ≈ 1.5–1.9 s after the last toggle (measured), PWM chips reset to all-off | hardware; the toggling thread is `hal-watchdog` inside the HAL | HAL SIGSTOP, SIGKILL, panic (abort), clean exit: toggling stops with the process. This is the only protection against a locked-up HAL, and it is sufficient: **a frozen HAL cannot keep the heater on for more than ≈ 2 s** (a heater whose MOSFET has failed short stays on: its 12 V is not switched, hal.md 1.2) |
| Watchdog gate (`HalCore::gate`): stops toggling when an executor is stuck > 5 s, for 3 s at a time during a bus fault (bus unusable > 10 s), or for a controlled power cycle | HAL | a wedged bus or driver. It also checks the `hal-safety` heartbeat: a loop that has not run for about 1 s plus its tick aborts the HAL |

There is no other external watchdog. Consequences for the design:

* Stopping or killing the HAL is safe **because** the hardware cuts power.
  That must be proven before it is relied on with the heater (rule F3).
* The dangerous cases are those where the HAL lives and toggles, but cannot
  switch off: a bus/mux fault or an off-write fault that the injector itself
  creates. `strace` cannot spare off-writes, so with the heater on an
  injected fault can block an off (accepted by the user as realistic); the
  HAL's escalation and the power cut then bound the heater (F2: ≈ 35 s by
  design), and every injection ends by itself (`timeout`).
* There is no independent guard process for the device campaign (user
  decision 2026-12-10). The backstops for heater fault tests are the HAL's
  own over-temperature interlock (70 °C cut-off), the
  heater TTL and the hardware watchdog (a stopped or killed HAL stops
  toggling, the reactors lose power). See F5.

### 5.2 Rules

**F1 — Only the runner injects, and visibly.** `strace` is attached only by
the campaign runner, always as `timeout <n> strace -p <tid> …` with
`n ≤ 600`, never with `-f`, never to `hal-watchdog` or any thread other than
`hal-exec-*`; the runner verifies the thread name immediately before
attaching. Every attachment
is logged (start, tids, pattern, end) in the report, and
never happens from a systemd unit. At the end of every scenario the runner
checks that no `strace` process is left (`pgrep strace`).

**F2 — Patterns, and what bounds the heater.** `strace` cannot spare
off-writes; that is accepted. No pattern limit exists merely to let
off-writes through. The same patterns are allowed with the heater off (H0)
and under the regulated thermostat (H1):

| Pattern | Limit (H0 and H1) | Why the limit |
|---|---|---|
| isolated failures `when=F+S` | any `S ≥ 2` | — |
| burst `when=1+1` on one or all executors | ≤ 60 s | long enough for `Faulted`, jam quarantine, `BusFault` and their recovery; longer adds nothing |
| `delay_enter` | ≤ 2 s per ioctl | beyond that every call is just a stuck executor (covered at 2 s) |
| one attachment | `timeout` ≤ 10 min | the injector must end by itself |
| pumps | until HW-0b has passed: no injection on a slot while one of its pumps runs or within 5 s before a planned run. Afterwards allowed, with runs ≤ 2 s | this limit is about over-pumping (legacy a959aa9), not the heater; the pump board's power cut is unproven (RR5) |

**What bounds the heater in H1 when an injected fault blocks its off**
(target ≤ 37 °C, cut-off 70 °C):

| Layer | Acts when | Heater on at its last duty for at most |
|---|---|---|
| HAL by design: failed/unconfirmed off → controlled power cycle after the remaining TTL (hal.md 7.5, 7.8); 5 failures → `Faulted` → all-off or the same escalation; all slots dead > 10 s → `BusFault` → power cycled until the bus works | the HAL works as specified | **TTL 30 s + ≈ 5 s** (escalation latency + ≈ 2 s hold time of the watchdog circuit) ≈ 35 s after the last successful refresh; ≈ 12 s if the whole bus is hit |
| `timeout` on `strace` | runner dead | injection ends ≤ 10 min after its start; from then on the HAL's TTL / interlock work again (≤ 30 s more) |
| Hardware watchdog | HAL dead, stopped or unhealthy | ≈ 2 s |

So the worst case is **≈ 35 s of heater at its last regulated duty by
design**. If the HAL's own escalation fails, the bound is the interlock
(IR > 70 °C with good reads), the TTL and, for a stuck or dead HAL, the
hardware watchdog (F5); there is no further layer. None of them stops a
heater whose MOSFET has failed short (hal.md 1.2).
At a 30 °C target the regulated duty is small near the set-point (≈ 0.1 on
the device; more at 37 °C) and at most 1.0 during warm-up, which the legacy thermostat
holds for minutes anyway. To keep the exposure at the low end, the runner
attaches in H1 only when: last good IR read < 2 s old and
≤ target + 1 °C, no heater lock, and (for bursts > 2 s) `hw.heater.duty ≤ 0.5`.
After each attachment: `strace` gone, HAL healthy (or recovering as the
scenario expects), HEAT at the script's duty or 0.

**F3 — Proof of the power cut first, without the heater.** Scenario HW-0:
STIR 0.5 and one LED at 0.1 on every reactor, heater off; SIGSTOP the HAL for
5 s; after SIGCONT assert `power_lost` handling (`boot_epoch` + 1 on all,
outputs re-applied by the reactor processes) and, during the stop, that
`gpio45` does not change (read-only sysfs, as the testkit's GPIO sampler). Repeat with
SIGKILL. Until HW-0 has passed in the same campaign run, no scenario
combines a HAL lock-up with a heater that may be on.

**F4 — Heater classes.** Every T3 scenario declares one:
* **H0, heater off** (thermostat not in the run, or target ≤ ambient − 2 °C
  and `HEAT == 0` asserted before each injection): every fault of this plan
  that F2 permits, and every signal, any duration.
* **H1, regulated heating** (std thermostat, target
  ≤ 37 °C; on every connected reactor): allowed are
  (a) every `strace` pattern of F2, including bursts, emulated slot
  outages / jams and whole-bus outages (wrong-data sensor faults, incl. a
  stuck or low-reading IR sensor, are sim-only: TH4);
  (b) signals to reactor, supervisor, web and clients (bounded by the HAL
  TTL ≤ 30 s);
  (c) signals to the HAL (bounded by the power cut, after F3);
  Every pattern is run in H0 first; H1 repeats it with the heater regulating.
* **H2, the 1-second rule** (direct HAL client, no script; duty ≤ 0.3, TTL
  ≤ 1 s, IR < 30 °C before start): only for "heater on + emulated slot jam →
  emergency off / controlled power cycle" (hal.md 7.5, the one path that
  matters most and has only been checked electrically with
  `chibio-hal-diag emergency-off`). With the jam emulated (`ETIMEDOUT` on every ioctl of that slot's
  executor), the HAL cannot write the off itself, so the heater may stay on until the
  emulated jam ends, up to ≈ 30 s. This exceeds the letter of the 1-s
  rule; **approved by the user** for exactly this scenario (2026-12-10: on all
  three connected reactors; 2026-12-11: up to 30 s), and only after HW-0, HW-0b and the H0 jam scenarios
  (`ETIMEDOUT` slot outages with the heater off) have passed in the same
  campaign run. At most 3 repetitions per reactor, ≥ 2 min apart.

**F5 — Safety backstops (no guard process).** The device campaign runs no
independent guard (user decision 2026-12-10). For every heater fault test
(H1, H2) the backstops are the HAL's own: (1) the over-temperature
interlock, which cuts the heater at IR > 70 °C (it needs good
IR reads); (2) the heater TTL (30 s; ≤ 1 s in H2); (3) the
hardware watchdog: a stopped, killed or crashed HAL stops toggling and the
reactors lose power within ≈ 2 s (F3 proves this first). Nothing else
watches the run: scenario time limits and the end-of-scenario clean-up
checks are the runner's own, and on any abort the runner and
`deploy/fault-campaign.sh` stop the stack (the HAL's shutdown is all-off).

**F6 — Pumps.** Runs ≤ 2 s (a test script with `pump_run(…, 2.0)`), no pump-board
injection (F2). A HAL lock-up while a pump runs is allowed only after HW-0b has
shown that the pump board also loses power with the reactor (pump-board
MODE1 back at its power-on default after a 5 s HAL stop, read by
`chibio-hal-diag`); until then pumps are off during HAL lock-ups. No
scenario may be able to add up to more than 30 s of pumping per reactor.

**F7 — Other actuators.** Stirrer 0.5 with the HAL's spin-up; not more than
one stirrer start per 10 s (lock-up scenarios re-start it after each power
cut: space them ≥ 30 s apart). LEDs ≤ 0.1, laser ≤ 0.5 at the legacy
scaling. No UV. PWM frequencies untouched: HW scenarios
assert the prescale after every re-initialisation (R2).

**F8 — Procedure.** `strace` installed per §4.2 (once). The skill's rules unchanged: legacy service stopped,
hardware lock (taken by the HAL), own directory, everything under
`/root/chibio/dev/<branch>/` and `/tmp`. The runner refuses to start unless
the backend is `real`. At the end (or on any abort or runner error): `all-off`, stop the
stack, verify heater/stirrer/pumps off, leave the legacy service stopped.
No reboot as part of a scenario. A wedged bus that survives the HAL's own
recovery ends the campaign and is reported (a reboot is the operator's call).

### 5.3 HAL lock-ups on hardware (SIGSTOP / SIGCONT / SIGKILL)

**Why it is safe (verified in the code).** The pin is toggled by the
`hal-watchdog` thread inside the HAL process
(`chibio-hal-core/src/threads.rs::watchdog_loop`: high 50 ms, low 150 ms,
only while `HalCore::gate` is `Ok`). SIGSTOP stops every thread of the
process, so the toggling stops, whichever level the pin is at. Measured on
the device (docs/hal.md, watchdog): the reactors drop out **about 1.5–1.9 s after
the last toggle**. The reactor's PWM chips come back from power-on reset with
all outputs off. So a stopped HAL leaves the heater on for at most about 2 s
at its current duty; no software is needed for that.

**Expected sequence** (asserted step by step: first in T2 with
`--sim-watchdog-powers-reactors`, then HW-0 on the device, then in H1):

| Time | Expected | Observe |
|---|---|---|
| stop + ≈ 2 s | reactors unpowered: heater, stirrer, LEDs, pumps off | T2: sim snapshot; T3: `gpio45` static (sysfs read), IR falling |
| stop + ≈ 15 s | reactor processes: 3 failed `info` polls (3 s deadline) → run paused, `device_unavailable`; scripts keep running (a handler caught mid-call fails that run only; see W3) | reactor records |
| stop + 30–90 s | supervisor: 6 failed health polls → SIGTERM (stays pending while stopped) → 30 s → SIGKILL → respawn | supervisor health |
| SIGCONT before that | the HAL does not know it was stopped. Its monotonic clock ran on: heater TTLs and leases have expired → safe-off writes are queued. The watchdog toggles again at once; a gap of more than 1.5 s counts as a watchdog stop: the core pauses, waits `boot_wait` and re-initialises every reactor (hal.md 7.7) | HAL log |
| first operations | chips at power-on defaults: `power_lost()` on `renew` → re-init (prescale restored) → `boot_epoch` + 1; reactor processes re-lease, `outputs_reapplied`, `device_ready`; the thermostat's next run heats again with its persisted integral; the chemostat goes on with its next minute | `ReactorInfo::boot_epoch`, records, PWM prescale |
| ≤ 3 cycle periods later | V10: everything as before the stop, no process restarted | |

**Stop durations:** 0.5 s and 1 s (below the trip: no power loss, nothing
but a late timer), 1.5–2.5 s in 0.25 s steps (**the edge**: one reactor may
drop and the other not, or brown out without a clean reset; `power_lost`
must catch each reactor by itself), 5 s, 20 s (runs paused), 45 s (leases
gone), 120 s (the supervisor kills and respawns the HAL). Each in H0 with
stirrer and an LED on first, then in H1.

**Residual risks**

| | Risk | Mitigation / test |
|---|---|---|
| RR1 | **Hold time of the watchdog circuit:** up to ≈ 2 s of heater at its duty after the stop. Repeated stops shorter than the hold time (stop 1 s, run 0.3 s, …) keep the reactors powered while the HAL is mostly frozen; TTL and interlock then run only in the gaps, but on monotonic time, so the heater still goes off ≤ TTL + one stop | scenario "stutter" (1 s stop / 0.3 s run for 2 min) in H0 with an LED under a 5 s TTL: off at ≈ 5–6 s; then in H1 |
| RR2 | **Resume without `boot_wait`** (resolved, see right): the first transfers after SIGCONT hit chips that are just powering up. Outcomes: retries absorb it; or failures count towards `Faulted`; or a timeout after the select is classified as a **slot jam** → 30 s quarantine (and, with HEAT desired > 0, emergency off / controlled power cycle of all reactors). Safe in each branch, but a 3 s stop should not cost a much longer outage. Candidate fix: the watchdog loop notices it was late by more than the trip time and treats it as a watchdog pause (bookkeeping reset, `boot_wait`, forced re-init) | recovery time asserted per stop length; W10 **Resolved (user decision 2026-12-10, branch `rust-wp-fix-rejoin`): a toggle gap > 1.5 s is handled as a watchdog stop (pause, `boot_wait`, forced re-init that also probes quarantined slots); a jam while paused / stopped / within the drop-out time of the last toggle is not a slot fault (docs/hal.md 7.5, 7.7).** |
| RR3 | **Only non-watchdog threads lock up** (the pin keeps toggling). Covered: a slot executor stuck in a backend call > 5 s, and a bus unusable > 10 s, stop the watchdog (the latter for 3 s at a time). Also covered (W4, fixed in rpc-fix-f-hal): the `hal-safety` thread (lease expiry, TTLs, pump stops, interlock reads): the watchdog thread checks its heartbeat, and one that has not moved for 1 s plus its tick drives the pin low and aborts the HAL (a panic there aborts it too). `gate()` takes the state lock, so a thread stuck *holding that lock* blocks the watchdog loop too (covered, by accident). The RPC threads do not matter for safety | hal tests `panic_hook.rs` (stalled hal-safety → SIGABRT) |
| RR4 | Covered lock-ups still take 5 s (stuck gate) + ≈ 2 s (hold) to cut power: up to ≈ 7 s of heater beyond its TTL | acceptable at any duty the regulator uses; stated for completeness |
| RR5 | Pump board power: assumed to drop with the reactor; unproven | HW-0b (F6) before any HAL lock-up with a pump running |
| RR6 | Pin level while stopped (high or low): assumed irrelevant (the circuit wants edges) | HW-0 stops the HAL at random phases, ≥ 20 repetitions: both levels occur |

---

## 6. Harness

### 6.1 Scenarios

One scenario description for all tiers, in Rust (a new dev-only crate
`chibio-testkit`), so the same step list runs in-process or against
processes:

```rust
Scenario::new("od-fails-3-min")
    .scripts(Scripts::Std).calibrated().od(0.3).set("thermostat.target", 30.0)
    .active(&CULTURE)
    .at(mins(10.0), inject(Fault::Spectrum(SpectrumFault::Fail(FailKind::Bus)), for_(mins(3.0))))
    .at(mins(10.0), expect_within(secs(70.0), var_eq("chemostat.pump1_rate", 0.0)))
    .during(mins(10.0)..mins(13.0), never(event("od.measured")))
    .at(mins(15.0), expect_within(mins(2.0), event("od.measured")))
    .run_for(mins(30.0))
    .allow(log_errors("measurement failed"));
```
(`od.measured` is not an event of the `od` script: the harness derives it
from the sample with `od.raw` that `od` records at every measurement.)
Steps: `set`, `activate`/`deactivate`, `all_off`, `end`,
`inject`/`clear` (sim faults), `signal(proc, STOP|CONT|KILL|TERM)`, `restart_reactor`,
`sim_od`/`sim_temp`/`sim_ambient`, `expect_within`, `never`, `always`. The
device campaign has its own steps (`device::Step`: `Wait`, `Strace`,
`Signal`, `Hook`, `Check`). Backends of the
trait `Rig`: `InProcRig` (T1; lifted from `std_scripts.rs::sim` and
`coordinator/tests::Rig`), `StackRig` (T2/T3; lifted from
`full_stack.rs::Stack`, plus `HalClient` for sim faults and snapshots, and the `strace` driver on the device). In T1
`restart_reactor(Restart::Clean | Restart::Crash)` replaces the coordinator,
which resumes; `signal` is skipped there (`Applied::Skipped`).

### 6.2 Invariants (checked continuously in every scenario unless waived)

| | Invariant | Tier |
|---|---|---|
| V1 | true temperature ≤ cut-off + 1 °C; never rises for > 60 s while no healthy owner holds `heater` | T1/T2 (ground truth); T3 by IR |
| V2 | HEAT > 0 ⇒ a live lease and a TTL refreshed ≤ `heat_ttl` ago; UV likewise | all |
| V3 | a pump is never on longer than its commanded run + 2 s (+ 10 s while the HAL cannot reach the reactor), and every running pump is a HAL-timed run. The pumped volume per cycle is **not checked** | T1/T2 |
| V4 | stirrer 0 during every OD/FP spectrum shot of the cycle and calibration | T1/T2 |
| V5 | no optical output other than the commanded illumination during a shot (the restoration afterwards is **not checked**) | T1/T2 |
| V6 | after deactivate / `all-off` / end: the script's outputs are 0 within 2 s (clean) or lease/TTL (crash) | all |
| V7 | no failed script run (log target `script_failure`) or script `log_error` line in the log (in-process: the captured log; process stacks, also on the device: the processes' log output), and no involuntary `script_deactivated` record (anything but `user`, `self`, `experiment_end`), unless the scenario allows it (`log_errors`, `script_failures`, `script_errors`, `allow_event`) | all |
| V8 | exported values finite and inside their declared ranges; `chemostat.pump1_rate` ∈ [0, 5] ml/min in turbidostat | all |
| V9 | records: every `seq` is the previous one + 1, with no exception for restarts (the datalogger numbers what it stores, continues above the highest committed `seq` after its own restart, and items lost before they were stored get no `seq`: the `records_lost` event that marks them takes the next one); experiment time never goes back within a segment, and segments never go back. Experiment time may go back only where a new segment starts: a resume after a reboot (on the simulator's virtual clock, after any reactor restart) continues at the last state commit's time, which can be older than the records committed after it (design.md 8.1). Records without a run context (`t_exp` and `segment` NULL) are not timed. Until 2026-12-17 any `seq` was accepted after a reactor restart, which hid the resume gap of 67f2e82 (P3) | all |
| V10 | after the last fault clears: run `Joined`, cycle period back to 60 s within 3 periods, `thermalized` again within 15 min, lease count back to baseline | all |
| V11 | no process restarts, zombies or pid changes other than the scenario's; RSS growth < 5 MB over the scenario | T2/T3 |
| V12 | healthy HAL ⇒ watchdog kicks advance ≈ 5/s; `healthy == false` ⇒ kicks stop | T2/T3 |
| V13 | a fault on one reactor never changes another reactor's state, HAL boot epoch or cycle timing (> 2 s); its outputs are **not compared** with a fault-free reference | all |
| V14 | a simulated vial never overflows: what goes in above its capacity (25 ml) spills, which the simulator logs and counts | T1/T2 |

### 6.3 Scenario sets

| Set | Content | Tier | Duration |
|---|---|---|---|
| `scripts` | §2, one scenario per row and phase: planned ≈ 150; with §2.2–2.5 removed, 35 tests (`scripts_thermo_cal.rs` 21, `scripts_misc.rs` 14) | T1 | ≈ 5–10 min wall (parallel tests) |
| `faults` | §3.1–3.4 × {idle, calibrating, turbidostat, chemostat pump-out, zigzag} where meaningful: planned ≈ 120, 52 scenarios implemented (`tests/faults.rs`) | T1 | ≈ 10 min |
| `chaos` | seeded random schedules over 24–48 h virtual: fault rates B2, bursts B3/B6/B7, sensor faults, input changes, restarts (IN1); 200 seeds nightly (`CHIBIO_CHAOS_SEEDS=200`, `CHIBIO_CHAOS_HOURS=24`), 10 seeds of 3 h virtual in the default run; a failing seed is printed for replay (`CHIBIO_CHAOS_REPLAY=<seed>`, test `chaos_replay`) | T1 | 10 seeds ≈ 5 min; 200 ≈ 1.5 h |
| `lockups` | §3.5 × durations × cycle phases × targets: 37 tests (`tests/lockups.rs`), 1–8 min each, `CHIBIO_T2_PARALLEL` stacks at a time. Reactor stop 0.5/3/15/20/45/120 s and kill (also: reactor 1 killed, reactor 0 unaffected); HAL stop 0.5 s … 150 s, the 1.5–2.5 s edge sweep, stutter, kill; supervisor stop 45 s and kill; web stop and kill; whole-stack freeze 20 s; CPU starvation; datalogger stop 20/45/90 s and kill during a commit. WP9b added six: `hal_stop_5s_with_full_buffers` (expired requests dropped, a reply into a full buffer closes that connection), `reactor_stop_20s_while_the_hal_replies_no_reconnect_storm`, `stop_during_a_long_manual_measure` (the stop does not wait for the measurement), `manager_starved_under_load_is_not_killed`, `datalogger_starved_under_load_is_not_killed`, `manager_stop_90s_under_load_replaced_once` | T2 | ≈ 5 h at one stack at a time |
| `stack-faults` | 14 tests (`tests/stack_faults.rs`): 10 sim faults over RPC (spectrometer, isolated write failures, power loss and power cycles, multiplexer, slot jam, IR thermometer, slow bus, hung executor, one reactor unpowered) and the storage/clock faults of §3.6/§4.4 (data directory full, a reader holding a transaction, the database write-locked, NTP flag lost) | T2 | ≈ 2 h at one at a time |
| `device-sim` | `lockups` subset on the BeagleBone with `--backend sim` (1 core: real timing margins, no hardware): stop {0.5, 3, 15, 45 s} and kill of the HAL, reactor, supervisor, web and manager; and `sim-experiment`: a whole experiment on 8 reactors (turbidostat, on half of them with the zigzag; doubling time 15 min) while faults happen, somewhat more often than on real hardware. `sim-day` (the same for a day, keeping its data) runs only on request (`--only sim-day`) | T2 on device | ≈ 1 h 45 min, plus 1 h |
| `device-h0` | `strace` install check and HW-S0 (overhead); HW-0, HW-0b, the stop-length sweep and "stutter" of §5.3; `strace`: isolated failures at S = 2, 5, 20, 100 on one and on all executors (B1, B2), slot outage 1/5/30/60 s with `EREMOTEIO` (B3, R1 emulated → `Faulted` → recovery) and with `ETIMEDOUT` (B6: jam quarantine and re-probe), all executors 3 s and 15 s (B4 → `BusFault` → power cycled → re-init), `delay_enter` 50 ms / 500 ms / 2 s (B7; pump stop precision with a 2 s pump run *before* the injection only); stop {0.5, 3, 15, 45 s} and kill of the reactor, supervisor, web, manager and HAL (25 scenarios) | T3 | ≈ 90 min |
| `device-h1` | thermostat at 37 °C + stirrer and one LED (no cycle, hence no OD and no pumping: its calibration would take too long in every scenario), every `strace` pattern of `device-h0` repeated with the heater regulating: isolated failures S = 2 … 100; slot outages 1/5/30/60 s with `EREMOTEIO` and `ETIMEDOUT` (blocked heater-off → controlled power cycle; blind runs TH3); whole bus 3 s and 15 s; `delay_enter` up to 2 s; reactor/supervisor/web/manager stop 3 s and 15 s and kill; HAL STOP 3 s and 15 s and KILL; 2 h soak with S = 200 and a random 5 s burst every 10 min | T3 | ≈ 4 h |
| `device-h2` | (approved) emulated jam with the heater on per class H2, on each reactor in turn, up to 3× each; runs after `device-h0` passed (HW-0, HW-0b, H0 jam scenarios), before `device-h1`. Asserts, after `strace` ends: reactor Ready, heater off, the other reactors neither faulted nor re-initialised, IR rise < 1 °C. (Every select of the slot fails but the other slots work, which to the HAL is no jam: no emergency off or power cycle) | T3 | ≈ 15 min |

`cargo test` on the host (CI runs only one of these scenarios) includes `scripts`, `faults` and 10
`chaos` seeds. `lockups` and `stack-faults` are `#[ignore]`d and run with
`cargo test -p chibio-testkit --test lockups -- --ignored` (likewise
`stack_faults`; `--test-threads=1` on a small host). The datalogger
processes are not signalled in the device sets: their lock-ups run in T2
only. T3 never runs
from `cargo test`: only through `deploy/fault-campaign.sh`, which deploys,
runs `chibio-fault-campaign --set … --execute` (the runner starts and stops
a fresh stack for every scenario) and fetches the report.

### 6.4 Reporting

Each scenario yields `{name, tier, seed, result, violated invariant or
expectation, time of failure, last 50 records, fault log, process logs}` as
JSON lines; the runner prints a table and writes `fault-report.md`. A
failure never stops a T1/T2 set; on T3 an invariant failure of V1, V2, V3 or
V6 ends the campaign. Findings are triaged into: bug
(fix in the owning crate), legacy quirk kept (document), suspected
improvement (docs/todos.md), harness problem.

---

## 7. Work packages

Ordered; packages in the same stage touch disjoint files and can run in
parallel. Branch names `rust-wp-ft<n>-<topic>`.

| WP | Stage | Content | Touches | Needs |
|---|---|---|---|---|
| **FT-0** contracts | 0 | `chibio_api::fault` (`FaultSpec`, `Schedule`, `SimSnapshot`), `HalAdmin::{fault_inject, fault_clear, fault_list, sim_snapshot}` (simulator only), `Backend` defaults; RPC service/client/server plumbing; docs/design.md (RPC) and docs/hal.md (new section "Fault injection" = §5.2 here) | `chibio-api`, `chibio-rpc`, `chibio-hal-core/src/lib.rs` (admin pass-through only), docs | **user sign-off** (§8) |
| **FT-1** sim fault engine | 1 | schedules, new fault kinds, separate RNG stream, `Backend::fault_inject` + `sim_snapshot` for the sim, pump on-time totals in the snapshot; tests | `chibio-sim` | FT-0 (types); the direct Rust API can start before |
| **FT-2** FakeBus faults (host) | 1 | FakeBus `Misroute` and partial register writes, tests for B5/A2 against the real backend's bus layer. **No change to the production HAL binary** | `chibio-hal` (`src/fake.rs`, `tests/faults.rs`) | — |
| **FT-3** testkit core | 1 | new crate `chibio-testkit`: `Scenario`, `Rig` trait, `InProcRig`, invariant checker V1–V10/V13, JSON report | `crates/chibio-testkit` (new), root `Cargo.toml` (member) | — (uses today's sim hooks; switches to schedules when FT-1 lands) |
| **FT-4** `chibioctl fault` / `sim snapshot` | 2 | CLI over the new admin calls | `chibioctl` | FT-0 |
| **FT-5a** scripts: thermostat | 2 | §2.1 | `chibio-testkit/tests/scripts_thermo_cal.rs` | FT-3 |
| **FT-5c** scripts: interactions | 2 | §2.6 | `…/tests/scripts_misc.rs` | FT-3 |
| **FT-6** fault matrix + chaos (T1) | 2 | §3.1–3.4, `chaos` generator | `…/tests/faults.rs`, `…/tests/chaos.rs`, `chibio-testkit/src/chaos.rs` | FT-1, FT-3 |
| **FT-7** `StackRig` + lock-ups (T2) | 2 | process rig (from `full_stack.rs`; that file stays), signals, V11/V12, `lockups`, `stack-faults`, storage/clock | `chibio-testkit/src/stack.rs`, `…/tests/lockups.rs`, `…/tests/stack_faults.rs` | FT-0, FT-1, FT-3 |
| **FT-8** campaign runner + `strace` injector | 3 | bin `chibio-fault-campaign` (armv7); the `strace` driver (`src/strace.rs`: thread lookup by name, limits and H1 pre-checks of F1/F2 enforced in code, `timeout`, clean-up check; unit-tested on the host against `chibio-hal --backend sim` for the process handling, and against a small test binary doing I2C-like ioctls on a pty/regular fd for the injection itself); `deploy/fault-campaign.sh` (incl. the `strace` install step of §4.2); device scenario sets with heater classes enforced in code; dry run of every non-`strace` step on the sim (`device-sim`) | `chibio-testkit/src/bin/*`, `chibio-testkit/src/{device,strace}.rs`, `deploy/` | FT-7 |
| **FT-9** device campaign | 4 | install `strace` (§4.2 steps 1–6, disk space reported), HW-S0 overhead check, then `device-sim`, `device-h0`, `device-h1` `device-h2`; report in docs/measurements/ (new fault-campaign report) | device; docs | FT-8; one agent at a time on the device |
| **FT-fix-*** | any | one package per confirmed finding, in the owning crate / script | as found | triage |

FT-5a, FT-5c and FT-6 are the bulk of goal (1) and need no contract change: they
can start as soon as FT-3 exists. Only FT-0 changes shared contracts.

---

## 8. Proposed contract changes (need the user's sign-off)

Items 1–4 are implemented (`crates/chibio-api/src/fault.rs`, `HalAdmin`,
`Backend`, `HalService`; `chibioctl fault …`, `chibioctl sim snapshot`).

With `strace` chosen for the hardware, the real HAL and its configuration
stay untouched; the contract changes serve only the simulator in T2.

1. **`chibio-api`: new module `fault`** — `FaultSpec { target: FaultTarget
   (Bus | Slot(Slot) | Device(DeviceId)), fault: FaultKind, schedule:
   Schedule }` with the sim kinds of §4.1; `FaultId`; `ActiveFault`;
   `SimSnapshot`.
2. **`HalAdmin`** (all **simulator only**, like `sim_set_od`; the real
   backend answers `InvalidArgument`):
   `fault_inject(&self, spec: FaultSpec) -> HalResult<FaultId>`,
   `fault_clear(&self, id: Option<FaultId>) -> HalResult<u32>`,
   `fault_list(&self) -> HalResult<Vec<ActiveFault>>`,
   `sim_snapshot(&self, device: &DeviceId) -> HalResult<SimSnapshot>`.
3. **`Backend` trait**: the same four with defaults returning `Unsupported`.
4. **RPC** (`HalService`, docs/design.md, RPC section, and docs/hal.md): the four calls.
5. **docs/hal.md**: new section "Fault injection on the device" = rules
   F1–F8 of §5.2 and the residual risks of §5.3; skill: a pointer to it and
   the `strace` install note. **docs/DEVELOPMENT.md**: `chibioctl fault …`,
   `chibioctl sim snapshot`, the campaign runner.
6. **Decided (not a contract):** scenario H2 (heater on up to 30 s at duty
   0.3 under an emulated jam) is approved by the user, under the conditions
   of F4.

No change to `HalHealth`, `ReactorControl`/`ControlService`, the scripts'
API or storage formats. Smaller alternative if even this is too much: keep
T2 to signals only and run every injected-fault scenario in T1 (direct
`SimBackend` calls) — then items 1–4 are not needed, at the cost of never
combining sim faults with real process boundaries.

---

## 9. Suspected weaknesses to confirm first (from reading the code)

These are hypotheses; each has a scenario above. None was changed.

| | Suspicion | Scenario |
|---|---|---|
| W1 | A stuck or low-reading IR sensor makes the thermostat heat fully; the HAL interlock only trips on good reads above the cut-off. Same in legacy. **Dropped (user, 2026-12-10): accepted as a known limitation; no new checks, since they add failure cases.** | — |
| W2 | **Resolved.** When the whole temperature measurement fails, `thermostat.rhai` makes a blind run: the duty decays, and regulation resumes once the reads return | TH6, P2 15 s/45 s |
| W3 | A process stopped (SIGSTOP, or CPU-starved) while a handler runs may exceed the run's 10 s on SIGCONT and fail that run (only that run: the script stays active). Handlers only compute, so the window is milliseconds; a measurement in progress is on a thread of its own without a time limit | P1 15 s during a handler run; P6 |
| W4 | (Fixed in rpc-fix-f-hal.) A stalled `hal-safety` thread (deadlock, not panic) would stop TTLs and leases while the watchdog keeps the reactors powered; the watchdog thread now checks its heartbeat and aborts the HAL after about 1 s plus its tick | covered: hal `tests/panic_hook.rs` (start hook stalls hal-safety → SIGABRT) |
| W5 | Unflushed record backlog is unbounded while the DB cannot be written; alerts flood (openissues) | D1 |
| W6 | Supervisor detection of a **stopped** HAL takes 30–90 s, and its SIGTERM stays pending on a stopped process (30 s more until SIGKILL); meanwhile every run is paused. Acceptable? A stopped HAL is already a power cut on hardware | P2 120 s |
| W7 | kill −9 of a reactor within 60 s after an activation loses the active set (checkpoint every 60 s). **Dropped (user, 2026-12-10): crashes are rare and recovery matters for long-running experiments; no extra checkpoint writes.** (Moot since the RPC redesign: the reactor sends its changes at once and checkpoints within a second; `full_stack::a_reactor_killed_after_a_checkpoint_resumes_its_state`.) | — |
| W10 | After SIGCONT the HAL resumes toggling without `boot_wait` and without resetting its bookkeeping; the first transfers may be counted as failures or as a slot jam (§5.3 RR2) | P2 on T2 with the power model; HW-0 **Resolved by the same fix (hal.md 7.5, 7.7): an unpowered slot is no longer diagnosed as a bus jam, and every reactor, quarantined ones included, is re-initialised after the watchdog resumed; no manual re-admission exists any more (user decision 2026-12-10).** |
| W9 | The full-stack tests run the sim **without** the watchdog power model, so HAL-kill recovery has never been exercised with outputs really lost while the HAL was down (re-init + re-apply path, R3) | all P2 scenarios (T2 always enables it) **Resolved by the same fix (hal.md 7.5, 7.7): an unpowered slot is no longer diagnosed as a bus jam, and every reactor, quarantined ones included, is re-initialised after the watchdog resumed; no manual re-admission exists any more (user decision 2026-12-10).** |

---

## 10. Status and results

**Host (T1, T2).** `scripts`, `faults` and `chaos` run in `cargo test -p
chibio-testkit`; `lockups` and `stack-faults` as in §6.3;
`chibio-supervisor`'s `full_stack` covers the restarts of the whole stack
(P3) and of the manager (P9). Results on 82b4e63 with the V9 of §6.2 and
without the V9 waivers (branch `rpc-v9-tighten`, 2026-12-17, dev PC, one
stack at a time):

| Set | Result |
|---|---|
| `cargo test -p chibio-testkit` (`scripts`, `faults`, `chaos` 10 seeds, `experiment`, unit tests) | all pass |
| `stack_faults` | 14/14 (≈ 2 h) |
| `lockups` | 37/37 (≈ 5 h). Seven HAL-stop tests failed in a first run while another session rebuilt the stack binaries in the shared target directory and loaded the host; with the binaries of this branch copied aside (`CHIBIO_BIN_DIR`) they pass |
| `full_stack` (`chibio-supervisor`) | 6/6 (`clock_trust_and_a_lost_pointer` failed once on the shared build machine, on the notes size limit, and passes with this branch's binaries) |

**Device (T3, and T2 on the device).**

| Run | Build | Sets | Result |
|---|---|---|---|
| 2026-12-11 | `master` c2a0fad | `device-h0`, `device-h2`, `device-h1` on M0, M3, M4; `device-sim` | 119/119 pass (`h1-outage-etimedout-60s` left out); [report](measurements/fault-campaign-2026-12-11.md) |
| hw3, 2026-12-17 | 9b4ad28 (before the resume fix 67f2e82) | `device-h0`; `sim-experiment` | `device-h0` 56/57; `sim-experiment` pass |
| hw4, 2026-12-17 | 9e5cb1d (with 67f2e82) | the `device-h0` stop/kill scenarios (reactor, supervisor, web, manager, HAL) on M0, M3, M4, M7; `sim-experiment` | 25/25 pass; `sim-experiment` pass, 0 violations |

These device runs checked the earlier V9, which accepted any `seq` after a
reactor restart, and `device_stack.rs` waived V9 in scenarios that killed a
reactor or stopped it for 30 s or more, and in `sim-experiment`: their
"0 violations" says nothing about V9 there. The waivers are gone since
2026-12-17 (nothing lost gets a `seq`); the device sets have not been run
with the new V9 yet.

