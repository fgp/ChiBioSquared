# Method tables of the command queue

> These are the tables of phase A (signed off 2026-12-15), with notes
> where phase B changes them. Phase B (docs/proposal-rpc-redesign.md 7.4,
> decided 2026-12-15 and revised after its review the same day): the
> datastore becomes `chibio-datalogger` and runs no queries, the RPC
> server takes over the experiment lifecycle and all client queries, and
> the supervisor keeps process management, the reactors' joins (lane
> `join`) and the clock trust. WP0b writes the phase B tables, for the
> user's sign-off before phase B code; where a note here and 7.4 differ,
> 7.4 wins.

The contract of every service on the command queue (cq): command ids,
classes, kinds and deadline groups. Written for WP0 of
[proposal-rpc-redesign.md](proposal-rpc-redesign.md) (section 11) and
signed off with it (user, 2026-12-15). The macro of WP2 takes these tables
as they are. A change here is a contract change.

## Columns

* **Id:** the `command` field of the header. Unique per service, never
  reused within one build. Ids have gaps on purpose: removed methods leave
  their number free.
* **Class** (design §5.4):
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
* **Seq:** the request carries the per-lease sequence number (design 12.1).

`Inline` handlers take only leaf locks, make no cq call and wait for
nothing. The lock audit of every `Inline` method is in the last section.

## HAL (`hal.sock`, `hal.ext.sock`)

Today's `HalService`, unchanged in content. There are no lanes: everything
is `Inline` or `Deferred` (design §5.4, "Why the HAL needs no lane").

| Id | Method | Class | Kind | Deadline | Seq |
|---|---|---|---|---|---|
| 1 | `devices() -> Vec<ReactorInfo>` | Inline | read | DEFAULT | |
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
  phase B from the join message, since the reactor links no SQLite (7.4).
  A missing or altered
  file refuses the join (`Script` error), and a resume with one does not
  run (the error is in `status`). `validate_config` needs a current
  experiment (`NoExperiment`). `ReactorStatus.run_config` carries the
  same names and paths.
* **Deadlines that stay with the callee.** `join` and `join_experiment`
  keep their own deadline check while they wait for the lifecycle lock
  (`life_by`). They don't run if the deadline passed while they waited,
  as today.
* **Phase B.** `join`, `join_experiment` and `leave_experiment` become
  one `join(JoinMessage)` and a `leave`, called only by the supervisor's
  `join` lane. The message carries the experiment, a generation, the
  scripts (names, paths, hashes, which to activate at a first start) and,
  for a resume, the checkpoint and last `seq` (7.4).
* **Fixed later.** The lane assignment of `status` and `script_state` is
  until `Host::start` no longer holds `host.inner` across a compile
  (docs/todos.md).

## Supervisor (`control.sock`, `control.ext.sock`)

Today's `SupervisorService` without `experiment_history`, with `library`
as paths and `script_info`. Lanes: `api`, `experiment`; in phase B `api`
and `join` (7.4).

| Id | Method | Class | Kind | Deadline | Phase B |
|---|---|---|---|---|---|
| 1 | `list_reactors() -> Vec<ReactorEntry>` | Lane(api) | read | DEFAULT | stays; also carries the `instance_id` and the joins held per device |
| 2 | `rescan() -> ScanResult` | Lane(api) | always | SCAN | stays |
| 3 | `health() -> SystemHealth` | Lane(api) | read | DEFAULT | stays |
| 4 | `restart_reactor(device) -> ()` | Lane(api) | always | DEFAULT | stays |
| 5 | `time_status() -> TimeStatus` | Lane(api) | read | DEFAULT | stays |
| 6 | `confirm_time(now) -> TimeStatus` | Lane(api) | always | DEFAULT | stays |
| 7 | `set_reactor_name(device, name) -> ()` | Lane(api) | always | DEFAULT | RPC server |
| 10 | `create_experiment(request) -> ExperimentInfo` | Lane(experiment) | always | DEFAULT | RPC server |
| 11 | `current_experiment() -> Option<ExperimentInfo>` | Lane(api) | read | DEFAULT | RPC server |
| 12 | `list_experiments() -> Vec<ExperimentInfo>` | Lane(api) | read | DEFAULT | RPC server |
| 13 | `end_experiment() -> ExperimentInfo` | Lane(experiment) | always | LONG | RPC server |
| 14 | `set_experiment_notes(experiment, notes) -> ExperimentInfo` | Lane(api) | always | DEFAULT | RPC server |
| 15 | `delete_experiment(experiment) -> ()` | Lane(experiment) | always | DEFAULT | RPC server |
| 16 | `experiment_state(experiment) -> ExperimentState` | Lane(api) | read | DEFAULT | RPC server |
| 17 | `export_csv(request) -> ExportResult` | Lane(experiment) | always | LONG | RPC server |
| 20 | `reset_fault(device) -> ()` | Lane(api) | always | SCAN | stays |
| 21 | `reset_heater_lock(device) -> ()` | Lane(api) | always | DEFAULT | stays |
| 30 | `library() -> Vec<LibraryEntry>` | Lane(api) | read | DEFAULT | goes (`sysconfig`) |
| 31 | `script_info(path) -> ScriptInfo` | Lane(api) | read | DEFAULT | goes (RPC server `scripts`, `experiment_scripts`) |
| — | `join(JoinMessage) -> JoinOutcome`, `leave(device, experiment, generation) -> ()` | Lane(join) | always | LONG / STOP | new, from the RPC server (7.4); ids in WP0b |

Removed (ids free): `experiment_history`.

**New types.**
* `LibraryEntry {path, name, mtime}`: the library's system scripts first,
  then the user's, as paths under the library root.
* `ScriptInfo`: today's `LibraryScript` without `path` and `name` (title,
  description, standard, needs, owns, exports, error).

**Scripts of an experiment** (user, 2026-12-15). `create_experiment`
(the RPC server's in phase B) copies the whole library into `<experiment>/scripts/` (paths kept, files
and directories synced) and records each file's path, SHA-256 and
declarations (`ScriptInfo` as JSON, or the load error) in the new
database, before the database is renamed into place. `library` and
`script_info` still list the library itself. `experiment_state` names a
reactor's scripts by `ExperimentScript {name, title, description, path,
sha256, file, runs, variables, state}`: `file` is the absolute path of the
copy; the text is not in the answer.

## Datastore (`datastore.sock`, `datastore.ext.sock`)

New (design §6, collector proposal §3). One lane, `store`. The committer is
the datastore's own thread, not a lane. In phase B: renamed
`chibio-datalogger`; it runs no queries, so `open` goes (the reactor gets
its checkpoint and last `seq` in its join message); `publish_system` and
the `System` item go (the RPC server asks the supervisor);
`open_experiment` and `close_experiment` come from the RPC server; a
`commit` while it is stopping is refused at once (7.4).

| Id | Method | Class | Kind | Deadline | Caller |
|---|---|---|---|---|---|
| 1 | `health() -> DatastoreHealth` | Inline | read | DEFAULT | supervisor |
| 2 | `append(AppendBatch)` | OneWay | — | — | reactor |
| 3 | `publish(StatePublish)` | OneWay | — | — | reactor |
| 4 | `publish_system(SystemPublish)` | OneWay | — | — | supervisor (phase A only) |
| 10 | `open(device, folder) -> Loaded` | Lane(store) | always | STOP | reactor (phase A only) |
| 11 | `commit(ForcedCommit) -> CommitReport` | Lane(store) | always | STOP | reactor |
| 12 | `open_experiment(folder) -> ()` | Lane(store) | always | DEFAULT | supervisor (phase B: RPC server) |
| 13 | `close_experiment(folder) -> ()` | Lane(store) | always | LONG | supervisor (phase B: RPC server) |
| 20 | `listen(ListenRequest)`, then stream items | Listen | read | — | web, chibioctl (phase B: the RPC server only) |

**Types** (in `chibio-store-read`, beside `RunConfig`, `CheckpointData`
and `SegmentInfo`, which they use):

* **`AppendBatch {device, folder, records: Vec<Record>, checkpoint:
  Option<CheckpointData>}`**: records in `seq` order. The checkpoint's
  `last_record_seq` is the last record the reactor produced before it.
  The datastore keeps the batch in memory until the next commit.
* **`StatePublish {device, version, full: bool, variables: Vec<VarEntry>
  (changed only, or all if full), status: Option<ReactorStatus>,
  script_states: Vec<(String, Map)>}`**: latest value wins. `full` after a
  (re)connect.
* **`SystemPublish {health: SystemHealth, reactors: Vec<ReactorEntry>}`**
  (decision Q3).
* **`Loaded`, `CommitReport`, `LoadedCheckpoint`**: today's, from
  `storage/db/reactor.rs`, moved to `chibio-store-read`. `Loaded.last_seq`
  is the highest `seq` the datastore has seen for the device, committed or
  not.
* **`ForcedCommit {device, folder, records, checkpoint, run_config:
  Option<RunConfig>, now: EpochMs}`**: the forced points (join, resume,
  leave; in phase A also a clean shutdown, in phase B not: the reactor's
  last message is then an `append` with its final checkpoint, 7.4). The
  answer comes after the commit.
* **`RunConfig {first_start, scripts: Vec<ScriptRow {name, path,
  sha256}>}`** (in `ForcedCommit` at the join and in `Loaded`): names,
  paths in the experiment's copy and hashes only, never script text. In
  phase A the datastore refuses a run configuration whose path and hash
  are not in the database's `scripts` table. In phase B the datalogger
  looks nothing up and stores it as it comes; the paths and hashes come
  from the RPC server, which takes them from the `scripts` table when it
  builds the join.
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
  - `Gone {device}`.

**`seq` with gaps** (collector proposal §3.3). `Record.seq` is strictly
increasing per device and stream, and may have gaps. A gap is marked by a
`records_lost` event:
* `source` = `datastore`;
* its own `seq` is the first missing one;
* `data` = `{from, to, reason}`.

Duplicates are dropped with a log line.

## RPC server (`chibio-rpc`; phase B)

`chibio-rpc` serves the HAL, reactor and remaining supervisor calls
above over tarpc/JSON on
`control.json.sock`, `hal.json.sock` and `reactors.json.sock`. On
`reactors.json.sock` every method takes the device as a first argument.
Every generated tarpc method takes the caller's absolute deadline
(`CLOCK_MONOTONIC` ns) as an extra argument.

The RPC server adds its own queries. System-wide and per-experiment
settings are kept apart (user, 2026-12-15):

| Method | Content |
|---|---|
| `sysconfig() -> SysConfig` | `{data_root, library_root, library: Vec<LibraryEntry>}`: system-wide only |
| `scripts() -> Vec<{path, name, info: ScriptInfo or error}>` | the library's scripts, parsed on every call (an in-process cache by modification time at most) |
| `experiment_scripts(experiment, include_sources) -> Vec<{path, sha256, info, source: Option<String>}>` | an experiment's scripts as stored in its database at creation; with `include_sources`, each copy's text from the experiment's `scripts/` folder, checked against its hash: a mismatch adds a warning comment line at the top (tarpc only, no size limit) |
| `experiment_config(experiment) -> ExperimentConfig` | `{folder, database, scripts_dir, scripts: Vec<{path, sha256}>}`: the experiment's copy of the library |
| `experiment_state(experiment) -> ExperimentState` | read from the database with `chibio-store-read`, by the RPC server itself |

Also the experiment lifecycle and the data calls of 7.4 (`experiments`,
`create_experiment`, `end_experiment`, `cleanup`, `history` paged,
`records`, `watch_next`, `query`, …); WP0b gives them ids and types.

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
