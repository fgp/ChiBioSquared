# Reactor data stream by key owner (`DataSink`) — design proposal

Status: implemented on `proposal-datasink`; design.md describes the result. This document stays
as the record of the proposal, agreed in discussion with the user (2026-12-21/22), including every
finding of the regression review (section 7; finding ids B, G, M refer to that review, whose text
with file:line evidence is summarised there). Where the implementation differs from it, design.md
and the code are authoritative. Changes Phase 1 contracts (`chibio-api`, design.md).

**Superseded in part (2026-12-23): experiment ids replace the recorded set.** The manager's
"record device X" / "stop recording device X", the recorded set the datalogger keeps across its
restarts, and the idle filter (idle reactors sending no persisted `hw.*`) of 5.2 were never kept:
every value and event carries the id of the experiment its writer ran when it was written (none
outside any), a reactor tags every variable with the id at a first start's `run` (a resume tags
only what it restores), and the datalogger stores what carries the open experiment's id and
relays everything else (design.md 6.10, 7.3). Idle reactors send all their keys, untagged. The
datalogger opens the pointer's experiment itself at its start and retries every 5 s while it
cannot (`datalogger/alert/open`). The passages marked *Superseded* below are the history of the
discussion, not the current behaviour.

## 1. Principles

* **Every key has exactly one owner thread, and only the owner sends it.** The owner sends its
  keys, its events and its checkpoints on its own connection to the datalogger, through its own
  `DataSink`. There is no shared view, no lock on the send path, no central sweep, and no
  coordinator thread.
* A thread that writes a key it does not own writes only the structure behind it (the store, a
  script's fields), and the owner is woken and sends it. This is not thread bouncing: the owner
  publishes its own state.
* **Design rule (user, 2026-12-21): the manager is needed only for state changes.** A running
  experiment continues as long as the supervisor and the reactors run; while the datalogger runs
  too, its data keep being logged, with the manager down. So the reactors reconnect to the
  datalogger by themselves, and the datalogger knows by itself what to record.
* **Synchronisation and waiting belong in the manager** (not real time, can wait, tokio), as
  little as possible in the reactor. The reactor never waits for the datalogger.
* **No removals, but values are nullable** (agreed, review B3). Keys stay as last sent; a key
  whose absence means something (`status/paused`, `status/heater_lock`, `status/stalled/<s>`, the
  supervisor's `system/reactor/<id>` and `hal/slot/*`, `datalogger/alert/*`, a sensor never
  measured) is set to null by its owner: an ordinary last-wins value, not a removal (no
  tombstones, no versions). The one exception: `clear(pattern)` removes keys from the live view
  only (review G2). `Entry::value` is already an `Option`; `None` changes meaning from
  "remove the key" to "null". The live view keeps the key with a null value; the state table
  stores NULL; a recorded variable set to null gives NULL in its history row (a gap, not a fill
  forward). Readers treat null as "no value" (the UI shows nothing, as for an absent key).

## 2. Owners

| Owner | Keys | Events |
|---|---|---|
| **Script thread** `script:<s>` (one per loaded script, from `run` until `stop`, active or not) | `var/<s>.*` (outputs, inputs, bidirectional, with their metadata, including the `record` override), `script/<s>/<field>`, `run/timer/<s>/<handler>`, `run/last_run/<s>/<handler>`, `run/active/<s>`, `status/script/<s>` | the script's events (`script_deactivated` by self, …) |
| **Adapters thread** (the "HAL thread") | `hw.*` variables (raw, raw config, sensors, info, with metadata), `run/slot`, `status/device_id`, `status/slot`, `status/hal_state`, `status/led_version`, `status/boot_epoch`, `status/heater_lock`, `status/paused`, `status/alerts` (heater lock, run paused) | HAL events, `device_ready` / `device_unavailable`, `ownership_changed`, `manual_released` |
| **Lifecycle lane** | none | `joined`, `resume`, `script_added`, `script_activated`, `script_deactivated` (by user / experiment end) and the other lifecycle events |
| **API lane** | none | `variable_set` and the other API events |
| **Script monitor** | `status/stalled/<s>` (new): a stalled script cannot report its own stall | — |

* **Script threads start at `run`** (agreed, review B2), after the lifecycle lane has applied the
  restore (resume chunks are collected and applied on the lifecycle lane, as today: `resume` only
  stores a chunk, `run` puts the chunks into the store and the scripts' memory). The first thing
  a script thread sends is its full state, which then holds the restored values. Between `join`
  (load: compile only) and `run` nothing of a script exists to send.
* **Inactive scripts have a thread.** It runs no handlers, but owns and sends the script's keys,
  so API writes to an inactive script's inputs reach the datalogger. Activation sets a flag and
  wakes the thread (no spawn, no reap).
* **Deactivation** sends `run/active/<s> = false`; the script's other keys stay as last sent, and
  whoever cares infers that they are no longer updated. Its resets (outputs with `persist: false`,
  `state` back to its defaults) are ordinary writes, sent by the script's thread before it.
* **`record` overrides** go through the variable's owner: `set_value` on
  `var/<v>/meta.record` stores the override with the variable (store, under its lock), wakes the
  owner and returns. The owner sends the key `var/<v>/meta.record` (unchanged, its own key, now
  owned by the variable's owner) and the variable's metadata. Only the override map of today's
  shared sink goes. **At a resume nothing changes:** the `meta.record` keys are stored state rows
  like any other and come back in the resume chunks (the manager filters only `status/*`,
  lifecycle.rs 1190); the reactor turns them back into overrides, as `restored()` does today
  (test `datastream.rs:138 a_resume_restores_what_the_user_records`). Overrides of `hw.*`
  variables, which outlive a run in the store, go back to the declarations at `stop`. Later,
  scripts may be told that a variable is recorded (a controlscripts.md change).
* **Alerts:** script errors leave `status/alerts`; they are in `status/script/<s>.last_error`
  already. `status/alerts` is the adapters thread's alone. Note: "run paused" is never cleared
  today (todos "Alerts: clearing and persistence"); moving it does not by itself fix that (see B3).
* **The reactor sends no run keys and no `status/join_error`** (`run/experiment`,
  `run/generation`, `run/config/<s>`, `run/joined`). They only echoed the manager's data:

  | Key | Used today by | From now on |
  |---|---|---|
  | `run/experiment` | datalogger: whether to store a device's rows; the records' context; `chibioctl` shows it | *superseded:* the experiment id on every value and event (design.md 6.10; proposed here: the manager's "record device X", 5.2); `chibioctl` asks the manager |
  | `run/generation` | datalogger: replace a device's rows at a re-join; a full history row at a new run | nowhere in the datalogger (5.1); the generation stays only between manager and reactor, to refuse stale messages |
  | `run/config/<s>` | manager: a resume joins with exactly these scripts (`lifecycle.rs`, `storage/state.rs`, `chibio-store-read` `load_run_config`; also `chibio-testkit` `inproc.rs` 784, its resume emulation); set at the first start and by `add_script` | the manager's own table (`members`, or one for scripts added later); the manager makes `add_script` itself. No longer committed atomically with the script's state: a crash between the two at worst resumes with the added script present and switched off |
  | `run/joined` | manager: the join is confirmed | the manager's own record after the confirmation (5.3) |
  | `status/join_error` | UI | the manager keeps the error the refused `join` / `run` returned, and shows it |

  `run/slot` stays (the adapters thread's; the records' `slot` field). The reactor keeps its time
  base (experiment time for the scripts), it just does not send it.
* **No API call waits for the owner** (design.md 6.1 stays): a write returns once it is in the
  store; the owner sends after its current handler run (milliseconds normally; up to the throttle
  pause, 1 s, for a looping script; until the restart for a wedged one).

## 3. The coordinator thread goes

| Job of the maintenance loop | New home |
|---|---|
| HAL `info`/`hal_info` poll every 2 s | adapters thread, without waiting for the reply (M1); its own HAL calls (applies, renewals, timed actions) are split calls too |
| pause and resume (`housekeeping`: try the lifecycle lock, retry in 50 ms) | adapters thread, outside its step lock (the lifecycle lock comes first, design.md 11.2) |
| expiry of manual sessions | adapters thread |
| the data sweep every 1 s, the whole view after a datalogger restart, the hang-up watch | gone: each owner sends its own keys and reconnects itself |

Cost on the adapters thread: two HAL requests per 2 s, never waited for; pause and resume are a flag plus wakes. Lease
renewals run every third of the lease, so a few ms of extra latency cannot expire one. The thread
never waits for the HAL at all (design.md 6.5): a blocking apply or renewal of up to 30 s would
otherwise hold back the poll, and a hung HAL would pause the run only after minutes instead of
three polls.

The type `Coordinator` (holds store, adapters, script host, implements `ReactorControl`) stays as
the API's entry point; rename it (e.g. `Reactor`). Today's shared `DataSink` (view, run context,
alerts) goes; the name moves to the per-owner sink (section 4).

**No periodic temperature sampling.** The adapters thread's 10 s sampler of the three thermometers
(`AdapterConfig::sample_interval`, design.md 6.5) goes: a rewrite addition, not legacy. Its tick
also runs `refresh_info()` (`hw.slot`, `hw.led_version`, `hw.boot_epoch` and the `boot_epoch`
re-apply detection, adapters/mod.rs 556-578, 746-761): that moves to the 2 s HAL poll and stays
(G10). The
thermostat measures for itself every 30 s (`std/thermostat.rhai`, as legacy), `legacy_control.rhai`
in its cycle; the HAL's heater cut-off reads the IR thermometer itself every 2 s. `hw.temp.*` are
updated only by a script's measurement or a manual one. A reactor with no temperature-measuring
script shows no current temperature; a periodic display, if wanted, is a small standard script.
Reading `hw.temp.*` before the first measurement stays a script error.

## 4. `DataSink` (one per owner)

Single-threaded and non-reentrant: everything runs on the owner's thread.

* **State:** the connection (or none); a shadow of what was sent per key; the set of keys changed
  since (coalesced: only the newest value is sent); an ordered queue of unsent events, capped at
  `MAX_UNSENT_EVENT_BYTES`, 32 KiB (the excess is dropped and counted); a "checkpoint owed" flag; the count
  of dropped updates (5.4).
* **Update:** the owner reports changed keys and events, each with its stamp (5.5), and the end of
  a consistent step (a handler run): a checkpoint. The sink sends at once, non-blocking.
* **Send order on a connection:** a `clear` if any (G2), then changed entries, then events, then
  the checkpoint; all under that one checkpoint. Events keep their immediate/transactional flag
  as today: a transactional event (a script's `deactivate()`) is stored with its connection's keys
  at the next checkpoint, and dropped if the connection ends without one. A key is
  marked sent only once its message was queued. `SOCK_SEQPACKET`: a message goes whole or not at
  all, so EAGAIN can only stop a batch between messages.
* **EAGAIN:** keep the rest, retry with a progressive back-off (user): 32 ms after the first
  EAGAIN, doubled on every further one, at most 4 s; back to 32 ms once a send got everything out
  (the sink is no longer blocked). User, 2026-12-22: a retry that gets part of the pending data
  out (progress) also starts anew at 32 ms; only a retry that sends nothing doubles. Only one
  timer is pending at a time; a back-off timer ends a block, never the wait for a reconnect.
* **Disconnected** (peer gone, connect failed): wait 1 s, then try to connect once per second.
  After a connect: the hello, **every key it holds** (the shadow overlaid with the pending
  changes: the sink keeps the newest value of each changed key anyway, to coalesce and to retry,
  so together they are the owner's current state; no full-state callback), then the queued
  events, then a checkpoint. Everything non-blocking; a full state
  that does not fit goes out over several pumps. This happens at `run` too: the adapters thread's
  `hw.*` with metadata (some 10–30 KiB, plus the kernel's per-message overhead) may not fit the
  32 KiB socket buffer, and the rest goes out at the next retries (32 ms, 64 ms, …, while the
  datalogger reads), possibly after the manager's `flush`(sync) confirmed the join. Harmless and
  intended: at a join no script is active, so what a crash in that moment loses is declared defaults, which a resume restores
  anyway.
* **Re-entrancy:** a call from inside a send (a store hook firing during a send) queues and does
  not send.
* **Noticing a dead connection** (agreed, review B6): an owner that sends finds a dead
  connection on its next send; quiet owners (an idle reactor, an inactive script) would not. All
  sinks of a process talk to the same datalogger, so one watcher is enough: the adapters thread
  waits for a hang-up (`POLLRDHUP`) on its datalogger connection directly, in the same wait as its
  timers and its HAL connection (M1), so a datalogger restart is noticed at once. It gets the fd
  through the sink's optional **connection callback** `on_connect(fd)`, called whenever the sink
  has established a new connection (so a loop with a persistent poll set, e.g. epoll, adds it
  once; the old fd leaves the set when the sink closes it). On `POLLRDHUP` the thread calls the
  sink's `hung_up()`. The supervisor's publishing thread (`publish.rs`, the system keys, also a
  rarely changing sender) does the same with its own sink, instead of today's
  `Poster::watch_hangup` on its cq dispatcher.
  Whichever sink finds its connection dead (by that wait or by a failed send) raises a
  process-wide counter (an atomic) and wakes every owner through the wake path they have for
  store writes. A sink whose counter is behind reconnects and sends its full state, even with
  nothing new to send. Each sink remembers the counter value at which it connected and raises the
  counter only if that value is still current; a sink whose dead connection predates the current
  value just reconnects (otherwise the sinks finding their old connections dead one after another
  after a datalogger restart would make the ones already reconnected reconnect again). No polling; no manager involved (design rule,
  section 1); nobody sends for another thread. (Replaces the hang-up watch on the coordinator's
  connection.)
* **Shutdown:** one last non-blocking try to send deferred work; on EAGAIN it is dropped. The end
  of the connection commits what was checkpointed.
* **Scheduling:** the sink is constructed with a callback `schedule(delay, f)` that registers a
  **one-shot timer**: run the closure `f` on this thread after `delay`. Which member `f` calls (a
  retry, a reconnect, …) is the sink's internal affair. Same thread (the closure need not be
  `Send`), one-shot, not cancellable: the loop keeps every timer it was given; the sink ignores a
  call it no longer needs. This is the whole interface between the sink and its thread, and it
  fits any run loop. (Besides it, only the optional connection callback above, set by the
  threads that wait for a hang-up.)
  * script threads (`Next::Wait`, also while paused), adapters, script monitor: the timer joins
    the wait of their loop, through the `Clock` trait (deterministic on the virtual clock);
  * lanes (lifecycle, api): `Lane::run` (`chibio-cq` `server.rs`) waits on its queue's condvar
    with no timeout today; it gets a timed wait on a per-thread list of pending timers, provided
    by `chibio-cq` (no lock: one thread). Lane timers run on real time, also in the virtual-clock
    tests (fine).

  The cq dispatcher is not involved (it handles incoming requests only). `Poster::watch_hangup`
  goes: its two users, the coordinator's connection and the supervisor's, watch for themselves now.
* **The adapters thread checkpoints at most once per `CHECKPOINT_DELAY` (1 s).** Its updates
  (temperatures when a script measures them, the `hw.*` values scripts write, the HAL status) are
  gathered and checkpointed together.
* **Connection name:** stable per owner (`reactor-<device>/script:<s>`, `/adapters`,
  `/lifecycle`, …), so a reconnect of the same owner replaces its old connection.

## 5. The datalogger and the manager

### 5.1 State

* **No versions.** Each key has one sender and arrives in order on its connection; per key, the
  last value received wins. When an owner reconnects, the datalogger reads the old connection to
  its end before the new one (design.md 7.7). This holds only for connections of the same name:
  today's reactor connection names carry a per-thread counter (sink.rs 129-147, `script/od-17`),
  so the stable names of section 4 are a needed change, not existing behaviour. `Entry::version`, the store's version
  counter as used by the stream, tombstones and "keep the removal until every connection has
  checkpointed" go.
* **No start-over on a reactor restart, no replacement on a re-join.** The old state stays in the
  live view and in the database until each owner's full state overwrites it; rows are only ever
  overwritten. The rule "nothing written before the coordinator's first checkpoint", `replace_all`
  and every use of the generation go.
* **Consistency:** each owner's part is consistent as of its own last checkpoint; the parts of a
  device may be from different moments. design.md 7.3's promise of one whole state changes
  accordingly.

### 5.2 Which devices are recorded: the manager says so

*Superseded (2026-12-23), see the note at the top:* there is no recorded set, no "record device
X" or "stop recording", and no idle filter; what is stored is what carries the open experiment's
id (design.md 6.10, 7.3). The section is kept as the record of the proposal.

* The datalogger no longer decides from run keys whether a device's rows belong to the open
  experiment (today: only while its `run/experiment` names it, design.md 7.3, 7.6).
* **Idle reactors send no persisted state, except during a manual session** (agreed, review B1).
  A reactor process that is not running an experiment (`idle`, `loaded`, and a member that was
  restarted and is not yet resumed) does not send the variables a resume restores (`persist:
  true`: the raw outputs, `hw.led_v.scale`), so it cannot overwrite a member's stored state before
  the resume reads it. Everything else it sends as usual: the status keys (`status/hal_state`,
  `status/heater_lock`, `status/alerts`, …), sensors and info (`hw.temp.*` of a manual
  measurement, `hw.id`, `hw.slot`, …) and its events. During a manual session the adapters thread
  sends the persisted `hw.*` too (the UI shows manual control from them). Every owner sends its
  full state when it starts sending it: the adapters thread all its keys again at `run` (after the
  restore, which re-applies the raw outputs; so the experiment gets the keys sent before "record
  X", G1) and its persisted part at the start of a manual session; the script
  threads at `run` (section 2).
* **The manager tells the datalogger "record device X"** in its join sequence, after the boot's
  `time_base` row is written (recorded items always have an experiment time, review G4) and
  before `run` (so `run`'s events, `joined` and the rest, are stored; review G3). The start may be
  fuzzy (agreed). Nothing of X is stored that X sent before: what the experiment stores of X is
  what X sends from `run` on, and that starts with every owner's full state, so keys that never
  change (`hw.id`, `hw.slot`, `hw.led_version`, `hw.led_v.scale`) are in it (review G1), and the
  previous experiment's keys still in the live view are not (part of review G2).
* **History:** each owner's first checkpoint after it (re)connects writes a full history row of
  that owner's recorded variables (review G6: per owner, so no other owner's stale value is
  written at a segment's start). This replaces "the first history row of each segment, run or
  start-over" (design.md 7.6).
* **"Stop recording device X"** from the manager after a `stop` (and its `flush`), and for a
  member that is absent at the end; recording also ends with `close_experiment`.
* **After a datalogger restart the datalogger restores the recorded set itself** (design rule,
  section 1: no manager needed). It keeps the set in the experiment database, written when the
  manager changes it, and reads it back when it re-opens the current experiment at its start
  (`serve::resume_current_experiment`, which it already does), before the reactors reconnect.
  So no window opens in which reconnected owners' items are relayed but not stored (review G3).
* Devices not named are relayed to the live view, never stored. The system device (supervisor,
  datalogger keys) is exempt and always stored (review G11).
* **Manual sessions are allowed on every reactor** (agreed). A manual session on a member that
  is idle (between a restart and its resume, seconds; or after a refused join) sends `hw.*` that
  is stored and overwrites the stored raw outputs and `hw.led_v.scale` the resume re-applies.
  Accepted (user): a user who intervenes in exactly that window is responsible for it; no
  mechanism against it. (The stored `hw.*` matters: a resume re-applies the active scripts' raw
  outputs, design.md 6.9, and `hw.led_v.scale` is a stored user setting.)

### 5.3 Durability: the manager confirms, the reactor never waits

* **The reactor makes no commit checkpoints:** not at shutdown, not at the restart for a wedged
  script (the end of a connection already commits what it last checkpointed, design.md 7.3), not
  at `run` or `stop`. A checkpoint only says "this connection's state is consistent".
  `CheckpointArgs::sync` and `CheckpointArgs::commit` go.
* **Only the datalogger can confirm** that values were read, committed and synced; the manager
  listens to it (its subscription, the live view). `run` neither waits for nor depends on the
  datalogger (design.md 6.3, unchanged).
* **No script is switched on by the join** (agreed): `MemberSpec::activate` and
  `JoinRequest::activate` go. No user path ever filled them (web UI, `chibioctl` and the test stack
  send empty lists; only the manager's own tests used them). `run` starts every script inactive;
  users switch scripts on with `activate_script`, as they do today. The exactly-once switch-on at
  a first start and the commit of `run/joined` after it go with it.
* **Join (first start):** the manager calls `run`, then `flush` with **sync** (new: today `flush`
  commits without an fsync), then records the join in its own table; only then the join counts.
* **Stop:** the manager calls `stop`, then `flush` with sync.
* **No waiting on the live view at all** (agreed). `flush` already reads every
  connection to its current end before it answers (design.md 7.7), and at `stop` the script
  threads have ended after their last non-blocking try, so whatever they sent is in their sockets
  and in the flush. What a thread had to drop is lost either way (section 4, shutdown).

### 5.4 Loss visibility

* Each `DataSink` counts the updates it dropped: events beyond its cap, and value updates
  overwritten before they could be sent (coalesced during EAGAIN or a reconnect, each a lost
  history step). Deliberately not counted: normal coalescing (several writes in one handler run,
  the adapters' 1 s checkpoint window, M2).
* Every checkpoint carries the count since the last checkpoint that went out (a checkpoint that
  fails keeps its count for the next).
* The datalogger adds them up, for all senders together, into the system key
  `datalogger/dropped_updates` (next to `datalogger/alert/*`; since the datalogger's start, in
  memory), **not recorded by default**; a user may switch its recording on (then a loss shows
  when it happened; the count starts at 0 again after a datalogger restart). Today `record`
  overrides (design.md 7.14) exist only for a reactor's variables: switching on a system key's
  recording needs that extended to the datalogger's keys (to settle at implementation). Not everything is counted (work dropped at shutdown, a datalogger crash), which is
  fine: the point is that regular loss shows in the system health.
* The reactors' `records_lost` event goes. The datalogger's own `records_lost` events stay: they
  mark gaps in the stored records (a failed commit, the memory bound, an unclean stop), not lost
  sends.

### 5.5 Timestamps at the source

* **Every variable update and every event carries the time it happened,** stamped by its owner:
  boot time (`CLOCK_BOOTTIME`, the `Clock` trait's `boot_ns`, available in every process and on the
  virtual clock of the tests), in microseconds (`u64`).
* **Script variables:** the time the handler run finished (one stamp for all of a run's writes).
  Other owners: the time of the write (a sensor value: its measurement).
* **The datalogger converts** boot time to experiment time (`t_exp`, seconds, `f64`) with the
  current boot's `time_base` row, as it does today for its own arrival stamps. Arrival time no
  longer matters: a send deferred by EAGAIN or a reconnect keeps its true time (replaces design.md
  7.6's "late by the time the item waited in the socket buffer"). Per key the stamps are mostly
  monotonic (one owner per key), but not always: a manual measurement (measure lane) and a
  script's measurement of `hw.temp.*` can overlap, and the later write may carry the earlier
  measurement time (M5). Last received still wins.
* **History rows: one per owner checkpoint, at its stamp.** The row holds the recorded variables
  that owner changed since its previous checkpoint; its time is the checkpoint's stamp (for a
  script: the end of the handler run, shared by its values; for the adapters thread: the time of
  its checkpoint, at most one per second). `records.t_exp` stays one time per row; the schema keeps
  its shape. A script's own variables and the `hw.*` values it wrote land in different rows (up to
  1 s apart); readers fill forward. A full history row still starts each segment (to define
  per owner, G6).
* Note: readers' `t_real` is rounded to milliseconds in the time-base view of the database;
  `t_exp` keeps full resolution.

## 6. Resume

* A resume uses `run/timer/...` only of scripts whose `run/active` is `true` (stale timer keys of a
  deactivated script stay in the stored state now).
* The scripts to join with come from the manager's own table (section 2).
* One-shot timers and queued events stay memory only (unchanged; controlscripts.md 3.5).

## 7. Review findings

From the regression review (kept in the session notes, with file:line evidence for each).
Each item: the problem in short, and how it was resolved.

### 7.1 Blockers

* **B1. A restarted or idle member reactor overwrites the stored state the resume reads.** "Record
  X" lasts until the experiment closes, and there is no start-over: a restarted process would send
  its `hw.*` defaults (raw outputs and `hw.led_v.scale` are `persist: true`) over the stored
  state. *Agreed:* idle reactors send no persisted state except during a manual session (5.2). A manual
  session on an idle member in that window may overwrite it: accepted (5.2). *Superseded
  (2026-12-23):* idle reactors send everything, without an experiment id, so nothing they send
  (a manual session's values included) is stored; a resume tags only what it restores
  (design.md 6.10).
* **B2. Script threads would exist from `load`, before `run` restores their state.** Sending then
  writes declared defaults over the stored state and adds default history rows. *Agreed:* script
  threads start at `run`, after the restore (section 2).
* **B3. Keys that legitimately go away cannot be cleared** (`status/paused`, `status/heater_lock`,
  `status/slot`, `status/hal_state`, `status/led_version`, `status/stalled/<s>`, the supervisor's
  `system/reactor/<id>` and `hal/slot/*`, `datalogger/alert/*`). `PlainValue` has no null. The UI
  would show "paused" forever and keep ghost reactors. *Agreed:* nullable values (section 1).
* **B4. A stale `run/active = true` could confirm a join.** *Obsolete:* the join switches nothing
  on and the manager no longer waits on the live view (5.3, agreed).
* **B5. `record` overrides lost at every resume.** *Not a problem:* it arose only from an
  earlier version of this design that dropped the `var/<v>/meta.record` keys. They stay (section
  2), are stored, and come back in the resume chunks as today. Left: `hw.*` overrides go back to
  the declarations at `stop`.
* **B6. Owners with nothing to send never notice a datalogger restart.** An idle reactor, an
  inactive script, a quiet script: their keys stay missing from the live view (and from
  `set_variable_meta` / `recorded_anywhere`, which read it). *Agreed:* the adapters thread watches, a
  process-wide counter wakes the other owners (section 4).

### 7.2 Gaps

* **G1. What "record X" writes.** Keys sent before "record X" that never change (`hw.id`,
  `hw.slot`, `hw.led_version`, `hw.led_v.scale`, `status/*`) would never reach the experiment's
  state table, and history would have no starting row. *Proposed:* the whole live state and a full
  history row at "record" (5.2). *Settled otherwise:* every owner sends its full state at `run`,
  after "record X"; nothing sent before is stored (5.2). *Superseded (2026-12-23):* every
  variable is tagged with the experiment's id at a first start's `run`, so its owners send them
  all again, now stored (design.md 6.10).
* **G2. Stale keys across runs and experiments, and keys of owners that no longer exist.** Today
  keys go with the run (removals at `stop`) or with the process (start-over). New: an idle reactor
  keeps showing the last experiment's `var/<s>.*`, `script/<s>/*`, `status/script/<s>`; with G1's
  full write they enter the next experiment's state table (extra fields → a `state_field_dropped`
  event at every resume; `experiment_state` lists old variables); `recorded_anywhere` carries a
  stale `record: true` into the new experiment. After a crash `run/active/<s> = true` stays until a
  resume; `status/stalled/<s>` of a wedged script stays, forever for a script not in the next run.
  *Agreed:* a **`clear(pattern)`** message (a prefix or a pattern), **live view only**: the
  datalogger never applies it to the stored state. The stored state needs none: each experiment
  has its own database and nothing sent before "record X" is stored (5.2), so an old experiment's
  keys never get in; within an experiment nothing is upgraded and scripts and members are only
  added, so a resume runs the same scripts, which overwrite their own keys; the leftovers are
  harmless (a crashed process's `run/active = true` is what the resume needs, status keys are
  filtered at resume, timers of inactive scripts are ignored, section 6). Being harmless to a
  resume, a clear may be sent at any time.
  * **Stamp:** the clear carries its stamp and removes only matching keys whose last update is
    stamped **at or before** it. Connections are read independently; a later-stamped value from
    another connection survives a clear that arrives after it.
  * Sent by the sender together with its values and applied at its next checkpoint (clear, then
    values, then a checkpoint: the live view is never half cleared).
  * **At a process start,** the adapters thread clears all script keys of the device
    (`var/<script>.*`, `script/`, `run/timer/`, `run/last_run/`, `run/active/`, `status/script/`,
    `status/stalled/`): a restarted reactor no longer shows the dead process's scripts.
  * **At `stop`,** the lifecycle lane sends the same clear: an idle reactor no longer shows the
    experiment's scripts.
  * Departed scripts need no thread of their own: these two clears cover every script key.
* **G3. The window after a datalogger restart moves, it does not go away.** Owners reconnect
  within ~1 s; the manager re-subscribes after `RELISTEN` (1 s) and only then names the processes
  again: events and history rows in between are relayed, not stored, without a mark. Also: at a
  first start "record X" must precede `run`'s events (`joined`, read by
  `experiment_state.runs()`, storage/state.rs 121-142), which conflicts with 5.2's "after `run`".
  *Agreed (design rule, section 1):* the datalogger keeps the recorded set in the experiment
  database and recovers it at its own start; the manager says "record X" before `run` (5.2).
  *Superseded (2026-12-23):* no recorded set; the datalogger opens the current experiment at its
  start (retrying every 5 s while it cannot, `datalogger/alert/open`) and stores what carries its
  id, also the resent values (design.md 7.3).
* **G4. Recorded items before the boot's `time_base` row get `t_exp = NULL` (read as 0),** i.e.
  the very start of the experiment. *Agreed:* "record X" comes after the boot's row is
  written, and nothing sent before "record X" is stored (5.2). *Superseded (2026-12-23):* the
  datalogger writes the boot's row when it opens the experiment, before it stores anything
  (design.md 7.3, 8.1).
* **G5. Events made on threads that do not own them.** `ownership_changed` comes from a store
  hook on whichever thread claims or releases (lifecycle lane, script thread, API lane, any thread
  at stop); `manual_released` from the API lane (manual.rs 55); `state_field_dropped` and
  `script_deactivated {by: resume}` from `host.start` on the lifecycle lane; measurement threads and
  the measure lane (`cq-lane-measure`, missing from the owner table) write `hw.*`. The design has a
  wake path for keys, not for events. *Agreed:* an event about a variable goes through the
  thread that owns (sends) the variable, woken by the store hook like for a value change.
  Control ownership is a property of the variable: `own([...])` takes raw namespaces and
  variables of other scripts (the turbidostat owns the chemostat's rates, the stirring monitor
  `stirring.stir_override`; store `release_vars` already emits `StoreEvent::Owner` for them). So
  `ownership_changed` for an `hw.*` namespace is sent by the adapters thread (which also mirrors
  it into the leases), and for a script variable by the declaring script's thread, together with
  the value the variable goes back to. `manual_released` (manual sessions hold only `hw.*`) is
  sent by the adapters thread. Changes a thread sees together are
  coalesced (A→B→C is recorded as A→C); that is accepted, since nobody acts on these events (only
  a test reads `ownership_changed`). The store keeps the reason for a manual release (user,
  expired, lifecycle) with the change, for `manual_released`'s `by`.
  `state_field_dropped` and `script_deactivated {by: resume}` are the lifecycle lane's own events
  (it has a sink). The `hw.*` written by the measure lane and measurement threads are keys, which
  already take the key wake path to the adapters thread. No event-forwarding path is needed.
* **G6. "A full history row starts each segment" is undefined without start-over.** A device-level
  full row would write other owners' stale values (an OD from before an outage) at the new
  segment's start. *Proposed:* define it per owner: the recorded keys received on that owner's
  current connection; triggers: a new connection, "record X" (*superseded:* no such call; a
  first start's re-tagged variables, design.md 7.6), a segment change, lost rows.
  *In 5.2:* each owner's first checkpoint after it (re)connects writes its full row.
* **G7. Experiment time no longer grows with `seq`.** Source stamps, deferred sends and the
  adapters' 1 s window make `t_exp` non-monotonic in `seq`. Affected: the CSV export (rows in
  `seq` order, filled forward), the web's live rows (appended unsorted, dashboard.js 29-35), the
  device's `t_exp` in the live view (from each checkpoint, live.rs 347), which would jump back
  between owners. The database history reader is fine (`ORDER BY t_exp, seq`). *Agreed:* everything that
  fills forward does so in `t_exp` order, ties by `seq` (the CSV export sorts like the history
  reader; the web inserts live rows in `t_exp` order, almost always at the tail); the live device
  time is the maximum seen. A small change in each reader, no design question.
* **G8. Deadlines of the manager's waits.** *Obsolete* for the live-view waits (5.3, agreed). Left:
  what replaces today's "an unconfirmed join restarts the reactor" (lifecycle.rs 1214-1222) when
  `flush` with sync fails or times out; and stopping members that are absent at the end (test
  `lifecycle.rs:824`). *Agreed:* no RPC caller waits for a join
  (create answers once the experiment is open; joins run in the per-device background task with
  back-off, their state in `join_status`). A failed or timed-out `flush`(sync) after `run` is
  retried there, without restarting the reactor: once the datalogger is back, every owner
  reconnects with its full state and the join lands; if the reactor dies before that, nothing is
  stored and the next sequence joins it afresh (what today's restart leads to as well). So a join
  waits as long as the datalogger is down; accepted. End: `stop` + `flush`(sync) per member under
  the caller's deadline, as today's end flush; a member that is absent gets "stop recording"
  (*superseded:* nothing; once the experiment is closed nothing it sends is stored) and is not
  waited for (if its reactor comes back still running the ended experiment, the
  manager stops it); past the deadline the experiment stays half-ended and ending again repeats
  the steps. A script thread's last send dropped on EAGAIN at `stop` counts as a lost update,
  as elsewhere.
* **G9. `status/script/<s>` loses `in_handler`.** Today the sweep reads the status at any moment,
  so a long run shows "running <handler>" (web states.js 25-31). A thread that sends only after its
  runs always sends `Idle`. *Agreed:* the script thread sends `in_handler` only for runs
  longer than 100 ms. The thread is busy in the run, so it checks at the points where it gets
  control: inside the host calls where a run waits (a measurement, the measure lane's answer) and
  in the engine's progress callback (`on_progress`, chibio-script engine.rs 933, already used),
  sending the status once when 100 ms have passed since the run started. The status after the run
  (`Idle`, with the run's stamp) follows as now.
* **G10. Side effects of removing the temperature sampler.** (a) The store publishes unwritten
  sensors with their default: a reactor without a temperature script shows 0.0 °C, and
  `hw.temp.*` (`record: true`) get 0.0 history rows (openissues "overview shows defaults as
  measurements" becomes the normal case). *Agreed:* nullable values fix it: a sensor never
  measured is sent as null (B3), not as its default; the same for the related cases of that open
  issue (any value whose declared default would be shown or recorded as if it were measured). (b) `refresh_info()` moves to the 2 s poll (section 3, corrected).
  (c) The HAL's pre-heat check (hal.md 5.2) without sampler reads: *moot*, there is no manual
  heating (`manual_set` refuses `hw.heater.*`, design.md 6.x, as in legacy); the thermostat
  measures before it heats. (d) Test `adapters/tests.rs:553` loses its subject.
* **G11. Components missing from "What changes where":** `chibio-testkit` and the manager's
  `live.rs` (added to section 8); the system device stays exempt from "only named devices are
  stored" (5.2; test `tests.rs:933`).
* **G12. Stamps of writes by non-owners.** The store keeps no time per value (store/mod.rs 96-98).
  Writes by other threads (API `set_value`, lifecycle resets, measurements, cross-script
  bidirectional writes such as the stirring monitor → `chemostat.stir_override`, turbidostat →
  `chemostat.pump1_rate`) need their stamp stored with the value for the owner to send. The
  history row still gets the owner's checkpoint time, not the write's. *Agreed:* a `u64` stamp
  (boot time, µs) per store slot, set by every write; the owner sends it with the value.

### 7.3 Minor

* **M1. HAL polls on the lease-renewing thread.** A blocking `info()` / `hal_info()` (default
  deadline 30 s) would delay the adapters thread's output applies and lease renewals while the HAL
  is slow. *Agreed:* the adapters thread never waits for the poll. The cq protocol is
  asynchronous already (requests carry ids, replies are matched by id; only `CqClient`'s API
  blocks), so `CqClient` gets a split call: `start(command, body, deadline) -> id` sends and
  returns; the reply is picked up later without waiting, by id. Replies to an outstanding split
  call are kept, not discarded as "late" while another (blocking) call on the same connection
  waits for its own reply (today `wait_reply` drops smaller ids, client.rs 442); only replies to
  calls that timed out are dropped. The adapters thread sends `info` and `hal_info` every 2 s and
  then waits for **either its next timer (or wake) or readable data on its HAL connection**; when
  a reply comes, it handles it at once. A poll with no reply by the next tick counts as failed (as
  a timeout today). This needs the adapters thread's wait to include file descriptors (`poll` on
  the HAL connection plus an eventfd for wakes, instead of a condvar), and `CqClient` to expose
  this thread's connection's fd. The poll merges today's two callers of `info()` (the
  coordinator's `poll_device` every 2 s, with `hal_info()`; the adapters' `refresh_info` in the
  10 s sampler tick) into one.
  Other HAL requests (output applies, lease renewals) go out at once while a poll is outstanding;
  they are split calls as well (design.md 6.5), so nothing on the thread waits for the HAL. Script
  threads' timed actions and the measurements' "outputs in line first" are requests to the adapters
  thread, answered when the HAL replied.
  **Requirement: every cq method with a reply must handle overlapping requests on one
  connection.** Checked: the cq server is built for it (the dispatcher reads up to `READ_BATCH`
  16 messages per connection per wake, each request gets its own `Responder` with its id, and
  inline, deferred and lane answers come back in any order; server.rs 1034-1100); in the HAL,
  `info` and `hal_info` are answered inline on the dispatcher, the output calls are deferred to
  executors with per-lease sequence numbers that refuse a stale request (chibio-hal ops.rs 1-13,
  86-91, hal.md 2.10). Only `CqClient` assumes one call at a time. To verify at implementation: a
  `chibio-cq` test with overlapping calls on one connection (replies out of order, a split call
  outstanding during a blocking one), and a review of every service's methods for per-connection
  assumptions.
* **M2. History resolution of `hw.*` written by scripts.** Today `hw.stir.level` gets a row per
  handler run (each pulse of the stirring monitor's trains); the adapters' 1 s coalescing drops
  intermediate values, uncounted. *Agreed:* accepted; `hw.*` history at most one row per second
  is enough (user: `hw.stir.level` need not be stored in that detail).
* **M3. Threads and connections.** *Corrected:* the review overcounted. Today every sending
  thread already has its own datalogger connection (thread-local, sink.rs 115), but a script
  thread exists only while its script is active. New: a thread and a connection per *inactive*
  loaded script too; the coordinator's go. With the standard set (6 scripts, ~3 active) about 3
  more per reactor, ~24 for 8 reactors; they sleep. The data stream's send buffer (today `STREAM_BUFFER`, sock.rs 27,
  set in datalogger.rs 339) goes from 1 MiB to 32 KiB (user), so a sink holds at most 64 KiB
  (32 KiB socket + 32 KiB unsent events): a message is at most 4 KiB, a typical value message
  under ~500 bytes, so a few hundred messages fit; a full state that does not fit goes out over
  several retries with the EAGAIN back-off (32 ms doubling to 4 s, section 4). Measure the threads' stacks on the BeagleBone.
* **M4. No loss record in the experiment.** With the reactors' `records_lost` gone, reactor-side
  loss shows only in `datalogger/dropped_updates` (memory only, not recorded by default); the
  experiment database and export keep no trace. *Agreed:* fine; users who care switch on the
  recording of `datalogger/dropped_updates`.
* **M5. Per-key stamps are not always monotonic** (`hw.temp.*`, manual and script measurements
  overlapping). Corrected in 5.5; last received wins.
* **M6. Loaded scripts that were never active** send `run/active/<s> = false` once, so consumers
  see a defined value. *Agreed:* part of each script thread's full state at `run` (an inactive
  script's thread sends `run/active/<s> = false`).

### 7.4 Effect on docs/todos.md and docs/openissues.md

* Fixed: todos "A send lost on one connection is not re-sent by any other"; largely "Lost
  data-stream sends are invisible" (see M4).
* Partly: todos "Alerts: clearing and persistence" (script errors leave the alerts; "run paused"
  clears only with B3); "One experiment-time clock instead of two" (the sink's `TimeBase` goes).
* Worse unless handled: todos "A resume records every variable's declared default before the
  stored value" (B2); openissues "Raw values of a manual session are checkpointed and restored
  unowned" (B1); "Web UI: overview shows defaults as measurements" (G10); "Datalogger memory grows
  during a long run" (M3).
* Unchanged: openissues "A checkpoint is not atomic with a commit that emits events"; todos "Flash
  write volume" (fewer connection-end commits; more if idle members' traffic were recorded).

## 8. What changes where

| Where | Change |
|---|---|
| `chibio-control` `coordinator/` | the shared `DataSink` (view, run context, alerts), the maintenance loop, `collect`, `status_keys`, the run keys, `status/join_error` and every commit checkpoint (`run`, `stop`, shutdown, wedge restart) go; `Coordinator` renamed |
| `chibio-control` `runtime/host.rs` | a thread per loaded script, started at `run` after the restore; activation without spawn/reap; the timer in the loop; source stamps at the end of a handler run; script errors out of the alerts; the monitor owns the stall key; resume ignores timers of inactive scripts |
| `chibio-control` `adapters/` | HAL poll, pause/resume, manual expiry; every HAL call of the step a split call (`ops.rs`), timed actions and `apply_now` as requests to the adapters thread; owns `hw.*`, `run/slot` and the HAL status keys; its `DataSink` with checkpoints at most once a second; no temperature sampler |
| `chibio-cq` `services/datalogger.rs`, `keyed.rs` | `DataStream`'s per-thread connection logic becomes the per-owner `DataSink` (non-blocking, timer-driven); `View` goes (or becomes the per-owner shadow) |
| `chibio-cq` `sock.rs`, `services/datalogger.rs` | the data stream's send buffer 1 MiB → 32 KiB, its own constant (`STREAM_BUFFER` also sizes multiplexed connections and subscriptions, not decided here) (M3); the sink's EAGAIN back-off 32 ms → 4 s |
| `chibio-api` `limits.rs` | `MAX_UNSENT_EVENT_BYTES` 256 KiB → 32 KiB |
| `chibio-cq` `client.rs` | split call (send now, reply later by id), replies to outstanding split calls kept; the calling thread's connection fd exposed (M1) |
| `chibio-cq` `server.rs` | `Lane::run` with a timed wait on a per-thread timer list; `Poster::watch_hangup` goes (no users left) |
| `chibio-api` (Phase 1 contract) | `Entry` without `version`, with a stamp; a `clear(pattern)` message with a stamp (live view only, G2); `EventRecord` with a stamp; `CheckpointArgs` without `sync` and `commit`, with a stamp and the dropped count; keys: the run keys except `run/slot`, `status/join_error` go (`<var>/meta.record` stays), `status/stalled/<s>` and `datalogger/dropped_updates` come; datalogger calls: `flush` with `sync`, "record device X" (*superseded:* `ExperimentId` on `Entry`, `EventRecord` and `RunRequest` instead); `MemberSpec::activate` and `JoinRequest::activate` go |
| `chibio-manager` | "record device X" around a join and again after a datalogger restart (*superseded:* the experiment's id with every `run`); `run` / `stop` followed by `flush` with sync; no `activate` in member specs and joins; records the join, the run configuration and the join error itself |
| `chibio-datalogger` | records the devices the manager names (*superseded:* stores what carries the open experiment's id); applies `clear` to the live view only, to keys stamped at or before it; `flush` with sync; no versions, generations, start-over, tombstones or coordinator special case; history rows per owner checkpoint at the sender's stamp; record times from the sender's stamps; `datalogger/dropped_updates` |
| `chibio-store-read` | the run configuration from the manager's table; history as above |
| `chibio-manager` `live.rs` (G11) | the replace-on-reconnect rule (a `Connection{connected}` or reset makes the next checkpoint replace the device's state, live.rs 9-14) would keep only one owner's keys: it must change |
| `chibio-testkit` `InProcRig` (G11) | resume emulation from `run/config/*` (inproc.rs 772-806); no manager, so something must say "record device X" in the simulated experiments and std-script tests (*superseded:* the `run` carries the experiment's id) |
| `chibio-supervisor` `publish.rs` | uses `DataStream` for the system state: follows the new API; its publishing thread waits for the hang-up of its own sink's connection (connection callback, section 4) |
| `chibioctl` | the experiment of a reactor from the manager |
| `chibio-web` | the join error from the manager; alerts without script errors (shown from the script status); the stall key; `run/active = false` instead of removals; no `run/*` context keys — tell the web session |
| docs | design.md 3.5, 6, 6.1, 6.3, 6.4, 6.5, 6.6, 6.10, 7.3, 7.4, 7.6, 7.7, 7.10, 7.14, 8.1, 9, 11.1, 11.2, 11.4, 11.5, 11.6, 12, 13; controlscripts.md (script threads, 4.4 temperatures, the recorded flag later); rpc-methods.md (key lists); usermanual where it mentions the temperature sampling or the run keys |

## 9. Tests

* Per `DataSink`, on the virtual clock: EAGAIN mid-batch, reconnect with a fresh full state,
  coalescing, the event cap and the dropped count, re-entrant calls, ordering entries → events →
  checkpoint, stamps, the one-shot timers.
* Datalogger: several owners per device, reconnect of one owner, a datalogger restart with owners
  coming back in any order, no start-over on a reactor restart, recording only of the devices the
  manager named, history rows per owner checkpoint at the sender's stamp, `dropped_updates`.
* Reactor runtime (existing `coordinator/tests`, `runtime/tests`): writes by non-owners reach the
  datalogger, inactive scripts' inputs, deactivation sends `run/active = false`, resume ignores
  timers of inactive scripts, a stalled script's stall key, no temperature sampling.
* Tests that encode today's behaviour and need replacements, not only deletion: see the review's
  list (datalogger `tests.rs` :243, :268, :286, :368, :391, :443, :700, :896, :933; control
  `datastream.rs` :138, :171, :187, :218, :251, :289, `hal_poll.rs:237`, `adapters/tests.rs:553`;
  manager `lifecycle.rs` :312-353, :776, :824, `storage/tests.rs:89-90`, `tests/live.rs`;
  testkit `inproc.rs`).
* End to end (`chibio-manager/tests/live.rs`, `lifecycle.rs`): join confirmed by `flush` with sync (no scripts switched on by the join), resume after a crash, stop, a datalogger restart during a run.
