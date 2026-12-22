# Open issues

Suspected problems or bugs in the current code that are not fixed. Each
entry was checked against the code on 2026-12-10 (the later ones on the
date they carry) unless it says "not re-verified"; most were found by reading and are not reproduced. Future
enhancements and simplifications are in [todos.md](todos.md).

The provenance in brackets names the review or session that found the
issue.

Failure cases that we know and accept are in the last section.

## Control scripts

### External temperature reads about 40 °C
The external temperature read 39.6–40.1 °C throughout the thermostat test
(room ≈ 26 °C). It is one sensor for all reactors: the MCP9808 at 0x1b is on
the control board, next to the BeagleBone (inferred from the published board
files, docs/hal.md 1.2), and so says nothing about the room, a reactor or
its medium. The driver decodes it exactly as legacy does for positive
temperatures (`crates/chibio-hal/src/drivers/mcp9808.rs:22-27`,
`app.py:1738-1742`), so legacy would show the same value. Legacy's
thermostat uses it in a feed-forward term for the cooling by medium, which
would switch the heater off while pumping; our thermostat has no such term;
`legacy_control` does.
(Thermostat convergence test, 2026-12-10; code re-checked 2026-12-10.)

### Controller variables of a switched-off script keep their last value
Only controller variables declared `persist: false` are reset at deactivation
(`crates/chibio-control/src/runtime/host.rs`, `reset_memory`); `persist`
defaults to true (`crates/chibio-script/src/stdvars.rs`, `crates/chibio-script/src/engine.rs`). So e.g. `od.value` keeps its last value after the script was
switched off. Such variables are often `record: true`, so every later sample row repeats the stale
value. (UI backend spec review, minor 4, 2026-12-09.)

## Reactor process and script runtime

### One re-initialisation can cause several re-applies of the outputs
Re-applies happen after a HAL restart, a power cycle and a boot-epoch
change. Stale lower epoch reports are ignored (`note_epoch`,
`crates/chibio-control/src/adapters/mod.rs:494-524`), but a lease grant
that still carries the old epoch and is processed after another thread
reported the new one counts as a restart (two more re-applies; narrow
window), and after a HAL restart the adapter's re-acquire grant and the
adapters thread's HAL poll (`force_reapply`) can each trigger one. Each re-apply sends
every desired output again and restarts the run of a pump that is on
(`hw.pumpN.dir`); nothing is dosed. Suggested: key the epoch on the HAL's
`started_at`.
(Concurrency review C8 and its fix review, 2026-12-09; re-checked
2026-12-11.)

### A deactivation can lose the race against a handler that is finishing
`run_handler` checks the stop flag and then applies the run's writes
(`crates/chibio-control/src/runtime/host.rs`, `run_handler`). If the whole
`deactivate_slot`, including `reset_memory` (`deactivate_slot`), runs
between the check and `write_many`, export-only writes land after the
reset: a `persist: false` export (e.g. `od.status =
"measuring"`) stays set on an inactive script. Runs that also write a raw
variable are safe (the write fails on ownership). The window is
microseconds. Fix: check the stop flag under the lock that `reset_memory`
takes, or reset after the script thread has ended.
(UI backend review, minor 4, 2026-12-10; re-checked 2026-12-10.)

### Raw values of a manual session are stored and restored unowned
Raw variables are `persist: true` and sent like every other key; a value
a manual session sets on a running member carries the experiment's id
(design.md 6.10), e.g. `hw.pump1.dir = 1`, and the datalogger stores it.
After a resume the
reactor writes that value back from the resume chunks (`restored`,
`ScriptHost::start`) with no owner. Not unsafe: the adapters drive owned
resources only, and the next claim resets the value. But the UI shows an
output as on that is off. (A manual session on a member between a
restart of its process and its resume is no longer stored: an idle
reactor's values carry no experiment id.)
(UI backend review, minor 8, 2026-12-10; re-checked 2026-12-22.)

### An interrupted handler run consumes its one-shot or event
`Timers::fire` removes a one-shot or a queued event when the handler
starts (`crates/chibio-control/src/runtime/timers.rs`). A run that
is interrupted by shutdown has no effects, and the script's last
checkpoint then holds neither the timer nor the effects; the same holds
if the process dies before the run commits. After the resume the chain link is missing. The standard scripts
recover at the next minute's tick; a
custom script with a pure event chain would stall. Either re-queue on an
aborted run or document it.
(Events review, minor 2, 2026-12-09; re-checked 2026-12-10.)

### Timed-action completions around a restart
Three small gaps in the completion path, all bounded by a few seconds:
* Action tags start at 1 in every reactor process
  (`Actions::next_tag`, `crates/chibio-control/src/runtime/mod.rs`), and the HAL's ring
  buffer still holds the previous process's completions with the same
  tags. Only timing (the first poll returns before the first action is
  registered) prevents a false `done`. Fix: start at a random 64-bit value.
* After a HAL restart every pending action is ended as `hal_restart`
  (`runtime/host.rs`), including one issued on the new HAL
  instance before the poller noticed; its real completion is then ignored.
* `wait_events` with `after_seq` above the HAL's last seq (the case right
  after a HAL restart) blocks for the full `max_wait`
  (`crates/chibio-hal-core/src/ops.rs`, `wait_events_then`) instead of returning at
  once, which delays the detection above by up to 2 s.
(Events review, minors 3–5, 2026-12-09; re-checked 2026-12-10.)

### A stop that never succeeded reports its original reason
`Device::fault` completes the pending tagged actions with the reason they
were queued with (`crates/chibio-hal-core/src/state.rs`,
`complete_pending`), so a pump whose off-write kept failing until the
device faulted is reported as `completed`, not `fault`.
(Events review, minor 15, 2026-12-09; re-checked 2026-12-10.)

### Reactor shutdown: the hurried exit can outlast the supervisor's grace
`SHUTDOWN_BOUND` (25 s) plus `RELEASE_BOUND` (5 s)
(`crates/chibio-control/src/main.rs`) equals the
supervisor's `stop_grace` of 30 s (`crates/chibio-supervisor/src/
main.rs`), which `restart_reactor` uses. When the clean shutdown runs into the 25 s bound, the lease
release that follows can be cut off by SIGKILL; the outputs then go off by
lease expiry (<= 30 s) instead of at once.
(Concurrency fix review M3, re-checked, 2026-12-09.)

## Storage

### The outputs `stop` released may miss the experiment's last commit
`stop` releases the outputs in the store (tagged with the experiment's
id, design.md 6.10) and returns; the adapters thread sends them after its
current HAL step and checkpoints at most once a second
(`CHECKPOINT_DELAY`). The manager's end goes on with `flush` with sync and
`close_experiment` without waiting for that checkpoint: if the close comes
first, the datalogger has the values pending, applies them after the
close (no experiment open: shown, not stored, with a warning), and the
stored state keeps the last values of the run (e.g. `hw.heater.duty`
0.4) although the outputs went to 0. The live view is right. More likely
with a slow HAL. Not a problem for a resume (an ended experiment is not
resumed); an analysis of the stored state sees the outputs still on.
Options: `stop` waits for the adapters' report and checkpoint of its
writes, or the adapters thread checkpoints at once when the reactor
leaves an experiment (still racy against the manager), or accept it.
(Experiment-id checkpoints, 2026-12-22.)

## HAL

### A misrouted write can leave a stray actuator on another reactor
If the multiplexer routes a write to the wrong reactor (e.g. M0's heater
set lands on M2), the read-back and retry fix M0, but M2 keeps the stray
duty with no owner, TTL or bookkeeping, and nothing clears it. A write that
is misrouted for a whole attempt passes the read-back unnoticed, and pump
writes have no read-back at all. Legacy `setPWM` has the same limitation
(read-back and retry on the target only). Test:
`crates/chibio-hal/tests/fakebus_faults.rs`,
`stray_heater_write_on_the_wrong_reactor_is_cleared` (`#[ignore]`). Option:
a read-back mismatch triggers a defensive all-off on the other slots.
(FakeBus fault tests, 2026-12-10.)

### A pump stop can be up to one shot late during a single-shot measurement
Pump stops and spin-up steps fire within milliseconds and are serviced
between the shots of a multi-shot spectrum
(`crates/chibio-hal-core/src/executor.rs`, `service_urgent`), but not
inside one shot: a stop that falls into the integration wait of an OD or FP
reading is late by up to the rest of the shot (about 0.9 s at 255 steps).
Realistic chemostat doses are 0.03-1.3 s, so this is a relevant over-dose.
Needs a `SlotBackend` change (urgent writes during the integration wait, or
a start/collect split of the measurement).
(Timing review T9 update, 2026-12-09.)

### A pulse that ends during a measurement darkens the remaining shots
A `pulse` on an LED that a running spectrum measurement uses ends at its
deadline; the remaining shots are taken dark, without an error (the same
class as a TTL expiry during a measurement). Not re-verified against the
current code. (Events review, minor 18, 2026-12-09.)

### A stale "on" is refused only where the HAL can number it
A switch-on that is delayed (a stopped HAL, a full socket buffer, a caller
that gave up) is refused by the per-lease sequence number
(docs/hal.md 2.10). What is left: requests with `seq` 0 are never checked.
These are the ones the manager forwards for outside clients (its ordinary
and urgent connections are not ordered against each other), so a
`chibioctl` or web manual command can in principle still overtake a newer
off on the same lease if the HAL stalls between them. In-process callers
(tests) send 0 as well. The effect is bounded: the next request of the lease's holder supersedes it, and the
lease and the TTL bound it in time. Closing the gap needs one counter for
all of the manager's connections.
(Concurrency review C4, interleaving B, 2026-12-09.)

### Scan results can overwrite a slot that jammed during the confirmation delay
`do_scan` writes the routing table from probe results that are up to
`scan_confirm_probes` x `scan_confirm_delay` (2 x 300 ms) plus probe time
old (`crates/chibio-hal-core/src/scan.rs`, `do_scan`). A slot that was
quarantined in that window is overwritten (`Probe::Empty` -> `Empty`,
`Probe::Id` -> `Device` with an `init` queued on a quarantined slot). "May
be hot" survives in the list of unconfirmed slots, so this costs bus time and
a wrong slot state until the next scan, not a hazard. Fix: drop the results
of slots that became `Jammed` since they were probed.
(Timing fix review N1, 2026-12-09.)

### An all-off on a quarantined slot reports success when nothing hazardous was recorded
`submit_all_off` returns `Ok(())` without touching the bus when the slot
jammed before the job ran and no hazardous output was recorded
(`crates/chibio-hal-core/src/ops.rs`, `submit_all_off`). With a hazard it
escalates and returns an error. An operator "all off" should not claim
success for a slot it did not write to (stirrer, LEDs may be on); return an
error naming the quarantine instead.
(Concurrency fix review, nice to have for C16, 2026-12-09.)

### Thermal interlock: loose details
* `overtemp_reads` has no upper limit (`crates/chibio-api/src/safety.rs`
  checks only `>= 1`); a large value in `hal.toml` disables the trip.
* The internal-thermometer fault rule runs only when a client calls
  `read_temperatures` (`crates/chibio-hal-core/src/ops.rs`), not on
  the HAL's own interlock reads.
* `high_reads` also counts while the heater is off and has no age
  (`crates/chibio-hal-core/src/interlock.rs`), so one high read after
  heating starts can trip. Conservative; the pre-heat check relies on it.
(Events review, minors 14 and 16, 2026-12-09; re-checked 2026-12-10.)

### A watchdog pin that cannot be driven is not reported
`crates/chibio-hal-core/src/threads.rs`: a failing
`set_watchdog_pin` is only logged; `WatchdogStatus.kicking` stays true, so
`health` reports a toggling watchdog while the pin is not driven (and the
reactors lose power). (Documentation clean-up, 2026-12-10.)

### HAL: a panicking job aborts the process although the executor catches it
The executor wraps jobs in `catch_unwind` and its comments say it carries
on (`crates/chibio-hal-core/src/executor.rs`), but the panic hook of the
`chibio-hal` binary aborts on any panic in a thread named `hal-*`
(`crates/chibio-hal/src/panic.rs`), which includes the executors. A
HAL exit power-cycles every reactor. Decide which behaviour is intended.
(Documentation clean-up, 2026-12-10.)

### One reactor's IR sensor is noisy
The reactor that was in slot M0 in the thermostat convergence test: ±1 °C single-reading jumps during the ramp and ≈ 0.6 °C spikes at steady
state. The HAL's only IR glitch rule is the legacy one, a raw value above
100 °C (`crates/chibio-hal-core/src/interlock.rs:56-63`), so these are
passed on as good readings by design. `thermostat.thermalized` is
judged on an IIR-smoothed temperature (τ = 120 s,
`scripts/std/thermostat.rhai:46, 143-152`); the control loop itself still
uses the single reading (duty jitter ≈ 0.04). Open: is it the sensor
hardware of that reactor, and should the regulation use the smoothed value too (a
change against legacy).
(Thermostat convergence test, 2026-12-10; code re-checked 2026-12-10.)

## Supervisor

### Supervisor: escalation state is reset by any good poll
A successful poll clears `term_sent`
(`crates/chibio-supervisor/src/supervisor.rs`, the loops of the HAL, the
datalogger, the manager and the reactors), so a child that answers again
but hangs in its shutdown restarts the whole failure count. Minor: the
children stop serving first when they shut down.
(Timing fix review N3, 2026-12-09; not re-verified in detail.)

### Supervisor: respawn back-off never grows for a child that never answers
`Backoff::next_delay` resets when the child "ran" for 60 s
(`crates/chibio-supervisor/src/children.rs`). A child that never
becomes ready is killed only after `hal_ready_timeout` (120 s) or
`reactor_ready_timeout` (600 s), so it always counts as stable and is
respawned after 1 s. Also, `restart_reactor` tests `stopping` before it
takes the reactor's `op` lock
(`crates/chibio-supervisor/src/supervisor.rs`, `restart_reactor`); a restart racing
a shutdown can spawn a process nobody stops if the old one has already
released its pid lock (a very narrow window).
(Independent review B16, 2026-12-09; re-checked 2026-12-10.)

### Supervisor: `timedatectl` runs without a timeout
`NtpProbe::synchronized` runs `timedatectl show -p NTPSynchronized` with
`Command::output()` and no bound, while holding `NtpProbe.cache`
(`crates/chibio-supervisor/src/trust.rs`, `NtpProbe::synchronized`). A hung `timedatectl`
blocks the `sup-time` thread for good (clock trust is no longer updated);
nothing else waits for that lock. Only when the flag file is absent.
(Concurrency review C17 / timing review T33, 2026-12-09.)

## Web service and UI

### Web UI: a failed history load is not retried
`web/app/reactor/dashboard.js:86-110`: after an error `hist` is
`{error: true}`, so `needLoad` stays false until the range or the updates
epoch changes; the charts stay empty. (Post-merge review, 2026-12-10.)

### Web UI: a variable set to null disappears with its metadata
The reactor sends an output or sensor that was never written as null
(the OD before its first measurement, `hw.temp.*` without a script that
measures them), not as its declared default. The web's store drops a key
whose value is null, metadata included (`web/app/store.js`, `apply`), so
such a variable is missing from the overview, the dashboard's metric row
and the Variables tab instead of being shown without a value. (Post-merge
review, 2026-12-10; changed by the per-owner data stream, 2026-12-22.)

### Web UI: one setting cannot be set anywhere
`hw.led_v.scale`.
(Post-merge review, 2026-12-10.)

### Web UI: hook inside a dialog body function
`web/app/main.js:43-44`: `confirmTimeDialog`'s body calls `useTicker` and
runs inside `Dialogs` (`web/app/ui.js:67`) after an early return, so the
hook count of `Dialogs` varies and the 1 s interval probably survives the
dialog. Make the body a component, as `NewExperimentForm` is. Found by
reading; not reproduced in a browser. (Post-merge review, 2026-12-10.)

### Web UI: the reactor name field allows 100 characters, the backend 40
The rename field on the Experiments page has `maxlength=100`
(`web/app/pages/experiments.js`); the backend refuses names above 40, so
the user gets an error toast. (Documentation clean-up, 2026-12-10.)

### Web UI: Setup validation is not retried after a failure
`web/app/reactor/setup.js:47`: a failed validation request shows a banner
and leaves the result empty, so "Add" stays disabled until the selection
changes. (Documentation clean-up, 2026-12-10.)

## Command queue and process stack

### A whole-process stop makes the wedged-script monitor fire
After a `SIGSTOP` of a reactor for 30 s or more, the script monitor sees
every script as wedged at the `SIGCONT` and ends the process (exit 70,
restart). The restart is harmless (the manager joins and resumes the
reactor) but needless; it happens only when a process is stopped from
outside, for example in a debugger.
(Device-sim soak, 2026-12-16.)

### Datalogger memory grows during a long run
The datalogger's RSS grew from 10 to 22 MB in 29 minutes with eight
simulated reactors and a burst, and was flattening. A longer run (the
sim-experiment test) must show that it stops. With the per-owner data
stream each reactor has a connection per loaded script (about 3 more per
reactor), each with a 32 KiB send buffer. In the host stress runs of
2026-12-22 (two reactors, 40 minutes each) its RSS stayed at or below
13 MB; at the full byte bound (4 MiB held, about 50 000 rows) it reached
73 MB, since the bound's estimate of a row's size is far below the heap
it uses.
(Device-sim soak, 2026-12-16; to watch.)

## Simulator and tests

### A re-plugged reactor stays `Faulted` with outputs on in the in-process rig
After an unplug and re-plug (or 5 failed bus operations that then stop) in
`InProcRig`, the HAL keeps the reactor `Faulted` for ever, and heater
(19 %), UV and pump 2 stay on without a lease or TTL, though hal.md says a
re-initialisation leaves every output off. Probably the rig's HAL lacks
the auto-scan. Test: `scripts_misc::in4_experiment_end_while_the_device_is_absent`
(`#[ignore]`). Not re-verified. (Fault tests, 2026-12-10.)

### Simulator heater is 2.5–3× weaker than the device
The simulator's thermal model has `heater_max_rise_c: 25.0` and
`thermal_tau_s: 300.0` (`crates/chibio-sim/src/physics.rs`): a duty
of 0.4 holds 35 °C at 25 °C ambient. The device needs about 0.13 (fitted
plant ≈ 70 °C per unit duty, τ ≈ 2300 s;
docs/measurements/thermostat-convergence-2026-12-10.md). So the simulated
thermostat leaves a larger P offset and its time course does not match the
device (`thermostat.rhai` header: within 0.5 °C after about 20 min). The
gain should be about 65–75 °C per unit duty, with a matching time constant.
(Thermostat convergence test, 2026-12-10; constants re-checked 2026-12-10.)

### Simulator ignores `bus_fault_after`
`crates/chibio-sim/src/sim.rs` hard-codes `BUS_FAULT_AFTER = 10 s`, and
its bus stays `Degraded` for 5 s where the real backend uses 60 s
(`BusConfig::degraded_for`). (Documentation clean-up, 2026-12-10.)

## Other

### Small things
* `chibio-web` handles only SIGINT (`crates/chibio-web/src/main.rs`, `tokio::signal::ctrl_c`);
  systemd's SIGTERM ends it without the graceful shutdown.
* `emit` checks only the number of emits against the limit of 100,
  `pump_run` / `pulse` check emits + actions, `measure` all three
  (`crates/chibio-script/src/engine.rs`).
(Independent review, nits, and events review, minor 7, 2026-12-09;
re-checked 2026-12-10.)
* A malformed JSON body is rejected by axum's `Json` extractor as plain
  text (e.g. 422 "Failed to deserialize the JSON body…"), not in the API's
  `{"error": {kind, message}}` shape (`crates/chibio-web/src/api.rs`). The
  UI falls back to the text. (Device test, 2026-12-10.)

## Found in the device test (2026-12-10)

### The OD calibration may not settle with its defaults on the device
While stirring between readings the raw readings varied by ± 4 % on the
device (noise of ± 3 % between measurements). The `od` script wants 20
readings, a minute apart and 5 s after the stirrer stopped, with an error of
at most 0.01 OD and a drift of at most 0.0005 OD/min. Not tried on the device yet.

## Accepted failure cases

These are known and will not be fixed.

### The chemostat goes on at the last rates when the turbidostat is switched off
Pumping then continues at those rates, or resumes when only the chemostat is
switched on again. This can wash out the culture. Only an explicit user
action switches the turbidostat off and leaves the chemostat on; no failure
does. The user manual says to set the rates to 0.
(Script review, reproduced on the simulator; accepted by the user,
2026-12-11.)

### A supervisor death power-cycles every reactor
The children die with the supervisor (through a pipe); the HAL then stops
the watchdog, so the reactors lose power. systemd restarts the supervisor,
which starts everything afresh, and the experiments resume. Accepted so
that no process outlives its supervisor.

### The manager is on the path to resuming experiments
Joins and resumes are made by the manager. While it is down or badly broken
nothing resumes, and a reactor that restarts meanwhile stays `idle` until
the manager is back. Running reactors are not affected.

### A stalled process costs connections, not a queue
A full socket buffer closes the connection of a slow subscriber, and a
request that finds the buffer full fails with `Unavailable`. The outcome
of calls pending on a closed connection is unknown: callers read the state
again and decide. A data-stream sender keeps what did not fit and retries
with a back-off (32 ms doubling to 4 s); newer values replace waiting
ones, and what was overwritten or dropped is counted in
`datalogger/dropped_updates`.

### A database that cannot be written loses data
If the datalogger cannot commit (disk full, I/O error, a long transaction of
`chibioctl db query` or an export), the events and history rows of each
failed commit are lost (a failed commit is never tried again; the state
goes with the next commit), and beyond its byte bound it drops new events
and history rows; both are counted and marked by `records_lost` events.
It never stops reading the senders. A crash of the datalogger loses up to
one commit interval (60 s by default) of data.

### One dispatcher per listener
A handler that blocks stalls its listener. The rules (no blocking in
`Inline` handlers), a debug assertion and the supervisor's liveness polls
are the guard; the cost is accepted for having no thread per request.
