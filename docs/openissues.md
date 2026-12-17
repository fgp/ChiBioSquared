# Open issues

Suspected problems or bugs in the current code that are not fixed. Each
entry was checked against the code on 2026-12-10 (the later ones on the
date they carry) unless it says "not re-verified"; most were found by reading and are not reproduced. Future
enhancements and simplifications are in [todos.md](todos.md); background
that is neither is in [looseends.md](looseends.md).

The provenance in brackets names the review or session that found the
issue (the review documents themselves are no longer in the tree; see the
git history of `docs/`).

Failure cases that we know and accept are in the last section.

## Control scripts

### An owned variable's "go back" value is lost at a reactor crash
docs/controlscripts.md 4.3 says a variable that another script owns goes
back to its value from before the ownership when the owner is switched
off, "also after a restart of the reactor process in between". Phase B's
keyed state (proposal 8) has no key for that value (the store's `saved`),
so a resume restores only the current value: after a crash the owner,
switched off later, leaves the variable at its own last value. A clean
stop is not affected (the stop switches the owners off before the final
commit, the resume switches them on again). Needs a key (e.g. under
`run/`) or a decision to drop the promise.
(WP13b2, 2026-12-16.)

### External temperature reads about 40 °C
The external temperature read 39.6–40.1 °C throughout the thermostat test
(room ≈ 26 °C). It is one sensor for all reactors: the MCP9808 at 0x1b is on
the control board, next to the BeagleBone (inferred from the published board
files, docs/hal.md 1.2), and so says nothing about the room, a reactor or
its medium. The driver decodes it exactly as legacy does for positive
temperatures (`crates/chibio-hal/src/drivers/mcp9808.rs:22-27`,
`app.py:1738-1742`), so legacy would show the same value. Legacy's
thermostat uses it in a feed-forward term for the cooling by medium, which
would switch the heater off while pumping; our thermostat has no such term
(decided by the user, 2026-12-10), `legacy_control` does.
(Thermostat convergence test, 2026-12-10; code re-checked 2026-12-10.)

### Exports of a switched-off script keep their last value
Only exports declared `persist: false` are reset at deactivation
(`crates/chibio-control/src/runtime/host.rs`, `reset_memory`); `persist`
defaults to true (`crates/chibio-script/src/stdvars.rs`, `crates/chibio-script/src/engine.rs`). So e.g. `od.value` keeps its last value after the script was
switched off. Such exports are often `record: true`, so every later sample row repeats the stale
value. (UI backend spec review, minor 4, 2026-12-09.)

### Script warnings do not reach the UI
`log_warn` / `log_error` write a `script_log` record only
(`crates/chibio-script/src/engine.rs`); alerts are raised
only for `script_error`
(`crates/chibio-control/src/runtime/host.rs`), and the UI has
no log view. The thermostat's "flying blind" and the OD script's failed
measurements therefore show nowhere in the UI. (Documentation clean-up, 2026-12-10.)

## Reactor process and script runtime

### One re-initialisation can cause several re-applies of the outputs
Re-applies happen after a HAL restart, a power cycle and a boot-epoch
change. Stale lower epoch reports are ignored (`note_epoch`,
`crates/chibio-control/src/adapters/mod.rs:494-524`), but a lease grant
that still carries the old epoch and is processed after another thread
reported the new one counts as a restart (two more re-applies; narrow
window), and after a HAL restart the adapter's re-acquire grant and the
coordinator's `force_reapply` can each trigger one. Each re-apply sends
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

### Raw values of a manual session are checkpointed and restored unowned
Raw variables are `persist: true`, so `Store::persisted_values`
(`crates/chibio-control/src/store/mod.rs`), used by the checkpoints
(`RuntimeHost::snapshot`), includes e.g.
`hw.pump1.dir = 1` set by a manual session. After a resume
`store.restore` (`runtime/host.rs`) writes that value back with no
owner. Not unsafe: the adapters drive owned resources only, and the next
claim resets the value. But the UI shows an output as on that is off.
(UI backend review, minor 8, 2026-12-10; re-checked 2026-12-10.)

### A checkpoint is not atomic with a commit that emits events
A handler's commit that emits locks every script's timers
(`crates/chibio-control/src/runtime/host.rs`); `snapshot` locks
one script at a time. A checkpoint taken across such a
commit can hold the emitter's new state without the event queued for a
subscriber that was read before (lost on resume), or the reverse. The
store's values are read before the states, so variables and `state` can be
one run apart as well. Window: microseconds; effect only after a crash at
that checkpoint. Fix: take all timers locks in `snapshot` and read
`persisted_values()` inside.
(Events review, minor 1, 2026-12-09; re-checked by reading 2026-12-10.)

### An interrupted handler run consumes its one-shot or event
`Timers::fire` removes a one-shot or a queued event when the handler
starts (`crates/chibio-control/src/runtime/timers.rs`). A run that
is interrupted by shutdown has no effects, and the final checkpoint then
holds neither the timer nor the effects; the same holds for a periodic
checkpoint taken while the handler runs, if the process dies before the
run commits. After the resume the chain link is missing. The standard scripts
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

### CSV export holds a whole run in memory, inside the manager
`export_csv` reads every record of a device into a `Vec`, renders the CSV
into one `String` and then writes it
(`crates/chibio-control/src/storage/export.rs`, `export_csv` and `render`).
It runs in the manager (`crates/chibio-manager/src/lifecycle.rs`,
`export`), and every download re-runs it. A multi-week run has of the
order of a million history rows per reactor (estimate, see "Sample rows"
in docs/todos.md); on a 483 MB board this can exhaust memory in the
manager, on which the experiments and the outside clients depend. Not
measured.
Fix: stream page by page to the file, and serve an existing export file
when the data has not changed. (Independent review B13, 2026-12-09.)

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
(FT-2, 2026-12-10.)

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
(tests, `chibio-hal-diag`) send 0 as well. The effect is bounded as
before: the next request of the lease's holder supersedes it, and the
lease and the TTL bound it in time. Closing the gap needs one counter for
all of the manager's connections.
(Concurrency review C4, interleaving B, 2026-12-09; narrowed by the
per-lease number, proposal 4.8.)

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
(`crates/chibio-hal-core/src/ops.rs`, `submit_all_off`). With a hazard it now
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

### A failed hazardous off-write has no time bound while the device stays Ready
When a TTL expiry or an interlock trip sets HEAT (or UV) to 0 and the
off-write keeps failing, the HAL rewrites it every 250 ms (a safety pass),
but nothing bounds how long:
* `heating()` looks only at the desired outputs
  (`crates/chibio-hal-core/src/state.rs`), so the interlock's IR reads stop
  at once while the chip may still drive the heater;
* any successful operation (a lease renewal, a sampler read, an LED write)
  resets the device's `consecutive_failures`
  (`crates/chibio-hal-core/src/lib.rs`, `finish`), so a device whose other
  operations work never reaches `fault_after_failures`: no all-off and no
  power cycle, contrary to design.md's "5 failures fault the reactor".
Options (each a new escalation, so for the user): count HEAT/UV as heating
while their rewrite is pending (keeps the IR reads, and with them the
interlock); fault the device, or require a confirmed off, when a hazardous
off-write stays pending for N ticks, independent of the failure counter.
(Final correctness review, item 5, 2026-12-17.)

### A quick HAL respawn may not cut power; an unidentified slot is never zeroed
After a HAL crash the supervisor respawns it after 1 s. The new process's
first watchdog edge comes about 1.1-1.4 s after the old one's last toggle,
below the measured drop-out of 1.5-1.9 s, so the PCA9685s may keep the old
heater duty (`crates/chibio-hal/src/backend.rs`, `open_linux`). The initial
scan zeroes only identified reactors, through their init
(`crates/chibio-hal-core/src/scan.rs`); a slot whose IR or ID chip can't
be read (Unidentified, or a failed probe) gets no all-off, and the new
process has no record that it needs one, so its heater could run with no
TTL and no interlock. Options (new failure handling, so for the user):
hold the watchdog low for at least `powercycle_off_s` before the first
toggle at start-up (every HAL start then power-cycles every reactor); or
a best-effort `all_off` on unidentified and failed-probe slots.
(Final correctness review, item 6, 2026-12-17.)

### The watchdog gate doesn't check that `hal-safety` is alive
The watchdog gate (`crates/chibio-hal-core/src/lib.rs`, `gate`)
checks the executors, the bus and the power cycle, not `hal-safety`. A
`hal-safety` that hangs (not panics: a panic aborts the process,
`crates/chibio-hal/src/panic.rs`) leaves the watchdog toggling while no
TTL, lease or pump expiry and no interlock runs. Option: a heartbeat of
`hal-safety` in the gate (a new failure case: the HAL then stops toggling,
and every reactor loses power, when `hal-safety` is late). For the user.
(Final correctness review, item 7, 2026-12-17; the panic hook part is
fixed.)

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
passed on as good readings by design. `thermostat.thermalized` is now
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
(Timing fix review N3, 2026-12-09; reduced to this point, not re-verified
in detail after the rewrite.)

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

### Supervisor: reactor thread names can collide
The monitoring thread of a reactor is named `sup-r-<last 6 digits of the
device ID>` (`crates/chibio-supervisor/src/supervisor.rs`). Two reactors
whose IDs end in the same six digits get the same name: only logs and
`top` are affected.
(Hardware rerun after the real-time change, 2026-12-16.)

### Supervisor: the newest commit time comes from file times
The clock trust compares the wall clock with the newest commit of all
experiments, which the supervisor reads from the database files'
modification times (`newest_commit_wall` in
`crates/chibio-supervisor/src/supervisor.rs`), not from the data. A copied
or touched file, or a file system that rounds its times, shifts it.
(Review of the manager and datalogger split, 2026-12-16.)

## Web service and UI

### Web UI: a failed history load is not retried
`web/app/reactor/dashboard.js:86-110`: after an error `hist` is
`{error: true}`, so `needLoad` stays false until the range or the updates
epoch changes; the charts stay empty. (Post-merge review, 2026-12-10.)

### Web UI: overview shows defaults as measurements
`web/app/pages/overview.js:44`, `web/app/reactor/dashboard.js` (the metric
row): exports are never null, so the default of an `overview` variable
(the OD: 0.000) shows before the first measurement. Use
`vars[name].updated == null`. (Post-merge review, 2026-12-10.)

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

### `chibioctl` has no `cq-decode`
Captures of the command queue are binary (a header and MessagePack).
docs/proposal-rpc-redesign.md 4.3 and 9.2 promise `chibioctl cq-decode` to
turn a capture into JSON; it does not exist (`crates/chibioctl`). A capture
has to be decoded by hand with the types of `chibio-cq`.
(Documentation review, 2026-12-16.)

### A killed reactor loses its one-shot timers
Pending one-shots and queued events are memory only. After a crash of the
reactor process they are gone; the standard scripts recover at their next
tick, `legacy_control` restarts its chain after `LOST_S` = 120 s of silence
(`scripts/std/legacy_control.rhai`). That is documented script behaviour,
but a pump step or a measurement that was due in that time is skipped.
(Hardware rerun after the real-time change, 2026-12-16.)

### A whole-process stop makes the wedged-script monitor fire
After a `SIGSTOP` of a reactor for 30 s or more, the script monitor sees
every script as wedged at the `SIGCONT` and ends the process (exit 70,
restart). The restart is harmless (the manager joins and resumes the
reactor) but needless; it happens only when a process is stopped from
outside, for example in a debugger.
(Device-sim soak, 2026-12-16.)

### "Handler took longer than 5 ms" warnings
In the device-sim soak the dispatchers logged about 6000 such warnings per
30 minutes (the datalogger's checkpoint handler 16 ms on average, up to
198 ms; the HAL's `read_temperatures` up to 124 ms), with all threads at
normal priority. Not measured again with the real-time priorities. The
warning may need a rate limit or a higher threshold.
(Device-sim soak, 2026-12-16.)

### Datalogger memory grows during a long run
The datalogger's RSS grew from 10 to 22 MB in 29 minutes with eight
simulated reactors and a burst, and was flattening. A longer run (the
sim-experiment test) must show that it stops.
(Device-sim soak, 2026-12-16; to watch.)

## Simulator and tests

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

## Found in the device test (2026-12-10)

### The OD calibration may not settle with its defaults on the device
While stirring between readings the raw readings varied by ± 4 % on the
device (noise of ± 3 % between measurements). The `od` script wants 20
readings, a minute apart and 5 s after the stirrer stopped, with an error of
at most 0.01 OD and a drift of at most 0.0005 OD/min. Not tried on the device yet
(docs/measurements/device-test-2026-12-10.md problem 2).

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
A full socket buffer closes the connection of a slow subscriber or of a
data-stream sender, and a request that finds the buffer full fails with
`Unavailable`. The outcome of calls pending on a closed connection is
unknown: callers read the state again and decide. The data stream re-sends
its full state at the next send.

### A database that cannot be written loses data
If the datalogger cannot commit (disk full, I/O error, a long transaction of
`chibioctl db query` or an export), it keeps retrying within its byte
bound, then stops reading the senders; events beyond the senders' caps are
dropped and counted (`records_lost`). A crash of the datalogger loses up
to one commit interval (60 s by default) of data.

### One dispatcher per listener
A handler that blocks stalls its listener. The rules (no blocking in
`Inline` handlers), a debug assertion and the supervisor's liveness polls
are the guard; the cost is accepted for having no thread per request.
