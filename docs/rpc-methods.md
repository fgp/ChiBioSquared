# Method tables of the command queue

The contract of every service on the command queue and of the manager's
tarpc API ([design.md](design.md) 3). The tables in
`crates/chibio-cq/src/services/mod.rs` and
`crates/chibio-manager/src/api.rs` are generated from the same lists
and must agree with them.

## Columns

* **Id:** the `command` field of the header. Unique per service, never
  reused within one build. Ids have gaps on purpose: removed methods leave
  their number free.
* **Class** ([design.md](design.md) 3.2):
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
* **Deadline:** the default group of the caller's deadline (design.md 3.3).
  Callers may override it.
* **Seq:** the request carries the per-lease sequence number (hal.md 2.10).
* **Phases** (reactor only): the reactor phases in which a method is
  accepted (8).
* **Caller:** who calls the method.

`Inline` handlers take only leaf locks, make no cq call and wait for
nothing. The lock audit of the `Inline` methods is in the last section.

## Tables

Refusals use the existing `ControlError` variants: a wrong phase, or an
experiment or generation that doesn't match, is `InvalidState`; a script
missing or altered at a `join` is `Script`; a stopping datalogger is
`Unavailable`. A request refused as `stale` (HAL) comes back to the
caller as `Timeout`.

### HAL (`hal.sock`, `hal.ext.sock`)

There are no lanes: everything is `Inline` or `Deferred`. Callers: on `hal.sock` the reactors and the
supervisor (`health` with `LIVENESS`, the `reset_*` it passes through);
on `hal.ext.sock` the manager's forwarding (not `health`) and
`chibio-hal-client`.

| Id | Method | Class | Kind | Deadline | Seq |
|---|---|---|---|---|---|
| 1 | `devices() -> Vec<DeviceSummary>` | Inline | read | DEFAULT | |
| 2 | `scan() -> Vec<DeviceSummary>` | Deferred(hal-maint) | mutate | SCAN | |
| 3 | `health() -> HalHealth` | Inline | read | LIVENESS | |
| 4 | `hal_info() -> HalInfo` | Inline | read | DEFAULT | |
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
| 40 | `sim_set_od(device, od) -> ()` | Inline (sim state only) | mutate | DEFAULT | |
| 41 | `fault_inject(spec) -> FaultId` | Deferred(hal-maint) | mutate | DEFAULT | |
| 42 | `fault_clear(id) -> u32` | Deferred(hal-maint) | mutate | DEFAULT | |
| 43 | `fault_list() -> Vec<ActiveFault>` | Inline | read | DEFAULT | |
| 44 | `sim_snapshot(device) -> SimSnapshot` | Inline | read | DEFAULT | |

Notes:

* **`health() -> HalHealth`** (id 3, Inline, read,
  LIVENESS): the supervisor's only, its liveness poll of the HAL and the
  source of the `hal/…` keys it publishes (design.md 6.10). Content: `healthy`, bus
  state with `last_error`, watchdog state with `stopped_reason`, the
  counters (mux resets, transient errors, failed bursts, kicks), and per
  slot (slot and executor merged) the content with its `detail` and
  `stuck`, with `current_op`, `busy_for` and `queue_len` only while
  stuck. One reply, about 0.6 KB. No `SafetyConfig`, version,
  backend, `started_at` or `uptime`.
* **`hal_info() -> HalInfo`** (id 4, Inline, read, DEFAULT): `{backend,
  version, started_at, safety: SafetyConfig}`, about 500 B; static. The
  reactors read `started_at` (a HAL restart) and the `SafetyConfig`
  from it; the manager forwards it.
* **`devices() -> Vec<DeviceSummary>`** (id 1) and **`scan()`** return a
  `DeviceSummary` per slot (device, slot, state, LED version; about
  0.5 KB for 8 slots); the live detail (leases, outputs, pumps, pulses,
  heater lock, counters) only in `info(device)`.
* **Message size**: `wait_events` fills its reply with as many
  completions as fit one message, by an upper bound of each one's
  encoded size (`ActionCompletion::size_bound`), at least one if one is
  pending; the rest come with the next call, at once (it continues after
  the last `seq`). A completion that wouldn't fit a reply on its own is
  dropped with an error log (it can't happen: a completion has no free
  text). At most 16 active faults (`fault_inject`); every text cut to
  `MAX_EVENT_TEXT` where it is made.
* **The per-lease sequence number** (hal.md 2.10) on the four `Seq` rows
  (`set_outputs`, `run_pump`, `pulse`, `stop_pumps`): the HAL keeps the
  highest number applied per lease and refuses a lower one with
  `refused: stale`, without applying it; the number is forgotten with
  the lease. A switch-off (`set_outputs` with all levels 0, `run_pump`
  with duration 0, `stop_pumps`, and `release`, which carries no number)
  is applied whatever its number and raises the highest number applied
  to the larger of the two, so an older "on" that arrives after it is
  still refused. `pulse` is a switch-on and is checked. `seq` 0 means no
  number: never refused, and it doesn't change the highest number
  applied.
* **The lease-holder check** ([hal.md](hal.md) 2.10): every holder of a
  lease sends its output requests from serialised senders with one
  counter. The reactors' adapters do (`StepLock`; one `HalClient` per
  process, whose clones share the counters); `chibio-hal-client` sends
  one call at a time. The manager's ordinary and urgent connections are
  not ordered against each other (design.md 3.2), so it forwards outside clients'
  output requests (`set_outputs`, `run_pump`, `pulse`, `stop_pumps` on
  `hal.json.sock`) with `seq` 0 (never refused, nothing checked).
  `chibioctl hal` sends none of them (its only output command, `all-off`,
  carries no number).

### Reactor (`reactor-<id>.sock`, `reactor-<id>.ext.sock`)

Lanes: `api`, `lifecycle`, `measure`. Phases (8): `idle` (no
experiment, manual control), `loaded` (joined, scripts compiled, nothing
runs, no output driven), `running`.

| Id | Method | Class | Kind | Deadline | Phases | Caller |
|---|---|---|---|---|---|---|
| 1 | `ping() -> PingInfo` | Inline | read | LIVENESS (supervisor) / DEFAULT | all | supervisor; manager (forwarded) |
| 4 | `lifecycle_state() -> LifecycleState` | Inline | read | DEFAULT | all | manager |
| 10 | `set_value(key, value: PlainValue) -> PlainValue` | Lane(api) | always | DEFAULT | `idle`, `running` (`loaded`: `InvalidState`; `run` restores the values) | manager (forwarded) |
| 11 | `manual_set(session, name, value) -> Value` | Lane(api) | mutate | DEFAULT | `idle`; `running` (only resources no active script owns); `loaded`: `InvalidState` | manager (forwarded) |
| 12 | `release_manual(session, resource) -> ()` | Lane(api) | always | DEFAULT | all (a no-op where nothing is held) | manager (forwarded, urgent) |
| 13 | `manual_keepalive(session) -> Vec<String>` | Inline | always | DEFAULT | all (empty where nothing is held) | manager (forwarded, urgent) |
| 20 | `join(request: JoinRequest) -> ()` | Lane(lifecycle) | always | DEFAULT | `idle` | manager |
| 31 | `add_script(experiment, generation, script: ScriptRow) -> ()` | Lane(lifecycle) | always | DEFAULT | `running` (also paused) | manager (its `add_script`) |
| 22 | `activate_script(name) -> ()` | Lane(lifecycle) | always | DEFAULT | `running` | manager (forwarded) |
| 23 | `deactivate_script(name) -> ()` | Lane(lifecycle) | always | STOP | `running` | manager (forwarded, urgent) |
| 24 | `deactivate_all() -> ()` | Lane(lifecycle) | always | STOP | `running`; `idle`, `loaded`: a no-op `Ok` | manager (forwarded, urgent) |
| 27 | `resume(chunk: ResumeChunk) -> ()` | Lane(lifecycle) | always | DEFAULT | `loaded` | manager |
| 28 | `run(request: RunRequest) -> ()` | Lane(lifecycle) | always | STOP | `loaded` | manager |
| 29 | `stop(experiment: String, generation: u64) -> ()` | Lane(lifecycle) | always | STOP | all (`idle`: `Ok`, nothing to do) | manager |
| 30 | `measure(request: MeasureRequest) -> MeasureResult` | Lane(measure) | always | MEASURE | `idle`, `running` (`loaded`: `InvalidState`) | manager (forwarded) |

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
  `status/`. On success: `loaded`. It keeps its own deadline check while
  it waits for the lifecycle lock. `activate` is used only at a first
  start; a resume takes the active set from its chunks. A `join` takes
  about 170 B per script; a set too large for one message fails at the
  manager when it encodes the call (no count or size check beforehand).
* **`add_script`**, only while `running` (also paused) in the named run
  (design.md 7.4): reads the file from the experiment's copy and checks
  its SHA-256 as `join` does, checks the running set plus this script as
  `join` does (`Script` or `InvalidArgument`; nothing changes), compiles
  it, declares its controller variables and adds it switched off; the other scripts go
  on. Then `run/config/<name>`, a `script_added` event and a commit
  checkpoint with `sync`. It keeps its own deadline check while it waits
  for the lifecycle lock. Not forwarded: clients use the manager's
  `add_script`.
* **`resume`**, only in `loaded`: stores one chunk. The reactor applies
  nothing before `run`.
* **`run`**, only in `loaded`: refused, staying `loaded`, unless every
  index from 0 to `chunks - 1` arrived exactly once (the manager then
  sends `stop` and starts over). `chunks = 0` is a first start, anything
  else a resume; what the reactor sends and restores is in design.md 6.3.
  Both end with a commit checkpoint (with `sync` at a first start).
  `run` neither waits for nor depends on the datalogger; the manager
  confirms the join with a `flush` after it (design.md 7.10).
* **`stop`**, from any phase, in this order: every script deactivated
  (`experiment_end`) and its thread shut down, manual sessions ended, leases released (outputs off); its last
  values and events sent, then a checkpoint with `commit` and `sync`
  (not waited for; the manager `flush`es after the `stop`s of an end);
  only then the run state removed (`run/experiment`,
  `run/generation`, …); `idle`.
* **`lifecycle_state`** is `Inline`: it reads a snapshot kept under a
  leaf lock, never the lifecycle lock (held across a compile).
* **`var/<variable>/meta.record`** (design.md 7.14) is the user's override
  of a variable's `record`: a key of the reactor's state like any other, so
  it is committed, comes back in the resume chunks and is covered by `run`'s
  completeness check. `set_value` takes a bool for it, and refuses `false`
  where the variable's script declares `record: true` (`InvalidArgument`: a
  declaration is never taken away), an unknown field (`InvalidArgument`) and
  a variable the reactor does not have (`NotFound`). A key with `/meta.` in
  it never carries metadata of its own and is never itself qualified, and
  the datalogger never writes one as a history row.
* **`set_value(key, value)`** sets any key, ignoring direction and owner
  (a debugging aid), except the actuator variables (`Raw`, `RawConfig`,
  `hw.*`: `InvalidArgument`, use `manual_set`, with session and dead-man
  switch; the heater is refused there), keys no writer stands behind
  (`status/…`: `NotFound`), and the `run/` keys other than
  `run/timer/<script>/<handler>` and `run/last_run/<script>/<handler>`
  (`InvalidArgument`): the run context, `run/joined` and
  the active set are the reactor's own and change only through the
  lifecycle (`run`, `stop`, `activate_script`, …).
* **Resume chunks** (the manager's split, design.md 7.10): each `ResumeChunk`
  encodes below `MAX_MESSAGE` with its header and holds at least one
  entry. The chunks are plain slices of the device's `state` rows
  (`var/`, `script/`, `run/`; never `status/`), in key order, split only
  between entries.

### Supervisor (`control.sock`, `control.ext.sock`)

One lane, `api`, plus one sender thread (not a lane): `sup-presence`,
which sends the presence notices to the manager (7). The system state
goes to the datalogger directly from the supervisor's threads. Nobody polls it:
its health and reactor list are keyed state in the stream (`hal/…`,
`system/…`); the manager forwards only the calls below.

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 2 | `rescan() -> Vec<DeviceSummary>` | Lane(api) | always | SCAN | manager (forwarded) |
| 4 | `restart_reactor(device) -> ()` | Lane(api) | always | DEFAULT | manager (forwarded; at `end_experiment` for a failing `stop`) |
| 5 | `time_status() -> TimeStatus` | Lane(api) | read | DEFAULT | manager (forwarded; at `create_experiment`) |
| 6 | `confirm_time(now) -> TimeStatus` | Lane(api) | always | DEFAULT | manager (forwarded; at `create_experiment` with `confirm_time` while the clock is untrusted) |
| 20 | `reset_fault(device) -> ()` | Lane(api) | always | SCAN | manager (forwarded) |
| 21 | `reset_heater_lock(device) -> ()` | Lane(api) | always | DEFAULT | manager (forwarded) |
| 40 | `presence_ping() -> ()` | OneWay | — | — | manager, at its start, repeated each second until sent |

* **`presence_ping`**: the supervisor re-sends the presence of every
  reactor it runs, once, with the usual retry.
* **The system state.** The supervisor sends the datalogger
  `value(ValueBatch)` without a device and without checkpoints, one-way
  and non-blocking, as keyed entries (design.md 6.10): `hal/…` from its liveness
  poll of the HAL's `health`, `system/…` its own (processes, reactors,
  clock trust). States are sent when they change, counters
  (`hal/counters`) at most every 10 s, everything after a new
  connection, in slices. It sends no events (a process death in the
  experiment's records is a todo, docs/todos.md). Each publishing
  thread sends directly, non-blocking, on its own connection
  (`supervisor/<thread>`), every entry with its write version, with no
  lock; there is no sender or connect thread. When a thread's
  connection is down, its next send reconnects and sends its own keys
  blocking, like a reactor's thread; the thread that watches the
  processes sends the whole system state, woken by `cq-dispatch` when
  its connection closes (design.md 6.10). Only that
  thread waits; otherwise the supervisor never waits on the datalogger.

### Datalogger (`datalogger.sock`, `datalogger.ext.sock`)

One lane, `store`; the
committer and the shutdown writer are its own threads. The semantics of
the data stream are in [design.md](design.md) 6.10 and 7.3–7.8.

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `health() -> DataloggerLiveness` | Inline | read | DEFAULT | supervisor (long timeout, design.md 3.3) |
| 2 | `event(EventBatch)` | OneWay | — | — | reactor (event records, each marked immediate or transactional by the call site: transactional is only a successful handler run's own state change (today: a script switching itself off with `deactivate()`), which waits for its connection's next checkpoint; all others immediate, design.md 7.6) |
| 3 | `value(ValueBatch)` | OneWay | — | — | reactor; supervisor (system state, no device) |
| 5 | `checkpoint(commit: bool, sync: bool)` | OneWay | — | — | reactor, each thread for its own connection (`commit` at `run`, `stop`, the restart for a wedged script and shutdown; `sync`, which implies `commit`, at a first start's `run` and at `stop`) |
| 12 | `open_experiment(folder) -> ()` | Lane(store) | always | DEFAULT | manager (idempotent) |
| 13 | `close_experiment(folder) -> ()` | Lane(store) | always | LONG | manager (commits, runs a `TRUNCATE` WAL checkpoint, closes; a `TRUNCATE` that finds a reader is logged, not an error) |
| 14 | `flush() -> ()` | Deferred (a barrier on `cq-dispatch`, then the committer) | always | LONG | manager, before it reads a resume state and after the `stop`s of an end |
| 20 | `listen(ListenRequest)`, then stream items | Listen | read | — | manager only (`datalogger.ext.sock`) |

* **One connection per sending thread.** Each of a reactor's sending
  threads (scripts, coordinator, lanes `api` and `lifecycle`) has its
  own connection for its `event`, `value` and `checkpoint`, named in
  the hello (`reactor-<device>/<thread>-<n>`, numbered per OS thread,
  the coordinator's `reactor-<device>/coordinator`, with the process's
  `instance_id`); the three methods carry no device. The supervisor's
  connections (`supervisor/<thread>`) are the device-less system
  sender. Live sends are non-blocking, with no lock and no sender or
  connect thread. When a thread's connection is down, its next send
  reconnects and sends, blocking, its full state (its keys and kept
  removals; every thread's is the whole keyed view
  as last seen, and `cq-dispatch` wakes the coordinator on
  `EPOLLRDHUP`), then a `records_lost` event if it dropped events, its
  own update, its queued events and a checkpoint; a live send's `EAGAIN` loses the send
  and closes that connection (design.md 6.10). Each
  connection's messages are processed in order, with no order between
  connections: the newest version wins per key, `checkpoint` covers
  its own connection, and a device's consistent state combines its
  connections' last checkpoints; a commit checkpoint first reads the
  device's other connections to their current end (those the
  dispatcher hasn't accepted yet included; never a connection that is
  being read already, which reaches its own checkpoint first). The
  datalogger never stops reading its senders (a full queue drops and
  counts events and history rows, design.md 7.3). A batch splits
  between any two entries or events, below `MAX_MESSAGE`.
* **`health`** answers only `DataloggerLiveness {incarnation, healthy}`
  (about 50 B); the datalogger's health data are `datalogger/…` keys in
  its stream (`experiment`, `last_commit`, `alert/<kind>`,
  `device/<device>`).
* **`flush`** is a barrier (design.md 7.7): the ext dispatcher posts it to
  `cq-dispatch`, which first accepts the connections waiting on the
  listener, then reads each sender's connection (a just-connected one
  too, before its hello has been seen) to its current end with a bounded
  amount of work per connection, puts the barrier into
  each device's held queue as a marker and queues a commit. The answer
  comes when every item read before the barrier is applied and
  committed (for a device holding behind a commit checkpoint: after its
  marker comes out of the held queue). If that commit fails (a failed
  commit is never tried again), the flush fails with `Unavailable`,
  also when its marker waits behind the failed commit. It answers just
  OK. A device without its coordinator's checkpoint since its state
  started over (the datalogger's start, a restarted reactor) has nothing
  written; `flush` never waits for a checkpoint.
* **`ListenRequest {devices: Option<Vec<DeviceId>>, after:
  BTreeMap<DeviceId, u64>}`**. Every stream carries the state snapshot
  (design.md 7.7).
* **Stream items**, each below `MAX_MESSAGE`, in the order of design.md 7.7:
  - `Reset`, first on every stream;
  - `Start {incarnation}`, then one `DeviceStart {device,
    first_seq_held, last_seq, committed_seq, connected, covered}` per
    device;
  - `Values`: a device (none for the system state) and a `ValueBatch`,
    split between entries; a device's are the entries a checkpoint
    changed in its consistent state, sent just before that checkpoint;
  - `Events`: a device (none for the device-less `system` records:
    today only the datalogger's own `records_lost`) and stored `Record`s,
    each with the datalogger's `seq`, experiment time and slot, split
    between events;
  - `Checkpoint {device, seq, t_exp, commit, sync}`: `seq` the
    highest given to the device before it;
  - `History {device, seq, t_exp, t_real, slot, var, value}`: one history
    value. On the command queue only experiment time travels: `t_real`
    (also of a `Record`) is always `None` there; the manager fills it in
    from the experiment's time base before it hands an item out
    (design.md 8.4);
  - `Committed {device, committed_seq}`;
  - `Connection {device, connected}`: connected means the device's state
    starts over (the datalogger's start, a restarted reactor); not
    connected, none of its connections is open.

### Manager

#### Its cq listener (`manager.sock`)

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `reactor_presence(notice: PresenceNotice)` | OneWay (handed to the tokio runtime) | — | — | supervisor (`sup-presence`) |
| 2 | `ping() -> PingInfo` | Inline | read | LIVENESS (long timeout, design.md 3.3) | supervisor |

The supervisor sends a notice at every start, restart and end of a
reactor process and retries about once a second while the send fails,
coalesced to the newest state per device. The manager answers it by
asking the reactor's `lifecycle_state` and acting on it (design.md 7.10), so a
repeated notice is harmless; one sequence per device at a time, a failed
step retried with a back-off of 1 s doubling to 60 s (no cap on
attempts), shown in the device's join status. At a `Gone` notice it
drops the device's live state.

#### Its tarpc API to clients

tarpc/JSON, no ids. Every method takes the caller's absolute deadline
(`CLOCK_BOOTTIME` ns) as an extra argument; the default group is given
below. `experiment: Option<String>` is a folder name, `None` the current
experiment. A method that needs a current experiment and finds none
answers `NoExperiment`.

**Forwarded** (one generic function per service, tarpc to cq;
switch-offs and the reactor's stops on the urgent lane, design.md 3.2; a `read` or
`mutate` request whose deadline has passed is not forwarded, `always` and
`safety` requests are forwarded even late):

* `hal.json.sock`: every HAL method but `health` (the supervisor's
  only), signatures and deadlines as in the HAL table; `hal_info`
  included. Output requests go out with `seq` 0 (hal.md 2.10).
* `reactors.json.sock`, the device as first argument: `ping`,
  `set_value`, `manual_set`, `release_manual` (urgent),
  `manual_keepalive` (urgent), `activate_script`,
  `deactivate_script` (urgent), `deactivate_all` (urgent),
  `measure`. **Not exposed:** `join`, `resume`, `run`, `stop`,
  `lifecycle_state`; only the manager drives a reactor's lifecycle. The
  phase is not streamed; the manager knows it from driving the lifecycle
  and shows its join status (14).
* `control.json.sock`: the supervisor's `rescan`, `restart_reactor`,
  `time_status`, `confirm_time`, `reset_fault`, `reset_heater_lock`.
  Clients read health and the reactor list with `state(None, prefix)`
  and `watch_next`, like any state.

A request whose encoding exceeds the command queue's body limit is
refused with `InvalidArgument`. No client path needs a reply over the
limit: a reactor's status and variables are read from the manager's
`state`, never from the reactor.

**Lifecycle** (`control.json.sock`):

| Method | Deadline | Meaning |
|---|---|---|
| `create_experiment(request: CreateExperiment) -> ExperimentInfo` | LONG | create in the order of design.md 7.12: folder with database, copy of the library parsed, `members`; rename; pointer; `open_experiment` (if it fails, the create fails with `Unavailable` and the pointer is cleared again: the folder stays half-created, for `delete_experiment`); answers then. The joins run in the background per device, their errors in the reactor's status and the device's join status. `ExperimentActive` if one is current; the clock must be trusted (the first row of the time base is anchored at the creation): if it is not and the request has `confirm_time`, the clock is set to it and confirmed first (the supervisor's `confirm_time`); `ClockUnconfirmed` if it is still not trusted |
| `end_experiment() -> ExperimentInfo` | LONG | end in the order of design.md 7.12: "ending" mark; `stop` to every member and every other present reactor (a failing one gets `restart_reactor` and comes back `idle`; one that can't be stopped or restarted is logged, its next join sequence stops it; the end goes on either way); `flush` (sent again each second while `Unavailable`, up to the deadline; still failing: the error, and the experiment is half-ended); end written; `close_experiment`; pointer cleared |
| `add_device(member: MemberSpec) -> ()` | DEFAULT | adds a device to the current experiment, at any time: a new `members` row, then the join as for a late device. A device that is already a member is refused (`InvalidState`). There is no leave: a device stays a member until the end |
| `add_script(device, script: ScriptSpec) -> ()` | DEFAULT | adds a script of the current experiment's copy of the library to a member's running reactor, switched off (design.md 7.4): `InvalidState` unless the experiment is current and not ending, the device a member and its reactor running this experiment with a join the manager confirmed; `NotFound` for a path not in the experiment's `scripts` table; then the reactor's `add_script` with the recorded hash (its refusals passed on). `members` is not changed. There is no removal |
| `delete_experiment(experiment: String) -> ()` | DEFAULT | deletes a past experiment's folder (also a half-created one); refused for the current one. A half-ended experiment is finished by `end_experiment` again |
| `set_notes(experiment: Option<String>, notes: String) -> ExperimentInfo` | DEFAULT | replaces the notes |
| `set_name(device, name: Option<String>) -> ()` | DEFAULT | names a reactor in the current experiment |
| `set_variable_meta(name: VarName, field: String, value: Value) -> Vec<DeviceId>` | DEFAULT | overrides one metadata field of a variable of the current experiment (design.md 7.14; `field` is `record` for now). Sends `set_value` of `var/<name>/meta.<field>` to every running member that has the variable and answers with those that took it — a reactor that refuses is **not** an error, and an empty list means every one of them refused (what a declared `record: true` does). `InvalidArgument` if no reactor has the variable at all. The reactor is the authority: the manager does not pre-judge a refusal |
| `set_default(name: VarName, value: Option<Value>) -> ()` | DEFAULT | sets (`Some`) or removes (`None`, always accepted) the system default of a script setting (design.md 7.13) in `<root>/state/defaults.json` (temporary file, fsync, rename, fsync of the directory). `InvalidArgument` (nothing changes) unless some library script of that name declares the variable as `input` or `bidirectional` and the value fits every such declaration as a write would (type, `choices`, range, set-point cap). Running reactors are not affected; each reactor's next first start gets it |

**Queries** (`control.json.sock`):

| Method | Deadline | Meaning |
|---|---|---|
| `sysconfig() -> SysConfig` | DEFAULT | `{data_root, library_root, system_library_root, library: Vec<LibraryEntry>}`, system-wide only |
| `get_default(name: VarName) -> Option<Value>` | DEFAULT | the system default of a script setting (design.md 7.13), if one is set |
| `scripts() -> Vec<LibraryScript>` | DEFAULT | the library's scripts `{path, name, info: ScriptInfo or error}`, parsed on every call (an in-process cache by modification time at most) |
| `experiment_scripts(experiment: Option<String>, include_sources: bool) -> Vec<ExperimentScriptFile>` | DEFAULT | `{path, sha256, info, source: Option<String>}` as stored at creation; sources from the copy, a warning comment line on top on a hash mismatch |
| `experiment_config(experiment: Option<String>) -> ExperimentConfig` | DEFAULT | `{folder, database, scripts_dir, scripts: Vec<{path, sha256}>}` |
| `validate_config(experiment: Option<String>, config: RunConfig) -> ConfigCheck` | DEFAULT | checks a set of scripts for one reactor with `chibio-script`: against the library (`None`, the set-up page before creation) or the experiment's copy with its hashes; errors (none chosen, attached twice, missing or altered file, load error, unmet `needs`) and warnings (two scripts own one resource). No reactor involved |
| `experiments() -> Vec<ExperimentEntry>` | DEFAULT | every experiment, each marked `complete`, `current`, `half_created` or `half_ended` |
| `experiment(experiment: String) -> ExperimentInfo` | DEFAULT | one experiment |
| `current_experiment() -> Option<ExperimentInfo>` | DEFAULT | from the pointer |
| `experiment_state(experiment: Option<String>) -> ExperimentState` | DEFAULT | members, their scripts and stored state, read from the `state` table with `chibio-store-read` |
| `state(device: Option<DeviceId>, prefix: String) -> Vec<Entry>` | DEFAULT | a consistent snapshot of the device's keys under `prefix` (`var/`, `script/<script>/`, `""` for all), metadata included; with `None` the system state, health included (`hal/`, `system/`, `datalogger/`); from the manager's live state (6.6); `Unavailable` while the datalogger is down |
| `history(device, experiment: Option<String>, query: HistoryQuery, page: Option<HistoryCursor>) -> HistoryPage` | DEFAULT | downsampled series, one page per call (below) |
| `records(device, experiment: Option<String>, query: RecordQuery) -> RecordPage` | DEFAULT | raw records, committed and in the manager's window, at most 1000 |
| `export(request: ExportRequest) -> ExportResult` | LONG | CSV files per device under `<experiment>/export/` |
| `export_page(experiment: String, device: DeviceId, page: Option<ExportCursor>) -> ExportPage` | DEFAULT | one page (≤ 2000 rows) of a device's CSV file, written nowhere; the web UI streams the pages into its `data.zip` with the scripts that `experiment_scripts` hands out (design.md 7.9) |
| `watch_next(cursor: WatchCursor, filter: Vec<WatchFilter>, max_wait: Duration) -> WatchReply` | `max_wait` + EVENT_WAIT_MARGIN | live data, a long poll (below) |
| `logs(query: LogQuery, max_wait: Duration) -> LogPage` | `max_wait` + EVENT_WAIT_MARGIN | a page of the systemd journal, newer pages as a long poll (below) |
| `query(experiment: Option<String>, sql: String, params: Vec<JSON>) -> QueryResult` | LONG | the expert SQL interface on the given experiment's database, the current one by default; runs as given, read-write, no safeguards (design.md 7.11) |

* **`history` paging.** A page holds at most `HISTORY_PAGE_POINTS`
  (5000) points summed over its series, cut along
  the bucket grid in time order: every page of one query uses the bucket
  grid and `last_seq` of its first page, so the pages join without
  overlap and `watch_next` continues after that `last_seq`.
* **`watch_next`** (design.md 7.8). The window holds one `State` item per
  checkpoint (the entries it changed, removed keys without a value; the
  checkpoint's `seq` and time). `filter` is a set of `WatchFilter
  {device, prefix}`, empty for everything: `State` items are cut to the
  entries under a prefix of their device; `Records`, `History`,
  `Committed` and `Connection` pass for a device in the filter;
  `System`, `Presence`, `Datalogger` and `Records` without a device
  always pass. A fresh cursor
  first gets the consistent state under the filter, metadata included.
  `max_wait` is at most 10 s; an empty poll answers with no items and
  the same cursor before the deadline. A cursor whose counter is older
  than the window, or with another epoch (new at the manager's start and
  at every `Reset` from the datalogger), gets `Reload` with each
  device's committed `seq`. Long polls count against the in-flight
  limits. While its subscription is broken the manager puts
  `Datalogger {up: false}` into the window.
* **`logs`** (`chibio-api/src/logs.rs`). The manager runs `journalctl
  -o json` (`--journalctl`, env `CHIBIO_JOURNALCTL`, for a fake one
  without a journal) on the request's own task, the pipe read
  asynchronously, and kills it when the page is done. `LogQuery {scope,
  process, device, script, max_priority, text, cursor, since_us,
  direction, limit}`: `scope` `chibiosq` (default: matches
  `_SYSTEMD_UNIT=chibiosq.service` and `chibiosq-web.service`) or `all`
  (the whole journal, kernel included); `process` matches
  `SYSLOG_IDENTIFIER`, or `_SYSTEMD_UNIT` if it ends in `.service` (a
  unit outside the scope gives an empty page); `device` `DEVICE`, `script`
  `SCRIPT`; `max_priority` 0–7 (`--priority=0..N`); `text` a
  case-insensitive substring of `MESSAGE`, filtered by the manager.
  `direction` `older` (default) goes back from `cursor` (excluded), else
  from the newest entry; `newer` goes forward after `cursor`, else from
  `since_us`, else from now, and with `max_wait` > 0 (at most 10 s) waits
  for entries (`journalctl --follow`; after the first one, 200 ms more
  for others). `limit` 1–1000 (default 200). A page stops at `limit`,
  128 KiB of entries (at least one), 20 000 entries read or 2 s (going
  newer: the wait). `LogPage {entries, older, newer, now_us}`: entries
  oldest first, each `{time_us, priority, process, unit, device, script,
  message, fields}` (`process`: `SYSLOG_IDENTIFIER`, else the unit, else
  `_COMM`; `message` cut to 4 KiB; `fields`: up to 16 other non-`_`
  fields, values cut to 256 bytes; a missing field is `null`/empty, as
  in the plain lines of today's stdout logging); `older` the cursor to
  page back from (`None`: the start of the journal), `newer` the cursor
  to follow from (`None`: nothing read; follow with `since_us` =
  `now_us`). The cursors are the read's, so a text filter that matched
  nothing still moves on. No journal (`journalctl` missing):
  `Unavailable`.
* **Offline mode** (`chibio-manager --data-root DIR --offline <command>
  [JSON_ARGS]`, design.md 7.11): `export`, `query`, `experiments`,
  `experiment_state`, `history` and `records`, with the same code, all
  read-only besides `query`. The arguments are one JSON object with the
  method's parameter names (`{"device": …, "query": …}`); the answer is
  printed as JSON, an error goes to stderr with exit code 1. Without the
  live window, `history` and `records` read the database only. Refused
  while the manager's lock file is held (the stack runs). `chibioctl
  --offline` runs it (found next to `chibioctl`).

### Experiment database

* **`members`**: per chosen device, its first start's scripts (name,
  path, SHA-256) and which to activate. No leave: a member stays one
  until the end.
* **The "ending" mark**: the column `ending` of `experiment`, written
  first by `end_experiment`.
* **`clean_stop`**: the datalogger's clean-stop mark (design.md 7.7), written when
  it stopped after every reactor's last messages were written, removed
  when it opens the experiment again.
* **`state (dev, key, value, meta)`** and **`state_commits (dev, seq,
  t_exp)`** (design.md 7.5); an index on
  `sample_values (dev, var, seq)`.
* **`time_base (segment, exp, boot, real, boot_id)`**: the experiment's
  time base, one row per boot (design.md 8.1); `records` and
  `state_commits` hold experiment time only (no wall or monotonic
  stamps, no boot ID, no tentative flag).
* **`system` records**: device-less records (source `system`, no
  reactor; today only the datalogger's own `records_lost`), committed
  while the experiment is open.

### Key types

* `JoinRequest {experiment: ExperimentRef, generation: u64, scripts:
  Vec<ScriptRow {name, path, sha256}>, activate: Vec<String>,
  time_offset_s: f64, segment: u32}`: `generation` is random per join;
  `time_offset_s` (`exp - boot`) and `segment` are those of the current
  boot's row of the experiment's time base: the reactor's experiment time
  is `CLOCK_BOOTTIME` (s) plus the offset (design.md 8.1).
* `ResumeChunk {experiment: String, generation: u64, index: u32,
  entries: Vec<Entry>}`: a plain slice of the stored entries.
* `RunRequest {experiment: String, generation: u64, chunks: u32}`: `0`
  is a first start.
* `LifecycleState {phase: Idle | Loaded | Running, experiment:
  Option<String>, generation: Option<u64>}`: the answer of
  `lifecycle_state` only, not streamed; the `status/` keys carry no
  phase, experiment or join flag.
* Limits (`chibio_api::limits`): `MAX_MESSAGE` 4 KiB, header
  included; `MAX_EVENT_TEXT` 1 KiB (every free text, cut where made);
  the byte caps `MAX_UNSENT_EVENT_BYTES` (per sending thread, 256 KiB)
  and `MAX_HELD_BYTES` (the datalogger's whole queue of held and
  uncommitted items, 4 MiB; when full it drops and counts new events
  and history rows and keeps reading, design.md 7.3); `CHECKPOINT_DELAY`,
  the longest time from a change to its checkpoint (about 1 s). Messages
  are small by design; there are no bounds per key, value or list and
  no worst-case sizes. What doesn't fit 4 KiB fails where it is encoded:
  a call gets a local `TooLarge` error (`NotDelivered`), a one-way
  message (a data-stream entry or event) is dropped with a warning, and
  a reply that doesn't fit drops the connection (logged; the caller sees
  a lost connection). Lists that really exceed 4 KiB are split: a
  reactor's state to the datalogger, resume chunks, `wait_events`, the
  manager's history and records pages.
* `Entry {key: String, value: Option<Value>, version: u64, meta:
  Option<Meta>}`: one kind of entry. `version` is the sender's store
  write version (one counter per process, removals included); the
  datalogger keeps the highest per key. Keys (design.md 6.10): `var/<name>`, `script/<script>/<field>`,
  `run/…` (`run/experiment`, `run/generation`, `run/slot`,
  `run/active/<script>`, `run/timer/<script>/<id>`,
  `run/last_run/<script>/<handler>`, `run/config/<script>`), `status/…`. `value: None` removes the key.
  `Value` is any plain data (scalar, array, map), passed through
  unchanged; consumers that need scalars check.
* `Meta {type, owner, role, direction, unit, description, record: bool,
  kind: Input {persist: bool} | Output {persist: bool} | Persist | State |
  Run | Status}`, plus a declared variable's display fields (label,
  group, plot, min, max, step, precision, choices, advanced, overview,
  `controlled_by`): in the first set after a new connection and when it changes.
  An input's `persist: false` resets it after a restart of the reactor
  process (controlscripts.md 2.1).
  No value of its own.
  `record` only selects the `var/` keys that get history rows.
* `ValueBatch {entries: Vec<Entry>}` (method `value`): changed entries
  only; after a new connection all of them, in slices, split between any
  two entries. No device. From the supervisor: the system state.
* `EventBatch {records: Vec<EventRecord>}` (method `event`): event
  records in the order made, split between events. `EventRecord {source,
  event, data}`, without device, `seq` or times; the datalogger adds the
  device (from the connection), `seq`, `t_exp` and `slot`, giving the
  stored `Record`. `records_lost` (source `reactor` or `datalogger`):
  `data` = `{count: Option<u64>, from, to}` (experiment times if known).
* `checkpoint(commit: bool, sync: bool)`, its only arguments, for the
  connection it is sent on: `commit` asks the datalogger to commit the
  device's consistent state now, `sync` (implies
  `commit`) also to force it to flash; nothing answers.
* `PresenceNotice {device: DeviceId, presence: Present | Gone}`: no
  process number.
* `HalHealth` (paged by slot), `HalInfo {backend, version, started_at,
  safety}`, `DeviceSummary` (device, slot, state, LED version): see the
  HAL.
* `CreateExperiment {name, confirm_time, default_config, members:
  Vec<MemberSpec {device, scripts: Vec<ScriptSpec>, activate:
  Vec<String>}>}`: the manager adds the hashes from the experiment's
  `scripts` table. `confirm_time` (the web UI sends the browser's time)
  is used only while the clock is untrusted: the supervisor sets the
  clock to it first.
* **Both times in replies**: every time the manager hands out carries
  experiment time and real time (`None` where it can't be translated):
  `data::Record {t_exp, t_real}`, `RangePoint {t_exp, t_real, …}`,
  `VariableUpdate {t_exp, t_real, …}`, `ScriptTime {t_exp, t_real}`,
  `ReactorSavedState {saved_at_exp, saved_at}`, `StateItem {t_exp,
  t_real, …}`, and the watch's records and history rows.
* `ExperimentEntry {info: ExperimentInfo, condition: Complete | Current
  | HalfCreated | HalfEnded}`.
* `HistoryCursor {from_t_exp, to_t_exp, max_points, last_seq: u64,
  bucket: u32}` (opaque to clients: the first page's grid and
  `last_seq`, the datalogger's number, and the next page's first
  bucket);
  `HistoryPage {range: HistoryRange, next: Option<HistoryCursor>}`.
* `WatchFilter {device: DeviceId, prefix: String}`.
* `WatchCursor {epoch: u64, counter: u64, seqs: BTreeMap<DeviceId,
  u64>}`: a fresh cursor has `epoch` 0 and the client's per-device
  `seq`s (the datalogger's numbers).
* `WatchReply`: `Items {items: Vec<WatchItem>, cursor: WatchCursor}` or
  `Reload {committed: BTreeMap<DeviceId, u64>}`. `WatchItem` is
  `State {device, seq, t_exp, t_real, full, entries}` (one per
  checkpoint; `full` for the whole state under the filter),
  `Records {device: Option<DeviceId>, records}` (event records; without
  a device the device-less `system` records), `History {device, rows}` (history
  values), `Committed`, `Connection` (as the datalogger's stream items),
  `System {full, entries}` (the device-less `Values`: `hal/`, `system/`,
  `datalogger/` and the manager's own `manager/` keys), `Presence
  {device, presence: Present | Gone}` (from the notices) and
  `Datalogger {up}`.
* `QueryResult {columns: Vec<String>, rows: Vec<Vec<JSON>>}`.
