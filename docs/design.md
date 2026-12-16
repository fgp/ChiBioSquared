# ChiBioSquared — software design

ChiBioSquared is the control software of the Chi.Bio bioreactor platform: a
rewrite in Rust of the original Python program (`app.py`, described in
[legacy-architecture.md](legacy-architecture.md)). This document explains
how the software is built: the components, what each is responsible for, how
they communicate, how they behave when something fails, and why it was
designed this way.

Related documents:

| Document | Content |
|---|---|
| [hal.md](hal.md) | the hardware abstraction layer: interface, safety mechanisms, faults |
| [controlscripts.md](controlscripts.md) | the scripting API and how to write a control script |
| [usermanual.md](usermanual.md) | the web interface, `chibioctl`, setup notes |
| [DEVELOPMENT.md](DEVELOPMENT.md) | building, testing, deploying |
| [FAULT-TEST-PLAN.md](FAULT-TEST-PLAN.md) | the corner-case and fault-injection tests |
| [debugging/](debugging/README.md) | tracing the I2C bus on the device |
| [openissues.md](openissues.md), [todos.md](todos.md) | known problems, planned work |
| [looseends.md](looseends.md) | background from the development that fits nowhere else |
| [research/FORK-ROBUSTNESS.md](research/FORK-ROBUSTNESS.md) | how forks of the legacy software handled failing reactors |

---

## 1. Overview

### 1.1 Purpose

A Chi.Bio controller (a BeagleBone Black) drives up to eight reactors. Each
reactor has a heater, a stirrer, four peristaltic pumps, LEDs, a UV LED, a
650 nm laser, a spectrometer and three thermometers. The software

* keeps cultures at a temperature and an optical density (turbidostat,
  chemostat and other programs), for days without attendance;
* records the measurements;
* lets a user set up, watch and steer experiments from a browser or a
  command line.

### 1.2 The device and its constraints

| Fact | Consequence for the design |
|---|---|
| One ARMv7 core (AM335x, 1 GHz), 483 MB RAM, no swap | Threads block, they do not poll. Processes are small (a few MB each). Timeouts are generous: a slow component is normal, see "Communication" |
| Debian 10, glibc 2.28 | Binaries are static musl builds, cross-compiled; nothing is compiled on the device |
| All reactors hang on **one** I2C bus (`/dev/i2c-2`) behind a multiplexer; a slot is a multiplexer channel `M0`…`M7` | Exactly one process (the HAL) may use the bus |
| The reactors are powered only while a watchdog pin (GPIO P8_11) is toggled | The process that toggles it is the last line of defence: when it stops, every reactor loses power within about 2 s, and (inferred) the multiplexer with them. The heaters' 12 V stays on ([hal.md](hal.md), section 1.2) |
| No usable real-time clock: after a boot the wall clock is wrong until NTP syncs | Wall time is untrusted until confirmed; nothing waits for it. See "Time" |
| Storage is eMMC flash | Few, batched writes. See "Experiments and data" |
| Real hardware with a heater and pumps, running unattended | Safety limits are enforced in the lowest layer, independent of the control code. See "Safety" |

### 1.3 Goals

| Goal | Mechanism |
|---|---|
| The web UI is separate from experiment control | The web service is a separate, stateless process. It holds no hardware and no experiment state, and can be restarted at any time |
| Robust to failures | Every reactor and every control loop is its own fault domain. The HAL bounds every output in time (leases, TTLs). Experiment state is committed regularly and resumed after any restart |
| No fragile locking around the hardware | One process owns the bus. Inside it, one serial executor per slot and a bus lock that covers one transfer burst |
| Control loops are easy to change | Control loops are scripts (Rhai), attached per reactor. They own actuators, export variables and react to events. Rust provides the HAL, the runtime and the safety |
| Testable without hardware | The hardware sits behind traits. A simulator with a physics model, a fake I2C bus and a deterministic virtual clock replace it in tests |

Not goals: authentication (the device is assumed to be on a trusted
network), several independent experiments at once, and compatibility with
the data or the HTTP interface of the legacy software.

### 1.4 The components at a glance

```mermaid
flowchart TB
    browser["Browser: web app"]
    ctl["chibioctl"]
    subgraph bbb["Controller"]
        web["chibio-web"]
        sup["chibio-supervisor"]
        ra["chibio-reactor, device A"]
        rb["chibio-reactor, device B"]
        hal["chibio-hal"]
        db[("experiment.sqlite")]
        st[("state: current experiment, time confirmation")]
    end
    hw["I2C multiplexer and reactors, watchdog pin"]

    browser -- "HTTP and SSE, port 5000 (configurable)" --> web
    web -- "control.sock" --> sup
    web -- "reactor-ID.sock" --> ra
    web -- "reactor-ID.sock" --> rb
    ctl -- "control.sock, reactor-ID.sock, hal.sock" --> sup
    sup -- "spawns, monitors" --> hal
    sup -- "spawns, monitors" --> ra
    sup -- "spawns, monitors" --> rb
    sup -- "hal.sock" --> hal
    ra -- "hal.sock" --> hal
    rb -- "hal.sock" --> hal
    ra -- "control.sock: clock trust" --> sup
    hal -- "I2C, GPIO" --> hw
    ra -- "own rows" --> db
    rb -- "own rows" --> db
    sup -- "experiment row, durability" --> db
    sup --> st
```

All arrows between processes are RPC calls over Unix sockets, from the
caller to the callee. There is no shared memory and no server push between
processes. `chibioctl` talks to all three kinds of server; the diagram shows
one arrow for it.

---

## 2. Components and responsibilities

### 2.1 Processes

| Process | Started by | Count | Responsibility |
|---|---|---|---|
| `chibio-supervisor` | systemd (`chibiosq.service`) | 1 | Starts, monitors and restarts the HAL and the reactor processes. Owns the experiment as a whole (create, end, names, notes, export) and the clock trust state. Serves `ControlService`. Does no hardware work |
| `chibio-hal` | supervisor | 1 | The only process that touches I2C and GPIO. Offers coarse, atomic operations per reactor. Enforces leases, TTLs, the thermal interlock and the actuator envelope. Detects faults per reactor. Toggles the watchdog. Holds no control loops |
| `chibio-reactor --device <id>` | supervisor | one per connected reactor | One reactor's control: the variable store, the adapters that keep the hardware at the desired values, the script runtime, recording and checkpoints. Serves `ReactorControl` |
| `chibio-web` | systemd (`chibiosq-web.service`) | 1 | HTTP API and static files of the web app. Forwards requests as RPC calls, polls for the live stream, keeps manual-control sessions alive. No business logic, no data |
| `chibioctl` | the user | on demand | Command-line client of the manager; runs scripts on the built-in simulator (`script test`, through `chibio-script-test`); offline reads and export (through `chibio-manager --offline`) |
| browser | the user | any number | The web app: displays what the backend exports, sends commands |

### 2.2 Crates

| Crate | Kind | Content | Uses |
|---|---|---|---|
| `chibio-clock` | lib | `Clock` trait, `SystemClock`, `VirtualClock`, `Signal`, `MonoTime`, `EpochMs` | — |
| `chibio-api` | lib | The contracts: identifiers, HAL types and traits (`Controller`, `Reactor`, `HalAdmin`), `Backend`/`SlotBackend`, `SafetyConfig`, variable types, `ReactorControl`, `ControlService`, record and checkpoint types, `ClockTrust`. No implementations | clock |
| `chibio-manager` | lib + bin | the manager: the outside clients' tarpc services (`control.json.sock`, `hal.json.sock`, `reactors.json.sock`), generated from the command queue's tables and forwarded over `CqMux`; its own script calls; the generated async and blocking tarpc clients (docs/proposal-rpc-redesign.md 6) | api, cq, script, store-read |
| `chibio-hal-core` | lib | The HAL logic, generic over a backend: routing by device, executors, leases and TTLs, interlock, envelope, fault model, scan, watchdog gating | api, clock |
| `chibio-sim` | lib | Simulator backend: physics (growth, dilution, optics, heat) and fault injection | api, clock |
| `chibio-hal` | bin `chibio-hal` (+ `chibio-hal-client`, `chibio-hal-diag`) | Real backend: Linux I2C and GPIO, chip drivers, bus with retries, hardware lock; the HAL server (command queue); a fake bus for tests | hal-core, sim, cq |
| `chibio-store-read` | lib | Read-only access to experiment databases: records, clock corrections, checkpoints, downsampled history | api, clock |
| `chibio-script` | lib | The Rhai engine and the loader of a script's top level: the script API, declarations, `inspect`, the configuration checks (`check_config`), the script library (roots, system scripts), the standard variables' metadata. No runtime, no tokio, no SQLite | api, clock |
| `chibio-control` | lib + bin `chibio-reactor` | `store` (variables), `adapters`, `runtime` (running scripts: handlers, timers, threads), `coordinator` (lifecycle, recording, `ReactorControl`), `storage` (database writer, CSV export) | api, clock, rpc, store-read, script |
| `chibio-supervisor` | bin | Child processes, `ControlService`, clock trust | rpc, control (storage), script (library) |
| `chibio-web` | bin | axum HTTP server, `/api/v2`, live stream, embedded frontend | api, rpc |
| `chibioctl` | bin | CLI | rpc, control, hal-core, sim |
| `chibio-testkit` | lib + bins, for tests only | Scenarios with fault injection, in process or against the real binaries, and invariant checks; the device fault campaign (`chibio-fault-campaign`) | control, hal-core, rpc, sim |

Outside `crates/`: `scripts/std/` (the standard control scripts),
`web/` (the browser app), `deploy/` (build and deploy scripts, systemd
units), `tools/validation/` (measurements on the device), `tests/fixtures/`
(reference data recorded from the legacy program).

`chibio-api` is the contract between the components. The HAL traits have
three implementations: `HalCore` (in process, over the real backend or the
simulator), the RPC client (`chibio_rpc::client::HalClient`), and fakes in
tests. Code above the HAL is written against the traits and does not know
which one it has.

### 2.3 Who owns what

| Concern | Owner | Others |
|---|---|---|
| I2C bus, GPIO, watchdog pin | `chibio-hal` | nobody else opens the devices; a file lock (`/tmp/chibio-hw.lock`) and a check for a running legacy program guard against a second user |
| Limits on outputs (heater cut-off, duty and level caps, longest pump run, TTLs) | `chibio-hal` (`SafetyConfig`, from its configuration file) | the reactor process reads it from the HAL's `health` and derives the ranges of the raw variables from it. The set-point cap is hard-coded |
| Which slot a device is in | `chibio-hal` (scan) | everybody else addresses reactors by device ID |
| Who may drive an actuator now | the reactor's variable store (owner per resource) | mirrored into HAL leases by the adapters; the HAL enforces the lease |
| Desired values of actuators, sensor values, script variables | the reactor's variable store | scripts and API calls read and write through it; the UI shows snapshots |
| Control algorithms | the scripts of a reactor | the runtime only schedules them and applies their effects |
| A reactor's records, segments, checkpoints, run configuration | that reactor's process (its rows of the experiment database) | readers open the database read-only |
| The experiment's scripts (copy of the library in `scripts/`, with their hashes in the database) | supervisor, at the creation; never changed afterwards | reactors read the files and check the hashes |
| The experiment (name, creation, end, notes, reactor names), the pointer to the current experiment | supervisor | reactor processes read the pointer at start and are told of changes |
| Durability of the database | supervisor (periodic WAL checkpoint) | a reactor does it itself after forced commits and if the supervisor's is missing |
| Clock trust; setting the system clock | supervisor | reactor processes poll it and stamp their records accordingly |
| Child processes | supervisor | systemd only supervises the supervisor and the web service |
| Presentation, user interaction | the browser app | it holds no state the backend does not have, except what the user is typing |
| Manual-control sessions | created by the client (web: one per open page), kept alive by `chibio-web`, enforced by the reactor process | — |

---

## 3. Communication

### 3.1 Services and sockets

| Service | Server | Socket | Trait(s) served |
|---|---|---|---|
| `HalService` | `chibio-hal` | `<dir>/hal.sock` | `Controller`, `Reactor` (per device ID), `HalAdmin` |
| `ReactorService` | `chibio-reactor` | `<dir>/reactor-<device-id>.sock` | `ReactorControl` |
| `SupervisorService` | `chibio-supervisor` | `<dir>/control.sock` | `ControlService` |

The socket directory `<dir>` is the `--socket-dir` argument, else
`$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`. The systemd unit uses
`/run/chibio`, which is also the default of `chibioctl`. The supervisor passes its directory to its children.

A server creates the directory (mode 0700) if it is missing and binds the
socket with mode 0600. If a socket file exists, the server first tries to
connect to it: if that succeeds another instance is running and the server
exits; otherwise the stale file is removed. A reactor process also holds an
exclusive lock file (`reactor-<device-id>.lock`, with its pid inside) for
its whole life, so that there is never more than one process per device.

Who calls whom:

| Caller | Callee | For |
|---|---|---|
| web, chibioctl | supervisor | reactor list (with socket paths), health, rescan, time, experiments, history, export, restart and reset actions |
| web, chibioctl | reactor processes | status, variables, lifecycle, manual control, measurements, records |
| chibioctl | HAL | diagnostics (`chibioctl hal …`, `sim …`) |
| reactor process | HAL | `Reactor` operations for its own device; `health` for the safety configuration |
| reactor process | supervisor | `time_status`, every 2 s (falls back to systemd-timesyncd's flag file when the supervisor does not answer) |
| supervisor | HAL | `health` (liveness), `scan`, `devices`, `force_release`, `reset_fault`, `reset_heater_lock` |
| supervisor | reactor processes | `ping` (liveness), `status`, `join_experiment`, `leave_experiment`, `history` |

The operations of the HAL are described in [hal.md](hal.md), "Interface".
The operations of `ReactorControl` and `ControlService` are documented on
the traits in `crates/chibio-api/src/control.rs`; sections 5 and 6 below
explain what they do.

### 3.2 Transport

> **Redesign in progress** (docs/proposal-rpc-redesign.md). The HAL, the
> reactors and the supervisor are served over the command queue
> (`chibio-cq`, SOCK_SEQPACKET; tables in docs/rpc-methods.md); the reactor
> and the supervisor link no tokio. The outside clients (web, `chibioctl`)
> reach the reactors and the supervisor on their `.ext.sock` sockets
> (`chibio-rpc`'s `CqMux` clients). The tarpc description below still holds
> for the HAL's tarpc front in `chibio-rpc` until WP7.

* [tarpc](https://crates.io/crates/tarpc) (version pinned) over Unix domain
  sockets, length-delimited frames, **JSON** codec. Messages are the serde
  forms of the `chibio-api` types, so captured traffic is readable.
  Durations inside data types are seconds as floats.
* The services are only callable from Rust. Debugging and scripting from a
  shell go through `chibioctl` (`--json` for machine-readable output).
* Each process has one small tokio runtime for RPC (two worker threads).
  Everything else (HAL executors, script threads, the supervisor's child
  management) runs on plain threads.
* **Server side.** Requests on a connection run concurrently, at most 32 in
  flight per connection; a 33rd is rejected (not queued) and the client
  sees `Unavailable` "server busy". Every handler runs its blocking work on
  tokio's blocking pool, never on a runtime worker.
* **Client side.** One connection per (process, server), shared by all
  threads. Two layers: async clients (used by `chibio-web`), and blocking
  facades that implement the `chibio-api` traits (used everywhere else).
  A facade call made from inside a tokio context (an RPC handler calling
  another service) runs on a separate helper runtime, so it never waits for
  the thread it blocks.

How a server treats a request whose deadline has already passed depends on
the kind of operation (`Run` in `crates/chibio-rpc/src/server.rs`):

| Class | Rule | Examples |
|---|---|---|
| Read | not started once its deadline has passed | `status`, `variables`, `info`, `health`, `history`, `measure_spectrum`, `wait_events` |
| Mutate | not started once its deadline has passed; the deadline is passed down so the HAL also drops it from its executor queue. A request that timed out can therefore not act later | HAL `acquire`, `renew`, `set_outputs` with a non-zero level, `run_pump` with a duration, `pulse`, `scan`; reactor `manual_set` |
| Always | always executed | lifecycle and supervisor operations, `set_variable`, `manual_keepalive`, `release_manual` |
| Safety | always executed, on a thread of its own (not the shared blocking pool), so threads parked behind a stuck executor cannot delay it | HAL `release`, `stop_pumps`, `set_outputs` with all levels 0, `run_pump` with duration 0, `all_off`, `all_off_everywhere`, `force_release` |

The rule behind it: **an operation that switches something on must not run
after its caller gave up; an operation that switches something off must
never be dropped.** The reactor process applies the same rule to calls that
wait for its lifecycle lock: `join` and `join_experiment` do nothing if
their deadline passed while they waited; deactivation and
`leave_experiment` always run.

### 3.3 Deadlines

Every call carries a deadline: now plus the default of its group
(`chibio_rpc::deadlines`), unless the caller overrides it.

| Group | Default | Methods |
|---|---|---|
| `DEFAULT` | 30 s | everything not listed below |
| `MEASURE` | 60 s | reactor `measure` |
| `SCAN` | 60 s | HAL `scan`, `reset_fault`, `reprobe_slot`; supervisor `rescan`, `reset_fault` |
| `STOP` | 120 s | reactor `deactivate_script`, `deactivate_all`, `join_experiment`, `leave_experiment` |
| `LONG` | 120 s | supervisor `end_experiment`, `export_csv` |
| long poll | `max_wait` + 10 s (`EVENT_WAIT_MARGIN`) | HAL `wait_events` |
| `LIVENESS` | 10 s | the supervisor's polls of its children |

**Deadlines are not a safety mechanism.** The HAL keeps outputs safe by
itself, whatever a caller does. A deadline only frees a caller from a
component that hangs. It is therefore chosen so that it never fires on a
component that is merely slow (queueing behind other operations, CPU load
on the single core, a slow flash write): a deadline that fires on a working
component makes the outcome of the call unknown and causes repeated work.
A user interface that wants to stay responsive shows a call as pending
instead of shortening its deadline.

Calls that make a nested call use a shorter inner deadline, so that the
outer call reports the inner failure instead of timing out itself:

| Outer call | Inner call | Inner deadline |
|---|---|---|
| supervisor `health` | HAL `health` | 5 s |
| supervisor `create_experiment` | reactor `join_experiment` | 10 s (a slower reactor is told again by the reconciliation poll) |
| reactor's poll of the HAL | `info`, `health` | 3 s (`HAL_POLL_DEADLINE`) |

### 3.4 Errors

Every service method returns `Result<T, E>` with a domain error:
`HalError` for the HAL, `ControlError` for the other two (serialised as
`{"kind": "...", ...}`). A HAL error passes through a reactor process or
the supervisor unchanged as `ControlError::Hal`. The client maps transport
failures into the same enums:

| Condition | Error |
|---|---|
| deadline exceeded | `Timeout` |
| cannot connect; connection broke or closed during the call | `Unavailable` |
| server has 32 requests in flight on the connection (not executed) | `Unavailable` ("server busy") |
| the handler panicked (caught on the server), or the server rejected the request | `Internal` |

`Timeout` and `Unavailable` mean **the outcome is unknown**: the operation
may or may not have happened. Error messages of `ControlError` are written
to be shown to the user as they are ("`thermostat.target` must be between 0
and 65 °C", "`pump1` is controlled by script:chemostat").

### 3.5 Reconnect and retries

* A client connects lazily at the first call and again after any transport
  failure. A connection that the peer closed while the client was idle is
  detected before the next call and replaced, so a restarted server costs
  no failed call. Connecting may take at most 1 s and counts against the
  call's deadline.
* **The RPC layer never retries a call**: operations are not idempotent in
  general. Callers that get `Timeout` or `Unavailable` read the state
  again (`info`, `status`) and decide. The adapters of the reactor process
  do exactly that (section 6.5).

### 3.6 Versioning

All binaries are built from one commit and deployed together. There is no
version negotiation on the wire. `HalHealth`, `PingInfo` and `SystemHealth`
carry the build version; the supervisor logs a warning when a child
reports a different one.

### 3.7 Events

There is no push between processes. State is polled:

* the supervisor polls its children (`ping`, `status`, `health`);
* a reactor process polls the HAL's `info` and `health` and the
  supervisor's `time_status` every 2 s;
* `chibio-web` polls the supervisor and the reactor processes once per
  second and turns the differences into a stream for the browsers
  (section 9).

Two calls are shaped for polling without loss:

* `Reactor::wait_events(after_seq, max_wait)` is a **long poll** on the
  HAL: it returns as soon as the device has completions of timed actions
  (a pump run or light pulse that ended) with a sequence number above
  `after_seq`, or after `max_wait` (at most 30 s) with nothing. The HAL
  keeps the last 1024 completions per device, so a poller that failed just
  polls again with the same `after_seq`. A changed `instance_id` in the
  reply means the HAL restarted and everything was switched off. One
  thread per reactor process uses it (section 6.6).
* `ReactorControl::variable_updates(after_seq, names, limit)` returns the
  values recorded after a record sequence number, from memory. Together
  with `history` (whose reply carries the `last_seq` it includes) a client
  gets every recorded value exactly once.

### 3.8 An interaction end to end

A user changes the temperature set-point in the browser:

```mermaid
sequenceDiagram
    participant B as Browser
    participant W as chibio-web
    participant R as reactor: API and store
    participant S as script thread: thermostat
    participant A as adapter thread
    participant H as chibio-hal

    B->>W: PUT /api/v2/reactors/ID/variables/thermostat.target
    W->>R: set_variable(thermostat.target, 30)
    Note over R: the store checks kind, type, range and set-point cap
    R-->>W: the stored value
    W-->>B: 200, name and value
    Note over S: next run of the control handler
    S->>R: reads thermostat.target and hw.temp.ir
    S->>R: on return: writes hw.heater.duty, a sample is recorded
    R->>A: change hook wakes the adapter thread
    A->>H: set_outputs(lease, HEAT, TTL)
    loop every 10 s while the script is healthy
        A->>H: renew the lease, refresh the heater TTL
    end
    loop every second
        W->>R: status, variables, variable_updates(after_seq)
        W-->>B: SSE: values, updates
    end
```

The write returns as soon as the store has the value. Nothing in this chain
waits for a script: the script sees the new value when it next reads it,
and the hardware follows through the adapter thread.

---

## 4. Reactor identity

A reactor is identified by its **device ID**: the unique ID of its IR
thermometer (read from four registers of the MLX90614, as the legacy
`GetID()` does), a decimal string such as `49163623021729157794`. The
**slot** (`M0`…`M7`) is only where the reactor is plugged in at the moment.

* The HAL finds the device ID in each slot when it scans, and routes every
  operation by device ID to the slot the device is in now. No layer above
  the HAL addresses slots. `ReactorInfo` reports the current slot for
  display and recording.
* Reactor processes, their sockets and their rows in the experiment
  database are keyed by device ID.
* A **readable name** can be given to a reactor per experiment
  (`set_reactor_name`, 1–40 characters). It is used for display and in the
  CSV export; nothing depends on it. Commands of `chibioctl` accept a slot,
  a device ID or a name.
* The current slot is not part of any persistent state. Every record
  carries the slot it was produced on, so the connection history is part of
  the data.
* **Moving a reactor to another slot**, even during an experiment, is not
  an error. The HAL sees it at the next scan, re-initialises the chips
  there and increases the reactor's `boot_epoch`. The reactor process
  records `slot_changed`, re-applies its outputs and carries on.

The reason: experiments last days, and cables get replugged. Data and
control state must follow the vessel, not the socket it happens to be in.

Error cases: the same ID in two slots means a bad ID read; the HAL marks
both `Faulted` until a rescan resolves it. A slot that answers but whose ID
cannot be read is reported as `Unidentified` and gets no reactor process.
A reactor with a replaced IR thermometer is a new device.

---

## 5. Supervisor

The supervisor is the main process of the control stack. It does no
hardware work and holds no control state; it can be restarted while an
experiment runs without disturbing it.

### 5.1 Start-up

1. Delete leftover temporary files in `state/`. Read the pointer to the
   current experiment (`state/current_experiment.json`); if it is missing
   or corrupt, rebuild it by scanning the experiment folders. This happens
   before any reactor process starts, because they read the pointer too.
2. Open and check the current experiment's database and make durable what
   the last run left in its write-ahead log.
3. Determine the clock trust state (see "Time").
4. Serve `ControlService` on `control.sock`.
5. Start the worker threads: they spawn `chibio-hal`, wait until its
   `health` answers, run a `scan`, and spawn one `chibio-reactor` per
   device found.

### 5.2 Child processes

Children run in their own process group, so a Ctrl-C in a terminal reaches
only the supervisor, which then stops them in order.

| Event | Reaction |
|---|---|
| a child exits | respawn after a back-off of 1, 2, 4, … s, at most 60 s (`--max-backoff`); the back-off starts over once a child ran for 60 s |
| before a reactor process is (re)spawned | `force_release` of the device's leases at the HAL, so the outputs of the dead process go off at once instead of at lease expiry |
| a new child does not answer | given up after 120 s (HAL) or 600 s (reactor process: opening a long experiment takes time); then treated as unresponsive |
| a running child fails 6 liveness polls in a row (every 5 s, 10 s deadline each) | SIGTERM, so that a merely slow process can run its shutdown (the HAL switches everything off); SIGKILL if it is still there 30 s later; then respawn |
| the HAL restarted | nothing for the reactor processes: they pause and recover by themselves (section 6.2) |
| `restart_reactor` (user) | SIGTERM, wait up to 30 s, SIGKILL; a new process only once the old one is gone and its lock file is free |

Liveness of a reactor process is decided by `ping`, which is answered from
memory without any lock that a HAL call could hold. `status` is polled too,
but only to learn the run state; its failure does not count.

**Children die with the supervisor** (proposal-rpc-redesign.md, section 7;
WP13a). Each child gets the read end of the supervisor's pipe as fd 3
(`--parent-pipe 3`); when the supervisor dies, every child sees its end of
file and shuts down as on SIGTERM (the HAL switches off first, so the
reactors lose power). A new supervisor ends whatever an earlier one left
behind (outside systemd) and starts every process afresh; there is no
adoption. The systemd unit uses `KillMode=mixed`.

### 5.3 Scanning

The supervisor asks the HAL to scan the slots when the HAL becomes ready,
every 60 s (`--rescan-interval`) and on request (`rescan`; concurrent
requests share one scan). A device seen for the first time gets a reactor
process. A process whose device has disappeared stays alive in
`WaitingForReactor`; a device that moved to another slot keeps its process.

### 5.4 Experiments

An experiment is device-wide: it has a name and a creation time and holds
the data of every reactor that joins it. There is at most one current
experiment.

* **`create_experiment(name, confirm_time, default_config)`** fails with
  `ExperimentActive` if one is current and with `ClockUnconfirmed` if the
  clock is not trusted and no time is given (a given time confirms the
  clock). It creates the folder and the database, writes the pointer, and
  tells every running reactor process (`join_experiment`). The reactors
  are *not* part of the experiment yet: each is added by the user
  (section 6.3). `default_config` is only stored: it is the set of scripts
  the web UI preselects when a reactor is added.
* **`end_experiment`** calls `leave_experiment` on every reactor process
  (each switches its scripts off, writes its final checkpoint and
  releases its outputs). If a reachable reactor fails to leave, the call
  fails and the experiment stays current; an unreachable process is
  skipped. Then the experiment is marked ended, the pointer is removed and
  the write-ahead log is truncated.
* **Reconciliation.** With every status poll the supervisor compares the
  experiment a reactor process reports with the current one and sends
  `join_experiment` or `leave_experiment` if they differ. This covers
  reactor processes that started late, were unreachable during create or
  end, or read the pointer just before it changed. Create and end exclude
  reconciliation while they run.
* **`delete_experiment`** deletes a past experiment's folder for good; it
  refuses the current one. The web UI asks the user to type a sentence first
  (also before `end_experiment`).
* `set_reactor_name`, `set_experiment_notes` (at most 64 KiB; also for
  ended experiments), `export_csv` and `experiment_history` complete the
  experiment part of the service. `experiment_history` forwards to the
  reactor process for the current experiment (it also knows the values not
  yet committed) and reads the database itself otherwise, so a caller need
  not know which applies.

### 5.5 Other duties

* **Clock trust**: see "Time". The supervisor is the only process that
  sets the system clock (`confirm_time`).
* **Durability tick**: every 15 min (`--wal-checkpoint-interval`) the
  supervisor checkpoints the database's write-ahead log, which is the one
  fsync that makes the commits of all processes durable. It logs an error
  when the log stays above 64 MB after that (a reader is holding it up).
  See "Experiments and data".
* **Pass-through** of `reset_fault` and `reset_heater_lock` to the HAL.
* **`health`** assembles the HAL's health, the process states, the
  reactor list, the time status and the current experiment in one reply;
  it is what the web service polls.

### 5.6 Shutdown

On SIGTERM or SIGINT: send SIGTERM to all reactor processes in parallel
and wait up to 45 s for each (they write their final checkpoints; then
SIGKILL); then stop the HAL (up to 30 s: it switches every output off and
stops the watchdog, so the reactors lose power); then make the database
durable and stop serving. systemd allows 120 s for all of it.

---

## 6. Reactor process

A reactor process controls one reactor. It is built around a **variable
store**: scripts and users state what they want by writing variables;
adapters make the hardware follow; sensors and scripts publish what they
measured and computed as variables; the recorder writes the variables
flagged for recording.

```mermaid
flowchart LR
    subgraph api["RPC side"]
        rpc["blocking pool: one thread per request"]
        apihal["api-hal: lifecycle and measurement calls"]
    end
    subgraph ctl["control threads"]
        coord["coordinator: maintenance"]
        adapt["adapters"]
        mon["script-monitor"]
        compl["script-completions"]
        s1["script:thermostat"]
        s2["script:chemostat"]
    end
    store[("variable store")]
    sink[("data sink: records in memory")]
    db[("experiment.sqlite")]
    hal["chibio-hal"]

    rpc --> store
    rpc --> sink
    apihal --> hal
    s1 -- "read, write on return" --> store
    s2 -- "read, write on return" --> store
    s1 -- "measurements" --> hal
    s2 -- "measurements" --> hal
    s1 -- "samples, events" --> sink
    s2 -- "samples, events" --> sink
    store -- "change hook: wake" --> adapt
    adapt -- "leases, outputs, pumps, temperatures" --> hal
    adapt -- "sensor values" --> store
    compl -- "wait_events" --> hal
    mon -. "fails overdue scripts" .-> s1
    coord -- "info, health" --> hal
    coord -- "commit records and checkpoint" --> db
    sink --> coord
```

### 6.1 The coordinator

`Coordinator` (`chibio-control/src/coordinator/`) owns the pieces of one
reactor (store, adapters, script host, data sink) and implements
`ReactorControl`. Its **maintenance thread** does everything periodic:

* polls the HAL's `info` and `health` every 2 s and drives the run state
  from the result (section 6.2);
* polls the clock trust state and applies a clock confirmation;
* expires manual sessions;
* commits the pending records every 60 s, together with a checkpoint when
  the control state changed;
* re-reads the reactor's readable name every 30 s.

API calls are answered by RPC threads:

* **Reads** (`status`, `variables`, `variable_updates`, the recent part of
  `records`) are served from memory under short locks.
* **Writes** to variables go straight to the store and return.
* **Lifecycle calls** (`join`, `activate_script`, `deactivate_script`,
  `deactivate_all`, `join_experiment`, `leave_experiment`) are serialised
  by one lifecycle lock. The maintenance thread only *tries* that lock and
  comes back 50 ms later if it is busy, so it never stalls behind a long
  lifecycle call.
* **No API call waits for a script thread.** Deactivating a script raises
  its stop flag and releases its resources at once; the thread unwinds on
  its own.

### 6.2 Run states

The run state (`RunState` in `chibio-api`) says where the reactor stands
with respect to the current experiment:

```mermaid
stateDiagram-v2
    [*] --> WaitingForReactor
    WaitingForReactor --> Idle: device Ready, not joined
    WaitingForReactor --> Joined: device Ready, resume pending
    Idle --> WaitingForReactor: device not Ready
    Idle --> Joined: join
    Joined --> Paused: device Faulted or Absent, or HAL unreachable
    Paused --> Joined: device Ready again
    Joined --> Idle: experiment ends
    Paused --> WaitingForReactor: experiment ends
```

| State | Meaning |
|---|---|
| `WaitingForReactor {resume_pending}` | The device is not Ready (or the HAL was not reached yet). With `resume_pending`, the reactor had joined the experiment in an earlier process and resumes as soon as the device is Ready |
| `Idle {error}` | Not part of the experiment (or there is none). Manual control and manual measurements only; nothing is recorded. `error` explains a refused resume |
| `Joined` | Part of the experiment: scripts can be switched on and off, handler runs are recorded |
| `Paused {reason}` | Joined, but the device is Faulted or Absent or the HAL is unreachable. Active scripts start no new handler runs; their state and timers are kept. Deactivation still works |

**Pause and resume within a process.** A failed poll of the HAL pauses the
run at once if the connection is refused (the HAL process is gone), and
after three failed polls in a row otherwise (a timeout does not mean the
HAL is gone). When the
device is Ready again the run continues: due handlers run once and see the
gap in `info.dt` and `info.missed`. Experiment time runs through a pause. The
events `device_unavailable` and `device_ready` mark it in the data.

**Re-applying outputs.** Every reactor has a `boot_epoch` at the HAL that
increases whenever its chips were re-initialised (power loss, replug,
fault recovery): all its outputs are then off. The reactor process
compares the epoch at every poll, lease grant and measurement. On a change
the adapters forget what they believe is applied and apply every desired
output again (`outputs_reapplied`). A restarted HAL is detected by its
start time, because its epochs start over.

**Resume after a process restart.** A new reactor process reads the
pointer to the current experiment and opens its rows in the database. If
they hold a run configuration, the reactor had joined: the process loads
its scripts from the experiment's copy (checked against the recorded
hashes: a missing or altered file is an error, below) and the last
checkpoint and waits in
`WaitingForReactor {resume_pending}`. As soon as the device is Ready it
starts the scripts that were active (without their activation checks),
restores their memory, timers and variables, and records `resume`. A
resume never waits for the clock; how the gap is accounted for is
described in "Time". If the checkpoint cannot be used or a script of the copy is missing or
altered, the reactor goes to
`Idle {error}` and raises an alert.

### 6.3 Lifecycle of experiments and scripts

There is no "run start" and "run stop". A reactor **joins** the experiment
once, and from then on its scripts are switched on and off one by one.

**Join** (`join(RunConfig)`; a `RunConfig` is the list of scripts, each a
name and a path in the experiment's copy of the script library, 7.1; never
source text):

1. Preconditions: a current experiment (`NoExperiment`), the device Ready
   (`InvalidState`), a trusted clock (`ClockUnconfirmed`: the first
   timestamp of a run must be right, and a user is present to confirm the
   time), not joined already.
2. The scripts are checked as `validate_config` does: each must load, the
   scripts named in their `needs([...])` must be in the set, names must be
   valid. Two scripts that own the same resource give a warning only: they
   cannot be active at the same time, which is checked at activation.
3. The reactor reads each script from the experiment's `scripts/` and
   checks its SHA-256 against the one the supervisor recorded in the
   database at the creation (read-only). A missing or altered file
   refuses the join (`Script` error). The copy was made when the
   experiment was created, so later edits of the library do not affect
   it.
4. Experiment time starts at 0 for this reactor. A `joined` event, the run
   configuration and the first checkpoint are committed in one
   transaction. A join that fails leaves nothing behind.

After the join every script is **inactive**. There is no leaving before
the experiment ends. `library()` lists the scripts on offer with their
declarations (title, description, exports, owned resources) and
`validate_config` is the dry run of step 2, so a setup page can be built
without attaching anything.

**Scripts** have these states (`ScriptState`):

```mermaid
stateDiagram-v2
    [*] --> Loaded
    Loaded --> Inactive: reactor joins
    Inactive --> Idle: activate
    Idle --> InHandler: a timer or event is due
    InHandler --> Idle: handler returns
    Idle --> Inactive: deactivate
    InHandler --> Inactive: deactivate, or the script deactivates itself
```

A failed run (an error, a limit exceeded) is not a state: the script goes
back to `Idle`, stays active, and its status carries the diagnostic "last
run failed" (`ScriptStatus::last_error`) until its next successful run.

| | Inactive | Active (`Idle`, `InHandler`) |
|---|---|---|
| Thread | none | one |
| Resources (`own([...])`) | not held | held: leases at the HAL |
| Handlers, timers, events | none; events for it are dropped | running |
| Inputs and bidirectional variables | writable through the API | writable through the API |
| `persist` memory, exports with `persist: true` | kept | kept |
| `state` memory, outputs with `persist: false` | at their defaults | live |

* **Activation** (`activate_script`; only in `Joined`): first the script's
  activation check runs, if it declares one (`on(activate, ...)`): a
  read-only handler that may refuse by throwing; the caller gets the
  script's message (`ControlError::Script`). Then the script takes its
  resources: `ResourceBusy` if another active script holds one; a manual
  session yields. Then its timers start, with every `every` handler due at
  once.
* **Deactivation** (`deactivate_script`, `deactivate_all`, or the script's
  own `deactivate()`): the stop flag ends a running handler at its next
  runtime call, pending one-shots and queued events are dropped, the
  resources are released (outputs go to their safe values), `state` is
  reset. It is accepted in every state of a joined reactor, also while
  paused or waiting for the device, where it changes the set of scripts
  that will resume.
* **Failure** is not a deactivation: the run is discarded, the script
  stays active and is invoked again (section 6.6).
* The set of active scripts is part of the checkpoint and is restored on
  resume. Activation and deactivation write `script_activated` /
  `script_deactivated {by: user | self | resume | experiment_end}`
  records.
* **Leaving** (`leave_experiment`, sent by the supervisor when the
  experiment ends): every script is deactivated, the final checkpoint is
  written, the database is made durable and the scripts are unloaded.

Why activation instead of run start/stop: the phases of an experiment need
different controllers at different times (thermostat first, then the OD
calibration, then the growth control), while
experiment time and recording should run through. Manual control stays
possible for every actuator that no active script owns, which is what
filling and cleaning need.

### 6.4 The variable store

One `Store` per reactor process (`chibio-control/src/store/`), shared by
script threads, API threads, the adapters and the recorder.

**Variables.** A variable is named `<namespace>.<name>` (the device's: `hw.<group>.<name>`) and has metadata
(`VarMeta`) and a value (float, int, bool or string):

| Metadata | Meaning |
|---|---|
| `kind` | who may write it, see below |
| `type`, `min`, `max`, `choices` | enforced on every write |
| `default` | initial value, and the value a raw variable returns to when its owner changes |
| `writable` | a user may set it: through the API (inputs, bidirectional variables, events) or in a manual session (raw variables) |
| `record` | included in the sample written after each handler run |
| `persist` | `false`: an output goes back to its default when its script is switched off. A resume restores every other variable, and the outputs of the scripts that were active |
| `role` | `temperature_setpoint` triggers the set-point cap |
| `controlled_by` | the script that owns this variable of another script, if any ([controlscripts.md](controlscripts.md), "Ownership") |
| `owner` | who may write it now: `runtime`, `none`, `script:<name>`, `manual:<session>` |
| `unit`, `label`, `group`, `description`, `advanced`, `step`, `precision`, `plot`, `overview` | presentation: the UI generates its controls, charts and overview from these |

| Kind | Examples | Written by |
|---|---|---|
| `raw` | `hw.heater.duty`, `hw.stir.level`, `hw.pump1.dir`, `hw.led_a.level`, `hw.uv.level`, `hw.laser.level` | the owner of the resource namespace |
| `raw_config` | `hw.led_v.scale` | the owner of the resource namespace |
| `sensor` | `hw.temp.ir`, `hw.temp.internal`, `hw.temp.external` | the runtime |
| `info` | `hw.id`, `hw.slot`, `hw.boot_epoch` | the runtime |
| `input` | `turbidostat.volume` | the API only; read-only for scripts |
| `output` | `od.value` | the declaring script |
| `bidirectional` | `thermostat.target` | the API and every script |
| `event` | `od.calibrate` | the API: writing `true` publishes the event, nothing is stored |

The raw resources, the sensors and the device information are all in the
namespace `hw`; it and the raw resources are fixed (`RAW_RESOURCES`, `RESERVED_NAMESPACES` in `chibio-api`); every
script adds a namespace of its own name. The full list of variables a
script sees is in [controlscripts.md](controlscripts.md), "Device
variables".

**Reads** are snapshots under one short read lock: anyone may read
anything.

**Writes** name the writer (a script, the API, a manual session, or the
runtime) and are checked in this order: the variable exists; the writer is
allowed (kind and ownership); type (an int is accepted for a float and an
integral float for an int; non-finite numbers are rejected); `choices`;
range. A refused write is an error of the contract (`ReadOnly`,
`ResourceBusy`, `TypeMismatch`, `OutOfRange`, …) and changes nothing. The
check and the write happen under one lock, so a script that lost a
resource cannot write to it a moment later.

**Ownership** is per resource namespace (`heater`, `pump1`, …) and
exclusive:

* an active script owns the namespaces it declared with `own([...])`;
* a manual session takes an unowned namespace with its first write to it,
  and yields to a script that is activated; sessions do not take
  namespaces from each other;
* `led_v` (the virtual white LED) mixes into `led_b` and `led_i`, so it
  can only be owned together with them;
* when the owner of a namespace changes, its `raw` variables are reset to
  their defaults (so the hardware goes safe and the next owner starts from
  zero); `raw_config` values stay.

**Set-point cap.** Every variable with the role `temperature_setpoint` has
its range clamped into 0–65 °C, whatever the declaring script says, for
scripts and the API alike. This limit is hard-coded (`MAX_SETPOINT_C`).
The ranges of the raw variables are derived from the HAL's safety
configuration, which the reactor process reads from its `health`.

**Change hooks.** A subscriber is called after every change of a value or
an owner, on the writing thread, after the store lock is released. Hooks
must be quick: the adapters only raise a wake-up signal; the coordinator
records `ownership_changed`.

### 6.5 Adapters

The adapters (`chibio-control/src/adapters/`) connect the store to the
HAL. One adapter thread loops: do what is due, then wait until the next
due time or until a store change wakes it.

**Leases follow ownership.** For every owner that holds raw resources the
adapters hold a lease at the HAL (holder `<device-id>/<owner>`, 30 s,
renewed every 10 s). When ownership changes, the lease is released (the
HAL switches those outputs off) and the new owner's resources are leased
afresh.

**Outputs follow the desired values:**

| Variables | HAL calls |
|---|---|
| `hw.heater.duty` | `set_outputs(HEAT)` with a TTL of min(`max_heat_ttl`, 30 s), refreshed every 10 s |
| `hw.uv.level` | `set_outputs(UV)` with a TTL, refreshed likewise |
| `hw.stir.level`, `hw.laser.level`, `hw.led_a.level` … `hw.led_i.level` | `set_outputs` (the HAL does the stirrer's spin-up) |
| `hw.led_v.level`, `hw.led_v.scale` | mixed into LED B (`led_b + led_v × scale`) and LED I (`led_i + led_v`), each limited to 1, as in the legacy program |
| `hw.pump1.dir` … `hw.pump4.dir` (−1, 0, 1) | 1 or −1: `run_pump(direction, 60 s)`, repeated every 30 s; 0 stops the pump |

Scripts can also start a HAL-timed action directly (`pump_run`, `pulse`);
the adapters issue it under the script's lease.

**Liveness.** The adapters renew leases and TTLs, repeat pump runs and
apply non-zero outputs **only for a healthy owner**. A script is healthy
while the runtime says so (section 6.6); a manual session is healthy until
its own deadline. For an unhealthy owner the adapters do nothing, and the
HAL's expiry switches the outputs off. Writing a zero is always applied.

**Errors** are never fatal. A failed call is noted in the adapter status
and retried after 2 s. A call whose outcome is unknown (`Timeout`,
`Unavailable`, a bus error) is treated as "state unknown" and sent again.
A lost lease is taken again and the outputs re-applied. A release that
failed with an unknown outcome is retried a few times, so a deactivated
script's outputs do not stay on until the lease expires.

**Sensors.** Every 10 s the adapter thread reads the three thermometers
into `hw.temp.*` (a sensor that failed keeps its last value) and refreshes `hw.id`, `hw.slot`, … from the HAL's
`info`.

**Measurements are functions, not variables**, because each is one atomic
HAL operation: `measure_spectrum`, the raw laser reading for the optical
density, the fluorescence measurement. They run directly against the HAL,
on a thread of their own (a script's `measure`) or on the thread of a manual
`measure` call, need no lease, and never see another owner's light: the HAL
switches the requested illumination on, takes the reading and restores
the previous levels in one operation ([hal.md](hal.md), "Atomic
measurements"). A manual measurement of a joined reactor is recorded as a
sample with the source `manual`.

### 6.6 The script runtime

The script author's view (the API, the rules, examples) is in
[controlscripts.md](controlscripts.md). This section describes the design.

* **Language.** Scripts are written in [Rhai](https://rhai.rs), an
  embedded scripting language without access to files, network or
  processes. Each script has its own engine.
* **Load phase.** The top level of a script only declares: exports,
  owned resources, event handlers, the defaults of its private
  memory. Hardware functions are not available there. Loading a script is
  therefore free of side effects, which is what makes `library()` and
  `validate_config` possible.
* **Device variables** are read and written as `hw.heater.duty`,
  `thermostat.target`: the engine resolves a namespace name to a handle
  whose property access goes to the store.
* **One thread per active script** runs its handlers in the order they
  fall due. Handlers of one script never overlap, so a script's private
  memory needs no locking. Different scripts run in parallel and exchange
  data only through exported variables and events.
* **Events.** A handler runs because a timer fired (`every(period)`,
  `after(delay)`), because a named event of this reactor occurred (emitted
  by a script, or the completion of a HAL-timed action), because a
  measurement it started has ended, or as the activation check. An event or
  one-shot can carry arguments (plain data), which are checkpointed with it. A script can
  declare an event as a *condition*: subscribers can hold it, each up to a
  deadline, and the owner is told when nobody holds it any more
  ([controlscripts.md](controlscripts.md), "Conditions"). Timers run on experiment time. Missed runs execute
  once, not once per missed tick; the handler sees the elapsed time and
  the number of skipped runs.
* **There is no `sleep`.** A script that must wait (for the culture to
  settle, for a measurement, for a pump to finish) ends its handler and
  continues in another one, triggered by a one-shot timer, the result or a
  completion event. Physical
  on/off durations that matter (a dose, a light pulse) are timed by the
  HAL, not by the script.
* **Effects apply when the handler returns.** During a run, writes to
  device variables, changes of private memory, new one-shots, `record()`
  rows, emitted events, timed actions and measurements are collected. If the run
  succeeds they are applied together; if it fails or is stopped, none of
  them is. A handler is thus a transaction: there is no half-finished
  control step to recover from, and a handler interrupted by a crash
  simply runs again at its next event.
* **Measurements** (`measure(request, handler)`). When the run has
  committed, a short-lived thread (`measure:<script>`) first brings the HAL
  in line with the store, so that the run's writes precede the measurement,
  then takes the readings and queues the result for the handler like a
  one-shot. One cancel signal per handler, raised by a new request for the
  same handler, a deactivation and a stop, makes the thread drop its result.
  Nothing waits for these threads. Results are not checkpointed, and like
  the completions of timed actions they are lost in a restart of the process.
* **Recording.** After every successful run the runtime writes one sample
  with all variables flagged `record`, and marks the checkpoint dirty.
* **Private memory.** `persist.*` keeps its values for the whole
  experiment; `state.*` is reset at every deactivation. Both are declared
  by their defaults, type-checked, checkpointed and restored on resume.
* **Completions of timed actions.** One thread (`script-completions`)
  long-polls the HAL's `wait_events` and delivers the end of each pump run
  or pulse as an event to the script that started it. If the HAL
  restarted, everything in flight has ended and is delivered as such.
  Actions in flight are not checkpointed: after a restart of the reactor
  process their completions are not delivered (the HAL still stops them on
  time). Scripts are therefore written so that every chain of events
  starts at a periodic timer.

**Limits and failure handling** (`Limits` in `chibio-script`; the full
list is in [controlscripts.md](controlscripts.md), "Limits and failures"):

| Guard | Value | Effect |
|---|---|---|
| operations of one handler run | 1 000 000 | the run fails |
| call depth, string, array and map sizes, size of the private memory | 32; 64 KiB; 10 000; 256 KiB | the run fails |
| duration of a handler run | 10 s (`Limits::max_run`) | the run is terminated and fails |
| a script thread without progress (waiting for the HAL to start a run's timed actions does not count) | 30 s (`Limits::stall`) | the script is wedged: the process saves and restarts |

A failed run is only a diagnostic: `script_error` and an alert are written,
the status shows "last run failed" until the next successful run, and the
script stays active (ownership, outputs, memory and timers are untouched;
nothing is counted; nothing survives a restart). A **monitor thread**
enforces the stall rule from outside, so it holds even when the script's
thread is stuck in native code: it marks the owner unhealthy (the adapters
stop renewing; the HAL's lease and TTL make the outputs safe). The script
is then wedged, and a thread cannot be killed: the reactor process
saves (records, events, a forced checkpoint, without waiting for the wedged
thread, with bounded waits), releases its leases and exits with code 70; the
supervisor respawns it and the run resumes from the checkpoint. Other
scripts are not affected by a failure. A script error never takes the
process down: Rhai returns errors as values, and panics in native functions
and in the runtime's handling of a run are caught.

### 6.7 Manual control

A person can drive every actuator that no active script owns: pumps for
filling and cleaning, the stirrer, LEDs. The heater is the exception: only a
script (the thermostat) drives it, and `manual_set` refuses `hw.heater.*`, as
legacy had no manual heater either. Manual control must
not outlive the person watching it, so it belongs to a **manual session**
with a dead-man switch:

* The session ID is chosen by the client (1–64 characters of
  `[0-9A-Za-z_-]`). The first `manual_set(session, name, value)` creates
  the session and takes the resource namespace if nobody owns it.
  `set_variable` refuses raw variables and points to `manual_set`.
* A session lives while it is renewed, by `manual_set` or
  `manual_keepalive(session)`. After `manual_session_ttl` (10 s) without
  renewal the reactor releases everything the session holds: the values
  return to their defaults and the outputs go safe
  (`manual_released {by: expired}`).
* `manual_keepalive` returns the namespaces the session holds now. For an
  unknown or expired session that is an empty list, not an error: this is
  how a client notices that it lost its outputs (expiry, a script took
  them, the reactor process restarted).
* `release_manual(session, resource)` gives one namespace back at once.
* There are no timed manual runs: outputs are plain on/off/value.
* Sessions are not checkpointed. A restart of the reactor process ends
  them all.

The adapters do not depend on the maintenance thread for this: the session
table is shared with them, and they stop renewing for a session the moment
its deadline has passed. The maintenance thread only does the bookkeeping
(the release in the store, the record). Who creates and renews sessions:
`chibio-web` one per open page (section 9.3); `chibioctl reactor <dev> set
<raw variable> <value>` one per command, kept alive with `--hold` until
Ctrl-C.

### 6.8 Alerts

The reactor keeps its last 20 alerts in memory and reports them in
`status` for the user interface. An alert is raised when the heater
becomes locked by the interlock, when the run is paused, when a script run
fails, when a run cannot be resumed, and when
writing data starts to fail. The heater-lock alert disappears when the heater
unlocks; the others stay until newer ones push them out. Alerts are a convenience for display; the authoritative
trace of the same events is in the records (`script_error`,
`device_unavailable`, `heater_locked`, …).

### 6.9 Shutdown

On SIGTERM or SIGINT the process stops serving, then, on a separate
thread: refuses further lifecycle calls, notes the desired outputs, stops
the scripts, commits a final checkpoint that still lists the active
scripts (so they resume after the restart, with the outputs they had), and
stops its threads, which releases the leases: the outputs go off. This is
bounded to 25 s (`SHUTDOWN_BOUND`, below the supervisor's 30 s grace). On
a second signal or when the bound is reached, the process releases the
leases and exits without the final checkpoint; the run then resumes from
the last periodic one.

A panic of the maintenance or the adapter thread aborts the process: it
would otherwise keep serving RPCs while no longer expiring sessions,
committing data or driving outputs. The supervisor restarts it.

---

## 7. Experiments and data

All data of an experiment lives in one SQLite database that the supervisor
and every reactor process of the experiment write to. The storage code is a
library without threads (`chibio-control::storage`); the coordinator of the
reactor process decides what is stored and when (see "6. Reactor process").
The read side is a crate of its own, `chibio-store-read`.

Units: wall times are milliseconds since the Unix epoch (`EpochMs`, SQL
`INTEGER`), experiment times are seconds (`f64`, SQL `REAL`).

### 7.1 Storage layout on disk

The data root is `/var/lib/chibiosq` by default (`DEFAULT_DATA_DIR`, and
the systemd unit's default); the supervisor and the reactor processes
take `--data-dir`, else `CHIBIO_DATA_DIR` (as does `chibioctl`), and the
supervisor passes its data root to the reactors. The unit reads
`CHIBIO_DATA_DIR` and `CHIBIO_SYSTEM_SCRIPT_DIR` (the shipped scripts,
default `/usr/lib/chibiosq/scripts`) from the optional
`/etc/default/chibiosq` (user manual, section 8.4).

```
<root>/
  state/
    current_experiment.json      # pointer; absent = no current experiment
    time_confirmation.json       # a user's time confirmation in this boot (8.3)
  experiments/
    2026-12-08T15-30-00_glucose-pulse/   # <created UTC>_<sanitised name>[-n]
      experiment.sqlite          # the experiment database
      experiment.sqlite-wal      # SQLite write-ahead log (while in use)
      experiment.sqlite-shm      # SQLite shared memory (while in use)
      scripts/                   # the experiment's copy of the script library
      export/                    # CSV exports and notes.txt, on request
  scripts/                       # the user's script library (docs/controlscripts.md)
```

* **The experiment's scripts** (user, 2026-12-15). `create_experiment`
  copies the whole script library (system and user scripts, relative
  paths kept) into `scripts/`, syncs every file and directory, and then
  builds the database, which records each copied file's path, SHA-256 and
  declarations (table `scripts`, 7.2). Reactors run only these copies;
  scripts are never stored in the database nor sent over the command
  queue. Scripts added to or edited in the library later do not reach
  this experiment.

* **Folder name** (`experiment_folder_name`): the creation time as
  `YYYY-MM-DDTHH-MM-SS` (UTC), `_`, and the name with every run of
  characters outside `[A-Za-z0-9._-]` replaced by one `-`, leading and
  trailing `-`/`.` trimmed, at most 64 characters, `experiment` if nothing
  is left. On a collision `-2`, `-3`, ... is appended. The name as typed is
  kept in the database.
* A folder without `experiment.sqlite` (an interrupted creation, possibly
  with a partial `scripts/`) is not an experiment: it is skipped when
  listing and never deleted. The database is built as
  `experiment.sqlite.tmp` and renamed into place after the scripts are
  copied and synced.
* Devices are identified by their device ID everywhere. Readable reactor
  names are used for display and for CSV file names only. The slot is not
  state; it appears only in records.

### 7.2 The experiment database

`experiment.sqlite` is created by the supervisor (`SupervisorDb::create`)
with the schema below (`storage::db::schema::SCHEMA`). `PRAGMA
application_id` is `0x43484942` ("CHIB") and `PRAGMA user_version` is `3`
(`chibio_store_read::SCHEMA_VERSION`). Every open checks both and refuses
any other version: there are no migrations, because the software is only
updated between experiments and old data need not stay readable. All tables
are `STRICT` (external tools need SQLite 3.37 or newer); the page size is
4096 bytes, the unit in which the page cache, ext4 and the eMMC write anyway.

```mermaid
erDiagram
    experiment
    devices ||--o| run_config : "dev"
    devices ||--o{ run_scripts : "dev"
    scripts ||--o{ run_scripts : "path"
    devices ||--o{ segments : "dev"
    devices ||--o{ records : "dev"
    devices ||--o| checkpoints : "dev"
    records ||--o{ sample_values : "dev, seq"
    variables ||--o{ sample_values : "var"
```

| Table | Columns | Written by |
|---|---|---|
| `experiment` | `id` (always 1), `folder`, `name` (as typed), `created`, `created_clock` (`synced` / `user_confirmed`), `ended` (NULL while current), `notes` (free text, at most 64 KiB), `default_config` (the scripts offered first when a reactor is added, as JSON; NULL: the standard set) | supervisor |
| `devices` | `dev` (integer key), `device_id` (unique), `name` (readable name, may be NULL), `joined_at` (NULL: named but never joined) | reactor (its row, at the join); supervisor (`name`) |
| `run_config` | `dev`, `first_start` | reactor, once |
| `scripts` | `path` (key; relative to the experiment's `scripts/`), `sha256` (of the copied file), `info` (its declarations, `ScriptInfo` as JSON) or `error` (why it does not load); exactly one of `info` and `error`. No source text | supervisor, at the creation |
| `run_scripts` | `dev`, `name`, `path` (references `scripts`); key (`dev`, `name`) | reactor, once |
| `segments` | `dev`, `segment`, `tentative`, `gap_s`, `true_resume_wall`, `unresolved`; key (`dev`, `segment`) | reactor |
| `records` | `dev`, `seq`, `kind` (0 sample, 1 event, 2 clock_confirmed, 3 clock_unresolved), `t_wall`, `t_exp`, `t_tentative`, `segment`, `slot`, `source`, `event`, `data` (JSON text); key (`dev`, `seq`) | reactor |
| `variables` | `var` (integer key), `name`, `type` (`bool`, `int`, `float`, `string`); unique (`name`, `type`) | any reactor, insert only |
| `sample_values` | `dev`, `seq`, `var`, `value`; key (`dev`, `seq`, `var`) | reactor |
| `checkpoints` | `dev` (key: one row per device), `written_at`, `last_record_seq`, `data` (BLOB) | reactor |

Indexes: `records_event (dev, event)` for event records (event filters) and
`records_t_exp (dev, t_exp)` (history ranges). `records`, `sample_values`
and `segments` are `WITHOUT ROWID`.

The view `samples` is meant for analysis with external tools: one row per
sample value with `device_id`, `reactor` (name or ID), `seq`, corrected
`t_wall` and `t_exp`, `epoch`, `slot`, `source`, `variable` and `value`. It
applies the clock corrections of section 8.4; `epoch` is as in the CSV export.

* **Ownership is by rows.** A reactor process writes only rows of its own
  device; the supervisor writes the `experiment` row and `devices.name`.
  That there is one process per device is ensured by the reactor's lock
  file (`chibio_cq::services::reactor::lock_path`), not by the database.
* **The join list is the `devices` table.** A device has joined when its
  row has a `joined_at`, written by the reactor's first commit. The
  supervisor may insert a row earlier to name a device.
* **Values keep their type.** A variable is keyed by name and type; bools
  are stored as 0/1. `sample_values.value` is the one `ANY` column.
* **`segments` is derived**: the writer maintains it from the records in
  the same transaction, so readers get the clock corrections (8.4) without
  scanning the stream.

**Connections.** Read-write connections (`open_rw`) never create the file
and set:

| Setting | Value | Why |
|---|---|---|
| `journal_mode` | `WAL` | readers never block writers; a commit is one append |
| `synchronous` | `NORMAL` | no fsync per commit (7.3) |
| `wal_autocheckpoint` | `0` | the WAL is checkpointed only on purpose (7.3) |
| `foreign_keys` | `ON` | |
| busy timeout | 5 s (`BUSY_TIMEOUT`) | a writer that cannot get the lock fails and retries at its next commit |

Read-only connections (`open_ro`) set the busy timeout and check the header.
The supervisor additionally runs `PRAGMA quick_check` when it opens a
database for writing (`DbError::Corrupt` if it fails; the file is left as
it is).

### 7.3 Writes and durability

```mermaid
flowchart TD
    S["script threads, API calls, maintenance thread"] -->|"record: seq and times assigned"| P["pending buffer and tail (memory)"]
    P -->|"commit every 60 s and at lifecycle changes: records and checkpoint in one transaction"| W["experiment.sqlite-wal (page cache, no fsync)"]
    W -->|"wal_checkpoint PASSIVE every 15 min and after forced commits: fsync"| D["experiment.sqlite (durable)"]
    P -->|"records above the database's highest seq"| R["history, records, variable_updates"]
    D -->|"read-only connections"| R
    D --> X["CSV export, chibioctl checkpoint, external tools"]
```

**Transactions.** A writer validates and serialises everything before
`BEGIN IMMEDIATE`, so the write lock is held only for the inserts
(milliseconds). A failed commit is rolled back and leaves the writer's
in-memory state unchanged; the caller keeps its buffer and retries the same
commit later. A process killed inside a transaction leaves nothing of it.

**Cadence.**

| What | When | Constant |
|---|---|---|
| Reactor commit (pending records, plus the checkpoint if the state is dirty) | every 60 s | `StorageConfig.flush_interval_s` |
| Forced reactor commit with checkpoint, followed by a WAL checkpoint | join, resume, leaving the experiment, clean shutdown | |
| WAL checkpoint (`PASSIVE`) by the supervisor: the durability tick | every 15 min (checked once a minute), at supervisor start, when an experiment is created or ended | supervisor `--wal-checkpoint-interval` (900 s) |
| WAL checkpoint (`PASSIVE`) by each reactor, in case the supervisor's is missing | every 15 min | `StorageConfig.wal_checkpoint_interval_s` |
| WAL checkpoint (`TRUNCATE`): empties the WAL file | end of an experiment, clean supervisor shutdown, after editing the notes of an ended experiment | 3 attempts, 500 ms apart |
| WAL alert (error in the supervisor's log, once until it clears) | more than 64 MiB still in use after a tick | `WAL_ALERT_BYTES` |

A commit appends the transaction to the WAL without an fsync.
`wal_checkpoint(PASSIVE)` fsyncs the WAL, copies the committed pages into
the database file and fsyncs it; it never waits for readers or writers. A
`TRUNCATE` that stays busy (a reader or writer in the way) falls back to
`PASSIVE`: everything is durable, the WAL is just not emptied until the
next opportunity. The size of the WAL *file* is no signal for unsynced
data, because the file does not shrink when the WAL is reset; the reactors'
fallback is therefore timed, and the alert counts the frames in use.

**What can be lost.**

| Event | Lost | State afterwards |
|---|---|---|
| Clean shutdown or restart | nothing | forced commit and checkpoint |
| Crash or kill of a reactor process | the records still in memory: at most one flush interval (60 s) | the run resumes from the last commit; the `seq` numbers of the lost records are used again |
| Crash of the supervisor or the HAL | nothing in the database | commits are in the WAL and in the page cache |
| Power cut or kernel crash | at most the commits since the last WAL checkpoint (15 min), for all reactors | the database is consistent: only whole transactions are replayed from the WAL |

In every case the records and the controller checkpoint of a device agree,
because they are written in the same transaction. After a rollback, script
state, timers and desired outputs are those of the surviving checkpoint, so
a script may repeat what it did in the lost minutes (for example a dilution
step). In practice less is lost at a power cut than the table says, because
the kernel writes the WAL back on its own within seconds.

**Flash writes.** The device stores everything on a small eMMC. The write
volume is dominated by the number of commits and syncs and by page
granularity, not by the amount of data (a reactor produces a few KB per
minute); this is the reason for the cadence above.

| Design | Measured |
|---|---|
| Several small files per minute, each fsynced | about 0.7 GB/day per reactor (device) |
| Database, one commit per reactor and one WAL checkpoint per minute | about 174 MB/day per reactor (device, 37 min, two reactors, idle baseline of 45 MB/day subtracted); 8 MB resident memory and 0.6 % CPU per reactor process |
| The same, replayed on the development host: four reactors at the standard scripts' rate (20 records, 165 values per minute) | 1417 pages per reactor-hour |
| Checkpoint row overwritten in place in every commit, WAL checkpoint every 15 min (the current cadence), same replay | 915 pages per reactor-hour (35 % less); about 13 pages per commit, one of them the checkpoint; 3.3 MB of WAL per 15 min for four reactors |

The current cadence has not been measured on the device's eMMC. The device
measurements are in docs/measurements/validation-2026-12-09.md; the page
counts come from a replay benchmark that is no longer in the tree. A
further reduction is
possible outside the software, by raising the ext4 commit interval and the
dirty page expiry (docs/usermanual.md, "System setup notes").

A commit that keeps failing (disk full, lock timeout) is reported as an
alert, once per episode (until a commit succeeds again), and retried at
every flush: a failed attempt also starts the next flush interval, so the
retries come every 60 s, each with one error line in the log. The run is
not paused. A log line that cannot be written is dropped; it never stops
the process.

### 7.4 Run configuration

The run configuration of a device is written once, by the commit of its
join: `run_config.first_start` (the join time) and one `run_scripts` row per
script, naming a file of the experiment's copy of the library by path. The
same transaction holds the `joined` record and the first checkpoint, so a
device with a run configuration always has a checkpoint, and a join that
fails leaves nothing behind. On the command queue the run configuration
(`ForcedCommit.run_config`, `Loaded.run_config`) is names, paths and
hashes, never script text (user, 2026-12-15).

The copies in `scripts/` are fixed when the experiment is created: for the
rest of the experiment the reactor runs them, and later edits of library
files have no effect. The database refuses a second run configuration for a
device and a script whose path and `sha256` are not in `scripts`. The
reactor reads each file from the copy and compares its SHA-256 with the one
recorded: a missing or altered file refuses the join, and at a resume the
reactor does not run (`Idle {error}`, an alert). Readers that hand out a
script's text (the web's export and script view, `chibio-store-read`'s
`script_text`) never fail because of it: an altered file gets one warning
comment line on top, a missing one becomes a placeholder holding only such
a comment.

### 7.5 Checkpoints

A checkpoint is what a reactor process needs to continue a run after a
restart. There is one row per device, overwritten in place (`INSERT ... ON
CONFLICT (dev) DO UPDATE`).

| Column | Content |
|---|---|
| `written_at` | wall time of the commit |
| `last_record_seq` | the last record of the same commit: every record up to it is in the database |
| `data` | zlib-compressed JSON of `CheckpointData` |

| Part of `CheckpointData` | Content |
|---|---|
| `run` (`RunCheckpoint`) | `active` (names of the active scripts), `elapsed_s`, `last_commit_wall` and `boot` (experiment time, wall time and time since boot, taken at the same instant), `segment`, `segment_tentative`, `unresolved_segments`, `last_flushed_seq` (equal to `last_record_seq`), `timers` per script (due times in experiment time, including queued named events), `last_runs` per script and handler |
| `vars` (`VarsFile`) | `values`: every `persist`-flagged variable (desired raw outputs and their configuration, the scripts' variables) and the scripts' outputs with `persist: false`, restored by a resume (the latter only if the script was active). `other`: all other variables, never restored, only for `experiment_state` |
| `script_state` | the committed `state` map of each script |

Each part carries `"schema": 1` and is checked when decoded. The checkpoint
of the standard scripts is about 3 KB of JSON and 1.3 KB compressed.
Because the database shows only a blob, `chibioctl checkpoint <device>`
prints the decoded JSON.

`ControlService::experiment_state` returns the saved state of a past or
current experiment: each reactor that joined, with its scripts (path in the
experiment's copy, hash and absolute file name, but not the text; when they
were switched on, exported variables, `state`) and its `hw.*` variables.
The supervisor reads it from the database, so for a running reactor it is up
to a flush interval old.

**When.** The checkpoint is *dirty* after every handler run, every variable
write through the API, every ownership change, manual-control action, script
activation or deactivation, and after a clock confirmation. While dirty, it
rides in the periodic commit of the records, so it adds no commit of its
own. The first checkpoint after a join or resume is written at once, and
the forced points of 7.3 write one regardless. The values are taken from
the scripts' committed state, never from a handler that is still running.
At a clean shutdown the desired outputs are captured *before* the scripts
are stopped and the active set is kept, so that the resume re-applies the
outputs and starts the same scripts.

**Load.** `ReactorDb::load` reads, in one snapshot: the device's row, the
run configuration, the checkpoint, the highest record `seq` and the
segments. A checkpoint row that does not decompress, parse or validate is
`DbError::BadCheckpoint`: the reactor does not resume and reports the error
in its state (`Idle` with an error). There is no older checkpoint to fall
back to and none is needed, since the row is written atomically with its
records.

### 7.6 Records

The record stream of a device is the experiment's data: measurements and
everything that happened. The API type is `chibio_api::data::Record`:

| Field | Content |
|---|---|
| `seq` | per device and experiment, from 1, strictly increasing. A gap is marked by a `records_lost` event (source `datastore`, `data` = `{from, to, reason}`) at the first missing `seq`; a record at or below one already stored is dropped |
| `kind` | `sample`, `event`, `clock_confirmed` or `clock_unresolved`, with the payload below |
| `source` | a script name, `runtime`, `manual`, `hal`; for `clock_confirmed`: `ntp` or `user` |
| `slot` | the slot the reactor was plugged into (null if absent) |
| `t_wall`, `t_exp` | wall time and experiment time when produced |
| `t_tentative` | the clock was not trusted: the times need the correction of 8.4 |
| `segment` | the segment of 8.1 (for the two clock kinds: the segment they refer to) |

| Kind | Payload | Storage |
|---|---|---|
| `sample` | `values`: variable name to value | one `sample_values` row per value |
| `event` | `event` (name), `data` (JSON) | columns `event`, `data` |
| `clock_confirmed` | `gap_s`, `true_resume_wall` | `data`, and the `segments` row |
| `clock_unresolved` | none | the `segments` row |

**Samples** are written

* after every successful handler run of a script: one sample with `source`
  = the script and every `record`-flagged variable (exported, raw and
  sensor variables);
* by a script's own `record(#{..})`, with the keys prefixed by the script's
  name (docs/controlscripts.md, "Native functions");
* by a manual measurement, with `source` = `manual`.

Samples are recorded only while the device has joined and is live (between
join or resume and leaving); non-finite floats are dropped from a sample.

**Events:**

| `event` | `source` | Meaning |
|---|---|---|
| `joined` | runtime | the reactor joined; `data`: script names with hashes, `info`: their titles, descriptions and variables' metadata |
| `resume` | runtime | resumed after a restart; `data`: `checkpoint_seq`, `data_seq`, `gap_s` (null if unknown) |
| `script_activated`, `script_deactivated` | runtime | `data`: script, by whom |
| `script_error` | the script | a handler run failed |
| `script_log` | the script | `log()` at level warn or error |
| `state_field_dropped` | runtime | a restored `state` field is no longer declared |
| `ownership_changed` | runtime | a raw resource changed owner |
| `variable_set` | manual | a variable was written through the API |
| `manual_released` | manual | a manual session gave resources back or expired |
| `device_unavailable`, `device_ready` | runtime | the run paused or continued (8.2) |
| `slot_changed`, `outputs_reapplied` | runtime | the device moved, or its outputs were re-applied after a HAL or device restart |
| `heater_locked`, `heater_unlocked` | hal | the thermal interlock (docs/hal.md, "Thermal interlock") |
| `record_dropped` | runtime | stands in for a record the database cannot store (non-finite number), with the same `seq` |

### 7.7 The in-memory tail and flush

`DataSink` (in the coordinator) keeps the stream's state behind two locks,
so that script and API threads never wait for the disk:

* **`fast`**: the time context (8.1), `next_seq`, the `pending` buffer
  (records not yet committed), the tail (the newest `TAIL_LEN` = 1000
  records, committed or not) and the clock corrections seen so far. Held
  for in-memory work only.
* **`writer`**: the `ReactorDb`. Held while a commit runs; only the
  coordinator's lifecycle calls and maintenance thread take it.

A record gets its `seq` and its times when it is produced. A commit takes
the whole pending buffer, writes it in order (with the checkpoint, if one is
given, whose `last_flushed_seq` becomes the last record of this commit) and,
if the commit fails, puts the batch back in front of what was produced
meanwhile. Records that the database would refuse are replaced by
`record_dropped` first, so one bad record cannot block the stream. Records
exist only while a writer is attached and a stream is live; a join that
fails discards what it buffered.

When a process opens an existing run, `seq` continues from the database's
highest and the tail is rebuilt from the stored records.

### 7.8 Variable history and live updates

Clients plot recorded variables without knowing what is committed. Three
calls of the reactor's API serve the stream (shapes: "3. Communication"):

| Call | Returns | Limits |
|---|---|---|
| `history(HistoryQuery)` | per variable, min, max, mean, sample count and mean time per bucket over a range of corrected `t_exp`; `last_seq` | at most 64 names; 1 to 10 000 buckets (default 500); range default: 0 to the newest sample |
| `variable_updates(after_seq, names, limit)` | the values of sample records with `seq > after_seq` from the tail; `last_seq`; `truncated` | `limit` 1 to 1000 records examined |
| `records(RecordQuery)` | raw records, forward or backward, filtered by kind, event name and source | `limit` 1 to 1000 |

**`history`** reads the committed samples from the database and adds the
sample records of the tail whose `seq` is above the database's highest
into the same buckets. The tail is copied *before* the database is read, and
the split is by `seq`, so a flush in between neither loses nor doubles a
value. Clock corrections still in memory are applied to committed samples
too. Only numeric values are returned (bools as 0/1); a bucket is flagged
`tentative` or `unresolved` if one of its samples is (8.4). An unknown
variable gives an empty series.

`ControlService::experiment_history` is the call clients use: for the
current experiment and a running reactor process the supervisor forwards
it to that reactor; otherwise (an ended experiment, a reactor that is
restarting) it answers from the database alone. The result has the same
shape either way.

**The seq-join protocol.** A client that shows a live chart

1. calls `history` and keeps `last_seq`;
2. polls `variable_updates(after_seq = last_seq)` and appends the returned
   values, continuing with the returned `last_seq`: the first batch starts
   exactly where the history ended;
3. reloads the history and starts again when `truncated` is set (records
   after `after_seq` have already left the tail) or when the reactor is in
   a different experiment (the `seq` numbering starts again).

Update times are as recorded (not clock-corrected). The web service does
step 2 for all browsers: it polls every reactor once per second and
publishes the batches as `updates` events of its stream, with `reset` for
step 3 (see "9. Web service and UI").

**`records`** serves from the tail when it covers the request and reads
older records through a read-only connection; `last_seq` in its answer is
the highest `seq` that exists, committed or not.

### 7.9 CSV export

`ControlService::export_csv` (run by the supervisor; `chibioctl export`,
and the web service's download routes) writes, into the experiment's
`export/` folder:

* one file per joined device, `<label>.csv`, where the label is the
  sanitised readable name or the device ID (`-<device id>` is appended if
  two labels collide);
* `notes.txt` with the experiment's notes.

Files are written atomically and overwritten by the next export. The
export only reads the database, so it runs while the reactors write; it
contains what is committed (up to one flush interval behind).

Rows are the `sample` records in `seq` order with the clock corrections of
8.4 applied. Columns: `reactor`, `device_id`, `seq`, `time_utc` (ISO 8601
with milliseconds), `t_wall_ms`, `t_exp_s`, `t_exp_h`, `epoch`,
`slot`, `source`, then one column per variable found, sorted by name; missing
values are empty cells. `epoch` is 0 if the time is final or corrected. The
segments whose times are tentative or unresolved are the epochs 1, 2, ...,
in order: the length of the gaps around each is unknown. Only the newest can
still be confirmed (and join epoch 0), so the numbers of the others do not
change. Separator `,`, decimal point `.`, line end `\n`, RFC 4180 quoting.
A device without data gives a header-only file.

`chibioctl export --data-dir <root>` runs the same code without a
supervisor, on a copy of the data for example.

### 7.10 Resume at process start

1. The reactor process reads the current-experiment pointer
   (`peek_current_experiment`, never writing) and joins that experiment; a
   later `join_experiment` from the supervisor for the same folder is a
   no-op.
2. If the device has a run configuration, the process loads the stored
   scripts, the checkpoint (7.5), the segments and the tail, attaches the
   writer and restores the raw configuration values (`hw.led_v.scale`). Without a
   run configuration the device has not joined and stays idle.
3. It waits in `WaitingForReactor {resume_pending}` until the HAL reports
   the device ready. It never waits for the clock.
4. It sets the time base (8.1), writes a `resume` record, restores the
   persisted variables, script state and timers, and starts the scripts of
   the checkpoint's active set without running their activation checks.
   The restored variables include the desired outputs. Then it writes a
   forced checkpoint.

A checkpoint that cannot be decoded, or a run configuration without a
checkpoint, stops at step 2 with an error in the reactor's state; the
database is left for inspection.

### 7.11 Readers

| Reader | Access |
|---|---|
| reactor process (`history`, `records`) | read-only connection per call, plus its own memory |
| supervisor (`experiment_history` of ended experiments, `experiment_state`, CSV export, experiment list, clock check) | read-only connections |
| `chibioctl checkpoint`, `chibioctl export --data-dir` | read-only, without the supervisor |
| external tools (`sqlite3`, Python) | must open read-only (docs/DEVELOPMENT.md) |

The web service does not open the database; it calls the supervisor.

`chibio-store-read` holds the read code (`DbReader`, the checkpoint codec,
`ClockCorrections`, the bucketed history read) and does not depend on the
control runtime.

**Reader rules.** Writers never wait for a reader, but a read transaction
that stays open keeps the WAL from being reset, and the WAL then grows
until the disk is full. Every reader therefore follows these rules:

* Every statement is run to completion and its rows are collected before
  the next starts. No transaction stays open between statements, and
  nothing is streamed from an open cursor (no HTTP response, for example).
* A long read runs in bounded chunks: the history read pages through
  `records_t_exp` in chunks of 2000 records.
* The history read limits each statement to 5 s (a watchdog thread
  interrupts it: `DbError::Timeout`) and waits at most 2 s for a lock
  (`ReadLimits`).
* The header is checked at open; an unknown version is refused cleanly.
* A read-only connection still needs write access to the experiment
  folder, for the `-shm` file of a WAL database.
* The database is up to one flush interval behind the reactor. Whoever
  needs current data asks the reactor (7.8).

The supervisor's WAL alert (7.3) is the sign that some reader breaks these
rules.

### 7.12 Crash-injection `Io` layer and the current-experiment pointer

Files outside the database (the two files in `state/`, the CSV exports,
the experiment folders) are written through `storage::Io`. `write_atomic`
is the one protocol: write `<name>.tmp`, fsync it, rename it over `<name>`,
fsync the directory. The supervisor deletes leftover `*.tmp` files in
`state/` and in the experiment folders at start.

Every mutating primitive of `Io` (create a directory, write, fsync, rename,
delete) counts as one step. A test runs a protocol once to count its
steps and then once per step with `Io::crash_after(k)`: step `k` and all
later ones fail, and files that were written but not yet fsynced are cut
to half their length, as a power loss would leave them. This finds
protocols that rename before they sync. In production the layer costs one
atomic increment per step.

The database cannot be tested this way. Its crash test runs three reactor
writers and a supervisor as separate processes on one database, kills them
at random with SIGKILL and checks the file's integrity and the invariants
after every kill (`seq` strictly increasing with every gap marked, every acknowledged commit present with
its exact content, the checkpoint consistent with its commit). The database
file is created atomically too: built as `experiment.sqlite.tmp` with a
rollback journal and `synchronous=FULL`, renamed into place, the folder
fsynced, then switched to WAL.

**The pointer.** `state/current_experiment.json` is `{"schema": 1,
"folder": ..., "set_at": ...}`. It belongs to the supervisor, which writes
it after creating an experiment and deletes it after marking one ended.

| Pointer state at supervisor start | Result |
|---|---|
| names an experiment that has not ended | that experiment is current |
| names an ended experiment (an interrupted end) | the pointer is deleted; no current experiment |
| missing, unreadable, or names a missing experiment | the newest experiment without `ended` becomes current and the pointer is rewritten; none: no current experiment |

The supervisor resolves the pointer before it starts any reactor process.
Reactor processes only read it and never repair it, so they cannot race the
supervisor on `state/`.

---

## 8. Time

Two clocks are used, both through the `Clock` trait of `chibio-clock`
(`SystemClock` in production, `VirtualClock` in tests and the simulator):

* **Monotonic time** (`MonoTime`, `CLOCK_MONOTONIC`) for everything that is
  scheduled or measured: deadlines, leases, timers, `dt`, and the progress
  of experiment time. It never jumps.
* **Wall time** (`EpochMs`, `CLOCK_REALTIME`) only for timestamps in data
  and metadata. It may jump (NTP, a user's confirmation), and after a power
  cut it may be wrong: the board has no battery-backed clock, so without a
  network it starts at an old time.

The principle that follows: **operations never wait for the clock.** After
a restart everything resumes at once. Only the *data* treats its timestamps
as provisional until the clock is known to be right, and corrects them
afterwards without rewriting anything.

### 8.1 Experiment time and segments

Experiment time `t_exp` is the time in seconds since a device joined the
experiment, including downtime where it is known. Each device has its own.
In a running process

```
t_exp = base_exp + (mono_now - mono_base)
```

so it advances with the monotonic clock and is not affected by wall-clock
steps. Script timers and `info.dt` are kept in experiment time
(docs/controlscripts.md, "Events and handlers"), and every record carries
it.

A **segment** is the part of the stream recorded during one boot of the
controller; within it, all times relative to each other are known. The join
opens segment 0 at `t_exp = 0`; the first resume after a reboot opens the
next one. Nothing else does: a restart of the reactor process alone,
activating and deactivating scripts, a pause, and a restart of the HAL or of
the device leave the segment as it is. (Where the boot ID is not available,
as on the simulator's virtual clock, every restart of the process counts as
a reboot.)

The join requires a trusted clock (`ClockUnconfirmed` otherwise), as does
creating an experiment: a user is present then and can confirm the time,
and a first segment with a wrong wall time could not be corrected by the
rules below.

At a resume, the checkpoint gives `elapsed_s` and `last_commit_wall`, and
`boot`: the kernel's boot ID and the time since boot at that instant. The
first row that applies:

| Condition | Segment and time base |
|---|---|
| The boot ID is the same (only the process restarted) | `gap` = difference of the times since boot, whatever the clock trust; `base_exp = elapsed_s + gap`; the segment continues. If it is tentative, it stays so, anchored at `last_commit_wall + gap`: all its data is off by the same unknown amount |
| The clock is trusted, the checkpoint's segment was not tentative, and the wall clock is not before `last_commit_wall` | `gap = wall_now - last_commit_wall`; a new segment; `base_exp = elapsed_s + gap`; times are final |
| Otherwise | a new segment; its gap is assumed to be 0: `base_exp = elapsed_s`; it is **tentative**, anchored at `last_commit_wall` |

The `resume` record carries the gap (null if unknown). With a known gap,
the downtime is part of experiment time, so the first run of a handler
sees it in `info.dt`. With an assumed gap, scripts are started with
`info.dt_reliable = false` and `info.missed = 0` for the first run of every
handler, the only run whose interval spans the unknown gap. A later restart
within the tentative segment does the same, since a handler may not have run
in between.

### 8.2 Pause, resume and `shift_exp_time`

When the device becomes unavailable (faulted, absent, or the HAL does not
answer), the coordinator pauses the run: no new handler runs start, a run
in progress finishes. State and timers are kept. Experiment time keeps running, because time is continuous within
the process; no segment is opened. A `device_unavailable` record marks the
pause and a `device_ready` record its end, after which each due handler
runs once and `info.missed` counts the periods that passed.

Experiment time is held in two places that must agree: the data sink
(which stamps records) and the script runtime's timeline (which schedules
timers). A clock confirmation (8.4) shifts both by the same gap: the sink
adds it to `base_exp`, and `ScriptHost::shift_exp_time(gap)` moves the
timeline, every timer's due time and the stored last-run times together,
under the timer locks, so that a script thread sees either all of them
shifted or none. Scheduling is therefore unaffected by the shift: a timer
due in 20 s is still due in 20 s.

### 8.3 Clock trust

The supervisor owns the trust state (`ClockTrust`, reported by
`time_status`):

```mermaid
stateDiagram-v2
    [*] --> Unconfirmed
    Unconfirmed --> Synced : NTP synchronised, clock not before newest checkpoint
    Unconfirmed --> UserConfirmed : confirm_time sets the system clock
    UserConfirmed --> Synced : NTP synchronised
```

| State | Meaning |
|---|---|
| `Synced` | systemd-timesyncd reports synchronisation |
| `UserConfirmed` | a user confirmed the time; the supervisor set the system clock |
| `Unconfirmed` | neither; timestamps of resumed runs are provisional |

**How the supervisor establishes it** (`TrustTracker`, re-evaluated every
2 s):

* **NTP.** `NtpProbe` reads systemd-timesyncd's flag file
  `/run/systemd/timesync/synchronized`; if it is absent it asks
  `timedatectl show -p NTPSynchronized` (at most every 30 s). Both are
  read-only.
* **Sanity check.** NTP synchronisation is not accepted while the wall
  clock is earlier than the newest `last_commit_wall` of any stored
  checkpoint, because the clock is then certainly wrong. The supervisor
  reads the checkpoints of all experiments at start and those of the
  current experiment every 60 s. The check only blocks the step to
  `Synced` (a warning is logged once).
* **Sticky.** Once trusted, the state stays trusted for the life of the
  supervisor process. A later NTP correction is a clock step, not a loss
  of trust.
* **Across a supervisor restart.** A user confirmation is stored in
  `state/time_confirmation.json` with the kernel's boot ID; a supervisor
  restarted within the same boot starts `UserConfirmed` again, since the
  system clock it set is still valid. After a reboot the file is ignored.
* **Steps.** A wall-clock step of more than 2 s against the monotonic
  clock is logged. A step after a user confirmation while NTP is
  synchronised is logged as `clock_discrepancy` (NTP corrected the
  confirmed time). No data is rewritten and no record is written for it.

**How a reactor process learns it.** The coordinator's maintenance thread
asks the supervisor (`time_status`) at every poll (2 s) and caches the
answer; script and API threads read the cache. If the supervisor cannot be
reached (a reactor process started by hand, for example), the reactor
reads the timesyncd flag file itself (`TimesyncFile`). The reactor applies
its own check at a resume: a wall clock before the checkpoint's
`last_commit_wall` gives a tentative segment whatever the trust state.
Scripts can read the cached state with the native function
`clock_confirmed()`.

### 8.4 Provisional timestamps and clock corrections

While a segment is tentative, its records carry `t_tentative = true` and
times computed on the zero-gap assumption:

```
t_wall = last_commit_wall + (mono_now - mono_at_resume)
t_exp  = elapsed_s        + (mono_now - mono_at_resume)
```

Both are wrong by the same unknown amount, the length of the downtime.
**Stored timestamps are never rewritten.** Instead:

* **Confirmation.** When the maintenance thread sees a trusted clock while
  the current segment is tentative, it computes

  ```
  true_resume_wall = wall_now - (mono_now - mono_at_resume)
  gap_s            = true_resume_wall - last_commit_wall
  ```

  adds `gap_s` to experiment time (8.2), marks the stream non-tentative and
  appends a `clock_confirmed {gap_s, true_resume_wall}` record for the
  segment, with `source` `ntp` or `user`. The gap may be negative. Records
  written afterwards are final.
* **Unresolved segments.** If the controller reboots again before the clock
  is confirmed, the gap of the earlier tentative segment can never be
  computed: the confirmation gives only the sum of the two gaps. When the next
  segment opens, the earlier one gets a `clock_unresolved` record (and is
  listed in the checkpoint's `unresolved_segments`).
* **The `segments` table** is updated in the same transaction as these
  records: `tentative`, `gap_s` and `true_resume_wall`, `unresolved`.

Readers apply the corrections (`ClockCorrections`, built from the
`segments` table or from the records):

| Record | Time state | Reader does |
|---|---|---|
| `t_tentative = false` | final | uses the times as stored |
| tentative, segment confirmed | corrected | adds `gap_s` to `t_exp` and `gap_s * 1000` to `t_wall` |
| tentative, segment not confirmed yet | tentative | uses the stored times and flags them |
| tentative, segment unresolved | unresolved | uses the stored times and flags them |

The history call returns corrected times and flags per bucket; the range
it scans in the database is widened by the largest gap and then filtered
exactly. Live `variable_updates` carry the times as recorded, with
`t_tentative`.

### 8.5 The "confirm time" flow

The API offers three ways in (`ControlService`; HTTP: `GET /time`, `POST
/time/confirm {"now": <epoch ms>}`; `chibioctl time status`, `chibioctl
time confirm <TIME>`):

* `time_status()` returns the `TimeStatus`: `trust`, `now`,
  `unconfirmed_since`, `newest_commit_wall`, `ntp_synchronized` and
  `last_confirmation` (time and source). A client shows a notice while
  the state is `Unconfirmed` and offers to confirm the time, with its own
  clock as the default.
* `confirm_time(now)`:
  1. If the clock is already trusted, nothing changes and the status is
     returned.
  2. A time before 2020-01-01 or after 2100-01-01 is refused
     (`InvalidArgument`).
  3. The supervisor sets the system clock with
     `clock_settime(CLOCK_REALTIME)`. It does not use `timedatectl
     set-time`, which refuses while time synchronisation is enabled;
     systemd-timesyncd stays active and takes over when it gets a sync.
     The monotonic clock is not affected, so nothing that is scheduled
     jumps.
  4. The state becomes `UserConfirmed`, and the confirmation is stored for
     this boot (8.3).
* `create_experiment {name, confirm_time, default_config}` applies `confirm_time` first if
  it is given, and fails with `ClockUnconfirmed` if the clock is then still
  not trusted. An experiment therefore always has a trusted creation time,
  which also names its folder; `experiment.created_clock` records how it
  was trusted.

Within one or two polls (2 s each) every reactor process with a tentative
segment sees the trusted state and writes its correction (8.4). If NTP
synchronises before anyone confirms, the same happens with `source =
ntp`.

This flow was exercised on the device with the clock set back two hours:
creation refused, confirmation (a step of 7204 s), then NTP correcting the
confirmed time by 3.9 s (docs/measurements/validation-2026-12-09.md).

---

## 9. Web service and UI

### 9.1 Principle

**The web UI holds no business logic.** It shows exported variables
(current values, and their history for plotting) and acts only through the
same control API that scripts and `chibioctl` use. It does not read event
logs or records to derive state. Anything it wants to show must be
exported by a script or the backend; a feature that needs more is added to
the backend, not worked around in the UI.

The consequences in the design: the web service keeps no experiment data,
does not open the database and does not talk to the HAL, the reactors, the
supervisor or the datalogger; its only peer is the manager, whose services
it calls and whose live data it relays. Controls for scripts are generated
from the variable metadata and the script library; refusals show the
backend's own messages; and the web service can be restarted during an
experiment.

### 9.2 `chibio-web`

An [axum](https://crates.io/crates/axum) server (`--listen`, else
`CHIBIO_LISTEN`, else `0.0.0.0:5000`, also the systemd unit's default;
the device in the lab uses port 80), with three parts. It links tokio and
no SQLite, and has no command-queue code of its own: it uses the
manager's tarpc clients (`AsyncControlClient`, `AsyncReactorsClient`) on
`control.json.sock` and `reactors.json.sock` in the socket directory.

**The HTTP API** (`/api/v2`, `crates/chibio-web/src/api.rs`) is a thin
layer: each route makes one or a few calls to the manager and returns the
result as JSON.

| Method and path | Manager call |
|---|---|
| `POST /rescan` | `rescan` (forwarded to the supervisor) |
| `GET /time`, `POST /time/confirm` | `time_status`, `confirm_time` (forwarded) |
| `GET /experiments`, `GET /experiments/current` | `experiments`, `current_experiment` |
| `POST /experiments`, `POST /experiments/current/end` | `create_experiment`, `end_experiment` |
| `DELETE /experiments/{folder}` | `delete_experiment` |
| `PUT /experiments/{folder}/notes` | `set_notes` |
| `GET /experiments/{folder}/history?device=&names=&from=&to=&points=` | `history`, every page of the query joined |
| `GET /experiments/{folder}/state` | `experiment_state` |
| `GET /experiments/{folder}/data.zip` | `export`, `experiment_state` and `experiment_scripts`, sent as one zip: the CSV files, `settings.json` and the experiment's `scripts/` |
| `GET /experiments/{folder}/scripts/{path}` | `experiment_scripts`: one script of the experiment's copy, as text |
| `POST /experiments/export`, `GET /experiments/{folder}/export.csv`, `GET /experiments/{folder}/export/{file}` | `export`; the `GET` forms then send the file the manager named |
| `GET /reactors/{id}/state?prefix=` | `state(device, prefix)`: the reactor's keys under the prefix (`status/`, `var/`, …) |
| `PUT /reactors/{id}/variables/{name}` | `set_value` |
| `PUT /reactors/{id}/manual/{name}`, `POST /reactors/{id}/release/{resource}` | `manual_set`, `release_manual` |
| `GET /reactors/{id}/library`, `POST /reactors/{id}/validate`, `POST /reactors/{id}/join` | `scripts`, `validate_config`, `add_device` (an empty body means the standard set of scripts) |
| `POST /reactors/{id}/scripts/{name}/activate`, `…/deactivate`, `POST /reactors/{id}/all_off` | `activate_script`, `deactivate_script`, `deactivate_all` |
| `PUT /reactors/{id}/name` | `set_name` |
| `POST /reactors/{id}/measure` | `manual_measure` |
| `POST /reactors/{id}/restart`, `…/reset_fault`, `…/reset_heater_lock` | `restart_reactor`, `reset_fault`, `reset_heater_lock` (forwarded) |
| `GET /stream`, `GET /state` | the live stream and its snapshot, see below |

`{folder}` may be `current`; `{id}` is a device ID. There is no route for
`cleanup` or `query` (`chibioctl` has them). Errors are JSON,
`{"error": {"kind", "message", ...}}`, with the fields of the
`ControlError` and its display text as `message`. HTTP status: 400 for
invalid values, 403 read-only, 404 unknown, 409 for conflicts with the
current state (`ResourceBusy`, `InvalidState`, `NoExperiment`,
`ExperimentActive`, `ClockUnconfirmed`), 422 for a script refusal, 503
`Unavailable`, 504 `Timeout`, 500 otherwise.

The web service keeps one reconnecting client for the manager's control
socket and one per device on its reactors socket. The manager accepts at
most 32 requests per connection and rejects the 33rd, so the web limits
itself: at most 10 request handlers hold a connection at a time, each
making at most 3 concurrent calls; a handler that cannot get its turn
within 5 s fails with `Unavailable`. Switch-off actions (`deactivate`,
`all_off`, `release_manual`, the session keep-alive) use a separate
**urgent lane** with its own slot per connection, so they never wait
behind ordinary requests; the manager forwards them on its own urgent
connections to the reactors.

**The live stream** (`GET /api/v2/stream`, Server-Sent Events,
`stream.rs`, `live.rs`). The web keeps no state for it: every stream
connection runs its own `watch_next` loop against the manager, on a
connection of its own (a long poll holds its slot for up to 10 s), and
relays what comes back. The manager holds the live state and the window
of recent items. A new connection starts with a
fresh cursor, so its first answer is the whole consistent state. `GET
/state` returns that first answer once.

| Event | Data |
|---|---|
| `session` | `{session}`: the manual-control session of this connection; first message |
| `items` | `{now, items}`: the manager's `WatchItem`s in order, `now` the device's clock (ms). The first ones carry the whole state: `State` (a device's keys at a checkpoint, with metadata; the first one `full`), `System` (the `hal/…`, `system/…`, `datalogger/…` and `manager/…` keys), `History` (changed `record: true` variables), `Records` (events), `Committed`, `Connection`, `Presence`, `Datalogger` |
| `reset` | `{}`: the cursor was too old or the manager's epoch changed (it or the datalogger restarted): drop the state and reload the histories; the items that follow begin with the whole state |
| `down` | `{now, error}`: the manager can't be reached; the loop retries every second |
| `manual` | `{device, held: [namespace]}` or `{device, error}`: what this connection's session holds, every 3 s per reactor it was used on |

An empty `items` comes at least every 10 s (the end of the long poll): the
page's clock and a sign of life.

**History for charts.** A chart loads `…/history` (downsampled min, max
and mean per bucket; the web joins the manager's pages, which share one
bucket grid, for everything up to now, committed or not) and then appends
the `History` items of the stream above the `last_seq` of that history.
The UI needs no knowledge of where the values are stored; a variable that
did not change has no row in between, the reader fills it forward.

**Static files.** Everything outside `/api/` is a file of the browser
app, embedded into the binary at build time, or served from a directory
with `--web-root` (for development: edit and reload).

### 9.3 Manual sessions and the stream connection

Every open stream connection has its own manual session, announced in the
`session` event. The manual routes require the session of an open
connection (409 `no_session` otherwise). While the connection is open,
`chibio-web` calls `manual_keepalive` every 3 s on every reactor the
session was used on (through the manager, on the urgent lane), and reports
what it holds in a `manual` event. When the page is closed or reloaded, or
the network drops, the connection ends, the renewals stop, and each
reactor releases the session's outputs after its 10 s TTL. The keep-alive
runs on the server, so a browser that throttles timers in a background
tab does not lose its outputs.

### 9.4 The browser app

`web/` is a single-page app without a build step: ES modules loaded
directly by the browser, with Preact, Preact signals, htm (templates) and
uPlot (charts) vendored as unmodified module builds and mapped by an
import map in `index.html`.

| File | Role |
|---|---|
| `app/store.js` | the live state as signals, fed by one `EventSource` on `/api/v2/stream`: connection state, the system keys, reactors (their `status/` and `var/` keys, recent history rows), device clock, manual session |
| `app/api.js` | `fetch` wrappers for `/api/v2`; errors carry the server's `kind` and `message` |
| `app/main.js` | router (`#/…`), top bar (experiment, clock state, problems) |
| `app/pages/overview.js` | all reactors at a glance |
| `app/pages/reactor.js` | the reactors as tabs on the left, and one reactor with the tabs below |
| `app/reactor/dashboard.js`, `chart.js` | charts of recorded variables |
| `app/reactor/controllers.js` | the attached scripts: switch on and off, their exports as generated controls |
| `app/reactor/manual.js` | manual outputs and measurements |
| `app/reactor/setup.js` | choosing scripts from the library and joining the experiment |
| `app/pages/experiments.js` | create, end, delete, notes, download, past experiments |
| `app/pages/experiment.js` | one experiment: its reactors' scripts and saved variables |
| `app/pages/system.js` | HAL and process health, clock, faults, heater lock |
| `app/ui.js`, `format.js`, `states.js`, `lib.js` | shared widgets, formatting, state names, re-exports of the libraries |

Pages read signals and call `api.js`; there is no other state. The user's
view of the pages is in [usermanual.md](usermanual.md), "The web
interface".

---

## 10. Safety

### 10.1 Layers

Safety is layered so that each layer bounds the damage a failure of the
layers above it can do. The lower a layer, the simpler it is and the less
it knows about the experiment.

| # | Layer | Where | What it guarantees |
|---|---|---|---|
| 1 | Hardware watchdog | the reactors' power supply | Reactors are powered only while the HAL toggles the watchdog pin. A dead or stuck HAL means all outputs off within about 2 s, except a heater or UV LED whose transistor has failed short: their 12 V is not switched ([hal.md](hal.md), section 1.2) |
| 2 | HAL: watchdog gating | `chibio-hal` | The HAL stops toggling when it cannot do its job: an executor stuck in a bus call, or (for 3 s at a time) an unusable bus. A panic in a HAL thread aborts the process |
| 3 | HAL: interlock and envelope | `chibio-hal` | Heater off and locked when the vial is too hot; hard caps on duty, levels and the length of pump runs and pulses; the legacy sequences (stirrer spin-up, PWM frequencies) |
| 4 | HAL: leases and TTLs | `chibio-hal` | Every output belongs to a lease that must be renewed (30 s); heater and UV additionally carry a TTL (at most 120 s); pump runs and pulses are timed by the HAL. An output whose client disappears switches off by itself |
| 5 | HAL: fault isolation | `chibio-hal` | A reactor that misbehaves on the bus becomes `Faulted` and is switched off; the others continue |
| 6 | Supervisor and the real-time budget | `chibio-supervisor` | Restarts dead and hung processes; force-releases the leases of a dead reactor process. Every real-time process (HAL, supervisor, reactor) demotes a thread that spins (section 11.6) |
| 7 | Reactor process: store and adapters | `chibio-reactor` | Set-point cap; exclusive ownership; type and range checks on every write; outputs renewed only for healthy owners; dead-man switch for manual control |
| 8 | Reactor process: script runtime | `chibio-reactor` | Limits, deadlines and the monitor per script; a handler's effects apply only if it succeeds |
| 9 | Scripts | `scripts/` | The control algorithms, with the legacy program's own guards (for example the thermostat's handling of implausible readings) |

Layers 1 to 5 are described in [hal.md](hal.md): "Watchdog", "Thermal
interlock", "Safety limits and actuator envelope", "Leases and TTLs",
"Faults and recovery". Their key property is that they hold **whatever the
software above does**: a wrong script, a crashed reactor process, a hung
RPC or a closed browser cannot keep an output on.

### 10.2 Safety limits

The HAL's `SafetyConfig`, by default: heater cut-off at an IR temperature of 70 °C,
longest heater TTL 120 s. A configuration file can only tighten the
limits; the HAL refuses to start with an invalid one. They are logged at
start and reported in `health`.

### 10.3 Above the HAL

**Set-point cap** (section 6.4). No script and no API call can store a
temperature set-point outside 0–65 °C; this is hard-coded. This
is the first line; the interlock's cut-off, 5 °C above the cap, is
the backstop.

**Ownership** (section 6.4). One writer per actuator at any time. The HAL
enforces the same through leases, so even a bug in the store cannot make
two clients drive one output.

**Liveness of scripts** (sections 6.5, 6.6). The adapters keep a script's
outputs alive only while the script is healthy. A script whose thread
stalls is unhealthy: its outputs are no longer renewed, and the lease and TTL
switch them off; the reactor process releases its leases and restarts
itself. A run that merely fails is only reported; the script stays active.

**Heater TTL renewal.** The heater is never switched on "until further
notice". The adapters apply `hw.heater.duty` with a TTL of at most 30 s and
refresh it every 10 s. Whatever stops the refreshing (script hung,
adapter thread dead, process killed, HAL unreachable) ends the heating
within the TTL.

**Manual control** (section 6.7). An output set by hand stays on for at
most the session TTL (10 s) after the client is gone, plus what the HAL
still allows: a pump its current run, other outputs the remaining lease.
The heater cannot be set by hand.

**Commands that arrive late** (section 3.2). A request that switches
something on is not started after its deadline, and the HAL refuses an
"on" whose per-lease sequence number is lower than one it has applied
(a stale "on" behind a newer "off"); a request that switches something
off is never dropped or refused as stale.

**Clock trust** (see "Time"). A wrong clock cannot corrupt control:
intervals, timers, deadlines, TTLs and leases use monotonic time only,
and a reactor process (and its scripts) knows no wall clock at all, only
experiment time. Wall time appears only in the datalogger's timestamps of
the data, which are marked tentative while the clock is not trusted and
corrected afterwards. The one operation that fixes a time origin for good,
creating an experiment, requires a trusted clock or a time the user
confirms.

### 10.4 Hazards and what bounds them

| Hazard | Bounded by |
|---|---|
| Culture overheated by a wrong set-point or a control bug | set-point cap in the store (7); HAL interlock cut-off (3); duty cap (3) |
| Heater on while its script hangs | run time limit and stall rule (8); adapters stop renewing (7); heater TTL and lease (4) |
| Heater on while the reactor process is dead | heater TTL ≤ 30 s, lease 30 s (4); `force_release` before the respawn (6) |
| Heater on while the HAL is dead or stuck | watchdog (1, 2) |
| Heater on because its transistor has failed short | none in software: the watchdog does not switch the heater's 12 V. Unplug the reactor's 12 V supply |
| Heater on in a reactor whose bus is jammed | HAL emergency-off and controlled power cycle (5; [hal.md](hal.md), "Faults and recovery") |
| IR thermometer fails while heating | the thermostat lowers its duty to 0 within 25 min (9); duty cap (3) |
| Pump runs on (overflow, medium wasted) | every pump run has a duration and is stopped by the HAL (4), capped at `max_pump_run` (3); a continuous run (`hw.pumpN.dir`) is renewed only for healthy owners (7) |
| A pump dose is given twice because a call timed out | timed-out requests are not started later (section 3.2); the adapters re-send only when the outcome is unknown |
| UV left on | UV TTL and lease (4) |
| Stirrer or LED left on by a dead client | lease (4) |
| Output left on after a browser closed or a `chibioctl` command ended | manual session TTL 10 s (7), then lease and TTL (4) |
| Two controllers drive the same actuator | ownership in the store (7); lease conflict at the HAL (4) |
| A measurement is disturbed by another script's light or by a half-finished sequence | atomic measurements with exclusive optics in the HAL |
| A script loops for ever or grows without bound | operation and size limits (8) |
| A script fails halfway through a control step | effects apply only on success (8) |
| One faulty reactor stops the others | per-slot executors and `Faulted` state (5); one process per reactor (6) |
| Two programs drive the I2C bus | hardware lock file and the check for the legacy program in the HAL; `Conflicts=chibio-legacy.service` in the systemd units |
| Two processes control one reactor | lock file per device; the supervisor never spawns while the old process may live |
| Wrong timestamps after a boot without network | clock trust (see "Time") |
| A thread spins at real-time priority (script stuck in a loop, bug, spinning lock) and starves the HAL's safety threads and the watchdog | `RLIMIT_RTTIME` budget in every real-time process: demotion at 20 ms, kill at the hard limit (11.6); one priority per process, the HAL's highest; mimalloc instead of the spinning libc allocator |
| Data lost or corrupted by a crash | transactions and the datalogger's commits and WAL checkpoints (see "Experiments and data") |

---

## 11. Concurrency and failure model

### 11.1 Threads

| Process | Threads |
|---|---|
| `chibio-hal` | `cq-dispatch` (the stack's listener) and `cq-dispatch-ext` (the manager's); `hal-exec-Mx` (one per slot: runs that slot's jobs in order); `hal-safety` (expiry of leases and TTLs, ends of pump runs and pulses, spin-up steps; never touches the bus); `hal-maint` (bus recovery, re-probes, re-initialisation); `hal-watchdog`; the pipe watcher; the log writer. Details: [hal.md](hal.md), "Threads, executor and locking" |
| `chibio-reactor` | `cq-dispatch`, `cq-dispatch-ext`; the lanes `cq-lane-api`, `cq-lane-lifecycle`, `cq-lane-measure`; `coordinator` (maintenance and the data stream's full state); `adapters`; `script:<name>` (one per active script); `measure:<name>` (one per measurement in progress); `script-monitor`; `script-completions`; `shutdown`, `release` and `wedge-save` (the bounded exits); the pipe watcher; the log writer. No tokio, no SQLite |
| `chibio-supervisor` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-api`; `sup-hal`, `sup-datalogger`, `sup-manager` (spawn, poll and respawn that child); `sup-scan` (scans, device list, new reactor processes); `sup-r-<id>` (one per reactor process: spawn, `force_release`, ping, respawn); `sup-presence` (presence notices to the manager); `sup-publish` (the system state to the datalogger); `sup-time` (clock trust every 2 s, the newest commit time every 60 s from the database files' modification times); the pipe watcher; the log writer. No tokio, no SQLite |
| `chibio-datalogger` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-store` (`flush`, `open_experiment`, `close_experiment`); `ds-committer` (commits at the interval and at commit checkpoints, the WAL checkpoints); `ds-shutdown-writer`; the pipe watcher. No tokio |
| `chibio-manager` | a tokio runtime (`manager-rt`, 2 workers; a blocking pool for SQLite and `query`); `cq-dispatch` (presence notices, `ping`); `manager-live` (the datalogger subscription); `manager-presence-ping`; the pipe watcher |
| `chibio-web` | one tokio runtime: request handlers, per stream connection a `watch_next` loop and a keep-alive task |

Every thread of the HAL, the reactors, the supervisor and the datalogger
lives as long as its process (or its script or measurement); none is
created per request. Signals are handled by a plain handler or a
`signal-hook` thread, not tokio.

All waits in the HAL core and in the control threads of the reactor
process go through the `Clock` trait, and these threads register with the
clock as *participants*. On the system clock that is a plain wait. On the
virtual clock of the tests, time advances only when every participant is
blocked in a clock wait, which makes simulated runs deterministic and lets
a simulated day take seconds.

### 11.2 Lock order

"A < B" means: B may be taken while A is held, never the reverse. Locks
not listed are leaves (nothing is taken while they are held).

**Reactor process**

```
life  <  everything below               (maintenance thread: try_lock only)
host.op < host.inner < Slot.status < Slot.timers < { ctx.state, Timeline.base }
adapters.st (the step lock)  <  { Store, view, sampler, known_epoch }
status (RwLock), Store.inner, Store.hooks, sink.view, sink.fast, sink.alerts, manual table: leaves
```

| Lock | Protects | May be held across |
|---|---|---|
| `Inner.life` | lifecycle: experiment, run, the commit checkpoints | compiling scripts, joining script threads |
| `Inner.status` | the run state and phase (`lifecycle_state`), the last join error, HAL reachability | nothing |
| `ScriptHost.op`, `.inner` | start, stop, activate, deactivate; the loaded scripts | loading scripts, spawning threads. Script and monitor threads never take them |
| `Slot.status`, `Slot.timers` | a script's state, its timers and queued events | a handler's commit (state, timers, events) is one critical section under `timers`, so a checkpoint or a time shift sees it whole |
| `RawAdapters.st` | leases and applied outputs as the adapters believe them | the adapter thread's HAL calls. Only the adapter thread and shutdown take it; API and script paths use the leaf locks next to it |
| `Store.inner` | variables | nothing; hooks run after it is released |
| `DataSink.view`, `.fast`, `.alerts` | the keyed view the threads send from, the run context and time base, the alerts | in-memory work only; a send happens outside them |

The reactor has no database lock: its threads never wait for the disk,
only (in a thread's full state after a reconnect) for the datalogger to
read.

**Supervisor**

```
r.op (per reactor)  <  r.inner          hal_op, ds_op, mgr_op  <  the child's own lock (hal_child, ds_child, mgr_child)
scan (one scan at a time)  <  { reactors, hal_devices }
```

`r.op` serialises spawn, kill and restart of one reactor process and is
held across the termination wait of a restart; the same for `hal_op`,
`ds_op` and `mgr_op`. `r.inner` and the children's locks are held only
briefly, never across a call. The supervisor knows no experiment and has
no experiment lock.

**Datalogger**: `writer` < `board`. The board's lock is held only for
memory work: the committer copies what it commits out of the board,
writes without it, and takes it again to record the result, so the
senders' input and the subscriptions never wait for the flash.

**Manager**: std mutexes are held only in synchronous sections, never
across an `await`. `Lifecycle.op` (async; serialises create, end,
`add_device`, cleanup and delete) < a device's join sequence lock <
its join status; the live state's lock is a leaf.

**HAL**: state < executor queue; the bus lock covers one
select-and-transfer burst and is never held across a sleep
([hal.md](hal.md), "Threads, executor and locking").

**Web**: std mutexes are held only in synchronous sections, never across
an `await`; the semaphores of the two lanes are never nested.

### 11.3 Invariants and conventions

1. **One owner per thing.** Only the HAL touches the bus. Only the
   datalogger writes records, history and the stored state; only the
   manager writes experiment metadata and the pointer; the supervisor and
   the reactors have no database. Only the adapter thread drives outputs.
2. **One live process per device.** A reactor process holds its lock file
   for life; the supervisor starts a new one only once the old one is
   gone.
3. **Time through the clock.** Waits go through `Clock::wait_until` with a
   `Signal`. Intervals, deadlines and experiment time use monotonic time;
   wall time is only for the datalogger's timestamps. A reactor and its
   scripts see experiment time (`now()`) only.
4. **No lost wake-up.** The setter sets its flag, then raises the signal;
   the waiter clears the signal, then checks the flag, then waits. Used by
   script threads (stop), the monitor, the adapters and the maintenance
   thread.
5. **`Timeout` and `Unavailable` mean "unknown".** Never retry blindly;
   read the state again.
6. **On goes stale, off never does** (section 3.2).
7. **No API call waits for a script.** The longest wait is an activation
   that gives a just-deactivated script's thread up to 2 s to unwind, and
   otherwise asks the caller to try again.
8. **Script and adapter threads never wait for the disk, nor for the
   datalogger.** They send their updates one-way and non-blocking on
   their own connections; the datalogger numbers and stamps them. A send
   that finds the socket full closes the connection and loses that
   update; the thread's next full state carries the values again.
9. **A checkpoint is committed with the items it covers**, in one
   transaction, so the stored state never claims more or less than the
   data next to it.
10. **Effects of a handler apply on success, together** (section 6.6).
11. **The status lock is a leaf**, so `lifecycle_state` and `ping`
    answer while other threads sit in HAL calls. The supervisor's
    liveness decision uses `ping`.
12. **Store hooks run without the store lock** and must not block.
13. **A poisoned mutex is not fatal**: guards are recovered. Panics are
    handled where they matter: caught in command-queue handlers and in
    native script functions; a panic of the coordinator or adapter thread,
    or of any HAL thread, aborts the process so that it is restarted
    clean.
14. **Virtual clock**: a participant never blocks on something that only
    the passing of virtual time can release, except through the clock.

### 11.4 Timing constants

The constants that matter across components. Values in the safety
configuration are the defaults unless noted.

| Constant | Value | Where | Purpose |
|---|---|---|---|
| deadlines `DEFAULT` / `MEASURE` / `SCAN` / `STOP` / `LONG` | 30 / 60 / 60 / 120 / 120 s | `chibio-cq/src/service.rs` `deadlines` | free a caller from a hung peer |
| `LIVENESS` | 10 s | same | deadline of the supervisor's polls |
| `EVENT_WAIT_MARGIN` | 10 s | same | added to `max_wait` of `wait_events` and `watch_next` |
| `MAX_EVENT_WAIT` | 30 s | `chibio-api/src/hal.rs` | longest `wait_events` long poll |
| `MAX_WATCH_WAIT` | 10 s | `chibio-api/src/watch.rs` | longest `watch_next` long poll |
| `MAX_MESSAGE` | 4 KiB | `chibio-api/src/limits.rs` | longest command-queue message, header included |
| connect timeout | 1 s | `chibio-cq/src/client.rs` | |
| `SLOW_HANDLER` | 5 ms | `chibio-cq/src/server.rs` | a handler on a dispatcher that takes longer is counted and logged |
| `MAX_IN_FLIGHT_PER_CHANNEL` | 32 | `chibio-manager/src/server.rs` | requests per tarpc connection of the manager |
| watchdog toggle | 50 ms high, 150 ms low | `chibio-api/src/safety.rs` | legacy timing |
| watchdog boot wait | 2 s | same | reactors need power before the first bus access |
| `safety_tick` | 250 ms | `chibio-api/src/hal.rs` `HalConfig` | backstop period of the HAL's safety thread |
| `executor_stuck_after` / `bus_fault_after` | 5 s / 10 s | same | when the HAL stops the watchdog |
| `default_lease` (`min` / `max`) | 30 s (1 / 120 s) | `SafetyConfig` | lease duration; the adapters renew at a third |
| `max_heat_ttl` | 120 s | `SafetyConfig` | the adapters use min(this, 30 s), refreshed every 10 s |
| `max_uv_ttl` | 120 s | `SafetyConfig` | likewise |
| `max_pump_run` / `max_pulse` | 300 s / 3600 s | `SafetyConfig` | longest HAL-timed action |
| `interlock_read_interval` | 2 s | `SafetyConfig` | IR reads while heating |
| adapter `sample_interval` / `retry_interval` | 10 s / 2 s | `chibio-control/src/adapters/mod.rs` `AdapterConfig` | temperatures; retry after a failed HAL call |
| `poll_interval` | 2 s | `coordinator/mod.rs` `CoordinatorConfig` | HAL `info` poll of a reactor process |
| `HAL_POLL_DEADLINE` | 3 s | `chibio-control/src/main.rs` | deadline of those HAL polls |
| `HAL_POLL_FAILURES` | 3 | `coordinator/mod.rs` | failed polls before a pause (a refused connection pauses at once) |
| `manual_session_ttl` | 10 s | `CoordinatorConfig` | dead-man switch |
| `CHECKPOINT_DELAY` | 1 s | `chibio-api/src/limits.rs` | a thread's checkpoint at most this long after its first change |
| `MAX_UNSENT_EVENT_BYTES` / `MAX_HELD_BYTES` | 256 KiB / 4 MiB | same | events a sending thread keeps while the datalogger is away / the datalogger's queue of items not yet committed |
| `max_run` | 10 s | `chibio-script` `Limits` | |
| `stall` | 30 s | same | script thread without progress: wedged, the process restarts |
| `POLL_WAIT` | 2 s | `runtime/host.rs` | `max_wait` of the completion poller |
| `commit_interval` | 60 s | `chibio-datalogger/src/lib.rs` | the datalogger's commit of all devices |
| `wal_checkpoint_interval` | 900 s | same | `PASSIVE` WAL checkpoint after the first periodic commit past it |
| `COMMIT_RETRY` | 1 s | same | retry of a failed commit and of a commit checkpoint |
| `STOP_WAIT` | 30 s | same | the datalogger's wait for the reactors' last messages at its stop |
| `SHUTDOWN_LIFE_WAIT` / `SHUTDOWN_BOUND` / `RELEASE_BOUND` | 10 / 25 / 5 s | `coordinator/mod.rs`, `chibio-control/src/main.rs` | bounded shutdown of a reactor process |
| `--ping-interval` / `--max-poll-failures` | 5 s / 6 | `chibio-supervisor/src/main.rs` | liveness of the real-time children (HAL, reactors) |
| `--nonrt-liveness-timeout` | 60 s | same | the datalogger or manager that does not answer `ping` this long is stopped |
| `stop_grace` | 30 s | same | SIGTERM to SIGKILL for an unresponsive or restarted child |
| shutdown waits | manager 10 s, reactors 45 s, datalogger 40 s, HAL 30 s | `supervisor.rs` | stopped in this order |
| `--hal-ready-timeout` / `--reactor-ready-timeout` | 120 s / 600 s | `main.rs` | a new child must answer |
| respawn back-off | 1 s doubling to `--max-backoff` 60 s; reset after 60 s uptime | `children.rs` `Backoff` | |
| manager's join back-off | 1 s doubling to 60 s, no cap on attempts | `chibio-manager/src/lifecycle.rs` | retry of a failed join or resume step |
| `--rescan-interval` | 60 s | `main.rs` | periodic scan |
| clock trust loop / commit-time scan | 2 s / 60 s | `supervisor.rs` `time_loop` | |
| `SYSTEM_PUBLISH_INTERVAL` | 1 s | `supervisor.rs` | the supervisor looks for changes of the system state |
| real-time budget: soft / hard / re-promotion | 20 ms / 1 s / 60 s | `chibio-cq/src/rt.rs` | 11.6 |
| `TimeoutStopSec` / `RestartSec` | 150 s / 2 s | `deploy/chibiosq.service` | systemd |
| `KEEPALIVE_INTERVAL` | 3 s | `chibio-web/src/manual.rs` | manual session renewal |
| `RETRY` | 1 s | `chibio-web/src/live.rs` | a stream's `watch_next` loop after a failure |
| `GUARDS` / `MAX_FAN_OUT` / `URGENT_GUARDS` / `ACQUIRE_TIMEOUT` | 10 / 3 / 1 / 5 s | `chibio-web/src/backend.rs` | in-flight limit per connection |

How they fit together:

* Renewal periods are a third of what they renew (lease 30 s / 10 s,
  manual session 10 s / 3 s), so two renewals may fail before anything
  expires.
* A reactor process notices a dead HAL at its next poll (≤ 2 s) and a hung
  one after three polls (about 15 s). The supervisor decides that a
  real-time child hangs after six failed polls, which takes 30 s or more,
  and then allows 30 s for a clean exit. The non-real-time children (the
  datalogger, the manager) are judged by their exit or a much longer
  silence (60 s): under real-time load they may be slow without being
  stuck. The slower, coarser mechanism never fires before the finer one has
  had its chance.
* The chain of shutdown bounds is nested: reactor process 25 s <
  the supervisor's 30 s grace (restart) and 45 s (shutdown); the
  datalogger's 30 s wait for the reactors' last messages < its 40 s; the
  sum of the four stops (125 s) < systemd's 150 s.
* Deadlines (30 s and more) are an order of magnitude above normal call
  durations (milliseconds; a measurement a few seconds), so they fire only
  on a real hang.

### 11.5 What happens when something dies or hangs

| Event | Effect on hardware | Effect on the experiment | Recovery |
|---|---|---|---|
| A script throws, or exceeds a limit | none: the script stays active and keeps the outputs of its last good run | the run's effects are discarded; the script is invoked again at its next event; other scripts continue | `script_error` record and alert; "last run failed" on the status until the next good run |
| A script hangs | its outputs go off when the monitor finds it wedged (30 s stall, then the lease and TTL) | other scripts continue | the reactor process sends a commit checkpoint and restarts itself; the manager joins and resumes it from the stored state |
| A reactor process crashes | its outputs go off: at the latest by lease (30 s) and heater TTL, in practice at the respawn about 1 s later (`force_release`); HAL-timed pump runs end on time | only each thread's updates after its last checkpoint are lost (about 1 s; the datalogger commits the last consistent state when the connections end); other reactors are not affected; manual sessions end | the supervisor respawns it and sends a presence notice; the manager flushes, joins and resumes it from the stored state with a new time segment, and the reactor re-applies the outputs |
| A reactor process hangs | outputs stay as long as its adapter thread still renews them; otherwise off by lease and TTL | — | the supervisor's ping fails 6 times: SIGTERM, then SIGKILL, then as above |
| `chibio-hal` crashes or is killed | the watchdog stops: every reactor loses power | every reactor process pauses at its next poll; scripts keep their state | the supervisor respawns the HAL (back-off 1 s to 60 s); it boots, scans and initialises the chips; the reactor processes see a new HAL instance, take new leases, re-apply all outputs and continue |
| `chibio-hal` hangs | the HAL stops its own watchdog when an executor is stuck for 5 s, and cuts the power for 3 s at a time while the bus is unusable for more than 10 s; if the whole process is stuck the watchdog thread stops with it | reactor processes pause after three failed polls | the supervisor's `health` poll fails 6 times: SIGTERM, then SIGKILL, then as above |
| One reactor faults on the bus, or is unplugged | the HAL switches it off (`Faulted` / `Absent`); the others continue | that reactor's run pauses | resumes by itself when the device is Ready again, in any slot |
| `chibio-web` dies | none, except that manual outputs go off after 10 s | none | systemd restarts it; browsers reconnect by themselves and get a new manual session |
| A browser closes or loses the network | its manual outputs go off after 10 s | none | — |
| `chibio-supervisor` dies | every child shuts down through its parent pipe: the HAL switches off first and the reactors lose power (accepted) | every running reactor pauses with its stored state | systemd restarts the whole stack; the new supervisor starts every process afresh; the manager's ping brings the presence of the reactors and it resumes every member from its stored state |
| `chibio-manager` dies or hangs | none: running reactors go on | the outside is cut off; no experiment can be created, ended or resumed. The reactors and the datalogger are not affected | the supervisor restarts it (by its exit, or by the 60 s silence of its `ping`); its ping brings the presence; `running` reactors are left alone, a `loaded` one gets `stop` and a fresh join; half-created or half-ended experiments are marked for `cleanup` |
| `chibio-datalogger` dies | none | its uncommitted items are lost (at most one commit interval), marked by a `records_lost` event per device; no live system state meanwhile; resumes and ends wait; the reactors keep running and keep unsent events up to their cap | the supervisor restarts it; its stream starts with `reset` and the manager's clients reload; the reactors' coordinators reconnect and send their whole keyed view again |
| The database cannot be written (full, I/O error, busy for long) | none | the datalogger retries the commit and raises `datalogger/alert/commit`; its queue grows up to `MAX_HELD_BYTES`, then it stops reading, the senders' live sends close at `EAGAIN` and events beyond their cap are dropped and counted; the stack keeps running and that time's data are lost | reading resumes once a commit makes room |
| Power loss, or the controller reboots | everything off | commits since the last WAL checkpoint can be lost (see "Experiments and data"); the wall clock is untrusted until NTP or a user confirms it | systemd starts the stack; the manager resumes the members from their last durable state, giving each the experiment time to continue from (a downtime of 0 while the clock is untrusted), with timestamps marked tentative until the clock is confirmed (see "Time") |
| A thread spins at real-time priority | it is demoted at 20 ms of CPU time without a wait, so the HAL's safety threads and the watchdog keep running; if the demotion fails the kernel kills the process at 1 s | the demoted thread runs as an ordinary thread and gets its priority back at a wait after about a minute; after a kill the process is restarted (a reactor: restart, join, resume) | see 11.6 |

No path was found on which a timeout or a crash leaves an output *on*:
every failure ends in the safe direction for the hardware. The cost of a
failure is paid by the experiment (a pause, a gap), which is why the
timeouts above are chosen not to fire on components that are merely slow.

### 11.6 Real-time priorities and the budget

The HAL, the supervisor and the reactors run real time (`SCHED_FIFO`),
the datalogger, the manager, the web and `chibioctl` do not. The board has
one CPU, so the rules keep a spinning thread from starving what
guards the hardware.

* **One priority per process**, from `chibio_cq::rt::prio`: the HAL 40,
  the supervisor 35, a reactor 30, all below the kernel's interrupt
  threads (50). Every real-time thread of a process runs at its
  process's priority, so the HAL's intake, `hal-safety` and the watchdog
  cannot be starved by a reactor, nor the supervisor's monitoring by a
  reactor. Within a process the threads share the priority; the budget
  below bounds how long one can keep the CPU. The HAL's `cq-dispatch`,
  `hal-safety`, `hal-watchdog`, `hal-exec-*`, `hal-maint` and main
  thread (its shutdown: all-off), the supervisor's `cq-dispatch` and
  monitoring threads (`sup-hal`, `sup-datalogger`, `sup-manager`,
  `sup-scan`, `sup-presence`, `sup-r-*`) and all of a reactor's
  threads (dispatcher, lanes, `adapters`, `coordinator`, script,
  measurement and monitor threads) are real time. Every
  `cq-dispatch-ext`, the supervisor's `api` lane, `sup-publish`,
  `sup-time`, the log writer, the pipe watcher and `rt-budget` are
  `SCHED_OTHER`, nice 0; the datalogger and the manager are
  `SCHED_OTHER` in sessions (autogroups) of their own. Real-time threads
  use `SCHED_RESET_ON_FORK`, so nothing inherits a real-time priority.
* **A budget in every real-time process** (`rt::init_realtime`, early in
  `main`): before any thread goes real time the process sets
  `RLIMIT_RTTIME` (soft 20 ms, hard 1 s) and installs a `SIGXCPU`
  handler. At the soft limit the handler demotes the calling thread to
  `SCHED_OTHER`, resets the soft limit and sets a flag; the `rt-budget`
  thread logs the demotion (for a script it also counts in the script's
  status). The thread is promoted again only at its next wait (the end
  of a handler run, a dispatcher's `epoll_wait`, a loop's sleep), and
  not before about a minute after the demotion, because the kernel
  resets the counter only when a thread wakes as a real-time thread.
  Threads without a wait loop (`measure:*`, `shutdown`, `release`, the
  HAL's main thread) stay demoted, logged. At the hard limit the kernel
  kills the process: a reactor is restarted, joined and resumed; a
  killed HAL stops the watchdog and is restarted like any HAL crash; a
  killed supervisor takes the stack down.
* **The allocator is mimalloc** in every binary that links `chibio-cq`
  (feature `mimalloc`, on by default). The libc of the device build
  (Zig's) allocates through a per-CPU slot lock that is a flag retried
  in a loop without sleeping: on one CPU a real-time thread that
  preempted a lower thread holding the slot spun on it for ever (seen on
  the device: `hal-safety` spinning, the watchdog starved, the reactors'
  power cut). mimalloc allocates from thread-local heaps and its few
  locks are futexes, so a waiter sleeps and the holder runs. Bounded
  allocation time is not needed (no hard real time). C code (SQLite in
  the datalogger and the manager) still calls the libc allocator; those
  processes are not real time.
* **No allocation in the steady state** of `hal-safety`, `hal-watchdog`
  and the supervisor's monitoring loops where that is straightforward
  (they allocate nothing while nothing is due); the reactors allocate
  freely. This is defence in depth: with mimalloc and the budget an
  allocation cannot livelock.
* **No priority inversion on the control path.** Real-time processes
  wait only on real-time processes there; they log through the
  non-blocking `tracing` writer, which drops lines when its buffer is
  full; and everything a reactor sends to the datalogger is one-way and
  non-blocking, each thread on its own connection.
* `CHIBIO_RT=off` turns all of it off (`CHIBIO_RT_DEMOTION=0` only the
  demotion, for the hard-limit test); without the permission (an
  unprivileged process) the refusal is logged once and the process runs
  at normal priority. The kernel's real-time throttle
  (`sched_rt_runtime_us`) stays, so sshd and the way out stay alive.

---

## 12. Testing

The design goal "testable without hardware" shapes the code: hardware
behind `Backend`/`SlotBackend`, the HAL behind `Controller`/`Reactor`, time
behind `Clock`, the clock trust behind a trait, storage behind a path.
How to run everything is in [DEVELOPMENT.md](DEVELOPMENT.md).

Results of runs on the device are kept in [measurements/](measurements/):
the on-device validation (soak, flash writes, kill tests, watchdog timing,
load; the scripts are in `tools/validation/`), the thermostat's
convergence, the device test and the fault campaign. What is not tested yet is listed in [todos.md](todos.md),
"Tests and tooling" and "Before production use".

| Level | What is tested | With | Where |
|---|---|---|---|
| Unit | types and their JSON forms, the store, the adapters, timers, the database writer and readers (including crashes in the middle of commits), clock corrections, CSV export | plain `cargo test` | `#[cfg(test)]` modules and `tests/` of each crate |
| Golden traces | the chip drivers produce the same I2C register sequences and decoded values as the legacy program | a fake bus (`chibio-hal/src/fake.rs`) replaying traces recorded from the unmodified legacy `app.py` | `crates/chibio-hal/tests/golden.rs`, `tests/fixtures/golden/` |
| Characterisation | the control math of the standard scripts (thermostat, OD regulation, zigzag) gives the same outputs as the legacy functions | vectors exported from the legacy program | `chibio-control/src/runtime/tests/std_scripts.rs`, `tests/fixtures/vectors/` |
| HAL core | leases, TTLs, interlock, envelope, fault model, scan, power-cycle escalation, timing of pump stops, concurrency | a mock backend, and the simulator on a virtual clock; the real drivers on the fake bus | `crates/chibio-hal-core/tests/`, `crates/chibio-hal/tests/` |
| Reactor runtime | scripts → store → adapters → HAL core → simulator: lifecycle (join, resume, run, stop), activation, failures, resume after a crash, manual sessions, the data stream the reactor sends | in-process, virtual clock; a dropped `Coordinator` behaves like a crash | `chibio-control/src/coordinator/tests/`, `runtime/tests/` |
| Command queue | round trips, deadlines, error mapping, `EAGAIN` on each side, hello mismatches, reconnects, message sizes (every message type below 4 KiB), latency, a soak; the allocator livelock on one CPU (device only) | fake services over real sockets | `crates/chibio-cq/tests/` |
| Datalogger | the data stream (versions, checkpoints, `Reset`, `flush`), commits and crashes in the middle of them, the subscription | the real datalogger over the command queue, with senders in the test | `crates/chibio-datalogger/src/tests.rs`, `tests/cq.rs` |
| Manager | the experiment lifecycle (create, end, half-created and half-ended experiments, `cleanup`), joins and resumes from presence notices, the live state, `state`, `watch_next`, `history`, `records`, `query`, the offline mode | the real manager and datalogger in process, fake reactors and a fake supervisor served over the command queue | `crates/chibio-manager/tests/` |
| Web | every route, the stream protocol, manual sessions, the lanes | the web service in front of the real manager and datalogger, with fake reactors and a fake supervisor | `crates/chibio-web/tests/` |
| Full stack | the real binaries (supervisor, HAL on the simulator, datalogger, manager, reactors) as processes: kill −9 of a reactor process, the HAL and the supervisor (the children exit through the parent pipe, the stack comes back and the runs resume); the manager learning the reactors from presence notices; clean restart; end and export; clock trust; pointer repair | `chibio-supervisor --backend sim` | `crates/chibio-supervisor/tests/full_stack.rs` |
| Corner cases and faults | the standard scripts in corner cases; bus, sensor and actuator faults, stopped and killed processes, random mixes of them ([FAULT-TEST-PLAN.md](FAULT-TEST-PLAN.md)) | scenarios with continuously checked invariants, in-process on the simulator or with the real binaries | `crates/chibio-testkit/tests/` |
| Script tests | a user's script before it is used | `chibioctl script test <file> --sim <duration>`: the whole reactor runtime on an in-process simulator and virtual clock; hours run in seconds. See [controlscripts.md](controlscripts.md), "Testing a script" | `crates/chibio-testkit/src/bin/chibio-script-test.rs` |
| On the device | the cross-compiled test binaries; hardware tests against real reactors, under the device rules | `deploy/device-test.sh`; hardware tests are `#[ignore]`d by default and hold the hardware lock | device |
| Device fault campaign | the stack on the device under I2C faults and process lock-ups ([FAULT-TEST-PLAN.md](FAULT-TEST-PLAN.md), sections 4.2 to 5.3) | `deploy/fault-campaign.sh` | device |

**The legacy harness** (`tools/legacy_harness/` on the branch
`legacy_harness`) imports the unmodified legacy `app.py` on a development machine with fake hardware modules and
exports two kinds of reference data, checked in here as `tests/fixtures/`:
register-level I2C traces of its hardware functions, and input/output
vectors of its control functions.
The export is deterministic; `export.py --check` verifies that the
committed fixtures match a fresh run. This is what "close to legacy" is
checked against: given similar culture behaviour, the legacy program and
this one produce identical or very similar control output.

**The simulator** (`chibio-sim`) models what the control loops react to:
logistic growth depending on temperature, dilution by pump run time,
optical density through the legacy calibration curve (so a controller
using the legacy formulas recovers the true density), LED light and
fluorescence in the spectrometer bands, and a first-order thermal model
with the three thermometers. It can inject faults: unplug and replug,
NACKs, bus jams, power loss, wrong sensor readings. Because it sits *below* the HAL core,
simulated runs exercise the real leases, TTLs, interlock and envelope.

**Rules for tests that heat** on real hardware are part of the device
rules (the `deploy-and-run-on-device` skill): targets at most 37 °C.

---

## 13. Design decisions and their reasons

| Decision | Reason |
|---|---|
| The web UI and experiment control are separate processes | In the legacy program the web server's worker timeout could kill running experiments, and hardware was initialised when the web module was imported. A stateless web service can be restarted freely |
| One process (the HAL) owns the bus | All reactors share one multiplexed bus; two processes switching the multiplexer corrupt each other's transfers. A single owner serialises access without locks between processes and is the natural owner of the watchdog |
| The HAL offers coarse, atomic operations, not register access | Multi-step protocols (select, configure, integrate, read, restore lights) must not interleave with other clients. Atomic operations per reactor remove the need for a client-side lock that could leak |
| The HAL is a safety layer, not a control layer; the thermostat is a script | Control policy in the single point of failure would be untestable without hardware. The HAL only guarantees that the heater goes off if its controller stops |
| Leases per resource, not per reactor | A control loop leases exactly what it drives. If it dies, only its outputs go safe; the other loops on the same reactor continue |
| Every output is bounded in time (lease, TTL, timed runs) | A crashed or hung client must not leave an actuator on. In the legacy program a silently dead thread did |
| One process per reactor | Fault isolation: a wedged or crashed reactor process is restarted without touching the others. Memory is not a constraint |
| A supervisor binary instead of one systemd unit per process | Fewer units to install; one place for restart policy, scanning, the presence notices, the system state and the clock trust. It has no database, no Rhai and no experiment state, so it is small enough not to fail. A supervisor crash restarts the whole stack |
| The experiment lifecycle and the outside clients' backend are the manager's, a process of its own | The supervisor must stay small and real time; the manager needs SQLite, Rhai and tokio and may be slow. The web and `chibioctl` reach the stack only through it, so there is one place for every rule and nothing outside can queue in front of the control path |
| The datalogger is the only writer of records, history and stored state | One writer batches the commits (fewer flash writes), numbers and stamps everything in one place, and keeps SQLite out of the real-time reactors. The reactors send keyed changes one-way and never wait for it |
| On a normal stop, everything is switched off | The watchdog cuts the power anyway when the HAL exits; an explicit all-off makes the state unambiguous |
| A reactor is identified by its device ID, not its slot | Data and control state follow the vessel when cables are replugged during a days-long experiment |
| Rust for the system | No garbage-collection pauses near the watchdog, small static binaries, strong typing where safety lives. Cross-compiling for the device is routine |
| Static musl binaries | Independent of the old glibc on the device |
| Rhai for the control loops | Embedded and sandboxed (no files, no network, cannot crash the host), with operation and size limits; scripts can be edited and tested without rebuilding. All control loops, including the standard ones, use the same mechanism users have |
| Scripts access device variables directly (`hw.heater.duty = u`) | Reads like the control law it implements; every write is still checked against ownership, type and range |
| Separate standard scripts for moving the liquid, measuring and regulating, coordinated by the condition `chemostat.settled` | Each is short and can be replaced alone; more measurements can be added without changing the others |
| Event-driven scripts without `sleep`; effects apply on return | A sleeping handler cannot be interrupted, checkpointed or deadline-checked cleanly, and it guesses when a pump has finished. Handlers as short transactions make failure and resume simple |
| Missed timer runs execute once | After downtime a loop should act on the current state once, knowing how much time passed, not replay every missed tick |
| The script library is copied into the experiment folder at its creation, with hashes in the database; scripts never travel over the command queue nor sit in the database (user, 2026-12-15) | An experiment must not change behaviour because somebody edited the library; the data stays attributable to the code that produced it; messages stay small |
| Reactors join an experiment once; scripts are switched individually | Experiments have phases that need different controllers while time and recording run through; manual control must stay possible for unowned actuators |
| A manual command for an actuator that a script owns is refused, naming the owner | Two writers on one actuator produce behaviour nobody intended; the user gets a clear reason |
| Manual control lives only while a client is connected | A browser that crashes during a manual pump run must not leave the pump running |
| A command queue (`SOCK_SEQPACKET`, MessagePack, at most 4 KiB per message, an absolute deadline per request) inside the stack; tarpc over JSON only between the manager and the web and `chibioctl` | No tokio, JSON or blocking pool on the control path, no thread created per request, sends that never block. One method table per service serves both transports. The outside keeps readable JSON and typed clients |
| A send that finds a full buffer is an error, and closes the connection of a reply or a stream item | A stalled peer must not build a queue that drains later (stale "on" commands) nor block a real-time sender |
| No automatic retries in the command-queue layer; generous deadlines | Operations are not idempotent. Deadlines that fire on a slow but working component caused repeated doses and failed scripts; safety does not depend on deadlines |
| Reactors push their state to the datalogger as a one-way keyed stream; clients get it through one subscription and `watch_next` | The reactor never waits for a reader; a restart or a lost message is repaired by the next full state; nobody polls a reactor or the supervisor |
| One SQLite database per experiment, in WAL mode, with a WAL checkpoint by the datalogger every 15 min | Events, history and the stored state commit atomically in one transaction; far fewer flash writes than files synced every minute; data readable with standard tools during a run. A crash of any process loses nothing committed; only a power loss can cost the minutes since the last sync, which is acceptable for a controller that falls back to a slightly older state |
| The datalogger commits every 60 s and at commit checkpoints (`run`, `stop`, the end of a connection) | The time scale of the experiments is minutes; extra commits cost flash writes without changing what a resume can do |
| No sample records and no script `record(map)`: history rows are the changed `record: true` variables at each checkpoint, filled forward by readers | One mechanism for what is shown and what is stored; an unchanged variable costs nothing. Accepted: one value per variable and checkpoint |
| CSV only as an export | The stored form keeps types, events and time corrections; CSV is derived on demand |
| After a restart with an untrusted clock: resume at once, assume a zero gap, mark timestamps tentative, correct them later | A culture must not wait for a network time server. Control uses monotonic time; only the timestamps need the wall clock, and they can be corrected when it is known |
| A confirmed time sets the system clock | One notion of wall time on the device, for logs and data alike, instead of an application-level offset |
| One real-time priority per process (HAL above supervisor above reactors), an `RLIMIT_RTTIME` budget with demotion in every real-time process, mimalloc as the allocator | The HAL's safety threads and the watchdog must not be starved by a script or a spinning lock on the one CPU; a split of priorities inside a process needs a concrete failure to justify it; the libc allocator's spinning lock livelocked the device |
| The hardware watchdog timing is the legacy one | Its trip time is a property of the hardware; the legacy values are known to work |
| A thermal interlock and an actuator envelope in the HAL | Protection of the hardware and the cultures must not depend on any script being right. |
| Control loops and device handling stay close to the legacy program, including its quirks | The quirks very often fix a real hardware issue. Suspected improvements are collected ([todos.md](todos.md)) rather than applied silently |
| The UI holds no business logic | One place for every rule (the backend), usable alike from the browser, `chibioctl` and scripts; the UI cannot disagree with the controller about the state |
| The browser app has no build step | The device and its users have no JavaScript toolchain; a file can be edited and reloaded |
| No compatibility, for now | The software has no installed base: database schemas, checkpoints, RPC and HTTP interfaces and scripts may change freely between versions. This will change once it is in production use |
| No software upgrades during an experiment | In-flight state (checkpoints, timers, script memory) never has to survive a version change |
| No authentication | The device is operated on a trusted laboratory network |
