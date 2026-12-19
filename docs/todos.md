# Todos

Future enhancements, simplifications, missing tests and postponed work.
Suspected bugs in the current code are in [openissues.md](openissues.md).
Entries that change a shared contract (`chibio-api`) say so or are obvious
from the text; those need the user's sign-off (CLAUDE.md).

## Before production use

### Cutover: retire the legacy stack on the device
The legacy service `chibio-legacy.service` is disabled, `/root/chibio`
holds the deployed software, and `chibiosq.service` and
`chibiosq-web.service` are enabled, so the device boots into the new
stack. Left to do, with the user's permission: test the
rollback (disable the new units, enable the old one).
The procedure is not written down yet;
it belongs in docs/usermanual.md, "System setup notes". (Refactoring plan
§8, 2026-12-09.)

### Exercise set-points above 37 °C on the device
The limits are a cap of 65 °C and a cut-off at 70 °C,
but set-points above 37 °C have not been exercised. They need the user
present.

### Device tests that need the user
Still open:
* a short real run with water or medium, pumps connected (optionally with a
  pull-the-plug test of the database);
* supervised unplug tests (power, cable, both) of one reactor while the
  other runs: jam detection, multiplexer reset, slot quarantine, resume
  after re-plugging. Until then single-reactor power loss is tested only on
  `FakeBus` and the simulator;
* reactor crash patterns on hardware (NACKs, stuck values, chip resets, a
  reactor holding the bus), as far as they can be provoked;
* the workflow of the web UI on the device (add reactor, thermostat,
  calibrate, inoculate, end, export), with a tablet, and `chibio-web`'s
  binary size and memory. No such run is recorded.
(Refactoring plan and UI redesign, 2026-12-09.)

### Compare legacy and rewrite side by side before cutover
The plan's mitigation against a drifting turbidostat was "characterisation
vectors, and a side-by-side simulated comparison before cutover". The
vectors exist (`regulate_od`, `regulate_od_random`, `zigzag`, `thermostat`);
a comparison of whole runs (legacy `app.py` in the harness against the
scripts on the simulator, same culture) does not. Known differences in
control output and records without a documented reason (the ones with a
reason are in controlscripts.md, "The standard scripts"); each needs a
decision:
* Legacy's CSV logged every cycle the set-points of all LEDs, the laser
  and UV, `zigzag_target`, `media_vol` and `od_zero_setpoint`. Ours:
  `led_*.level`, `hw.laser.level` and `hw.uv.level` have `record: false`;
  the zigzag target, the volume and the OD zero are controller variables without
  `record`. An analysis that needs the light levels over time can't get
  them from the history.
* Legacy features without a counterpart: `CharacteriseDevice` (spectra of
  every LED at 20 power levels, to a file; could be a script), OD from
  `LEDF`/`LEDA` instead of the laser (reachable in legacy only by editing
  the code), pumps 3 and 4 (raw variables exist, no script uses them).
(Refactoring plan §11 and post-merge review, 2026-12-09/10.)

### Pump flow not measured on the lab's reactors
The flow default is 4 ml/s (usermanual.md). Measure each pump's flow with
tubing connected (e.g. 30 s into a measuring cylinder) and the dilution
rates actually used. (Pump dosing notes, 2026-12-10.)

The experiment of 2026-12-18 shows the default is far off for M0's medium
line: the delivered dose was 28 ± 4 % of the commanded one, i.e. an
effective 1.1 ml/s ([measurements/flowrate.tex](measurements/flowrate.tex)).
Delivery is proportional to the burst length over 0.88–1.76 s (implied flow
1.03, 1.12, 1.18 ml/s), so there is no saturating loss; a fixed-fraction loss
cannot be told apart from a lower flow from the experiment's data alone,
because the waste pump's run always covers the whole medium burst
(4 × pump 1 + 4.2 s). **After the experiment ends**, on each reactor:

* pump 1 through its own medium line, ten bursts of the length the controller
  uses (~1–2 s) with gaps, collected and divided — this includes any start-up
  loss, which one long run hides;
* if that gives ~1.1 ml/s, the flow constant was simply wrong and nothing
  else is needed; if it gives the ~1.7 ml/s measured on M4's pump 3 (air),
  about a third of each dose leaves again through the waste straw, and the
  next item applies;
* then one dilution leg with pump 1 delayed until `chemostat.pumped_out`,
  compared with a normal leg (legacy's own commented-out ordering,
  app.py:789-792; a change to `std/chemostat.rhai`, so not during a run).

A balance under the medium bottle would settle it best of all, and needs no
actuation at all: the mass the bottle loses per cycle is what the pump really
moves, so comparing it with the dilution the OD shows separates a low flow
(bottle loses what the OD implies) from a short-circuit (bottle loses more).
It works during a running experiment, unlike everything above. Not available
as of 2026-12-18.

### Flash write volume is above the goal
Measured ≈ 174 MB/day per reactor (goal ≤ 100; 2026-12-09, a database
writer per reactor, 2 reactors, commits every 60 s, 37 min of a planned
24 h soak, idle baseline subtracted), and not re-measured after the last
change of the storage layout (checkpoint in every commit, WAL checkpoint every 15 min), which
saves 35 % of the page writes on the host. To do: a 24 h soak measuring the
flash writes (`/proc/diskstats`), then decide on the levers: commit records less
often than every 60 s (the datalogger's commit interval)
or ext4 mount options (`commit=`, `lazytime`; outside `/root/chibio`, needs
permission). (SQLite storage plan
§15–16, 2026-12-09.)

## Control scripts

### Legacy features without a standard script
The standard scripts don't have: light programs (`LightActuation`), the custom
programs C1 to C6, and fluorescence with settings. `legacy_control` has all but C1 to C6. (2026-12-11.)

### Chemostat: a limit for `pump2_rate`
With a rate so high that it runs nearly all the time, pump 2 would still run at
the next minute's measurement; nothing refuses that (`scripts/std/chemostat.rhai`). (2026-12-11.)

### No cancelling of one-shots
`scripts/std/legacy_control.rhai` recognises a superseded chain by a number
passed as the one-shot's argument (legacy: `threadCount`). (Port of the
legacy control loops, 2026-12-10.)

### Chemostat: a tick can drop the release of `settled`
The chemostat's minute tick has `clear_events`, which also drops delivered
events still in its queue. If it drops `released("settled")`, that cycle's
pumping (`handle_measured`) does not run; the next tick restarts the stirrer,
so nothing hangs, but one dose of medium is skipped. (Stuck stirrer,
2026-12-15.)

### Scripts activating other scripts
A script can deactivate itself (`deactivate()`), but cannot switch another
script on (e.g. the turbidostat once the OD is calibrated).
Not needed so far. (UI backend B1, 2026-12-09.)

### Switching on a script whose dependencies are off
`needs` is checked only for the script set (at the join): a script can be
switched on while a script it needs is off, and then does nothing, without
saying why. In the first real experiment (2026-12-18), M4 had od,
turbidostat, zigzag, pump 4 and the stirring monitor on but its chemostat
off, so nothing measured, and `od.status` stayed at "calibration: starting".
Maybe: allow switching a script on only while the scripts it needs are on.
Open: what happens to the dependents when a needed script is switched off
later (switch them off as well, or refuse), and whether "All off" and a
resume need an order. (User, 2026-12-18.)

### Removing a script during an experiment
`add_script` adds a script to a running reactor (design.md 7.4); there is
no removal: a script once added stays, and can only be switched off. A
`remove_script` would take only an inactive script, drop its controller variables and
its `run/config` key. Not wanted for now (user, 2026-12-18). Also left
out: adding a library script that was added after the experiment was
created (the manager would copy the new file into the experiment's
`scripts/`).

### Events in the records
Named events between scripts and timed-action completions are not written
to the records (`crates/chibio-control/src/runtime/host.rs`), so
a lost or late completion cannot be seen there. (Documentation clean-up, 2026-12-10.)
Later, as a debugging and monitoring aid: send script events (emits,
completions, one-shots run) to the data stream as `event` records, so
they show in the log and the live view. (User, 2026-12-16.)

## Web UI and web service

### Web UI: event log view
The web UI has no events tab: the UI holds no business logic and does not
read records or event logs (CLAUDE.md, "Design assumptions"). A view of a
reactor's non-sample records (events) is wanted later; script logs and
warnings show under System → Log. The manager's `records` call already filters by kind, event name and
source and pages backwards (`RecordQuery.before_seq`, `RecordFilter`,
`crates/chibio-api/src/control.rs`); `chibioctl` uses it. Missing
for a display API: an HTTP route in `chibio-web`, a live tail, and the list
of distinct names and sources per experiment, so that the UI only displays
what it gets. (User, 2026-12-09.)

### Web UI: alerts and the heater lock on the reactor page
`status.alerts` shows only on the overview card (last two, no time,
`web/app/pages/overview.js:32`); the heater lock only under System →
Actions. The reactor page should show both. (Post-merge review, 2026-12-10.)

### Web UI: stale-connection indicator
If the network drops without a TCP close, `EventSource` reports nothing and
the UI keeps showing old values as live. A `clock` event arrives every tick:
show "no data for N s" and set the connection to lost after a few seconds
(`web/app/store.js`, `web/app/main.js`). (Post-merge review, 2026-12-10.)

### Web UI: features planned and not built
From the feature list of the UI redesign, checked against `web/app/`:
* bulk actions on several reactor cards (add, switch a controller,
  calibrate, all off, set a value), including calibrating several reactors
  at once;
* copy a setup to other reactors; saved setups reusable across experiments;
* custom inline scripts (upload or paste) in the setup (`RunConfig` supports
  `Inline` sources; `web/app/reactor/setup.js` offers library scripts only);
* compare reactors on one chart; manual measurements as points on the
  charts; gaps marked on the charts (`web/app/reactor/chart.js:56` draws
  through them, `spanGaps: true`);
* script diagnostics: timers, last run, error line and column (the
  Controllers panel shows state and the last error message only,
  `web/app/reactor/controllers.js:149-150`); script source view and the
  committed `persist`/`state` maps;
* "takes effect at the end of the next cycle" hints for inputs (needs
  metadata from the scripts);
* browser notifications; a dark theme; a layout for tablets
  (`web/app/style.css` has no media queries).
(UI redesign §3, 2026-12-09.)

### Web UI: script editor

A script editor in the web UI (User, 2026-12-16): write and change control
scripts in the browser, with syntax highlighting, and the check a load does
(compile and top level, as `chibioctl script test` and the reactor's
`validate`) before saving, with the error line and column. It saves to the
script library (or the experiment's folder for an inline script) through the
manager: script sources never travel on the command queue, only paths and
hashes. It covers the "custom inline scripts (upload or paste)" item above.

### Web UI: structure clean-up
Two clock-difference blocks (`main.js:44-55`, `pages/experiments.js:105-141`),
two rename fields with different lengths (`pages/reactor.js:34`,
`pages/experiments.js:179`), `activate`/`setVar` helpers per file, and a
circular import (seven modules import `href` or `confirmTimeDialog` from
`main.js`): move the router to its own module. The whole app re-renders
every second because `t_exp` lives in the reactor object (`store.js:56,
129-131`): keep it in its own signal. `pages/experiments.js:31, 108` repeat
the backend's limits for notes and names. (Post-merge review, 2026-12-10.)

### Simulated experiments from the web UI
Users who change a control script should be able to try it on a simulated
experiment in accelerated time and watch it in the web UI, and to act on the
simulated culture while it runs: inoculate, dilute and so on. Today the
simulator is a developer tool: it is chosen when the stack starts, and the
culture is changed only through `chibioctl sim …` (e.g. `sim inoculate`,
backed by `HalAdmin::sim_set_od`); `chibioctl script test <file> --sim
<duration>` runs a script in-process without the UI. Needs a decision on
how a simulated experiment is started next to (or instead of) the real
hardware, how the UI shows that it is simulated, and which culture controls
it offers. (User, 2026-12-10.)

### Browser connection limit for the live stream
Each browser tab holds one SSE connection, and browsers allow 6 connections
per host over HTTP/1.1: with 6 or more tabs open on the device, further tabs
hang. Options: HTTP/2 (needs TLS in browsers), or one shared stream per
browser across its tabs (BroadcastChannel; note that a manual session is
tied to a stream connection). Needs a decision. (Web session, 2026-12-10.)

### chibio-web: unused routes
`GET /time` and `GET /experiments/current` in
`crates/chibio-web/src/api.rs` are not used by the UI (`chibioctl` uses
the manager directly). Remove them or keep them as documented HTTP API.
(Post-merge review, 2026-12-10.)

### chibio-web: asset caching and typed API
Planned for the frontend and not built: precompressed assets and ETags for
the embedded `web/` files (`crates/chibio-web/src/assets.rs`), and
TypeScript declarations generated from the Rust API types for a
`tsc --checkJs` development check. Both optional. (UI redesign §6,
2026-12-09.)

### Web: the urgent lane has one guard per connection
`URGENT_GUARDS` = 1 (`crates/chibio-web/src/backend.rs`): while one
`deactivate_all` / `release_manual` is in flight on a reactor, a second
urgent request waits and fails with `unavailable` after 5 s
(`ACQUIRE_TIMEOUT`). Deactivation does not wait for script threads, so
the guard is normally held briefly; revisit if urgent calls are seen to
fail. Two guards do not fit the 32-requests-in-flight limit as it stands.
(Concurrency fix review, C17 web row, 2026-12-09.)

## Control API and backend

### Process deaths in the experiment's records

When a stack process dies (a crash, a kill by the 1 s real-time limit, a
wedge restart), the supervisor logs the cause only to the journal
(`chibiosq.service`). The experiment DB shows a restarted reactor only
indirectly, by its next `joined` event and maybe `records_lost`, without the
cause. The supervisor could also send a system event to the datalogger
("reactor M3 killed: exceeded the real-time limit", "HAL exited: signal 9,
respawning"), for every death of a stack process, so the experiment's own
record explains the gap.

### A resume records every variable's declared default before the stored value

On the resume of an open experiment, a variable's declared default reaches
the datalogger before the stored value is restored, so the history of every
recorded variable gains one spurious sample at the restart. Seen on M0 in
the 2026-12-18 run when the stack was upgraded under it (2026-12-19 17:45):
the history bucket at `t_exp` 96617.2 holds two `od.value` samples, 0.0 and
4.4967, so its mean plots as 2.2484 — a dip to half, in `od.raw`
(0 and 216.0) and `od.zero` (0 and 20305.2) alike. No measurement dipped:
the readings either side are 4.4967 and 4.4926. Nothing acted on the zero
here (the turbidostat was inactive on that reactor, and an OD below the band
means grow, not dilute), but a controller that reads a variable on the cycle
of the restart would see the default rather than the stored value, which is
the part worth fixing. Only M0 of the four showed it, the last reactor to
rejoin, which fits the earlier writes falling before the datalogger was
listening — not confirmed. Restore the stored state before the recorder
sees the script's variables, or suppress the write of a default that a
stored value is about to replace.

### A send lost on one connection is not re-sent by any other

`DataSink` keeps one keyed `View` but one data-stream connection per thread.
`View::update` (`crates/chibio-cq/src/keyed.rs:158`) folds the new values in
and returns only what changed, and `DataSink::send` updates the view *before*
it sends. So when a send comes back `Sent::Lost` (EAGAIN) or
`Sent::NotConnected` (`crates/chibio-cq/src/services/datalogger.rs:316-335`),
the entries are gone while the view already holds them: no other thread will
produce them again, and the coordinator's 1 s sweep diffs against the same
view and finds nothing. The values return only at that thread's next send, at
any thread's reconnect, or at the next commit. A variable written once from
the API lane and then left alone can therefore stay stale in the datalogger's
state — and the `state` rows are what a resume restores, so a restart would
silently revert it. Fix: in `DataSink::label_and_send`, when a non-coordinator
thread gets `Lost` or `NotConnected`, raise the `hung_up` flag and wake the
coordinator (the `set_hangup_watch`/`take_hangup` path), so it reconnects and
re-sends the whole view within a second. (Review of message loss and
convergence, 2026-12-19.)

### Lost data-stream sends are invisible
`Sent::Lost` and `Sent::NotConnected` are only `tracing::debug!` lines
(`crates/chibio-control/src/coordinator/sink.rs:361-362`). There is no
counter, no `status/` key and no event, so nobody can tell after a run whether
the stream dropped anything: events have `records_lost`, values have nothing.
Export a per-reactor count of lost and not-connected sends as a `status/` key.
(Review of message loss and convergence, 2026-12-19.)

### Claiming a namespace before restoring its values
`ScriptHost::start` claims the active slots before `store.restore`
(`crates/chibio-control/src/runtime/host.rs:616-648`), and a claim resets the
namespace's raw values — the code says so itself. The adapter thread applies
desired `hw.*` values for healthy owners, so there may be a sub-second window
at every resume in which a declared default is applied to hardware before the
stored value arrives. The defaults are 0, the safe direction, and the HAL had
safed the outputs across a restart, so this is a glitch rather than a hazard:
confirm it on the simulator and, if it is real, claim after restoring. (Found
while reviewing the resume-defaults entry above, 2026-12-19.)

### `send_oneway` can be ignored silently
`CqClient::send_oneway` (`crates/chibio-cq/src/client.rs:282`) returns
`NotDelivered(Busy)` and keeps the connection; one-way messages carry no
sequence number, so a caller that ignores that error loses a message with no
resync possible. Every caller today handles it (the data stream closes and
resyncs, presence retries), but nothing enforces it. A `#[must_use]`-style
discipline, or a rule in design.md 3.2 that a one-way sender must either
resync or retry. (Review of message loss and convergence, 2026-12-19.)

### A join compiles every script twice
The reactor's join loads the scripts twice: `load` validates them
(`ScriptHost::validate`, compiling and running every top level), then
`start` compiles them all again (`ScriptHost::compile_all`). Keep the
compiled scripts from `load` and start from them. (RT rework,
2026-12-16.)

### Reboot the device when nothing else helps
The supervisor could reboot the device (a) when the bus has been unusable for
longer than X s (`BusHealth::unusable_for`), or (b) when the HAL still does
not report after a few restarts (counting again from zero once it has
reported normally for a while). Case (b) includes a HAL that cannot be
killed because it is stuck in the kernel. Leaving the reactors off until
someone notices is no option: cultures spoil quickly. (User, 2026-12-10.)

### `ScriptStatus.active` from the backend
`web/app/states.js:16-20` derives "switched on" as "state is neither
inactive nor loaded"; any new state would count as on. Add `active: bool` to
`ScriptStatus` (`crates/chibio-api/src/control.rs`). (Post-merge
review, 2026-12-10.)

### Release all manual outputs in one call
`web/app/reactor/manual.js` ("All off") loops one release per namespace and
builds the list from variable owners. Add `release_manual_all(session)` to
the control API. The same file hard-codes the default manual stir level 0.5,
the LED, band, gain and step lists and "about 10 s":
serve them (measurement options, session TTL) from the backend.
(Post-merge review, 2026-12-10.)

### Show when an output was not applied
The adapters keep the last error per output (`AdapterStatus.errors` in
`crates/chibio-control/src/adapters/mod.rs`, e.g. `acquire`: "STIR is
leased by …"), but nothing exports it: it only reaches the reactor's log as
`adapter HAL operation failed`. Meanwhile the manual panel and the dashboard
show the stored value ("manual (this page) 0.50") as if the hardware had it.
Reproduced on the simulator by holding STIR with `chibio-hal-client set`
while switching the stirrer on from the web UI: the store said 0.73 and the
HAL kept the other holder's level until its lease ended. Export the per-output
errors as `status/` keys (the reactor's status is exported as keys) and show them next to the output in the web UI.
(fix-webui, 2026-12-15.)

### Overall health from the backend
`web/app/main.js:67-76` ("System OK / n processes down"),
`web/app/pages/overview.js:68-79` and `web/app/pages/system.js:109-110`
each interpret HAL, run and script states. A `system/problems` key
exported by the supervisor would replace all three. (Post-merge review,
2026-12-10.)

### System page: versions, uptimes and HAL info as system keys
The web UI and `chibioctl status` read the system state only from the
keys (`hal/`, `system/`, `datalogger/`). The supervisor exports neither
the HAL's `hal_info` (backend, version, safety limits) nor the processes'
versions and uptimes, so the System page has no Versions card and the HAL
card does not show `hal_info`. Export them as
`system/…` keys (small, set at start). (WP13c, 2026-12-16.)

### Testkit: script timers and experiment time not in the keys
`crates/chibio-testkit/src/observe.rs::status_from_keys` rebuilds a
`ReactorStatus` from the manager's `state`: script timers, last runs,
`t_exp` and `segment` are not exported as `status/` keys, so the stack
tier's observations have them empty (the in-process tier still reads them
from the coordinator). Export them if an invariant needs them. (WP13c,
2026-12-16.)

### Readable owner in `ResourceBusy` for manual sessions
The message reads "pump2 is controlled by manual:web-14eeb8-…"
(`ControlError::ResourceBusy`, `crates/chibio-api/src/control.rs`). A wording for people ("another
browser page (manual control)") would be better for display; keep `owner`
as it is. (Web session, 2026-12-10.)

### Alerts: clearing and persistence
Alerts (`crates/chibio-control/src/coordinator/sink.rs`, `MAX_ALERTS` 20)
are never cleared (except "heater locked", which goes with the lock) and
not persisted: a stale "run paused" stays until 20
newer alerts push it out, and a restart of the reactor process forgets
them. (Documentation clean-up, 2026-12-10.)

### HAL-timed manual doses
Manual outputs are plain on/off/value; a timed manual pump dose is timed by
the browser, and after a browser crash the pump runs until the manual
session expires (`CoordinatorConfig::manual_session_ttl`, 10 s). If exact
manual doses are needed, add a manual call that uses the HAL's timed
`pump_run`. (UI backend B8, 2026-12-09.)

### Notifications on faults
Nothing tells the user about a faulted or quarantined reactor, a failing
script or a tripped heater lock unless the web page is open (banners,
`status.alerts`). A notification hook (mail, chat webhook) outside the bus
path, with short timeouts, was recommended from the fork's experience.
(Fork robustness research §6, 2026-12-09.)

### Rescan coalescing does not share errors
`Coalescer::run` stores only successful results
(`crates/chibio-supervisor/src/supervisor.rs`): N callers queued
behind a failing scan each run their own failing scan (up to 60 s each).
(Concurrency fix review, C17 rescan row, 2026-12-09.)

### Stuck-executor message prints the wrong duration
`gate()` reports "executor ... stuck in ... for N s" with `busy_for` (the
length of the job, `HalCore::gate` in `crates/chibio-hal-core/src/lib.rs`), but the
rule is "no heartbeat for `executor_stuck_after`". Print the quiet time.
(Timing fix review N4, 2026-12-09.)

### Scan confirmation sleep ignores the stop signal
`do_scan` sleeps `scan_confirm_delay` with `clock.sleep`
(`crates/chibio-hal-core/src/scan.rs`) and checks `shutting_down` only
afterwards: up to 0.3 s per confirmation at shutdown. Use the interruptible
wait. Tests that call `scan()` from the thread that advances a virtual
clock must set `scan_confirm_probes: 0` or drive the clock, else they hang.
(Timing fix review M1/N5, 2026-12-09.)

### HAL: an urgency flag instead of a job-name compare
`crates/chibio-hal-core/src/executor.rs`, `Exec::push`:
`urgent = front && name == "safety_pass"`. (Documentation clean-up,
2026-12-10.)

### Real time: allocator and allocations left as they are
Left as they are (design.md 11.6):
* C code still calls the libc allocator of the Zig build (the spinning
  `SmpAllocator`): SQLite in the datalogger and the manager. Both run
  `SCHED_OTHER`, so a busy slot costs time slices, not a livelock. Routing
  it to mimalloc (`override`, or `sqlite3_config(SQLITE_CONFIG_MALLOC)`)
  only if they ever go real time. The rest of the Zig libc (its locks, its
  stdio) is not audited for spinning.
* mimalloc (v3) has a rare busy wait (`mi_bfield_atomic_clear_once_set`:
  a free into an abandoned page while another thread maps it; its yield is
  `sleep(0)`). On one CPU an RT thread can spin there behind a lower
  thread: a script thread until its throttle (50 ms), any other thread
  until the real-time limit kills the process (1 s). Accepted; watch for
  "paused for" and "may be the real-time limit" in the logs.
* `hal-maint` calls `Backend::bus_health` every tick, which clones the
  last bus error string: one allocation per tick after a bus error. Not
  removed: the trait is a `chibio-api` contract.
(WP14b, 2026-12-16.)

### Real-time limit: check the values on the device
The script throttle (50 ms soft limit, 1 s pause) and the 1 s kill limit
(`chibio-cq/src/rt.rs`, design.md 11.6) were chosen on the host. On the
device, check that a looping script gets about 5 % of the CPU and that no
healthy real-time thread comes near 1 s without blocking (a join of the
largest script, a scan, a full state after a reconnect). (2026-12-17.)

### `history` page size not measured on the device
`HISTORY_PAGE_POINTS` (5000) is an estimate. Measure the time and CPU of a
`history` page and of `watch_next` with one browser on the device, and
adjust it. (2026-12-17.)

### Supervisor: the reactor's ready timeout is too long
`--reactor-ready-timeout` is 600 s (`crates/chibio-supervisor/src/main.rs`,
design.md, the supervisor's reactions). A reactor starts idle and reads nothing, so a reactor hung at
start goes unnoticed for 10 minutes. Lower it (about the HAL's 120 s or
less) after measuring the start time on the device. (Final review B3,
2026-12-17.)

## Simplifications and clean-up

### Backend simplifications
From the review of the UI backend changes ("Simplification candidates")
or found since; none changes behaviour. Paths are under `crates/chibio-control/src/`
unless a crate is named. (Post-merge review, 2026-12-10.)
* The current-experiment pointer file is a cache of "newest experiment
  without `ended`" with its own repair path
  (`chibio-manager/src/storage/experiment.rs`); with it gone, the crash-injection `Io`
  layer (`chibio-manager/src/storage/io.rs`, 249 lines) wraps almost nothing.
* `guarded()` (`chibio-store-read/src/history.rs`) spawns a watchdog
  thread per statement.
* `Reactor::stop_pumps` (`chibio-api/src/hal.rs`) is called by the dev
  client only; `chibio-hal-client` overlaps `chibioctl hal`. Contract
  change.
* Civil-date arithmetic three times (`chibio-manager/src/storage/export.rs`,
  `chibio-api/src/time.rs`, `chibioctl/src/fmt.rs`).
* `RuntimeEnv` and `Env` carry largely the same fields
  (`runtime/mod.rs`); `manual_renew` / `manual_keepalive`
  compute the same deadline (`coordinator/manual.rs`).
* Test-only accessors in production code: `Store::declare`, `contains`; `ScriptHost::is_running`, `active_scripts`;
  `MemoryRecorder`; `DbReader::{tail, run_config, last_seq}`.

### One experiment-time clock instead of two
Experiment time is kept twice and held in step by hand: the runtime's
`Timeline` (`crates/chibio-control/src/runtime/mod.rs`) and the
sink's `TimeBase` (the join's offset, `crates/chibio-control/src/coordinator/sink.rs`);
the runtime's is set from the sink's at each start (`host.rs`). One
shared timeline would remove a class of drift bugs.
(Independent review S8, 2026-12-09.)

### Configuration nobody sets
The script `Limits` (`chibio_script::Limits`, in `RuntimeEnv`),
the supervisor's interval and time-out flags
(`crates/chibio-supervisor/src/main.rs`; set only by tests) and the
reactor's `--hal-socket` / `--datalogger-socket`
(`crates/chibio-control/src/main.rs`) could be constants or
test-only overrides. Low priority. (Independent review S14, 2026-12-09.)

### Small clean-ups in the code
None affects behaviour.
* `legacy_running()` (`crates/chibio-hal/src/hwlock.rs`) matches any
  process with "gunicorn" in argv[0] or an argument ending in `app.py`.
(Documentation clean-up, 2026-12-10.)

## Tests and tooling

### Automated test of the browser UI
There is none; the UI was checked by hand on the simulator. (Refactoring
plan §7, 2026-12-09.)

### HAL safety tests on `FakeBus`
The safety specification asked for a test of every lease, interlock,
envelope and fault rule "on `FakeBus` and on the simulator". The rules are
tested in `crates/chibio-hal-core/tests/` against a mock backend
(`tests/common/mod.rs`), a subset on the simulator
(`sim_virtual.rs`), and the real drivers under the core in one test
(`crates/chibio-hal/tests/core_integration.rs`). Decide whether that is
enough or whether the interlock and jam-escalation tests should also run
over `FakeBus`. (Safety specification §10, 2026-12-09.)

### Run the device fault campaign with the current V9
The device sets (`device-h0`, `device-h2`, `device-h1`, `device-sim`)
last ran on 2026-12-11, before V9 became strict (each `seq` the previous
+ 1, no waiver after a reactor restart or kill). `h1-outage-etimedout-60s`
has never run on hardware: under it the heater can stay on for the whole
60 s outage. (Fault campaign, 2026-12-11.)

### Missing tests
Not covered by a test as far as checked (only the first four were
re-checked against the test names): the join of a long record stream
(time and peak memory; see docs/openissues.md); the 1000-event queue
overflow; action-tag reuse across reactor processes; a HAL restart and
`truncated` in the completion thread; events while paused and events to a
script whose last run failed; in the HAL, a failed start or stop write of a tagged
action, the watchdog pause and re-initialisation with tagged actions, a
pulse during `measure_spectrum`, concurrent `wait_events` pollers and
shutdown waking a poller; in the interlock, `high_reads` across heater
off/on.
(Events review, minor 19, and independent review §6, 2026-12-09.)

### Missing concurrency and timing tests
Recommended by the reviews and not present:
- HAL property test on the virtual clock: random interleavings of acquire,
  renew, release, `set_outputs(HEAT)`, lease/TTL expiry, interlock trip,
  `all_off`, pause, with injected write latency; after quiescence plus two
  ticks the simulated level equals the HAL's desired level, and HEAT is 0
  whenever the interlock is locked or no live lease covers it.
- Reactor stress on the system clock: `status()` at 1 kHz from four threads
  alongside activate/deactivate cycles and a 10 ms handler, with a bound on
  status latency.
- HAL: a write completing during the watchdog pause is marked unconfirmed
  (the existing test skips its assertion when the re-init already ran);
  `reinit_at` cancelled when the watchdog stops again; the `init_device`
  re-check after `sb.init()`; `ScanGuard` clearing `st.scan` on unwind.
- RPC: 600 timed-out `set_outputs` behind a stuck executor while `health`
  and `all_off` of another device still answer.
- Reactor: a poll test with a slow (blocking) `info()` rather than instant
  errors; a `sleep`/handler whose deadline falls inside a pause; the
  `main.rs` shutdown path (second signal, 25 s bound); the deadline mapping
  in `Served`; a `health()` that fails once while `info()` succeeds (the
  real safety cap is applied at the next poll).
- Supervisor: `restart_reactor` when the old process does not die after
  SIGKILL; `end_experiment` against a concurrent name change; SIGTERM ->
  SIGKILL escalation for the HAL child; a reactor whose `status()` blocks.
(Concurrency review section 6 and both fix reviews, 2026-12-09.)

### Move the HAL-core scenario tests to the virtual clock
`crates/chibio-hal-core/tests/{leases_envelope,interlock_spectrum,
jam_escalation,faults_scan,unconfirmed_off,concurrency_fixes,timing_hal}.rs`
run the core on `SystemClock` with thresholds scaled down (`fast_config`,
`tests/common/mod.rs`: watchdog 10/30 ms, stuck and bus-fault
thresholds of a few hundred ms). A scheduler stall of 0.4-0.6 s changes the
scenario. `HalCore` and the mock already take a `Clock`
(`sim_virtual.rs`, `precise_timing.rs`, `completions.rs` show the pattern):
with virtual time the tests can use the production thresholds, assert exact
times and run in milliseconds. Calls from the test thread need a `Hold` or
`advance` discipline.
(Timing review section 5.2 item 1, 2026-12-09.)

### Remaining real-time assertions in tests
- Negative assertions on real time ("no power cycle within 800 ms",
  `chibio-hal-core/tests`) pass vacuously on a slow machine; keep them only
  on the virtual clock.
- `chibio-supervisor/tests/full_stack.rs` (the supervisor's arguments): real processes with
  `--ping-interval 1 --max-poll-failures 5` and direct `.unwrap()` on RPCs;
  use the defaults (or 2 s / 15), wrap calls in `wait_for`, and run this
  binary apart from the parallel suite.
Rules: assert order and lower bounds, not durations; wait for the effect
(the logged write), not for the flag that precedes it.
(Timing review section 5, 2026-12-09.)

### Test suite: shared fakes, slow and brittle tests
* Several hand-written fakes of `ReactorControl` and the control service
  (`crates/chibio-cq/tests/svc/mod.rs`, `crates/chibio-manager/tests/common/mod.rs`,
  `crates/chibio-web/tests/common/mod.rs`, `crates/chibioctl/src/manual_tests.rs`):
  one shared test-support module would save lines and stop them drifting
  from the real reactor.
* `crates/chibio-hal/src/fake.rs` (717 lines) is a public module of the
  library, so it is compiled into the device binaries
  (`crates/chibio-hal/src/lib.rs`): gate it behind a feature.
* `crates/chibio-supervisor/tests/full_stack.rs` (real processes, real
  time) is the first to fail on a loaded machine; the `chibio-control`
  tests take about 4 min, most of which could run on the virtual clock.
(Independent review §6, 2026-12-09.)

### Debug-build lock-rank check
A thread-local "highest rank held" in the `lock()` helpers that panics on
an out-of-order acquisition would keep the documented lock orders true
mechanically. The same thread-local can assert "no HAL state lock held" in
`Inner::wait`, the one-shot waits and the backend entry points, as
`gpio::sleep` already does for the bus lock. The lock order is written at
the top of `chibio-hal-core/src/lib.rs` and `runtime/host.rs`; the
coordinator, adapters and supervisor headers describe their rules only in
prose.
(Concurrency review section 5, items 1-2, 2026-12-09.)

### `chibioctl script test`: hardware latencies and long runs
`script test` runs the simulator with zero operation latency; the HAL has
`--sim-nominal-latency` (`crates/chibio-hal/src/main.rs`), `script
test` has no such flag (`crates/chibio-testkit/src/bin/chibio-script-test.rs`). Add
`--latency`, and host tests over 48 h of simulated time for turbidostat and
chemostat, FP on and off, that check: no script failure, the stirrer never
on while pump 2 runs, no measurement during a pump-out, and the data
spacing. (Script-sleeps analysis §3 and §9, 2026-12-09.)
