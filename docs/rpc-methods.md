# Method tables of the command queue

> These are the tables of phase A (signed off 2026-12-15), with notes
> where phase B changes them. Phase B (docs/proposal-rpc-redesign.md sections 5–8,
> decided 2026-12-15, revised after its review the same day, and the
> joins redesigned by the user after that): the datastore becomes
> `chibio-datalogger` and runs no queries; the manager (`chibio-manager`,
> first called the RPC server) takes over the experiment lifecycle, all
> client queries, and joining and resuming the reactors; the supervisor
> keeps only process management, the presence notices to the manager,
> its system state published to the datalogger, and the clock trust, and
> knows nothing about experiments. The phase B tables below (WP0b) are
> **signed off (user, 2026-12-15)**, with the decisions listed at their
> end; where a note in the phase A tables and the phase B tables differ,
> the phase B tables win.

## Phase B tables (WP0b, signed off)

Written from sections 5–8 of the proposal and signed off by the user on
2026-12-15. Columns as in phase A (below), plus **Phases** for the
reactor (the reactor phase in which a method is accepted) and
**Caller**. Ids not listed keep their phase A meaning; ids of removed
methods stay free. The decisions made at sign-off are listed at the end
of this section.

Refusals use the existing `ControlError` variants: a wrong phase, or an
experiment or generation that doesn't match, is `InvalidState`; a script
missing or altered at a `join` is `Script`; a stopping datalogger is
`Unavailable`. A request refused as `stale` (HAL) comes back to the
caller as `Timeout`, as in phase A.

### HAL, phase B changes

Sockets, ids, classes, kinds and deadlines unchanged, besides `health`
and the new `hal_info`. Callers: `hal.sock` the reactors and the
supervisor (`health` with `LIVENESS`, the `reset_*` it passes through);
`hal.ext.sock` the manager's forwarding (not `health`) and
`chibio-hal-client`. What changes (4.8, 4.2, 5.1, WP3):

* **`health(from: Option<Slot>) -> HalHealth`** (id 3, Inline, read,
  LIVENESS): the supervisor's only, its liveness poll of the HAL and the
  source of the `hal/…` keys it publishes (proposal 5.1). Trimmed:
  `healthy`, bus state with `last_error`, watchdog state with
  `stopped_reason`, the counters (mux resets, transient errors, failed
  bursts, kicks), and per slot (slot and executor merged) the content
  with its `detail` and `stuck`, with `current_op`, `busy_for` and
  `queue_len` only while stuck. Paged by slot: the first page holds the
  HAL-wide part, then slots after `from` until the message is full,
  `next: Option<Slot>` for the rest; normally one page, about 0.6 KB. No
  `SafetyConfig`, version, backend, `started_at` or `uptime`.
* **`hal_info() -> HalInfo`** (id 4, Inline, read, DEFAULT): `{backend,
  version, started_at, safety: SafetyConfig}`, about 500 B; static. The
  reactors read `started_at` (a HAL restart) and the `SafetyConfig`
  from it; the manager forwards it.
* **Message bounds** (proposal 4.2): `wait_events` answers at most 16
  completions (the rest with the next call, at once); `acquire` refuses
  a holder name over 64 B; at most 16 active faults (`fault_inject`);
  every text cut to `MAX_EVENT_TEXT` where it is made. `devices` and
  `scan` return a `DeviceSummary` per slot (device, slot, state, LED
  version; about 0.5 KB for 8 slots); the live detail only in
  `info(device)`. WP3 owns the `health`, `hal_info`, `devices` and
  `scan` changes.

* **The HAL checks the per-lease sequence number** of the four `seq`
  rows (`set_outputs`, `run_pump`, `pulse`, `stop_pumps`): it keeps the
  highest number applied per lease and refuses a lower one with
  `refused: stale`, without applying it. The number is forgotten with
  the lease.
* **A switch-off is never refused as stale:** `set_outputs` with all
  levels 0, `run_pump` with duration 0, `stop_pumps` (and `release`,
  which carries no number) are applied whatever their number. They never
  lower the highest number applied (it becomes the larger of the two), so
  an older "on" that arrives after them is still refused. `pulse` is a
  switch-on and is checked.
* **`seq` 0 means no number:** such a request is never refused as stale
  and doesn't change the highest number applied.
* **The lease-holder check** (WP3, written down there): every holder of
  a lease must send its output requests from serialised senders with one
  counter. The reactors' adapters do (`StepLock`). `chibio-hal-client`
  sends one call at a time. The manager forwards outside clients'
  requests on an ordinary and an urgent connection that are not ordered
  against each other (6.1), so it is not serialised: it forwards their
  output requests with `seq` 0, and the user is told (4.8).

Unchanged otherwise.

### Reactor (`reactor-<id>.sock`, `reactor-<id>.ext.sock`)

Lanes: `api`, `lifecycle`, `measure`. Phases (8): `idle` (no
experiment, manual control), `loaded` (joined, scripts compiled, nothing
runs, no output driven), `running`.

| Id | Method | Class | Kind | Deadline | Phases | Caller |
|---|---|---|---|---|---|---|
| 1 | `ping() -> PingInfo` | Inline | read | LIVENESS (supervisor) / DEFAULT | all | supervisor; manager (forwarded) |
| 4 | `lifecycle_state() -> LifecycleState` | Inline | read | DEFAULT | all | manager |
| 10 | `set_value(key, value) -> Value` | Lane(api) | always | DEFAULT | `idle`, `running` (`loaded`: `InvalidState`) | manager (forwarded) |
| 11 | `manual_set(session, name, value) -> Value` | Lane(api) | mutate | DEFAULT | `idle`; `running` (only resources no active script owns, as today); `loaded`: `InvalidState` | manager (forwarded) |
| 12 | `release_manual(session, resource) -> ()` | Lane(api) | always | DEFAULT | all (a no-op where nothing is held) | manager (forwarded, urgent) |
| 13 | `manual_keepalive(session) -> Vec<String>` | Inline | always | DEFAULT | all (empty where nothing is held) | manager (forwarded, urgent) |
| 20 | `join(request: JoinRequest) -> ()` | Lane(lifecycle) | always | DEFAULT | `idle` | manager |
| 22 | `activate_script(name) -> ()` | Lane(lifecycle) | always | DEFAULT | `running` | manager (forwarded) |
| 23 | `deactivate_script(name) -> ()` | Lane(lifecycle) | always | STOP | `running` | manager (forwarded, urgent) |
| 24 | `deactivate_all() -> ()` | Lane(lifecycle) | always | STOP | `running`; `idle`, `loaded`: a no-op `Ok` | manager (forwarded, urgent) |
| 27 | `resume(chunk: ResumeChunk) -> ()` | Lane(lifecycle) | always | DEFAULT | `loaded` | manager |
| 28 | `run(request: RunRequest) -> ()` | Lane(lifecycle) | always | STOP | `loaded` | manager |
| 29 | `stop(experiment: String, generation: u64) -> ()` | Lane(lifecycle) | always | STOP | all (`idle`: `Ok`, nothing to do) | manager |
| 30 | `manual_measure(request) -> MeasureResult` | Lane(measure) | always | MEASURE | `idle`, `running` (`loaded`: `InvalidState`) | manager (forwarded) |

Removed (ids free): `validate_config` (21; the manager checks script sets itself with `chibio-script`), `status` (2), `variables` (3) and `script_state` (14), replaced by the manager's `state(device, prefix)`, answered from the datalogger stream (user, 2026-12-15), `join_experiment` (25), `leave_experiment` (26), and
phase A's `join(config)`; id 20 is the new `join`.

* **The experiment and generation check.** `resume`, `run` and `stop`
  carry the experiment (its folder name) and the join generation; `join`
  sets them. One that doesn't match what the reactor holds is refused
  (`InvalidState`), so a delayed message can't act. A `stop` in `idle`
  has nothing to match and answers `Ok`.
* **`join`**, only in `idle`: first ends every manual session (outputs
  off, leases released); then reads each script from
  `<experiment>/scripts/<path>`, checks its SHA-256, compiles the set.
  A missing file, a hash mismatch or a compile error refuses it
  (`Script`); the reactor stays `idle` and publishes the error under
  `status/`.
  On success: `loaded`. It keeps its own deadline check while it waits
  for the lifecycle lock, as in phase A. `activate` is used only at a
  first start; a resume takes the active set from its chunks.
* **`resume`**, only in `loaded`: stores one chunk. The reactor applies
  nothing before `run`.
* **`run`**, only in `loaded`: refused, staying `loaded`, unless every
  index from 0 to `chunks - 1` arrived exactly once (a repeated or
  missing chunk refuses it; the manager then sends `stop` and starts
  over). `chunks = 0` is a first start: the reactor sends its state
  and the run configuration (`run/config/<script>` keys) as `value`,
  and `run/experiment` and `run/generation`, then a checkpoint with
  `commit` and `sync`; then the scripts in `activate` start. Otherwise:
  the reactor restores from the keyed map of all chunks (active scripts,
  script fields, timers, pending items, last runs, variables, the run
  configuration), sets `run/experiment`, `run/generation` and
  `run/time_base`, and sends its state and a checkpoint with `commit`.
  The reactor numbers
  nothing. In both cases `run` neither waits for nor
  depends on the datalogger; the manager doesn't `flush` after it
  (proposal 6.4).
* **`stop`**, from any phase, in this order: every script thread shut
  down, manual sessions ended, leases released (outputs off); its last
  values and events sent, then a checkpoint with `commit` and `sync`
  (not waited for; the manager `flush`es after `stop` for a leave and an
  end); only then the run state removed (`run/experiment`,
  `run/generation`, …), and the idle state follows; `idle`.
* **Values are small** (user, 2026-12-15). One value (a variable's
  value, or one field of a script's `persist` or `state`) encodes to at
  most `MAX_VALUE_BYTES`, about 2 KiB, below `MAX_MESSAGE` (4 KiB) with
  its key (`MAX_KEY_BYTES`, 128 B) and metadata (texts `MAX_META_TEXT`,
  512 B, checked when a script loads); the exact numbers are WP13b's
  (proposal 4.2). The limit is enforced where a value is set:
  `set_value` and `manual_set` refuse a larger one (`InvalidArgument`
  to the caller), and a script that writes one to a variable or to its
  private memory gets a script error. Timers, last runs, pending items
  and status parts are one key each and small by their shape. A key is
  at most `MAX_KEY_BYTES`, checked where it is created (at load, or at
  run time for timer ids and pending items); a script has at most
  `MAX_KEYS_PER_SCRIPT` keys and `MAX_PENDING_PER_SCRIPT` pending items
  (script errors beyond). So no stored value is ever larger, and every
  publish slice and resume chunk holds at least one entry.
* **Pending items** (proposal 8): every pending one-shot and queued
  event is one key `run/pending/<id>` (the script, the event or handler
  name, the arguments within `MAX_VALUE_BYTES`, the due time), restored
  at a resume like any key.
* **Writable keys** (user, 2026-12-15). `set_value(key, value)` sets any
  key, ignoring direction and owner (a debugging aid), except the
  actuator variables (`Raw`, `RawConfig`, `hw.*`: `InvalidArgument`,
  use `manual_set`, with session and dead-man switch; the heater refused
  there) and keys no writer stands behind (`status/…`: `NotFound`).
* **The split into chunks** (manager): each `ResumeChunk` encodes below
  `MAX_MESSAGE` (4 KiB) with its header. The chunks are plain slices of
  the device's `state` rows (`var/`, `script/`, `run/`; never
  `status/`), in key order; no head chunk. If the stored
  `run/time_base` names another boot, one more entry
  `run/continue_exp`: the experiment time to continue from, from the
  last committed checkpoint's stamps in `state_commits` (plus the
  wall-clock downtime if the clock is trusted, asked with the
  supervisor's `time_status`, and the stamp wasn't tentative, else
  plus 0). Chunks split only between entries.
* **`lifecycle_state`** is `Inline`: it reads a snapshot kept under a
  leaf lock, never the lifecycle lock (held across a compile).
* **`join`** fits one message: at most `MAX_SCRIPTS_PER_REACTOR` (16)
  scripts, about 170 B each; the manager checks the count and the
  encoded size of a set (`validate_config`, create, `add_device`).
* **No samples.** The reactor builds no sample records; the checkpoint after
  a handler run takes their place, and the datalogger derives the
  history from checkpoints (proposal 5.1). Its `event` messages carry event
  records only. `record: true` only says which `var/` keys get history rows;
  every key is streamed, checkpointed and shown live.

### Supervisor (`control.sock`, `control.ext.sock`)

One lane, `api`, plus two sender threads (not lanes): `sup-presence`,
which sends the presence notices to the manager, and `sup-publish`,
which publishes the system state to the datalogger. Nothing about
experiments. Nobody polls it: its health and reactor list are keyed
state in the stream (`hal/…`, `system/…`); the manager forwards only
the calls below.

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 2 | `rescan() -> ScanResult` | Lane(api) | always | SCAN | manager (forwarded) |
| 4 | `restart_reactor(device) -> ()` | Lane(api) | always | DEFAULT | manager (forwarded) |
| 5 | `time_status() -> TimeStatus` | Lane(api) | read | DEFAULT | manager (forwarded; at `create_experiment`; for `run/continue_exp` at a resume after a reboot) |
| 6 | `confirm_time(now) -> TimeStatus` | Lane(api) | always | DEFAULT | manager (forwarded; at `create_experiment` with `confirm_time`) |
| 20 | `reset_fault(device) -> ()` | Lane(api) | always | SCAN | manager (forwarded) |
| 21 | `reset_heater_lock(device) -> ()` | Lane(api) | always | DEFAULT | manager (forwarded) |
| 40 | `presence_ping() -> ()` | OneWay | — | — | manager, at its start, repeated each second until sent |

Removed (ids free): `list_reactors` (1) and `health` (3) (the reactor
list and health are keyed state in the stream; `SystemHealth` goes),
`set_reactor_name` (7), `create_experiment` (10),
`current_experiment` (11), `list_experiments` (12), `end_experiment`
(13), `set_experiment_notes` (14), `delete_experiment` (15),
`experiment_state` (16), `export_csv` (17), `library` (30),
`script_info` (31); the lane `experiment`. On `presence_ping` the supervisor
re-sends the presence of every reactor it runs, once, with the usual
retry.

**The system state** (user, 2026-12-15; Q3). `sup-publish` sends the
datalogger `value(ValueBatch)` and `event(EventBatch)` without a device
and without checkpoints, one-way and non-blocking like a reactor's, as keyed
entries (proposal 5.1): `hal/…`
from its liveness poll of the HAL's `health`, `system/…` its own
(processes, reactors without socket, clock trust, alerts). Only
changes travel:
* states when they change;
* counters (`hal/counters`) at most every 10 s;
* everything after a new connection, in slices (the datalogger drops
  what it held for the supervisor when the connection is new).

Latest value wins in the sender, so an `EAGAIN` merges into the next
send. Events worth keeping (a fault, an alert, a reactor process
restart) go as `event` with source `system`; on `EAGAIN` or with the
datalogger down they are kept up to the byte cap and retried, as a
reactor's events. The supervisor never waits on the datalogger.

### Datalogger (`datalogger.sock`, `datalogger.ext.sock`)

Phase A's datastore, renamed. One lane, `store`; the committer and the
shutdown writer are its own threads. `flush` is a barrier on
`cq-dispatch`, the dispatcher of the senders' connections.

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `health() -> DataloggerLiveness` | Inline | read | DEFAULT | supervisor (long timeout, 4.5) |
| 2 | `event(EventBatch)` | OneWay | — | — | reactor (event records only); supervisor (`system` events, no device) |
| 3 | `value(ValueBatch)` | OneWay | — | — | reactor; supervisor (system state, no device) |
| 5 | `checkpoint(commit: bool, sync: bool)` | OneWay | — | — | reactor (`commit` at `run`, `stop`, the restart for a wedged script and shutdown; `sync`, which implies `commit`, at a first start's `run` and at `stop`) |
| 12 | `open_experiment(folder) -> ()` | Lane(store) | always | DEFAULT | manager (idempotent) |
| 13 | `close_experiment(folder) -> ()` | Lane(store) | always | LONG | manager (commits, runs a `TRUNCATE` WAL checkpoint, closes) |
| 14 | `flush() -> FlushReport` | Deferred (a barrier on `cq-dispatch`, then the committer) | always | LONG | manager, before it reads a resume state and after `stop` for a leave and an end |
| 20 | `listen(ListenRequest)`, then stream items | Listen | read | — | manager only (`datalogger.ext.sock`) |

Removed (ids free): `open` (10), `publish_system` (4; the supervisor
uses `value` and `event`), `commit` (11; a checkpoint with `commit`
instead).

All three senders' methods are one-way; the datalogger processes each
connection's messages in order, and a batch splits between any two
entries or events, below 4 KiB.

* **One connection per reactor**, its `ds-send` thread's, carries its
  `event`, `value` and `checkpoint`, so they arrive in order. The
  reactor names itself once, in the hello (client name
  `reactor-<device>/ds-send`); the three methods carry no device. The
  supervisor's connection is the device-less system sender. A `value`
  or checkpoint lost on `EAGAIN` closes it; the end of the connection
  commits the device's last consistent state (it counts as a commit
  checkpoint and is never discarded), and on the new connection the
  reactor sends its full state in slices, then a checkpoint, which
  replaces the state. Unsent events (`EAGAIN`, datalogger down) are kept
  in order up to a byte cap (`MAX_UNSENT_EVENT_BYTES`, e.g. 256 KiB);
  beyond it new ones are dropped and counted, the connection closed,
  and the new one starts with a `records_lost` event (the count, and
  the time range if known).
* **Numbers and times are the datalogger's** (user, 2026-12-15). The
  senders number and stamp nothing. Order comes from the connection;
  nothing is sent twice, so there is no duplicate detection; gaps are
  reported by the reactor (above), not detected. The datalogger gives
  each event and each history row the next `seq` of a per-device
  counter (the system sender has its own), continued at its start from
  the highest `seq` in the open experiment's database; the key stays
  `(dev, seq)`. It stamps every event and checkpoint with its wall and
  monotonic time when it reads it; the experiment time comes from the
  device's `run/time_base`, the experiment, segment and slot from the
  device's state at that point (pending updates included), the
  tentative flag from the clock trust in the supervisor's `system/time`
  (tentative until the first system state arrives). A timestamp is late
  by the item's wait in the socket buffer, normally milliseconds; a
  datalogger starved of CPU (up to 60 s, proposal 4.5) stamps that much
  late; accepted. Records and `state_commits` keep `t_mono` and
  `boot_id`, and once the clock is trusted the tentative wall times of
  the current boot are corrected. After an unclean stop (no clean-stop
  mark) the datalogger writes at its start a `records_lost` event per
  device of the open experiment, without a count, from the device's
  last commit. Numbers of the old incarnation that were never committed
  are given again; the `Reset` stream item is the only handling.
* **After a datalogger restart** it calls nobody. `ds-send` sees EOF on
  its connection (also while the reactor is idle), reconnects about once
  a second until it works, and sends the full state in slices, then a
  checkpoint; `sup-publish` sends the full system state as `value`, without
  a checkpoint.
  Before a device's first checkpoint the datalogger has no consistent state
  for it and writes nothing to `state` for it. It doesn't open an
  experiment that has its end, also while the pointer still names it.
* **`checkpoint`** (proposal 5.1): the reactor sends it whenever
  everything it sent before gives a consistent state: after the updates
  that follow a handler run, an API write (`set_value`, a manual
  change, an activation or deactivation) or its start, before any
  further update; also while idle. It coalesces updates and sends them
  with a checkpoint at such a boundary, at the latest `CHECKPOINT_DELAY` (about
  1 s) after the first change, never part of one handler's updates
  without the checkpoint before the next handler's. The datalogger keeps
  per device, for every device, a consistent state and the updates
  since the last checkpoint; at a checkpoint it merges them in. It relays both
  (`Values` and `Checkpoint` items).
* **The `state` table** (proposal 5.1) replaces the checkpoint blob:
  `state (dev, key, value, meta)`, scalars as SQLite values, arrays and
  maps as JSON text, `meta` as JSON; `state_commits (dev, seq, t_wall,
  t_mono, boot_id, t_exp, t_tentative, written_at)`: the highest `seq`
  committed and the last committed checkpoint's stamps. At each commit,
  for each device whose consistent state's `run/experiment` names the
  open experiment, the datalogger writes the consistent state's changed
  keys and deletes its removed ones, in the same transaction as the
  events and history rows received up to the last checkpoint; the first
  write after `run/generation` changes (also from unknown, after its
  start) replaces the device's rows. A state with no `run/experiment`
  (an idle reactor) or another one is relayed, never written; its
  events are relayed and dropped at once, never held. The manager
  deletes a device's rows when it leaves.
* **History from checkpoints** (user, 2026-12-15). At each checkpoint whose
  state has a `run/experiment` the datalogger writes one `records` row
  (its next `seq`, the checkpoint's times, segment and slot from the state)
  and one `sample_values` row per `record` variable changed since
  the previous checkpoint; none if none changed. At the first checkpoint after
  a new connection, and the first of a segment, every `record`
  variable; a removed `record` variable gets a null row. Readers fill
  forward, with an index on `sample_values (dev, var, seq)`. A value
  that isn't a scalar of the
  history's types is logged and gets no row (the other variables' rows
  are written).
* **A checkpoint is an offer** to commit a consistent state; `commit`
  makes it a command to commit exactly that state now, with the records
  received before it. Until that transaction is done (with `sync`: on
  flash), the datalogger reads but holds back everything the device
  sends next (values, events, checkpoints), unapplied and unrelayed,
  then applies the held items in order. Held and uncommitted items count
  toward a byte cap per device (`MAX_HELD_BYTES`, e.g. 512 KiB): beyond
  it records are dropped and a `records_lost` with the count is
  written; values only replace older ones. SQLite: WAL with
  `synchronous=NORMAL` (commits atomic, not power-cut safe); a `sync`
  commit runs with `synchronous=FULL`. Nothing answers. A commit that
  fails (database busy) is retried each second; while stopping, the
  drain writes it; with the datalogger down it is lost like any item.
  Certainty that a state is committed comes only from `flush`.
* **`flush`** is a barrier: the ext dispatcher posts it to
  `cq-dispatch`, which reads each senders' connection to its current
  end with a bounded amount of work per connection (what was queued
  when the barrier arrived), so a commit checkpoint sent before it is
  included; then the commit; the answer comes when it is done.
  `FlushReport {devices: BTreeMap<DeviceId, Committed | NoState>,
  more: u32}`: `NoState` for a device with no checkpoint since the
  datalogger's start; at most 32 devices listed, the rest counted.
  `flush` never waits for a checkpoint, and the manager doesn't retry: it
  reads the stored state.
* **The system state** is kept in memory, the newest only (latest
  wins), and never written to the database. It is relayed to the
  subscriber whether an experiment is open or not. The supervisor's
  `system` events are committed with the experiment when one is open;
  with none open they are only relayed, not stored.
* **Stream items**, each below `MAX_MESSAGE`: `Reset` first on every
  stream ("everything uncommitted seen before may come again or be
  replaced"; the manager drops its uncommitted window and its clients
  get `Reload`), `Start {incarnation}` then one `DeviceStart` per
  device; then the senders' data, filled afresh into the datalogger's
  own items (never one item per incoming message):
  `Values(ValueBatch)` (as they arrive, split between entries; no
  device: the system state), `Events(EventBatch)` (split between
  events; no device: `system` events; each event with the datalogger's
  `seq`, times, segment and slot), `Checkpoint {device, seq, t_wall,
  t_mono, commit, sync}` (`seq` the highest given to the device before
  it); and
  the datalogger's own: `History {device, seq, t_wall, t_exp,
  t_tentative, segment, slot, var, value}` (one history value, as derived at a
  checkpoint, and in the backlog), `Committed`, `Connection` (connected: the
  device's state starts over). Its own
  health the datalogger puts into the stream as `datalogger/…` keys.
  Every stream, also a re-subscription within one incarnation, carries
  the state snapshot: per device the consistent state, its last
  checkpoint and the pending updates, and the newest system state
  (`ListenRequest {devices, after}`, no `state` flag). `Gone` goes (the manager has the
  presence notices). `health` answers only `DataloggerLiveness
  {incarnation, healthy}` (about 50 B); today's `DatastoreHealth`
  content becomes the `datalogger/…` keys (`experiment`, `last_commit`,
  `alert/<kind>`, `device/<device>`).
* **The run configuration** is `run/config/<script>` keys (path and
  SHA-256), sent by the reactor at a first start's `run` and kept in its
  state like any key; stored as it comes, nothing looked up.

### Manager

#### Its cq listener (`manager.sock`)

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `reactor_presence(notice: PresenceNotice)` | OneWay (handed to the tokio runtime) | — | — | supervisor (`sup-presence`) |
| 2 | `ping() -> PingInfo` | Inline | read | LIVENESS (long timeout, 4.5) | supervisor |

The manager answers a notice by asking the reactor's `lifecycle_state`
and acting on it (6.4, "Joining and resuming the reactors"), one
sequence per device at a time, a failed step retried with a back-off of
1 s doubling to 60 s (no cap on attempts), shown in the device's join
status. At a `Gone` notice it drops the device's live state. Presence goes directly from the
supervisor to the manager, so joins never depend on the datalogger.

#### Its tarpc API to clients

tarpc/JSON, no ids. Every method takes the caller's absolute deadline
(`CLOCK_MONOTONIC` ns) as an extra argument; the default group is given
below. `experiment: Option<String>` is a folder name, `None` the current
experiment. A method that needs a current experiment and finds none
answers `NoExperiment`.

**Forwarded** (one generic function per service, tarpc to cq; switch-offs
and the reactor's stops on the urgent lane, 6.1):

* `hal.json.sock`: every HAL method but `health` (the supervisor's
  only), signatures and deadlines as in the HAL table; `hal_info`
  included. Output requests go out with `seq` 0 (4.8).
* `reactors.json.sock`, the device as first argument: `ping`,
  `set_value`, `manual_set`, `release_manual` (urgent),
  `manual_keepalive` (urgent), `activate_script`,
  `deactivate_script` (urgent), `deactivate_all` (urgent),
  `manual_measure`.
  **Not exposed:** `join`, `resume`, `run`, `stop`,
  `lifecycle_state`. Only the manager drives a reactor's lifecycle. The
  phase is not streamed (not under `status/`); the manager knows it
  from driving the lifecycle and shows its join status (proposal 14).
* `control.json.sock`: the supervisor's `rescan`, `restart_reactor`,
  `time_status`, `confirm_time`, `reset_fault`, `reset_heater_lock`. No
  `health` or `list_reactors`: clients read health and the reactor list
  with `state(None, prefix)` and `watch_next`, like any state.

**Lifecycle** (`control.json.sock`):

| Method | Deadline | Meaning |
|---|---|---|
| `create_experiment(request: CreateExperiment) -> ExperimentInfo` | LONG | create in the order of 6.2: folder with database, copy of the library parsed, `members`; rename; pointer; `open_experiment`; answers then. The joins run in the background per device, their errors in each reactor's `status`. `ExperimentActive` if one is current, `ClockUnconfirmed` as today |
| `end_experiment() -> ExperimentInfo` | LONG | end in the order of 6.2: "ending" mark; `stop` to every member (a failing one gets `restart_reactor` and comes back `idle`); `flush`; end written; `close_experiment` (the datalogger runs the WAL checkpoint); pointer cleared |
| `add_device(member: MemberSpec) -> ()` | DEFAULT | adds a device to the current experiment: a new `members` row, then the join as for a late device |
| `leave_device(device) -> ()` | LONG | marks the device left in `members`, `stop` to its reactor, `flush`, then deletes its `state` and `state_commits` rows (6.2, "Leave") |
| `cleanup(experiment: String, action: CleanupAction) -> ExperimentInfo` | LONG | finish or discard a half-created or half-ended experiment (6.2); `discard` of a half-ended one is refused (`InvalidState`) |
| `delete_experiment(experiment: String) -> ()` | DEFAULT | deletes a past experiment's folder; refused for the current one |
| `set_notes(experiment: Option<String>, notes: String) -> ExperimentInfo` | DEFAULT | replaces the notes |
| `set_name(device, name: Option<String>) -> ()` | DEFAULT | names a reactor in the current experiment (phase A's supervisor `set_reactor_name`) |

**Queries** (`control.json.sock`):

| Method | Deadline | Meaning |
|---|---|---|
| `sysconfig() -> SysConfig` | DEFAULT | `{data_root, library_root, library: Vec<LibraryEntry>}`, system-wide only |
| `scripts() -> Vec<LibraryScript>` | DEFAULT | the library's scripts `{path, name, info: ScriptInfo or error}`, parsed on every call (an mtime cache at most) |
| `experiment_scripts(experiment: Option<String>, include_sources: bool) -> Vec<ExperimentScriptFile>` | DEFAULT | `{path, sha256, info, source: Option<String>}` from the database; sources from the copy, a warning line on top on a hash mismatch |
| `experiment_config(experiment: Option<String>) -> ExperimentConfig` | DEFAULT | `{folder, database, scripts_dir, scripts: Vec<{path, sha256}>}` |
| `validate_config(experiment: Option<String>, config: RunConfig) -> ConfigCheck` | DEFAULT | checks a set of scripts for one reactor with `chibio-script`: against the library (`None`, the set-up page before creation) or the experiment's copy with its hashes; errors (none chosen, attached twice, missing or altered file, load error, unmet `needs`) and warnings (two scripts own one resource). No reactor involved |
| `experiments() -> Vec<ExperimentEntry>` | DEFAULT | every experiment, each marked `complete`, `current`, `half_created` or `half_ended` |
| `experiment(experiment: String) -> ExperimentInfo` | DEFAULT | one experiment |
| `current_experiment() -> Option<ExperimentInfo>` | DEFAULT | from the pointer |
| `experiment_state(experiment: Option<String>) -> ExperimentState` | DEFAULT | members, their scripts and stored state, read from the `state` table with `chibio-store-read` |
| `state(device: Option<DeviceId>, prefix: String) -> Vec<Entry>` | DEFAULT | a consistent snapshot of the device's keys under `prefix` (`var/`, `script/<script>/`, `""` for all), metadata included; with `None` the system state, health included (`hal/`, `system/`, `datalogger/`); from the manager's live state (proposal 6.6); `Unavailable` while the datalogger is down. Replaces `variables` and `script_state`; not a reactor call |
| `history(device, experiment: Option<String>, query: HistoryQuery, page: Option<HistoryCursor>) -> HistoryPage` | DEFAULT | downsampled series, one page per call (below) |
| `records(device, experiment: Option<String>, query: RecordQuery) -> RecordPage` | DEFAULT | raw records, committed and held, as today's `RecordQuery` (at most 1000) |
| `export(request: ExportRequest) -> ExportResult` | LONG | the export (zip) with the whole `scripts/` folder |
| `watch_next(cursor: WatchCursor, filter: Vec<WatchFilter>, max_wait: Duration) -> WatchReply` | `max_wait` + EVENT_WAIT_MARGIN | live data, a long poll (below) |
| `query(experiment: Option<String>, sql: String, params: Vec<JSON>) -> QueryResult` | LONG | the expert SQL interface, on the given experiment's database, the current one by default; runs as given, read-write, no safeguards (6.5) |

* **`history` paging.** A page holds at most `HISTORY_PAGE_POINTS`
  (5000 until V3 measures it) points summed over its series, cut along
  the bucket grid in time order: every page of one query uses the bucket
  grid and `last_seq` of its first page, so the pages join without
  overlap and `watch_next` continues after that `last_seq`.
* **The live state.** The manager keeps per device a consistent state
  and the updates since the last checkpoint, from its subscription alone,
  and exposes only consistent states: live updates appear at checkpoints, at
  most `CHECKPOINT_DELAY` late.
* **`watch_next`.** The manager is the datalogger's one subscriber and
  keeps a window of recent items, one `State` item per checkpoint (the
  entries it changed, removed keys without a value; the checkpoint's `seq`
  and times); it holds nothing
  per client. `filter` is a set of `WatchFilter {device, prefix}`, empty
  for everything: `State` items are cut to the entries under a prefix of
  their device; `Records`, `Committed` and `Connection` pass for a
  device in the filter; `System`, `Presence` and `Datalogger` always
  pass. A fresh cursor first gets the consistent state under the filter,
  metadata included.
  `max_wait` is at most 10 s; an empty poll answers with no items and the
  same cursor before the deadline. A cursor whose counter is older than
  the window, or with another epoch (new at the manager's start and at
  every `Reset` from the datalogger), gets `Reload` with each device's
  committed `seq`: the client drops what it holds above it, reads
  `history` from there and starts again with a fresh cursor. Long polls count against the in-flight limits.
  The system state comes through the same subscription (the datalogger's
  device-less `Values` and `Events`, passed on as `System` items);
  the manager polls nothing. While its subscription is broken it puts
  `Datalogger {up: false}` into the window, and there is no live system
  state or health (accepted, like everything live).
* **Offline mode** (`chibio-manager --offline <command> --data-dir …`,
  9.2): `export`, `query`, `experiments`, `experiment_state`, `history`
  and `records`, with the same code, all read-only besides `query`;
  refused while the manager's lock file is held.

### Experiment database, phase B additions

* **`members`**: per chosen device, its first start's scripts (name,
  path, SHA-256), which to activate, and `left_at` (null while a member).
* **The "ending" mark**: one row (or column of `experiment`), written
  first by `end_experiment`.
* **`system` records**: the supervisor's events (source `system`, no
  reactor), committed while the experiment is open.

### Key types, new or changed

* `JoinRequest {experiment: ExperimentRef, generation: u64, scripts:
  Vec<ScriptRow {name, path, sha256}>, activate: Vec<String>}`:
  `generation` is random per join.
* `ResumeChunk {experiment: String, generation: u64, index: u32,
  entries: Vec<Entry>}`: a plain slice of the stored entries.
* Size bounds (proposal 4.2; WP13b sets the exact numbers):
  `MAX_MESSAGE` 4 KiB, header included; `MAX_VALUE_BYTES` about 2 KiB
  (one encoded value); `MAX_KEY_BYTES` 128 B; `MAX_META_TEXT` 512 B (a
  key's metadata texts together); `MAX_EVENT_TEXT` 1 KiB (every free
  text, cut where made; an event's texts together);
  `MAX_SCRIPTS_PER_REACTOR` 16; `MAX_KEYS_PER_SCRIPT` 256;
  `MAX_PENDING_PER_SCRIPT` 100; the byte caps `MAX_UNSENT_EVENT_BYTES`
  (reactor, 256 KiB) and `MAX_HELD_BYTES` (datalogger, per device,
  512 KiB). Every message
  type is below `MAX_MESSAGE` by construction; a test asserts each
  type's largest encoding.
* `EventBatch {records: Vec<EventRecord>}` (method `event`): event
  records only (no sample records exist on the wire), in the order
  made, split between events. No device, folder, `seq` or times:
  `EventRecord {source, event, data}`; the datalogger adds the device
  (from the connection), `seq`, `t_wall`, `t_mono`, `boot_id`, `t_exp`,
  `t_tentative`, `segment` and `slot`, giving the stored `Record`. From the
  supervisor: its `system` events. `records_lost` (source `reactor`
  or `datalogger`): `data` = `{count: Option<u64>, from, to}` (times if
  known).
* `ValueBatch {entries: Vec<Entry>}` (method `value`; user, 2026-12-15:
  all reactor state is keyed). Changed entries only; after a new
  connection all of them, in slices, split between any two entries. No
  `full` flag, no version, no device. From the supervisor: the system
  state (`hal/…`, `system/…`; proposal 5.1). The `Values` stream item
  adds the device (`None` for the system state). `SystemPublish` and
  `SystemHealth` go.
* `Entry {key: String, value: Option<Value>, meta: Option<Meta>}`: one
  kind of entry. Keys: `var/<name>` (a declared variable),
  `script/<script>/<field>` (a `persist` or `state` field), `run/…` (the
  run part: `run/experiment`, `run/generation`, `run/slot`,
  `run/segment`, `run/time_base` (the experiment time at a monotonic
  instant, and the boot ID), `run/active/<script>`,
  `run/timer/<script>/<id>`, `run/last_run/<script>/<handler>`,
  `run/pending/<id>` (a pending one-shot or queued event),
  `run/config/<script>` (path and SHA-256: the run configuration);
  `run/continue_exp` in resume chunks only, after a reboot), `status/…` (the reactor's status in parts; shown, never
  resumed). `value: None` removes the key. No value is a growing list.
  `Value` is any plain data (scalar, array, map), passed through
  unchanged; consumers that need scalars check. Every value at most
  `MAX_VALUE_BYTES`.
* `Meta {type, owner, role, direction, unit, description, record: bool,
  kind: Input | Output {persist: bool} | Persist | State | Run |
  Status}`: in the first set after a new connection and when it changes.
  Its free texts together at most `MAX_META_TEXT`; no value of its own.
  `record` only selects the `var/` keys that get history rows.
* `WatchFilter {device: DeviceId, prefix: String}`.
* `CHECKPOINT_DELAY`: the longest time from a change to its checkpoint (about
  1 s; WP13b sets it).
* `checkpoint(commit: bool, sync: bool)`, its only arguments: `commit`
  asks the datalogger to commit exactly this state now, `sync` (implies
  `commit`) also to force it to flash (one-way, nothing answers). The
  datalogger writes the state only into the open experiment that the
  state's `run/experiment` names; every checkpoint is relayed.
* `RunRequest {experiment: String, generation: u64, chunks: u32}`: `0`
  is a first start.
* `LifecycleState {phase: Idle | Loaded | Running, experiment:
  Option<String>, generation: Option<u64>}`: the answer of
  `lifecycle_state` only, not streamed; the `status/` keys carry no
  phase, experiment or join flag.
* `PresenceNotice {device: DeviceId, presence: Present | Gone}`: no
  process number.
* `HalHealth` (trimmed, paged by slot) and `HalInfo {backend, version,
  started_at, safety}`: see the HAL's phase B changes.
* `CreateExperiment {name, confirm_time, default_config, members:
  Vec<MemberSpec {device, scripts: Vec<ScriptSpec>, activate:
  Vec<String>}>}`: the manager adds the hashes from the new `scripts`
  table.
* `CleanupAction`: `Finish | Discard`.
* `ExperimentEntry {info: ExperimentInfo, condition: Complete | Current
  | HalfCreated | HalfEnded}`.
* `HistoryCursor {from_bucket: u32, last_seq: u64}` (opaque to clients;
  `last_seq` the datalogger's number);
  `HistoryPage {range: HistoryRange, next: Option<HistoryCursor>}`.
* `WatchCursor {epoch: u64, counter: u64, seqs: BTreeMap<DeviceId,
  u64>}`: a fresh cursor has `epoch` 0 and the client's per-device
  `seq`s (the datalogger's numbers).
* `WatchReply`: `Items {items: Vec<WatchItem>, cursor: WatchCursor}` or
  `Reload {committed: BTreeMap<DeviceId, u64>}`; `WatchItem` is `Records` (event records), `History` (history
  values), `State {device, seq, t_wall, entries}` (one per checkpoint, with
  the checkpoint's `seq` and time), `Committed`, `Connection` (as the
  datalogger's stream items), `System {entries, events}` (the
  device-less `Values` and `Events`),
  `Presence {device, present}` (from the notices) and `Datalogger {up}`.
* `QueryResult {columns: Vec<String>, rows: Vec<Vec<JSON>>}`.

### Decided at sign-off (user, 2026-12-15)

1. **Sequence numbers through the manager:** `seq` 0 is never refused as
   stale; the manager forwards outside clients' output requests with
   `seq` 0, and the user is told (4.8).
2. **`set_value` in `loaded`:** refused (`InvalidState`); `run`
   restores the variables.
3. **Manual control:** in `running` as today (only resources no active
   script owns); a `join` ends every manual session first.
4. **`validate_config` is the manager's** (user, 2026-12-15): it checks
   the set with `chibio-script`, against the library before creation and
   against the experiment's copy (with its hashes) after; the reactor has
   no such call.
5. **`deactivate_all` in `idle` and `loaded`:** a no-op `Ok`.
6. **`stop` in `idle`:** `Ok`, nothing to do.
7. **`manual_measure` (formerly `measure`) in `loaded`:** refused (`InvalidState`).
8. **A resumed `run`** sends a commit checkpoint too.
9. **Values are small:** at most `MAX_VALUE_BYTES` each, refused where
   set (user: "we certainly won't push 64 KiB values around"); chunks
   split only between entries.
10. **`create_experiment`** answers after `open_experiment`; the joins
    run in the background.
11. **`add_device(member)` and `leave_device(device)`.**
12. **`query`** takes `experiment: Option<String>`, the current one by
    default.
13. **`history` page:** 5000 points, until V3 measures it.
14. **Offline commands:** also `experiments`, `experiment_state`,
    `history` and `records`.
15. **System state through the datalogger, no polling** (restores Q3):
    the supervisor sends it with `value` and `event` (no device); the datalogger
    keeps the newest in memory only and relays it; the manager gets it
    through its `listen` subscription and polls nothing.
16. **All reactor state is keyed** (after sign-off, same day): one
    `Entry` kind with `var/`, `script/`, `run/` and `status/` keys on the
    wire, in the datalogger, in the `state` table (replacing the
    checkpoint blob) and in the manager; resume chunks are slices of
    entries; the manager exposes only consistent states through
    `state(device, prefix)` and `watch_next` with a prefix filter;
    `variables` and `script_state` dropped.
17. **`MAX_MESSAGE` is 4 KiB** (after sign-off, same day), header
    included: one page per message, small fixed buffers. Every message
    type is below it by construction (proposal 4.2); `MAX_VALUE_BYTES`
    about 2 KiB; keys, metadata texts, free texts, scripts per reactor,
    lease holder names and `wait_events` replies bounded.
18. **No sample records on the wire** (same day): a reactor streams
    keyed entries, checkpoints and event records only; history rows are
    derived by the datalogger at checkpoints, for `record` variables that
    changed (all of them at the first checkpoint of a connection or
    segment); readers fill forward. No `MAX_RECORDED`. `record` concerns
    only the history.
19. **Health is keyed state in the stream** (same day): `hal/…` (the
    supervisor publishes it from its liveness poll), `system/…`,
    `datalogger/…`, trimmed, only changes; no on-demand `health` or
    `list_reactors` for clients; static configuration in `hal_info`;
    liveness stays separate (HAL `health`, reactor `ping`, datalogger
    `health`).
20. **Three one-way methods, no `commit`** (2026-12-15): `event`,
    `value`, `checkpoint` (ids 2, 3, 5; 4 and 11 free). A checkpoint is an
    offer to commit; `commit` (at `run`, `stop`, the wedge restart
    and shutdown) makes the datalogger commit it at once. The reactor
    never waits for the datalogger; the manager `flush`es where it needs
    durability (resume, leave, end). The run configuration travels as
    `run/config/<script>` keys.
21. **The senders number and stamp nothing** (same day): no `seq` from
    the reactor (`run/next_seq`, `run/last_flushed_seq` and the
    datalogger's gap and duplicate checks go); the datalogger numbers
    events and history rows per device, continued from the database
    after its restart, and stamps wall and monotonic time on reading;
    `checkpoint(commit: bool)` only, no `CheckpointMarker` type; the device
    from the hello; experiment, generation, segment, slot and time base
    as `run/` keys; dropped events reported by the reactor's
    `records_lost`.
22. **Script time is monotonic** (same day): scripts get `now()` only;
    `wall_now()`, `clock_confirmed()` and `info.dt_reliable` go. The
    reactor has no wall clock and no clock trust: experiment time
    continues exactly within a boot, and after a reboot from the
    manager's `run/continue_exp` (downtime 0 with an untrusted clock).
23. **Review fixes** (user, 2026-12-15): `checkpoint(commit, sync)`; a
    commit checkpoint commits exactly its version, the device's later
    items held back until it is done; the end of a connection is a
    commit checkpoint; `stop` tears down, sends its last values and
    events, `checkpoint(commit, sync)`, then removes the `run/` keys.
    Every stream starts with `Reset` (reused numbers: `Reload`, nothing
    else). Pending one-shots and queued events are `run/pending/<id>`
    keys. `flush` is a barrier on `cq-dispatch`. The manager retries
    with a back-off (1 s to 60 s), answers `ping`, asks `time_status`
    for `run/continue_exp`, ends past a failing `stop` with
    `restart_reactor`, and deletes a leaving device's `state` rows; the
    datalogger replaces a device's rows when `run/generation` changes,
    runs every WAL checkpoint, and corrects tentative wall times of the
    current boot. Memory bounded by byte caps and
    `MAX_KEYS_PER_SCRIPT`. `set_value`: actuator variables
    `InvalidArgument`, keys without a writer `NotFound`.

## Phase A tables

The contract of every service on the command queue (cq): command ids,
classes, kinds and deadline groups. Written for WP0 of
[proposal-rpc-redesign.md](proposal-rpc-redesign.md) (section 13) and
signed off with it (user, 2026-12-15). The macro of WP2 takes these tables
as they are. A change here is a contract change.

## Columns

* **Id:** the `command` field of the header. Unique per service, never
  reused within one build. Ids have gaps on purpose: removed methods leave
  their number free.
* **Class** (proposal 4.5):
  - `Inline`: answered by the dispatcher;
  - `Deferred(thread)`: answered by an existing thread of the HAL;
  - `Lane(name)`: answered by that lane's thread;
  - `OneWay`: no reply;
  - `Listen`: a subscription.
* **Kind:** `read`, `mutate`, `always` or `safety`.
  - `read` and `mutate` are dropped once their deadline has passed:
    by the dispatcher, by a lane when the request's turn comes, and by an
    executor when the job starts.
  - `always` and `safety` are never dropped.
  - `safety` jobs go to the front of the executor queue.
  - A `switch(...)` entry decides the kind per request: `safety` if the
    request only switches something off, otherwise `mutate`.
* **Deadline:** the default group of the caller's deadline (design §3.3).
  Callers may override it.
* **Seq:** the request carries the per-lease sequence number (proposal 4.8).

`Inline` handlers take only leaf locks, make no cq call and wait for
nothing. The lock audit of every `Inline` method is in the last section.

## HAL (`hal.sock`, `hal.ext.sock`)

Today's `HalService`, unchanged in content. There are no lanes: everything
is `Inline` or `Deferred` (proposal 4.5, "The HAL has no lane").

| Id | Method | Class | Kind | Deadline | Seq |
|---|---|---|---|---|---|
| 1 | `devices() -> Vec<DeviceSummary>` | Inline | read | DEFAULT | summary per slot (device, slot, state, LED version); detail via `info` |
| 2 | `scan() -> ScanResult` | Deferred(hal-maint) | mutate | SCAN | |
| 3 | `health() -> HalHealth` | Inline | read | DEFAULT | |
| 10 | `info(device) -> ReactorInfo` | Inline | read | DEFAULT | |
| 11 | `acquire(device, holder, resources, duration) -> LeaseGrant` | Inline | mutate | DEFAULT | |
| 12 | `renew(device, lease, duration) -> LeaseGrant` | Deferred(executor) | mutate | DEFAULT | |
| 13 | `release(device, lease) -> ()` | Deferred(executor, join counter) | safety | DEFAULT | |
| 14 | `set_outputs(device, lease, levels, ttl) -> ()` | Deferred(executor) | switch(all levels 0) | DEFAULT | yes |
| 15 | `run_pump(device, lease, pump, direction, duration, tag) -> ()` | Deferred(executor) | switch(duration 0) | DEFAULT | yes |
| 16 | `pulse(device, lease, output, level, duration, tag) -> ()` | Deferred(executor) | mutate | DEFAULT | yes |
| 17 | `wait_events(device, after_seq, max_wait) -> ActionEvents` | Deferred(event hub; expiry on hal-safety) | read | `max_wait` + EVENT_WAIT_MARGIN | |
| 18 | `stop_pumps(device, lease) -> ()` | Deferred(executor) | safety | DEFAULT | yes |
| 19 | `read_temperatures(device) -> Temperatures` | Deferred(executor) | read | DEFAULT | |
| 20 | `measure_spectrum(device, request) -> Spectrum` | Deferred(executor) | read | DEFAULT | |
| 30 | `force_release(device, holder_prefix) -> u32` | Deferred(executor, join counter) | safety | DEFAULT | |
| 31 | `all_off(device) -> ()` | Deferred(executor, join counter) | safety | DEFAULT | |
| 32 | `all_off_everywhere() -> ()` | Deferred(executors, join counter) | safety | DEFAULT | |
| 33 | `reset_fault(device) -> ReactorInfo` | Deferred(hal-maint) | mutate | SCAN | |
| 34 | `reset_heater_lock(device) -> ()` | Deferred(executor) | mutate | DEFAULT | |
| 35 | `reprobe_slot(slot) -> SlotStatus` | Deferred(hal-maint) | mutate | SCAN | |
| 40 | `sim_set_od(device, od) -> ()` | Inline (sim state only; see audit) | mutate | DEFAULT | |
| 41 | `fault_inject(spec) -> FaultId` | Deferred(hal-maint) | mutate | DEFAULT | |
| 42 | `fault_clear(id) -> u32` | Deferred(hal-maint) | mutate | DEFAULT | |
| 43 | `fault_list() -> Vec<ActiveFault>` | Inline | read | DEFAULT | |
| 44 | `sim_snapshot(device) -> SimSnapshot` | Inline | read | DEFAULT | |

## Reactor (`reactor-<id>.sock`, `reactor-<id>.ext.sock`)

Today's `ReactorService` without `history`, `variable_updates`, `records`
and `library`. Those go in WP5 (phase A), when the datastore and the
supervisor take them over. Lanes: `api`, `lifecycle`, `measure`.

| Id | Method | Class | Kind | Deadline |
|---|---|---|---|---|
| 1 | `ping() -> PingInfo` | Inline | read | LIVENESS (supervisor) / DEFAULT |
| 2 | `status() -> ReactorStatus` | Lane(api) | read | DEFAULT |
| 3 | `variables() -> VarSnapshot` | Inline | read | DEFAULT |
| 10 | `set_variable(name, value) -> Value` | Lane(api) | always | DEFAULT |
| 11 | `manual_set(session, name, value) -> Value` | Lane(api) | mutate | DEFAULT |
| 12 | `release_manual(session, resource) -> ()` | Lane(api) | always | DEFAULT |
| 13 | `manual_keepalive(session) -> Vec<String>` | Inline | always | DEFAULT |
| 14 | `script_state(script) -> Map<String, JSON>` | Lane(api) | read | DEFAULT |
| 20 | `join(config) -> ()` | Lane(lifecycle) | always | DEFAULT |
| 21 | `validate_config(config) -> ConfigCheck` | Lane(api) | read | DEFAULT |
| 22 | `activate_script(name) -> ()` | Lane(lifecycle) | always | DEFAULT |
| 23 | `deactivate_script(name) -> ()` | Lane(lifecycle) | always | STOP |
| 24 | `deactivate_all() -> ()` | Lane(lifecycle) | always | STOP |
| 25 | `join_experiment(experiment) -> ()` | Lane(lifecycle) | always | STOP |
| 26 | `leave_experiment() -> ()` | Lane(lifecycle) | always | STOP |
| 30 | `measure(request) -> MeasureResult` | Lane(measure) | always | MEASURE |

Removed (ids free): `history`, `variable_updates`, `records`, `library`.

* **Scripts by path, never as text** (user, 2026-12-15). `config` of
  `join` and `validate_config` is `RunConfig {scripts: Vec<ScriptSpec
  {name, path}>}`; `path` is relative to the experiment's copy of the
  library (`<experiment>/scripts/`). There is no inline source. The
  reactor reads each file there and checks it against its SHA-256: in
  phase A from the experiment database (table `scripts`, read-only); in
  phase B from the `join` message, since the reactor links no SQLite
  (8); in phase B `validate_config` is the manager's. A missing or altered
  file refuses the join (`Script` error), in phase B at a first start as
  at a resume (the error is in `status`). `validate_config` needs a current
  experiment (`NoExperiment`). `ReactorStatus.run_config` carries the
  same names and paths.
* **Deadlines that stay with the callee.** `join` and `join_experiment`
  keep their own deadline check while they wait for the lifecycle lock
  (`life_by`). They don't run if the deadline passed while they waited,
  as today.
* **Phase B** (8). `join`, `join_experiment`
  and `leave_experiment` become four messages from the manager, all on
  Lane(lifecycle), and an `Inline` query; ids in WP0b:
  - `join(experiment, generation, scripts)`, only in `idle`: the
    scripts by name, path and SHA-256, which to activate at a first
    start; a missing file or hash mismatch refuses it;
  - `resume(experiment, generation, index, entries)`, only in `loaded`:
    one chunk of the stored state, a slice of its keyed entries.
    Several, so that each stays below `MAX_MESSAGE` even with a lot of state;
  - `run(experiment, generation, chunks)`: refused, staying `loaded`,
    unless every chunk came exactly once; no chunks is a first start;
  - `stop(experiment, generation)`: from any state back to `idle`, script
    threads shut down, state reset, leases released;
  - `lifecycle_state() -> {phase, experiment, generation}`, Inline.

  A message whose experiment or generation doesn't match is refused.
  `validate_config` moves to the manager (phase B tables).
* **Fixed later.** The lane assignment of `status` and `script_state` is
  until `Host::start` no longer holds `host.inner` across a compile
  (docs/todos.md).

## Supervisor (`control.sock`, `control.ext.sock`)

Today's `SupervisorService` without `experiment_history`, with `library`
as paths and `script_info`. Lanes: `api`, `experiment`; in phase B only
`api`, plus the threads `sup-presence` (presence notices to the manager)
and `sup-publish` (system state to the datalogger) (7).

| Id | Method | Class | Kind | Deadline | Phase B |
|---|---|---|---|---|---|
| 1 | `list_reactors() -> Vec<ReactorEntry>` | Lane(api) | read | DEFAULT | goes (`system/reactor/…` keys) |
| 2 | `rescan() -> ScanResult` | Lane(api) | always | SCAN | stays |
| 3 | `health() -> SystemHealth` | Lane(api) | read | DEFAULT | goes (`hal/…`, `system/…` keys) |
| 4 | `restart_reactor(device) -> ()` | Lane(api) | always | DEFAULT | stays |
| 5 | `time_status() -> TimeStatus` | Lane(api) | read | DEFAULT | stays |
| 6 | `confirm_time(now) -> TimeStatus` | Lane(api) | always | DEFAULT | stays |
| 7 | `set_reactor_name(device, name) -> ()` | Lane(api) | always | DEFAULT | manager |
| 10 | `create_experiment(request) -> ExperimentInfo` | Lane(experiment) | always | DEFAULT | manager |
| 11 | `current_experiment() -> Option<ExperimentInfo>` | Lane(api) | read | DEFAULT | manager |
| 12 | `list_experiments() -> Vec<ExperimentInfo>` | Lane(api) | read | DEFAULT | manager |
| 13 | `end_experiment() -> ExperimentInfo` | Lane(experiment) | always | LONG | manager |
| 14 | `set_experiment_notes(experiment, notes) -> ExperimentInfo` | Lane(api) | always | DEFAULT | manager |
| 15 | `delete_experiment(experiment) -> ()` | Lane(experiment) | always | DEFAULT | manager |
| 16 | `experiment_state(experiment) -> ExperimentState` | Lane(api) | read | DEFAULT | manager |
| 17 | `export_csv(request) -> ExportResult` | Lane(experiment) | always | LONG | manager |
| 20 | `reset_fault(device) -> ()` | Lane(api) | always | SCAN | stays |
| 21 | `reset_heater_lock(device) -> ()` | Lane(api) | always | DEFAULT | stays |
| 30 | `library() -> Vec<LibraryEntry>` | Lane(api) | read | DEFAULT | goes (`sysconfig`) |
| 31 | `script_info(path) -> ScriptInfo` | Lane(api) | read | DEFAULT | goes (manager `scripts`, `experiment_scripts`) |
| — | `presence_ping()` | OneWay | — | — | new, from the manager at its start: the supervisor re-sends every reactor's presence once (6.4); id in WP0b |

Removed (ids free): `experiment_history`.

**New types.**
* `LibraryEntry {path, name, mtime}`: the library's system scripts first,
  then the user's, as paths under the library root.
* `ScriptInfo`: today's `LibraryScript` without `path` and `name` (title,
  description, standard, needs, owns, exports, error).

**Scripts of an experiment** (user, 2026-12-15). `create_experiment`
(the manager's in phase B) copies the whole library into `<experiment>/scripts/` (paths kept, files
and directories synced) and records each file's path, SHA-256 and
declarations (`ScriptInfo` as JSON, or the load error) in the new
database, before the database is renamed into place. `library` and
`script_info` still list the library itself. `experiment_state` names a
reactor's scripts by `ExperimentScript {name, title, description, path,
sha256, file, runs, variables, state}`: `file` is the absolute path of the
copy; the text is not in the answer.

## Datastore (`datastore.sock`, `datastore.ext.sock`)

New (proposal §5, collector proposal §3). One lane, `store`. The committer is
the datastore's own thread, not a lane. In phase B: renamed
`chibio-datalogger`; it runs no queries, so `open` goes (the manager reads
the stored state after a `flush` and sends it to the reactor in its
`resume` chunks); a new `flush() -> ()` (Lane(store),
always, LONG, from the manager) commits everything held, after the
dispatcher has read every connection to its current end; `append`,
`publish` and `publish_system` become the one-way `event`, `value`
(the supervisor's without a device) and `checkpoint`, and `commit` goes
(a checkpoint with `commit` instead; see the phase B tables); the
manager still gets the system state through its subscription; `Gone`
goes; `open_experiment` and `close_experiment` come from the manager.

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `health() -> DatastoreHealth` | Inline | read | DEFAULT | supervisor |
| 2 | `append(AppendBatch)` | OneWay | — | — | reactor |
| 3 | `publish(StatePublish)` | OneWay | — | — | reactor |
| 4 | `publish_system(SystemPublish)` | OneWay | — | — | supervisor |
| 10 | `open(device, folder) -> Loaded` | Lane(store) | always | STOP | reactor (phase A only) |
| 11 | `commit(ForcedCommit) -> CommitReport` | Lane(store) | always | STOP | reactor |
| 12 | `open_experiment(folder) -> ()` | Lane(store) | always | DEFAULT | supervisor (phase B: manager) |
| 13 | `close_experiment(folder) -> ()` | Lane(store) | always | LONG | supervisor (phase B: manager) |
| 20 | `listen(ListenRequest)`, then stream items | Listen | read | — | web, chibioctl (phase B: the manager only) |

**Types** (in `chibio-store-read`, beside `RunConfig`, `CheckpointData`
and `SegmentInfo`, which they use):

* **`AppendBatch {device, folder, records: Vec<Record>, checkpoint:
  Option<CheckpointData>}`**: records in `seq` order. The checkpoint's
  `last_record_seq` is the last record the reactor produced before it.
  The datastore keeps the batch in memory until the next commit. Phase B:
  no checkpoint.
* **`StatePublish {device, version, full: bool, variables: Vec<VarEntry>
  (changed only, or all if full), status: Option<ReactorStatus>,
  script_states: Vec<(String, Map)>}`**: latest value wins. `full` after a
  (re)connect. Phase B: keyed entries, no `full` flag, no version, and
  the stored state built from the publishes and checkpoints (see the phase B
  key types).
* **`SystemPublish {health: SystemHealth, reactors: Vec<ReactorEntry>}`**
  (decision Q3; phase B adds `full` and `events`, see the phase B
  tables).
* **`Loaded`, `CommitReport`, `LoadedCheckpoint`**: today's, from
  `storage/db/reactor.rs`, moved to `chibio-store-read`. `Loaded.last_seq`
  is the highest `seq` the datastore has seen for the device, committed or
  not.
* **`ForcedCommit {device, folder, records, checkpoint, run_config:
  Option<RunConfig>, now: EpochMs}`**: the forced points (join, resume,
  leave, a clean shutdown). The answer comes after the commit. Phase B:
  gone; a checkpoint with `commit` at `run`, `stop`, the wedge restart
  and shutdown instead, nothing waits (see the phase B tables).
* **`RunConfig {first_start, scripts: Vec<ScriptRow {name, path,
  sha256}>}`** (in `ForcedCommit` at the join and in `Loaded`): names,
  paths in the experiment's copy and hashes only, never script text. In
  phase A the datastore refuses a run configuration whose path and hash
  are not in the database's `scripts` table. In phase B the datalogger
  gets it as `run/config/<script>` keys, looks nothing up and stores
  them as it comes; the paths and hashes come
  from the manager, which takes them from the `scripts` table when it
  builds the `join`.
* **`ListenRequest {devices: Option<Vec<DeviceId>>, after:
  BTreeMap<DeviceId, u64>, state: bool}`**.
* **Stream items**, an enum:
  - `Start {incarnation, devices: Vec<DeviceStart {device, first_seq_held,
    last_seq, committed_seq, connected, covered}>}`;
  - `State {device, StatePublish}`;
  - `System(SystemPublish)`;
  - `Records {device, records}`;
  - `Committed {device, committed_seq}`;
  - `Connection {device, connected}`;
  - `Gone {device}` (phase A only).

**`seq` with gaps** (collector proposal §3.3). `Record.seq` is strictly
increasing per device and stream, and may have gaps. A gap is marked by a
`records_lost` event:
* `source` = `datastore`;
* its own `seq` is the first missing one;
* `data` = `{from, to, reason}`.

Duplicates are dropped with a log line.

Phase B: the reactor numbers nothing; `seq` is the datalogger's, given
on receipt, without gaps from the sender; no duplicate or gap
detection; `records_lost` comes from the reactor (events it dropped,
with the count) or from the datalogger after its restart (without a
count). See the phase B tables.

## Manager (`chibio-manager`, today's `chibio-rpc` renamed; phase B)

`chibio-manager` serves the HAL, reactor and remaining supervisor calls
above over tarpc/JSON on
`control.json.sock`, `hal.json.sock` and `reactors.json.sock`. On
`reactors.json.sock` every method takes the device as a first argument.
Every generated tarpc method takes the caller's absolute deadline
(`CLOCK_MONOTONIC` ns) as an extra argument.

The manager adds its own queries. System-wide and per-experiment
settings are kept apart (user, 2026-12-15):

| Method | Content |
|---|---|
| `sysconfig() -> SysConfig` | `{data_root, library_root, library: Vec<LibraryEntry>}`: system-wide only |
| `scripts() -> Vec<{path, name, info: ScriptInfo or error}>` | the library's scripts, parsed on every call (an in-process cache by modification time at most) |
| `experiment_scripts(experiment, include_sources) -> Vec<{path, sha256, info, source: Option<String>}>` | an experiment's scripts as stored in its database at creation; with `include_sources`, each copy's text from the experiment's `scripts/` folder, checked against its hash: a mismatch adds a warning comment line at the top (tarpc only, no size limit) |
| `experiment_config(experiment) -> ExperimentConfig` | `{folder, database, scripts_dir, scripts: Vec<{path, sha256}>}`: the experiment's copy of the library |
| `experiment_state(experiment) -> ExperimentState` | read from the database with `chibio-store-read`, by the manager itself |

Also the experiment lifecycle and the data calls of 6.6 (`experiments`,
`create_experiment`, `end_experiment`, `cleanup`, `history` paged,
`records`, `watch_next`, `query`, …); WP0b gives them ids and types.

Its own cq listener (`manager.sock`) takes one method from the supervisor:

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| — | `reactor_presence(device, present \| gone)` | OneWay (handed to the tokio runtime) | — | — | supervisor; id in WP0b |

A notice carries no process number. The supervisor sends it at every
start, restart and end of a reactor process and retries about once a
second while the send fails, coalesced to the newest state per device.
The manager answers it by asking the reactor's `lifecycle_state` (6.4),
so a repeated notice is harmless.

## Lock audit of the `Inline` methods

Audit of 2026-12-15 (WP0): every lock each candidate takes, and whether
anyone holds that lock across I/O, a compile, a script run or a wait.

| Method | Verdict | Locks |
|---|---|---|
| HAL `info`, `devices` | Inline | the state mutex (`ops.rs:67`, `lib.rs:893`) |
| HAL `health` | Inline | the state mutex, executor state and heartbeat, watchdog, bus tracking or sim world: each taken briefly, on its own |
| HAL `acquire` | Inline | the state mutex; under it the executor's queue lock (`request_pass` only queues) and a `Signal` |
| HAL `fault_list`, `sim_snapshot`, `sim_set_od` | Inline | the state mutex, the sim world lock (released before the sim's simulated hangs and latencies); `sim_set_od` runs a bounded physics step |
| reactor `ping` | Inline | none |
| reactor `variables` | Inline | the store's read lock |
| reactor `manual_keepalive` | Inline | `manual` and the store. Expiring a session holds `manual` across the release and its hooks, which take only leaf locks |
| supervisor `time_status` | **lane `api`** | `trust` is held across setting the clock and a file write (`supervisor.rs:984-1030`) |
| supervisor `list_reactors`, `current_experiment` | **lane `api`** | `current` is held across file and SQLite I/O (`supervisor.rs:840-845`, 1279-1284, 1393-1400, 1422-1427, 1440-1444) |

**The two long-held locks underneath:**
* **The HAL's state mutex** is never held across a backend call, a sleep
  or a wait. Every `sb.*` call, `all_off`, bus recovery, the watchdog pin,
  the scan's sleep and every `OneShot` wait run after the guard is
  dropped. Locks nested under it are leaves.
* **The reactor's store lock** is never held across a script run or I/O.
  Writes drop the guard before the hooks run; a script's run applies its
  writes after the run.

**Caveat: logging under locks.** Both the HAL and the reactor log through
`tracing` while holding locks: under the HAL's state mutex (`acquire`,
faults, lease expiry, scan routing), and under the reactor's `timers`.
The subscriber writes to stderr synchronously, so a stalled journald
stalls those threads. Today it stalls the executors and the blocking pool;
here it would also stall the dispatcher. The fix is the non-blocking
logging writer the priorities report proposes. It goes into WP1/WP3 as a
`tracing` writer that drops lines when its buffer is full, and counts
them.

**Possible later, as todos:** each would let these become `Inline`.
* `set_variable`, `manual_set` and `release_manual` take only leaf locks
  (the event path of `set_variable` excepted: it waits for `host.inner`).
* The supervisor's `trust` and `current` could publish snapshots, written
  after each write under a separate lock.
