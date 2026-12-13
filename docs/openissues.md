# Open issues

Suspected problems or bugs in the current code that are not fixed. Each
entry was checked against the code on 2026-12-10 unless it says "not
re-verified"; most were found by reading and are not reproduced. Future
enhancements and simplifications are in [todos.md](todos.md); background
that is neither is in [looseends.md](looseends.md).

The provenance in brackets names the review or session that found the
issue (the review documents themselves are no longer in the tree; see the
git history of `docs/`).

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
would switch the heater off while pumping; our thermostat has no such term
(decided by the user, 2026-12-10), `legacy_control` does.
(Thermostat convergence test, 2026-12-10; code re-checked 2026-12-10.)

### Exports of a switched-off script keep their last value
Only exports declared `persist: false` are reset at deactivation
(`crates/chibio-control/src/runtime/host.rs:1095-1104`); `persist`
defaults to true (`runtime/engine.rs:716`). So e.g. `od.value` keeps its last value after the script was
switched off. Such exports are often `record: true`, so every later sample row repeats the stale
value. (UI backend spec review, minor 4, 2026-12-09.)

### Script warnings do not reach the UI
`log_warn` / `log_error` write a `script_log` record only
(`crates/chibio-control/src/runtime/engine.rs:425-438`); alerts are raised
only for `script_error`
(`crates/chibio-control/src/coordinator/sink.rs:578-593`), and the UI has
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
(`crates/chibio-control/src/runtime/host.rs:1431-1459`). If the whole
`deactivate_slot`, including `reset_memory` (`host.rs:1061-1104`), runs
between the check and `write_many`, export-only writes land after the
reset: a `persist: false` export (e.g. `od.status =
"measuring"`) stays set on an inactive script. Runs that also write a raw
variable are safe (the write fails on ownership). The window is
microseconds. Fix: check the stop flag under the lock that `reset_memory`
takes, or reset after the script thread has ended.
(UI backend review, minor 4, 2026-12-10; re-checked 2026-12-10.)

### Raw values of a manual session are checkpointed and restored unowned
Raw variables are `persist: true`, so `Store::persisted_values`
(`crates/chibio-control/src/store/mod.rs:791-798`), used by the periodic
snapshot and at shutdown (`coordinator/mod.rs:1620`), includes e.g.
`hw.pump1.dir = 1` set by a manual session. After a resume
`store.restore` (`runtime/host.rs:505`) writes that value back with no
owner. Not unsafe: the adapters drive owned resources only, and the next
claim resets the value. But the UI shows an output as on that is off.
(UI backend review, minor 8, 2026-12-10; re-checked 2026-12-10.)

### A checkpoint is not atomic with a commit that emits events
A handler's commit that emits locks every script's timers
(`crates/chibio-control/src/runtime/host.rs:1460-1505`); `snapshot` locks
one script at a time (`host.rs:942-967`). A checkpoint taken across such a
commit can hold the emitter's new state without the event queued for a
subscriber that was read before (lost on resume), or the reverse. The
store's values are read before the states, so variables and `state` can be
one run apart as well. Window: microseconds; effect only after a crash at
that checkpoint. Fix: take all timers locks in `snapshot`, as
`shift_exp_time` does, and read `persisted_values()` inside.
(Events review, minor 1, 2026-12-09; re-checked by reading 2026-12-10.)

### An interrupted handler run consumes its one-shot or event
`Timers::fire` removes a one-shot or a queued event when the handler
starts (`crates/chibio-control/src/runtime/timers.rs:185-215`). A run that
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
  (`crates/chibio-control/src/runtime/mod.rs:128-133`), and the HAL's ring
  buffer still holds the previous process's completions with the same
  tags. Only timing (the first poll returns before the first action is
  registered) prevents a false `done`. Fix: start at a random 64-bit value.
* After a HAL restart every pending action is ended as `hal_restart`
  (`runtime/host.rs:1365-1372`), including one issued on the new HAL
  instance before the poller noticed; its real completion is then ignored.
* `wait_events` with `after_seq` above the HAL's last seq (the case right
  after a HAL restart) blocks for the full `max_wait`
  (`crates/chibio-hal-core/src/ops.rs:520-556`) instead of returning at
  once, which delays the detection above by up to 2 s.
(Events review, minors 3–5, 2026-12-09; re-checked 2026-12-10.)

### A stop that never succeeded reports its original reason
`Device::fault` completes the pending tagged actions with the reason they
were queued with (`crates/chibio-hal-core/src/state.rs:440-447`,
`complete_pending`), so a pump whose off-write kept failing until the
device faulted is reported as `completed`, not `fault`.
(Events review, minor 15, 2026-12-09; re-checked 2026-12-10.)

### `status()` of the reactor waits while scripts are loaded or activated
`Coordinator::status()` no longer holds the status lock across other locks,
but it calls `host.status()` first (`crates/chibio-control/src/coordinator/
control.rs:46`), which takes `ScriptHost.inner`
(`runtime/host.rs:887-888`). `start` holds that lock across the Rhai
compilation and `activate` across the activation check
(`host.rs:362-375, 674-703`), so `status()` (and the UI) stalls for that
long. Liveness is decided by `ping`, so nothing is killed.
(Concurrency fix review, C1 row, 2026-12-09.)

### Reactor shutdown: the hurried exit can outlast the supervisor's grace
`SHUTDOWN_BOUND` (25 s) plus `RELEASE_BOUND` (5 s)
(`crates/chibio-control/src/main.rs:35-37, 199-222`) equals the
supervisor's `stop_grace` of 30 s (`crates/chibio-supervisor/src/
main.rs:181`). When the clean shutdown runs into the 25 s bound, the lease
release that follows can be cut off by SIGKILL; the outputs then go off by
lease expiry (<= 30 s) instead of at once.
(Concurrency fix review M3, re-checked, 2026-12-09.)

### On a very slow bus the stirrer can be on during a spectrum shot
With 1.5 s per bus transfer (testkit `faults.rs`, `b7_slow_bus_1_5_s`,
T1), about one run in three has a spectrum shot with the stirrer at 1.0
(the first spin-up step) or 0.5 (invariant V4), around the end of the
slow-bus fault. The chemostat sets the stirrer to 0 and the OD script
measures after the 5 s settle; the adapters apply the stirrer change
asynchronously and the HAL's measurement job does not touch the stirrer,
so when the adapters' writes lag by tens of seconds (and leases lapse and
are re-taken, which re-runs the spin-up) a stirrer write can land on
either side of the measurement. Root cause not confirmed. At 50 ms and
200 ms per transfer the test passes. (Found while fixing F-SLOW,
2026-12-13.)

### Join time of a long run is unknown, and the socket is bound after it
`open_existing` reads every record of the run page by page to rebuild the
1000-record tail (`crates/chibio-control/src/coordinator/mod.rs:1066-1086`;
the simplification is in docs/todos.md), and the reactor process binds its
RPC socket only after `join_current()` returned
(`crates/chibio-control/src/main.rs:152-160`). The supervisor tolerates
this (it adopts by the pid lock and allows `reactor_ready_timeout` = 600 s),
but a join that takes longer gets the process killed, in a loop, and after
a reboot up to eight reactors do this at once on one core. The join time
for a multi-week run was never measured.
(Independent review B7, 2026-12-09; not re-measured.)

## Storage

### A database error that persists makes the maintenance thread spin
After a failed commit the batch is put back and `last_flush` is not
advanced (`crates/chibio-control/src/coordinator/sink.rs:402-412`). The
maintenance loop then finds `next_flush()` in the past
(`coordinator/mod.rs:605-615`, `sink.rs:477-480`) and waits until "now", so
it runs `housekeeping` again at once: `persist` (`mod.rs:912-920,
1637-1645`) and `flush_if_due` both retry and fail, each time logging an
error and adding the alert "writing data failed". With an error that fails
fast (disk full, read-only file system) this is a busy loop: one core at
100 %, a flood of log lines (which are themselves flash writes), and the
alert list (20 entries, `sink.rs:550-556`) holds nothing else. Reproduced
on the simulator stack (`stack_faults.rs`, `data_dir_full_for_90s`,
2026-12-13): from the first flush with the data directory full, two error
lines every 0.5 ms; after about a second the reactor process is killed by
signal 6 (probably the failed write of a log line) and respawned, so the
alert is gone. Fix: retry with a back-off and raise the alert once per
condition.
(UI backend review, minor 11, 2026-12-10; extended 2026-12-10.)

### Unflushed records are unbounded; the memory tail is not
`push_locked` (`crates/chibio-control/src/coordinator/sink.rs:258-263`)
caps the in-memory tail at 1000 records but not `pending`. With more than
1000 unflushed records (a burst within the 60 s flush interval, or commits
that keep failing) `history` and `records` silently miss the older
unflushed ones; only `variable_updates` reports it (`truncated`). While
commits fail, `pending` grows until the process runs out of memory. There
is also no limit on `record()` calls in one handler run
(`crates/chibio-control/src/runtime/engine.rs:1315-1335`), so a looping script
can queue a very large batch before its deadline. (UI backend review,
minor 2, 2026-12-10; independent review B15, 2026-12-09.)

### CSV export holds a whole run in memory, inside the supervisor
`export_csv` reads every record of a device into a `Vec`, renders the CSV
into one `String` and then writes it
(`crates/chibio-control/src/storage/export.rs:78-81`, `render`). It runs in
the supervisor (`crates/chibio-supervisor/src/supervisor.rs:1434-1448`),
and every download re-runs it
(`crates/chibio-web/src/api.rs`, `export_csv_download`, `export_file`). A
multi-week run has of the order of a million sample rows per reactor
(estimate, see "Sample rows" in docs/todos.md); on a 483 MB board this can
exhaust memory in the process that supervises everything. Not measured.
Fix: stream page by page to the file, and serve an existing export file
when the data has not changed. (Independent review B13, 2026-12-09.)

### A failed `quick_check` at supervisor start is only logged
`crates/chibio-supervisor/src/supervisor.rs:288-292`: the reactors still
open and write a database that failed the check. (SQLite storage plan,
"Open", 2026-12-09.)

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
(`crates/chibio-hal-core/src/ops.rs:702-705`, `service_urgent`), but not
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

### A stale "on" can still overtake a newer "off" inside the HAL RPC server
Mutating HAL requests are no longer started after their deadline, but there
is no per-lease sequence number on `set_outputs` / `run_pump` / `pulse`.
If the HAL process stalls for a few seconds, buffered requests are read in
a burst, each with a fresh relative deadline, and each goes to its own
thread (`crates/chibio-rpc/src/server.rs:91-139`); a stale
`set_outputs(on)` can then be enqueued after a newer off. Rare; the adapter
re-sends its desired state at the next renewal, and TTL and lease bound the
effect. Fix: a per-lease sequence number, stale requests rejected.
(Concurrency review C4, interleaving B, 2026-12-09.)

### Scan results can overwrite a slot that jammed during the confirmation delay
`do_scan` writes the routing table from probe results that are up to
`scan_confirm_probes` x `scan_confirm_delay` (2 x 300 ms) plus probe time
old (`crates/chibio-hal-core/src/scan.rs:150-235`). A slot that was
quarantined in that window is overwritten (`Probe::Empty` -> `Empty`,
`Probe::Id` -> `Device` with an `init` queued on a quarantined slot). "May
be hot" survives in the list of unconfirmed slots, so this costs bus time and
a wrong slot state until the next scan, not a hazard. Fix: drop the results
of slots that became `Jammed` since they were probed.
(Timing fix review N1, 2026-12-09.)

### An all-off on a quarantined slot reports success when nothing hazardous was recorded
`submit_all_off` returns `Ok(())` without touching the bus when the slot
jammed before the job ran and no hazardous output was recorded
(`crates/chibio-hal-core/src/ops.rs:1056-1072`). With a hazard it now
escalates and returns an error. An operator "all off" should not claim
success for a slot it did not write to (stirrer, LEDs may be on); return an
error naming the quarantine instead.
(Concurrency fix review, nice to have for C16, 2026-12-09.)

### Thermal interlock: loose details
* `overtemp_reads` has no upper limit (`crates/chibio-api/src/safety.rs:211`
  checks only `>= 1`); a large value in `hal.toml` disables the trip.
* The internal-thermometer fault rule runs only when a client calls
  `read_temperatures` (`crates/chibio-hal-core/src/ops.rs:656-660`), not on
  the HAL's own interlock reads.
* `high_reads` also counts while the heater is off and has no age
  (`crates/chibio-hal-core/src/interlock.rs:80-93`), so one high read after
  heating starts can trip. Conservative; the pre-heat check relies on it.
(Events review, minors 14 and 16, 2026-12-09; re-checked 2026-12-10.)

### A watchdog pin that cannot be driven is not reported
`crates/chibio-hal-core/src/threads.rs:352-373`: a failing
`set_watchdog_pin` is only logged; `WatchdogStatus.kicking` stays true, so
`health` reports a toggling watchdog while the pin is not driven (and the
reactors lose power). (Documentation clean-up, 2026-12-10.)

### The watchdog thread is not isolated from CPU load
The HAL's watchdog thread runs at normal priority (no `sched_setscheduler`
or similar anywhere in `crates/`), on a single-core CPU. Under web load
(load average ≈ 2.8) the pulse was 31–66 ms high and 139–171 ms low instead
of 50/150 ms (docs/measurements/validation-2026-12-09.md, "Web load"). Far
from tripping in that test: the watchdog chip needs at least 1.12 s without
an edge (datasheet, docs/hal.md 1.2). A real-time priority needs the
user's permission on the device. (Refactoring plan §11 and on-device
validation, 2026-12-09.)

### HAL: a panicking job aborts the process although the executor catches it
The executor wraps jobs in `catch_unwind` and its comments say it carries
on (`crates/chibio-hal-core/src/executor.rs`), but the panic hook of the
`chibio-hal` binary aborts on any panic in a thread named `hal-*`
(`crates/chibio-hal/src/main.rs:94-107`), which includes the executors. A
HAL exit power-cycles every reactor. Decide which behaviour is intended.
(Documentation clean-up, 2026-12-10.)

### The adopted HAL exited after a supervisor kill on the device
In the device kill test the supervisor was killed with SIGKILL; systemd
restarted it and the new supervisor adopted the running HAL and reactors
(`crates/chibio-supervisor/src/supervisor.rs:421-426`). The adopted HAL then
exited and was respawned after 1 s; the cause was not established. A HAL
exit stops the watchdog, so every reactor loses power and is re-initialised:
a supervisor crash is then not transparent to the reactors. The host
full-stack test (`crates/chibio-supervisor/tests/full_stack.rs`,
`kill_tests`) passes this step. Not re-verified on the current code; see
docs/measurements/validation-2026-12-09.md, "Kill and adoption on the
device". (On-device validation, 2026-12-09.)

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

### Supervisor: escalation state is not reset by `restart_reactor`, and is reset by any good poll
`restart_reactor` sets `failures`, `spawned_at` etc. for the new process
but not `term_sent` (`crates/chibio-supervisor/src/supervisor.rs:1240-1247`;
`reactor_tick` does, line 699): a replacement that never answers can get
SIGKILL without a SIGTERM first if the old process was being escalated.
Conversely a successful poll clears `term_sent` (lines 477, 743), so a child
that answers again but hangs in its shutdown restarts the whole failure
count. Both minor: the children stop serving first when they shut down.
(Timing fix review N2/N3, 2026-12-09.)

### Supervisor: respawn back-off never grows for a child that never answers
`Backoff::next_delay` resets when the child "ran" for 60 s
(`crates/chibio-supervisor/src/children.rs:192-198`). A child that never
becomes ready is killed only after `hal_ready_timeout` (120 s) or
`reactor_ready_timeout` (600 s), so it always counts as stable and is
respawned after 1 s. Also, `restart_reactor` tests `stopping` before it
takes the reactor's `op` lock
(`crates/chibio-supervisor/src/supervisor.rs:1210-1215`); a restart racing
a shutdown can spawn a process nobody stops if the old one has already
released its pid lock (a very narrow window).
(Independent review B16, 2026-12-09; re-checked 2026-12-10.)

### Supervisor: `timedatectl` runs without a timeout
`NtpProbe::synchronized` runs `timedatectl show -p NTPSynchronized` with
`Command::output()` and no bound, while holding `NtpProbe.cache`
(`crates/chibio-supervisor/src/trust.rs:68-77`). A hung `timedatectl`
blocks the `sup-time` thread for good (clock trust is no longer updated);
nothing else waits for that lock. Only when the flag file is absent.
(Concurrency review C17 / timing review T33, 2026-12-09.)

### Supervisor: the cached reactor status goes stale without a mark
When `status()` fails but `ping` succeeds, the failure is only logged at
debug level and `last_status` keeps the old value
(`crates/chibio-supervisor/src/supervisor.rs:772-783`); `list_reactors`
reports its `run_state` as if it were current (line 1090). The web UI
cannot tell a fresh state from one that is minutes old.
(Timing fix review N6, 2026-12-09.)

### Supervisor: `reconcile` holds the experiment lock across slow calls
`reconcile` calls `join_experiment` / `leave_experiment` with the 120 s
deadline while holding the `exp_op` read lock
(`crates/chibio-supervisor/src/supervisor.rs`, about lines 789-815): a hung
reactor blocks `create_experiment` / `end_experiment` for up to two
minutes. `set_experiment_notes` / `set_reactor_name` hold the `current`
mutex across the database write. Found by reading. (Documentation clean-up,
2026-12-10.)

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

### chibio-web: a new experiment during a failed status poll is missed
The poller restarts the updates when the experiment folder in a reactor's
status changes (`crates/chibio-web/src/stream.rs`, `poll_reactor`). If the
status call failed on the tick before, there is no folder to compare with,
and the old experiment's updates stay until the new `seq` passes the old
one. Needs the stream id in `VariableUpdates` (docs/todos.md).
(Post-merge review, 2026-12-10.)

### Live updates after a reactor crash: reused `seq` numbers are not noticed
Records lost in a crash have their `seq` numbers reused after the resume,
but `variable_updates` answers `last_seq.max(after_seq)`
(`crates/chibio-control/src/coordinator/control.rs:171-175`), so a client
that is ahead of the restarted stream is never told; the web poller's test
`u.last_seq < p.last_seq` (`crates/chibio-web/src/stream.rs`) cannot fire.
Charts keep the lost points and skip the new records with reused numbers
until the page is reloaded. Same root as "chibio-web: a new experiment
during a failed status poll is missed"; fixed by the stream id
(docs/todos.md). (Documentation clean-up, 2026-12-10.)

## chibioctl

### chibioctl: `--json reactor <dev> vars --prefix` ignores the prefix
`crates/chibioctl/src/main.rs:989-1010`: the JSON output prints the whole
snapshot (`ctx.print(&snap, ..)`); `--prefix` and `--all` are applied only
in the text branch.
(Existing entry; re-checked 2026-12-10.)

### chibioctl: `reactors` lags after `experiment end`
`list_reactors` reports the run state from the status the supervisor
cached at its last poll (`crates/chibio-supervisor/src/supervisor.rs:1080-1092`,
`last_status`; polled every `ping_interval` = 5 s), so for up to about 5 s
after `experiment end` the reactors still show as "joined" while
`reactor status` already says idle. The cached status is also kept when the
process has died. (Existing entry and independent review B16c, 2026-12-09;
re-checked 2026-12-10.)

## Simulator and tests

### Simulator heater is 2.5–3× weaker than the device
The simulator's thermal model has `heater_max_rise_c: 25.0` and
`thermal_tau_s: 300.0` (`crates/chibio-sim/src/physics.rs:110-111`): a duty
of 0.4 holds 35 °C at 25 °C ambient. The device needs about 0.13 (fitted
plant ≈ 70 °C per unit duty, τ ≈ 2300 s;
docs/measurements/thermostat-convergence-2026-12-10.md). So the simulated
thermostat leaves a larger P offset and its time course does not match the
device (`thermostat.rhai` header: within 0.5 °C after about 20 min). The
gain should be about 65–75 °C per unit duty, with a matching time constant.
(Thermostat convergence test, 2026-12-10; constants re-checked 2026-12-10.)

### Simulator ignores `bus_fault_after`
`crates/chibio-sim/src/sim.rs:21` hard-codes `BUS_FAULT_AFTER = 10 s`, and
its bus stays `Degraded` for 5 s where the real backend uses 60 s
(`BusConfig::degraded_for`). (Documentation clean-up, 2026-12-10.)

## Other

### Small things
* `chibio-web` handles only SIGINT (`crates/chibio-web/src/main.rs:44-46`);
  systemd's SIGTERM ends it without the graceful shutdown.
* `after + 1` overflows for `after_seq = u64::MAX`
  (`crates/chibio-control/src/coordinator/sink.rs:496`,
  `coordinator/control.rs:170`): a panic in debug builds, a wrap in release.
* `emit` checks only the number of emits against the limit of 100,
  `pump_run` / `pulse` check emits + actions, `measure` all three
  (`crates/chibio-control/src/runtime/engine.rs:1050, 1161, 1303`).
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
