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
| [rpc-methods.md](rpc-methods.md) | the method tables of the command queue: ids, lanes, kinds, deadlines, callers |
| [controlscripts.md](controlscripts.md) | the scripting API and how to write a control script |
| [usermanual.md](usermanual.md) | the web interface, `chibioctl`, setup notes |
| [DEVELOPMENT.md](DEVELOPMENT.md) | building, testing, deploying |
| [FAULT-TEST-PLAN.md](FAULT-TEST-PLAN.md) | the corner-case and fault-injection tests |
| [debugging/](debugging/README.md) | tracing the I2C bus on the device |
| [openissues.md](openissues.md), [todos.md](todos.md) | known problems, planned work |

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
| Control loops are easy to change | Control loops are scripts (Rhai), attached per reactor. They own actuators, declare controller variables and react to events. Rust provides the HAL, the runtime and the safety |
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
        mgr["chibio-manager"]
        sup["chibio-supervisor"]
        ra["chibio-reactor, device A"]
        rb["chibio-reactor, device B"]
        hal["chibio-hal"]
        dl["chibio-datalogger"]
        db[("experiment.sqlite")]
        st[("state: current experiment, time confirmation")]
    end
    hw["I2C multiplexer and reactors, watchdog pin"]

    browser -- "HTTP and SSE, port 5000 (configurable)" --> web
    web -- "tarpc/JSON sockets" --> mgr
    ctl -- "tarpc/JSON sockets" --> mgr
    sup -- "spawns, monitors" --> hal
    sup -- "spawns, monitors" --> dl
    sup -- "spawns, monitors" --> mgr
    sup -- "spawns, monitors" --> ra
    sup -- "spawns, monitors" --> rb
    sup -- "presence notices" --> mgr
    sup -- "system state" --> dl
    mgr -- "join, resume, run, stop, forwarded calls" --> ra
    mgr -- "join, resume, run, stop, forwarded calls" --> rb
    mgr -- "forwarded calls" --> hal
    mgr -- "forwarded calls" --> sup
    mgr -- "record, flush, listen" --> dl
    ra -- "hal.sock" --> hal
    rb -- "hal.sock" --> hal
    ra -- "values, events, checkpoints" --> dl
    rb -- "values, events, checkpoints" --> dl
    hal -- "I2C, GPIO" --> hw
    dl -- "records, history, state" --> db
    mgr -- "metadata, reads" --> db
    mgr -- "pointer" --> st
    sup -- "time confirmation" --> st
```

Inside the controller the processes talk through the **command queue**
(section 3.2): Unix sockets with one message per request, reply or
one-way message. There is no shared memory. The web and `chibioctl`
reach the stack only through the manager, over tarpc with JSON; the
diagram shows one arrow for both. The reactors push their state to the
datalogger as a stream; the manager subscribes to it and serves it to
the clients.

---

## 2. Components and responsibilities

### 2.1 Processes

| Process | Started by | Count | Responsibility |
|---|---|---|---|
| `chibio-supervisor` | systemd (`chibiosq.service`) | 1 | Starts, monitors and restarts the HAL, the datalogger, the manager and the reactor processes. Sends presence notices to the manager, publishes the system state to the datalogger, owns the clock trust state. Serves `ControlService`. Does no hardware work and holds no experiment state |
| `chibio-hal` | supervisor | 1 | The only process that touches I2C and GPIO. Offers coarse, atomic operations per reactor. Enforces leases, TTLs, the thermal interlock and the actuator envelope. Detects faults per reactor. Toggles the watchdog. Holds no control loops |
| `chibio-reactor --device <id>` | supervisor | one per connected reactor | One reactor's control: the variable store, the adapters that keep the hardware at the desired values, the script runtime. Every key has one owner thread, which sends it, with its events, to the datalogger on a connection of its own. No SQLite. Serves `ReactorControl` |
| `chibio-datalogger` | supervisor | 1 | The data stream: keeps each reactor's state (each owner's part as of its last checkpoint), numbers the events and converts the senders' stamps to experiment time, derives the history rows, writes what the devices the manager named send to the experiment database in batches, and relays everything to its one subscriber, the manager. Not real time |
| `chibio-manager` | supervisor | 1 | The experiment lifecycle (create, end, names, notes, clean-up, export), the joins and resumes of the reactors, all other database work, the live data for clients (`state`, `watch_next`, `history`, `records`, `query`), the journal (`logs`). The one door for the web and `chibioctl`; forwards their calls to the HAL, the reactors and the supervisor. Not real time |
| `chibio-web` | systemd (`chibiosq-web.service`) | 1 | HTTP API and static files of the web app. Forwards requests to the manager and relays its live data to the browsers. No business logic, no data |
| `chibioctl` | the user | on demand | Command-line client of the manager; runs scripts on the built-in simulator (`script test`, through `chibio-script-test`); offline reads and export (through `chibio-manager --offline`) |
| browser | the user | any number | The web app: displays the controller variables the backend publishes, sends commands |

### 2.2 Crates

| Crate | Kind | Content | Uses |
|---|---|---|---|
| `chibio-clock` | lib | `Clock` trait (`now`, `wall`, `boot_ns`: `CLOCK_BOOTTIME`, which all processes of a boot read alike, `boot_id`), `SystemClock`, `VirtualClock`, `Signal`, `MonoTime`, `EpochMs` | — |
| `chibio-api` | lib | The contracts: identifiers, HAL types and traits (`Controller`, `Reactor`, `HalAdmin`), `Backend`/`SlotBackend`, `SafetyConfig`, variable types, `ReactorControl`, `ControlService`, the data-stream types (keys, entries, batches, records, `watch`), the message bounds (`limits`), `ClockTrust`. No implementations | clock |
| `chibio-cq` | lib | The command queue: the `SOCK_SEQPACKET` transport, the codec, the server (dispatcher, lanes) and client, the service tables of the HAL, reactor, supervisor, datalogger and manager (`services/`), the key owner's data sink (`DataSink`), the lane timers, the real-time setup (`rt`), the logging (to journald, without blocking; `logging`), the parent pipe, pid locks; also mimalloc, the global allocator of every binary | api |
| `chibio-manager` | lib + bin | The manager: the outside clients' tarpc services (`control.json.sock`, `hal.json.sock`, `reactors.json.sock`), generated from the command queue's tables and forwarded over `CqMux`; the experiment lifecycle; the datalogger subscription and its window; `state`, `watch_next`, `history`, `records`, `query`; `logs` (the journal through `journalctl`); offline mode; the generated async and blocking tarpc clients; `storage` (experiment folders and metadata, the pointer, CSV export pages); `download` (the data zip or one CSV file, streamed) | api, cq, datalogger (the database's write side, for the experiment metadata), script, store-read |
| `chibio-hal-core` | lib | The HAL logic, generic over a backend: routing by device, executors, leases and TTLs, interlock, envelope, fault model, scan, watchdog gating | api, clock |
| `chibio-sim` | lib | Simulator backend: physics (growth, dilution, optics, heat) and fault injection | api, clock |
| `chibio-hal` | bin `chibio-hal` (+ `chibio-hal-client`) | Real backend: Linux I2C and GPIO, chip drivers, bus with retries, hardware lock; the HAL server (command queue); a fake bus for tests | hal-core, sim, cq |
| `chibio-store-read` | lib | Read-only access to experiment databases: records, sample values, stored state, the scripts' copies, downsampled history | api, clock |
| `chibio-script` | lib | The Rhai engine and the loader of a script's top level: the script API, declarations, `inspect`, the configuration checks (`check_config`), the script library (roots, system scripts; reading a script of an experiment's copy against its SHA-256), the standard variables' metadata. No runtime, no tokio, no SQLite | api, clock |
| `chibio-datalogger` | lib + bin | The datalogger: the board (per-owner consistent state, held items, the open experiment), the committer, the subscription, the write side of the experiment database (`db`) | api, clock, cq, store-read |
| `chibio-control` | lib + bin `chibio-reactor` | `store` (variables), `adapters`, `runtime` (running scripts: handlers, timers, threads, their data sinks), `reactor` (lifecycle, the adapters thread with the HAL poll, the lanes' data sinks, `ReactorControl`). No SQLite | api, clock, cq, script |
| `chibio-supervisor` | bin | Child processes, presence notices, the system state, `ControlService`, clock trust | api, clock, cq |
| `chibio-web` | bin | axum HTTP server, `/api/v2`, live stream, embedded frontend | api, manager |
| `chibioctl` | bin | CLI | api, manager, clock |
| `chibio-testkit` | lib + bins, for tests only | Scenarios with fault injection, in process or against the real binaries, and invariant checks; the device fault campaign (`chibio-fault-campaign`); `chibio-script-test` (the script test on the simulator, not deployed) | api, clock, control, datalogger, hal-core, manager, cq, script, sim |

Outside `crates/`: `scripts/std/` (the standard control scripts),
`web/` (the browser app), `deploy/` (build and deploy scripts, systemd
units), `tests/fixtures/`
(reference data recorded from the legacy program).

`chibio-api` is the contract between the components. The HAL traits have
three implementations: `HalCore` (in process, over the real backend or the
simulator), the command-queue client (`chibio_cq::services::hal::HalClient`),
and fakes in tests; the manager's tarpc facades implement them too for the
web and `chibioctl`. Code above the HAL is written against the traits and
does not know which one it has.

### 2.3 Who owns what

| Concern | Owner | Others |
|---|---|---|
| I2C bus, GPIO, watchdog pin | `chibio-hal` | nobody else opens the devices; a file lock (`/tmp/chibio-hw.lock`) and a check for a running legacy program guard against a second user |
| Limits on outputs (heater cut-off, duty and level caps, longest pump run, TTLs) | `chibio-hal` (`SafetyConfig`, from its configuration file) | the reactor process reads it from the HAL's `hal_info` and derives the ranges of the raw variables from it. The set-point cap is hard-coded |
| Which slot a device is in | `chibio-hal` (scan) | everybody else addresses reactors by device ID |
| Who may drive an actuator now | the reactor's variable store (owner per resource) | mirrored into HAL leases by the adapters; the HAL enforces the lease |
| Desired values of actuators, sensor values, script variables | the reactor's variable store | scripts and API calls read and write through it; the UI shows the reactor's controller variables |
| Control algorithms | the scripts of a reactor | the runtime only schedules them and applies their effects |
| What a reactor sends (its keys, its events) | per key its owner thread in that reactor's process (6.10) | the datalogger receives it |
| Numbers, experiment times, history rows and the stored state of a reactor; commits to the experiment database; the WAL checkpoint | the datalogger | readers open the database read-only |
| Which values and events belong to the experiment | the writer: each reactor tags every value and event it writes with the experiment id of its `run`, from `run` to the end of `stop` (6.10) | the datalogger stores only what is tagged with the open experiment's id |
| The experiment's id (random, 64 bits) | manager, at the creation (in the `experiment` row) | the datalogger reads it when it opens the experiment and answers it; the manager sends it with `run` |
| The time base (`time_base` rows) | the datalogger (a boot's row when it opens the experiment in a boot without one, the first at the creation's real time; `real` of the current row, 8.4) | the manager reads a boot's offset and segment from `open_experiment`'s answer for the joins |
| The experiment's scripts (copy of the library in `scripts/`, with their hashes in the database) | manager, at the creation; never changed afterwards | reactors read the files and check the hashes |
| The experiment (name, creation, end, notes, reactor names), the pointer to the current experiment | manager | the datalogger opens the pointer's experiment at its start; the manager tells it of changes |
| Joining, resuming and stopping the reactors; each member's scripts and whether its join is confirmed | manager (its `members` table) | it acts on the supervisor's presence notices |
| What a client sees (current values, history, records) | manager | web and `chibioctl` ask only it |
| Clock trust; setting the system clock | supervisor | the datalogger reads it from the system state and anchors the experiment's time base while it is trusted (8.4); reactors keep no trust state and stamp what they send with boot time only |
| Child processes | supervisor | systemd only supervises the supervisor and the web service |
| Presentation, user interaction | the browser app | it holds no state the backend does not have, except what the user is typing |
| Manual-control sessions | created by the client (web: one per open page), kept alive by `chibio-web`, enforced by the reactor process | — |

---

## 3. Communication

### 3.1 Services and sockets

| Service | Server | Sockets | Served |
|---|---|---|---|
| HAL | `chibio-hal` | `<dir>/hal.sock`, `hal.ext.sock` | `Controller`, `Reactor` (per device ID), `HalAdmin` |
| reactor | `chibio-reactor` | `<dir>/reactor-<device-id>.sock`, `.ext.sock` | `ReactorControl` |
| supervisor | `chibio-supervisor` | `<dir>/control.sock`, `control.ext.sock` | `ControlService` |
| datalogger | `chibio-datalogger` | `<dir>/datalogger.sock`, `datalogger.ext.sock` | the data stream, `flush`, `listen` |
| manager (stack side) | `chibio-manager` | `<dir>/manager.sock` | presence notices, `ping` |
| manager (clients) | `chibio-manager` | `<dir>/control.json.sock`, `hal.json.sock`, `reactors.json.sock` | tarpc/JSON: everything the web and `chibioctl` may call |

The method tables (ids, lanes, kinds, deadlines, callers) are in
[rpc-methods.md](rpc-methods.md). The socket directory `<dir>` is the
`--socket-dir` argument, else `$CHIBIO_SOCKET_DIR`, else `/tmp/chibio`. The
systemd unit uses `/run/chibio`, which is also the default of `chibioctl`.
The supervisor passes its directory to its children.

Each serving process of the stack has two listeners: `<name>.sock` for
the stack's own processes, and `<name>.ext.sock` for the manager, served
by a second dispatcher thread. Both dispatchers run at the process's
priority (real time in the HAL, the supervisor and the reactors; see
"Real-time priorities"): the handlers take the same locks either way, and
a normal-priority dispatcher preempted while it holds one would make the
process's real-time threads wait.

A server creates the directory (mode 0700) if it is missing and binds the
socket with mode 0600. If a socket file exists, the server first tries to
connect to it: if that succeeds another instance is running and the server
exits; otherwise the stale file is removed. A reactor process, the
datalogger and the manager also hold an exclusive lock file
(`reactor-<device-id>.lock`, `datalogger.lock`, `manager.lock`, with the
pid inside) for their whole life, so that there is never more than one
process of a kind.

Who calls whom:

| Caller | Callee | For |
|---|---|---|
| web, chibioctl | manager | everything: experiments, `state`, `watch_next`, `history`, `records`, `query`, `logs`, export; the calls it forwards (below) |
| reactor | HAL | `Reactor` operations for its own device; `hal_info` (start, `started_at`, safety configuration); `wait_events` |
| reactor | datalogger | `value`, `event`, `clear`, `checkpoint`, one-way, one connection per key owner (6.10) |
| supervisor | HAL | `hal_info` and `health` (liveness and the `hal/…` keys), `scan`, `devices`, `force_release`, `reset_fault`, `reset_heater_lock` |
| supervisor | reactors, datalogger, manager | `ping` or `health` (liveness) |
| supervisor | datalogger | `value` for the system state, one-way, on its own connection (no events) |
| supervisor | manager | presence notices, one-way |
| manager | supervisor | `presence_ping` (one-way); `time_status`, `confirm_time`, `rescan`, `restart_reactor`, `reset_*`: its own and forwarded |
| manager | reactors | `join`, `resume`, `run`, `stop`, `add_script`, `lifecycle_state`; forwarded: `set_value`, manual control, script activation, `manual_measure` |
| manager | HAL | forwarded calls (`chibioctl hal …`, `sim …`) |
| manager | datalogger | `open_experiment` (answers the experiment's id and this boot's time base row), `close_experiment`, `flush` (with or without sync); `listen` (its one subscription) |

Nobody inside the stack waits on the manager: the supervisor's presence
notices are one-way and never block it.

The operations of the HAL are described in [hal.md](hal.md), "Interface".
The operations of `ReactorControl` and `ControlService` are documented on
the traits in `crates/chibio-api/src/control.rs`; sections 5 and 6 below
explain what they do.

### 3.2 Transport

**Inside the stack** (HAL, reactors, supervisor, datalogger, manager's
stack side) the transport is `chibio-cq`:

* Unix sockets of type `SOCK_SEQPACKET`: one message per request, reply or
  one-way message, with a fixed header and a MessagePack body. A message
  is at most 4 KiB (`MAX_MESSAGE`), header included; there are no
  fragments. Messages are small by design and carry nothing nobody reads;
  there are no bounds per key, value or list. Lists that really exceed
  4 KiB are split (an owner's keys to the datalogger, resume chunks,
  `wait_events`, the manager's pages); texts are cut where they are made
  (`MAX_EVENT_TEXT`). A message that doesn't fit fails where it is
  encoded: a call gets a local `TooLarge` error, a one-way message is
  dropped with a warning, a reply that doesn't fit drops the connection
  (logged; the caller sees a lost connection). Large data go through the
  database.
* A connection starts with a hello (service, build version, client name,
  instance id). A server refuses a client of another build version and
  logs it.
* **No tokio, no JSON, no thread per request.** Each listener has one
  dispatcher thread. It checks a request's deadline and answers it at once
  (`Inline` methods, which only take leaf locks), hands it to a thread that
  exists already (in the HAL an executor, `hal-maint`, `hal-safety` or the
  event hub), or queues it on a fixed lane thread (`api`, `lifecycle`,
  `measure`, `store`). Any thread can send the reply. Nothing blocks in
  the dispatcher.
* **Sends never block.** A full socket buffer (`EAGAIN`) is an error at the
  queue's level: a request fails with `Unavailable` and was not delivered;
  a reply or a stream item that finds the buffer full closes the
  connection; a key owner's data sink keeps what did not go and sends it
  after a back-off (6.10). Send buffers are 256 KiB on call connections,
  1 MiB on multiplexed connections and subscriptions, and 32 KiB on a data
  sink's connection (`DATA_SINK_BUFFER`), set with
  `SO_SNDBUFFORCE` (without `CAP_NET_ADMIN` the kernel caps them at
  `net.core.wmem_max`; a warning is logged).
* **Closing drops no request.** A server reads and dispatches everything
  queued on a connection before it closes it, so the requests of a client
  that sent and then gave up or exited (a switch-off) are still carried
  out.
* **Client side.** One connection per (client, thread), made at the first
  call, so no call waits for another thread's. A call sends its request
  right behind the hello and waits for the reply until its deadline plus
  250 ms. A multiplexed client (`CqMux`, used by the manager) shares one
  connection among its callers.
* **Order only within a connection.** One connection's messages are
  processed in the order they were sent. Between connections there is no
  order: the messages of two threads (two connections) may be read in
  either order, whatever the order in which they were sent. Threads that
  don't synchronise are unordered anyway; where order across threads
  matters, the design does not rely on the transport (one sender per key
  and the stamped clears of 6.10, and the drains of 7.7).
* Messages are the serde forms of the `chibio-api` types in MessagePack
  with named fields. The same service tables also generate the tarpc
  services of the manager.

**Outside** (web, `chibioctl`) the manager serves
[tarpc](https://crates.io/crates/tarpc) (version pinned) over Unix domain
sockets, length-delimited frames, **JSON** codec, generated from the same
tables. Durations inside data types are seconds as floats. JSON cannot
carry NaN or infinity: the manager refuses a reply holding one
(`Internal`) and its clients a request holding one (`InvalidArgument`),
instead of sending `null` (which in an entry would be a null value). Every method
takes the caller's absolute deadline as an extra argument. At most 32
requests per tarpc connection are in flight (the excess is rejected at
once); the manager sends at most 30 ordinary requests per target on to the
command queue (a request waits for its turn until its deadline), and
switch-offs and the reactor's session releases and stops use a connection
of their own, so they never wait behind a full one. The manager applies
the kinds below too: it does not forward a `read` or `mutate` request
whose deadline has passed (e.g. one that sat in a stopped manager's
socket), but forwards `always` and `safety` requests even late (trying
for at least 1 s to get them out, and on a task of its own, so a caller
that gives up does not cancel them). The services are only
callable from Rust; debugging and scripting from a shell go through
`chibioctl` (`--json` for machine-readable output).

How a server treats a request whose deadline has already passed depends on
its kind (given per method in rpc-methods.md):

| Kind | Rule | Examples |
|---|---|---|
| `read` | not started once its deadline has passed: dropped by the dispatcher, by a lane when its turn comes | `ping`, `info`, `hal_info`, `health`, `lifecycle_state`, `wait_events` |
| `mutate` | the same; the deadline is passed down so the HAL also drops it from an executor queue when the job starts. A request that timed out can therefore not act later | HAL `acquire`, `renew`, `set_outputs` with a non-zero level, `run_pump` with a duration, `pulse`, `scan`; reactor `manual_set` |
| `always` | always executed | lifecycle operations (`join`, `resume`, `run`, `stop`, `deactivate_*`), `set_value`, `manual_keepalive`, `release_manual`, the datalogger's `flush` |
| `safety` | always executed, never refused; in order in the executor queue (only the HAL's own safety passes and all-offs go to the front: hal.md 9.2) | HAL `release`, `stop_pumps`, `set_outputs` with all levels 0, `run_pump` with duration 0, `all_off`, `all_off_everywhere`, `force_release` |

The rule behind it: **an operation that switches something on must not run
after its caller gave up; an operation that switches something off must
never be dropped.** The reactor process applies the same rule to a `join`
that waits for its lifecycle lock: it does nothing if its deadline passed
while it waited; deactivation and `stop` always run.

A second rule protects against stale requests that are still within
their deadline: every output request carries a **per-lease sequence
number**, and the HAL refuses a lower one than it applied (the refusal
reaches the caller as `Timeout`). Switch-offs are never refused. The
manager forwards outside clients' output requests with number 0, which
is never refused and checks nothing. Details: [hal.md](hal.md) 2.10.

### 3.3 Deadlines

Every call carries an absolute deadline (`CLOCK_BOOTTIME` nanoseconds):
now plus the default of its group (`chibio_cq::service::deadlines`),
unless the caller overrides it.

| Group | Default | Methods |
|---|---|---|
| `DEFAULT` | 30 s | everything not listed below |
| `MEASURE` | 60 s | reactor `manual_measure` |
| `SCAN` | 60 s | HAL `scan`, `reset_fault`, `reprobe_slot`; supervisor `rescan`, `reset_fault` |
| `STOP` | 120 s | reactor `deactivate_script`, `deactivate_all`, `run`, `stop` |
| `LONG` | 120 s | manager `create_experiment`, `end_experiment`, `export`, `query`; datalogger `close_experiment`, `flush` |
| long poll | `max_wait` + 10 s (`EVENT_WAIT_MARGIN`) | HAL `wait_events`; manager `watch_next`, `logs` |
| `LIVENESS` | 10 s | the supervisor's polls of its children |

**Deadlines are not a safety mechanism.** The HAL keeps outputs safe by
itself, whatever a caller does. A deadline only frees a caller from a
component that hangs. It is therefore chosen so that it never fires on a
component that is merely slow (queueing behind other operations, CPU load
on the single core, a slow flash write): a deadline that fires on a working
component makes the outcome of the call unknown and causes repeated work.
A user interface that wants to stay responsive shows a call as pending
instead of shortening its deadline.

The supervisor judges the non-real-time children (datalogger, manager) by
their exit or by a much longer liveness timeout (60 s), so a database
that keeps the datalogger busy doesn't get it killed.

### 3.4 Errors

Every service method returns `Result<T, E>` with a domain error:
`HalError` for the HAL, `ControlError` for the other services (serialised
as `{"kind": "...", ...}`). A HAL error passes through a reactor process
or the manager unchanged as `ControlError::Hal`. The client maps transport
failures into the same enums:

| Condition | Error |
|---|---|
| deadline exceeded, or the request was refused as expired or stale | `Timeout` |
| cannot connect; connection broke or closed during the call | `Unavailable` |
| not delivered: the socket buffer is full (`EAGAIN`, `ENOBUFS`), or no kernel memory; the server is busy, shutting down, or dropped the request | `Unavailable` |
| the manager's in-flight limit reached until the deadline | `Unavailable` |
| a request too large for the command queue, from an outside client | `InvalidArgument` |
| a message too large between two processes of the stack, an unknown command, a body that doesn't decode, a handler that panicked | `Internal` |

`Timeout` and `Unavailable` mean **the outcome is unknown**, except that a
request that was not delivered certainly did not act. Error messages of
`ControlError` are written to be shown to the user as they are
("`thermostat.target` must be between 0 and 65 °C", "`pump1` is controlled
by script:chemostat").

### 3.5 Reconnect and retries

* A client connects lazily at the first call and again after any transport
  failure. A connection that the peer closed while the client was idle is
  detected when the next message is sent, and replaced once, so a
  restarted server costs no failed call. Connecting may take at most 1 s
  and counts against the call's deadline (a switch-off may wait for its
  whole deadline).
* **The command queue never retries a call**: operations are not
  idempotent in general. Callers that get `Timeout` or `Unavailable` read
  the state again (`info`, `state`) and decide. The adapters of the reactor
  process do exactly that (section 6.5).
* What is retried is built on top and is idempotent: the supervisor's
  presence notices (about once a second until sent, coalesced to the
  newest state per device); the manager's join and resume steps for a
  device (back-off from 1 s doubling to 60 s, no cap on attempts), the
  `flush` that confirms a run, and the `flush` at an end; a data sink's
  reconnect, once a second, with its owner's full state re-sent (6.10).

### 3.6 Versioning

All binaries are built from one commit and deployed together. There is no
version negotiation on the wire: the hello carries the build version and a
server refuses a client of another one. `HalInfo` and `PingInfo` carry the build version; the supervisor logs a
warning when a child reports a different one.

### 3.7 Events

Nothing inside the stack is polled for data. Data flow as streams:

* every key owner of a reactor sends its changed keys, its events and its
  checkpoints to the datalogger (one-way, on its own connection; 6.10,
  section 7);
* the datalogger relays them to the manager over one subscription (`listen`,
  then a one-way stream); the manager keeps a window of recent items;
* the manager's clients read with **`watch_next(cursor, filter,
  max_wait)`**, a long poll over that window: it answers as soon as there
  are items after the cursor (changed entries at an owner's checkpoint,
  events, committed numbers, connection changes, system state, presence),
  or after `max_wait` (at most 10 s) with none. A fresh cursor first gets
  the consistent state under the filter; a cursor older than the window
  or from before a `Reset` gets `Reload`. **`state(device, prefix)`**
  answers a device's keys (each owner's part as of its last checkpoint;
  null values included), or, without a
  device, the system state (the HAL's health, the processes, the reactor
  list, the time status). `history` and `records` read the committed data
  by pages.

What is still polled, by liveness and recovery, not by data flow:

* the supervisor pings its children (every 5 s; six failed polls of a
  real-time child, or no answer within 60 s from a non-real-time one,
  get it restarted) and polls the HAL's health for the system state;
* a reactor process polls the HAL's `info` and `hal_info` every 2 s (slot
  changes, heater lock, HAL restart, safety configuration);
* the manager's presence notices and joins are retried as above.

One call is shaped for polling without loss:

* `Reactor::wait_events(after_seq, max_wait)` is a **long poll** on the
  HAL: it returns as soon as the device has completions of timed actions
  (a pump run or light pulse that ended) with a sequence number above
  `after_seq`, or after `max_wait` (at most 30 s) with nothing. It answers
  as many completions as fit one message (at least one), the rest with
  the next call. The HAL
  keeps the last 1024 completions per device, so a poller that failed just
  polls again with the same `after_seq`. A changed `instance_id` in the
  reply means the HAL restarted and everything was switched off. One
  thread per reactor process uses it (section 6.6).

### 3.8 An interaction end to end

A user changes the temperature set-point in the browser:

```mermaid
sequenceDiagram
    participant B as Browser
    participant W as chibio-web
    participant M as chibio-manager
    participant R as reactor: API and store
    participant S as script thread: thermostat
    participant A as adapter thread
    participant H as chibio-hal
    participant D as chibio-datalogger

    B->>W: PUT /api/v2/reactors/ID/variables/thermostat.target
    W->>M: reactors.json.sock: set_value(ID, var/thermostat.target, 30)
    M->>R: set_value (forwarded)
    Note over R: the store checks kind, type, range and set-point cap
    R-->>M: the stored value
    M-->>W: the stored value
    W-->>B: 200, name and value
    R->>S: change hook wakes the script thread (the key's owner)
    S->>D: value and checkpoint (one-way, its own connection)
    Note over S: next run of the control handler
    S->>R: reads thermostat.target and hw.temp.ir
    S->>R: on return: writes hw.heater.duty
    R->>A: change hook wakes the adapter thread
    A->>H: set_outputs(lease, HEAT, TTL)
    A->>D: hw.heater.duty at its next checkpoint (at most one a second)
    loop every 10 s while the script is healthy
        A->>H: renew the lease, refresh the heater TTL
    end
    D-->>M: each owner's values at its checkpoint (subscription)
    loop long polls
        W->>M: watch_next(cursor, filter)
        M-->>W: the changed entries
        W-->>B: SSE: values, updates
    end
```

The write returns as soon as the store has the value. Nothing in this chain
waits for a script: the script sees the new value when it next reads it,
and the hardware follows through the adapter thread. The key's owner, the
thermostat's thread, sends the new value when it is woken (at once if it
is waiting, after its current handler run otherwise). The browser sees it
when the datalogger has relayed that owner's checkpoint; a variable
flagged `record: true` also gets a history row at that checkpoint.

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

The supervisor is the main process of the control stack. It starts, stops
and watches the other processes, announces them, publishes the system
state and keeps the clock trust. It does no hardware work, has no SQLite,
no Rhai and no experiment state; it links no tokio. It runs at real-time
priority (section 11.1), below the HAL and above the reactors.

### 5.1 Start-up

1. Determine the clock trust state (see "Time"): the newest commit time
   over the experiment databases (from the files' modification times),
   and a user confirmation from this boot (`state/time_confirmation.json`).
2. Create the pipe whose read end every child gets, and serve
   `ControlService` on `control.sock` and `control.ext.sock`.
3. End what an earlier supervisor left behind: the HAL (found by its
   socket), the datalogger, the manager and the reactors (found by their
   lock files), each only if its command line names the right binary.
   They have seen the end of their parent pipe and are shutting down;
   they get time to do so before SIGTERM.
4. Start the worker threads: they spawn `chibio-hal` and wait until it
   answers; spawn `chibio-datalogger`; run a `scan` and spawn one
   `chibio-reactor` per device found; once the first scan has started the
   reactors, spawn `chibio-manager`.

### 5.2 Child processes

Children run in their own process group, so a Ctrl-C in a terminal reaches
only the supervisor, which then stops them in order.

| Event | Reaction |
|---|---|
| a child exits | respawn after a back-off of 1, 2, 4, … s, at most 60 s (`--max-backoff`); the back-off starts over once a child ran for 60 s |
| before a reactor process is (re)spawned | `force_release` of the device's leases at the HAL, so the outputs of the dead process go off at once instead of at lease expiry |
| a new child does not answer | given up after 120 s (HAL, datalogger, manager) or 600 s (reactor process); then treated as unresponsive |
| a running real-time child (HAL, reactor) fails 6 liveness polls in a row (every 5 s, 10 s deadline each) | SIGTERM, so that a merely slow process can run its shutdown (the HAL switches everything off); SIGKILL if it is still there 30 s later; then respawn |
| a running non-real-time child (datalogger, manager) gives no answer for 60 s | the same: SIGTERM, SIGKILL 30 s later, respawn. The long timeout is for a busy database or a slow flash write |
| the HAL restarted | nothing for the reactor processes: they pause and recover by themselves (section 6.2) |
| `restart_reactor` (the manager's, at an experiment end for a `stop` that failed; or a user) | SIGTERM, wait up to 30 s, SIGKILL; a new process only once the old one is gone and its lock file is free |

The liveness calls are `hal_info` (HAL), `ping` (reactor and manager) and
`health` (datalogger). A reactor's `ping` is answered by the dispatcher
from memory without any lock that a HAL call could hold.

**Children die with the supervisor.** Each child gets the read end of the
supervisor's pipe as fd 3 (`--parent-pipe 3`); when the supervisor dies,
every child sees its end of file and shuts down as on SIGTERM (the HAL
switches off first, so the reactors lose power). A new supervisor ends
whatever an earlier one left behind (outside systemd) and starts every
process afresh; there is no adoption. The systemd unit uses
`KillMode=mixed`. That a supervisor death power-cycles every reactor is
accepted: the supervisor is small and has nothing that can fail often
(no SQLite, no scripts, no tokio).

### 5.3 Scanning

The supervisor asks the HAL to scan the slots when the HAL becomes ready,
every 60 s (`--rescan-interval`) and on request (`rescan`; concurrent
requests share one scan). A device seen for the first time gets a reactor
process. A process whose device has disappeared stays alive (the system state
shows the device as `Absent`); a device that moved to another slot keeps
its process.

### 5.4 Presence notices

At every start, restart and end of a reactor process the supervisor sends
the manager a one-way **presence notice** (`reactor_presence` on
`manager.sock`: the device and `Present` or `Gone`), from one thread on
one connection, so they arrive in order. A send that fails (no manager, a
full buffer) is tried again about once a second; pending notices are
coalesced to the newest state per device. The notice carries no process
number: the manager asks the reactor for its `lifecycle_state` and joins
and resumes it as that requires (section 6.3), so a repeated notice is
harmless. When the manager starts it sends `presence_ping`, and the
supervisor sends the presence of every reactor it runs again. Nothing
waits for the manager.

The supervisor knows no experiment: it has no reactor names, run states
or joins. Those are the manager's.

### 5.5 System state and other duties

* **The system state.** The supervisor's publishing thread
  (`sup-publish`) owns these keys and sends them to the datalogger through
  its own data sink (connection `supervisor/watch`, 6.10), one-way and
  non-blocking, as keyed entries without a device and without checkpoints
  of its own: `hal/…` (from its poll of the HAL's `health`:
  `hal/healthy`, `hal/bus`, `hal/watchdog`, `hal/slot/<slot>`, and the
  counters `hal/counters` at most every 10 s) and `system/…`
  (`system/process/<hal|datalogger|manager>`, `system/reactor/<device>`
  with the process state and the HAL's view of the device,
  `system/time`). It looks at the state every second and sends what
  changed, and everything after a new connection; a key that goes away (a
  reactor removed, the HAL unreachable) is set to null. Like the reactors'
  adapters thread it waits for the datalogger's hang-up (`POLLRDHUP`) in
  its own `poll`, so a restarted datalogger gets the whole state again
  within a second. The datalogger keeps
  it in memory and streams it to the manager, which serves it as
  `state(None, prefix)`; nobody polls the supervisor for it. Its `health`
  poll of the HAL has a 5 s deadline, so a hung HAL shows as not healthy.
* **Clock trust** (see "Time"): the supervisor is the only process that
  sets the system clock (`confirm_time`); every 2 s it updates the trust
  state, once a minute the newest commit time.
* **Pass-through** (called by the manager): `rescan`, `restart_reactor`,
  `time_status`, `confirm_time`, `reset_fault`, `reset_heater_lock`.
* **No durability duty.** The write-ahead log of the experiment database
  is the datalogger's (section 7).

### 5.6 Shutdown

On SIGTERM or SIGINT, in the reverse order of the start: stop the manager
(SIGTERM, up to 10 s: it holds nothing to save); send SIGTERM to all
reactor processes in parallel and wait up to 45 s for each (each owner
thread sends its last values; the end of its connection commits what it
checkpointed; then SIGKILL); stop the
datalogger (up to 40 s: it writes what still arrives, commits and
checkpoints the log); then stop the HAL (up to 30 s: it switches every
output off and stops the watchdog, so the reactors lose power); then stop
serving. systemd allows 150 s for all of it.

---

## 6. Reactor process

A reactor process controls one reactor. It is built around a **variable
store**: scripts and users state what they want by writing variables;
adapters make the hardware follow; sensors and scripts publish what they
measured and computed as variables. The process keeps no database: every
key has one owner thread, which streams the key and its events to the
datalogger on its own connection (section 6.10), and the reactor is joined
and resumed by the manager (section 6.3). It serves the command queue on its own sockets and links neither
tokio nor SQLite.

```mermaid
flowchart LR
    subgraph api["command queue side"]
        disp["cq-dispatch: ping, lifecycle_state"]
        lanes["lanes: api, lifecycle, measure"]
    end
    subgraph ctl["control threads"]
        adapt["adapters"]
        mon["script-monitor"]
        compl["script-completions"]
        s1["script:thermostat"]
        s2["script:chemostat"]
    end
    store[("variable store")]
    dl["chibio-datalogger"]
    hal["chibio-hal"]

    lanes --> store
    lanes --> hal
    s1 -- "read, write on return" --> store
    s2 -- "read, write on return" --> store
    s1 -- "measurements" --> hal
    s2 -- "measurements" --> hal
    s1 -- "its keys, events, checkpoint" --> dl
    s2 -- "its keys, events, checkpoint" --> dl
    store -- "change hook: wake" --> adapt
    store -- "change hook: wake" --> s1
    adapt -- "leases, outputs, pumps; info, hal_info" --> hal
    adapt -- "sensor values" --> store
    adapt -- "hw.*, status keys, events, checkpoint (1/s)" --> dl
    compl -- "wait_events" --> hal
    mon -. "fails overdue scripts" .-> s1
    mon -- "status/stalled/*" --> dl
    lanes -- "their events, at the end of each call" --> dl
```

### 6.1 The reactor and its threads

`Reactor` (`chibio-control/src/reactor/`) owns the pieces of one reactor
(store, adapters, script host, where the owners' data sinks connect) and
implements `ReactorControl`. There is no central thread: everything
periodic belongs to the thread that owns it.

* **The adapters thread** (`adapters`) runs the adapters' step (lease
  renewals, applies, timed actions, section 6.5; split calls it never
  waits for) and besides it
  * polls the HAL's `info` and `hal_info` every 2 s as split calls it never
    waits for: it sends both requests on its own HAL connection, goes on
    with its loop and handles the replies when that connection becomes
    readable. A poll with no reply 3.5 s after it started (its deadline
    of 3 s and half a second) counts as failed, and the next poll starts
    then: a hung poll delays the next one, due 2 s after it started, by
    up to 1.5 s. The results drive the pause and resume of a running reactor
    (section 6.2), `hw.slot`, `hw.led_version`, `hw.boot_epoch` and the
    re-apply after a new boot epoch or a HAL restart;
  * expires manual sessions;
  * owns the device's keys (`hw.*`, `run/slot`, the HAL status keys,
    `status/alerts`) and the events about them, and sends them with a
    checkpoint at most once every `CHECKPOINT_DELAY` (1 s; section 6.10);
  * watches its datalogger connection for a hang-up (section 6.10).

  Its one wait covers its timers, its wake (raised by the store's change
  hook for `hw.*`, by the lifecycle and by the data sinks' reconnect
  counter), its HAL connection while a poll is out, and its datalogger
  connection.
* **A thread per loaded script** (`script:<name>`), from `run` until
  `stop`, active or not, owns that script's keys (section 6.6).
* **The script monitor** (`script-monitor`) owns `status/stalled/<script>`.
* **The lanes** own no keys; the events their calls make go out on each
  lane's own data sink at the end of the call.

API calls arrive on three lanes (`api`, `lifecycle`, `measure`; the
classes and the phases in which each call is allowed are in
[rpc-methods.md](rpc-methods.md)); `ping` and `lifecycle_state` are
answered by the dispatcher itself:

* The reactor serves **no read of its state**: current values and the
  status are the manager's `state` call, from the data stream (section
  6.10). `lifecycle_state` is the exception, a snapshot under a leaf lock
  that the manager needs for its join decisions.
* **Writes** to variables (`set_value`, `manual_set`) go straight to the
  store and return; the store's change hook wakes the variable's owner,
  which sends it (section 6.10).
* **Lifecycle calls** (`join`, `resume`, `run`, `stop`, `activate_script`,
  `deactivate_script`, `deactivate_all`, `add_script`) are serialised by
  one lifecycle lock. The adapters thread only *tries* that lock (for a
  pause or resume) and comes back 50 ms later if it is busy, so it never stalls behind a long lifecycle call. A
  call that waited for the lock past its deadline does nothing when it
  gets it, unless it switches something off.
* **No API call waits for a script thread**, except `stop`, which shuts
  the threads down as its order requires. Deactivating a script raises its
  stop flag and releases its resources at once; the thread unwinds on its
  own.

### 6.2 Run states

The reactor is in one of three **phases** (`LifecyclePhase`). The manager
moves it with `join`, `resume`, `run` and `stop`; it does nothing on its
own, and a new process starts in `idle`.

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Loaded: join
    Loaded --> Loaded: resume (a chunk)
    Loaded --> Running: run
    Loaded --> Idle: stop
    Running --> Idle: stop
    Running --> Paused: device Faulted or Absent, or HAL unreachable
    Paused --> Running: device Ready again
    Paused --> Idle: stop
```

| State (`RunState`) | Meaning |
|---|---|
| `Idle` | No experiment. Manual control and manual measurements only; nothing is recorded as history. A refused `join` leaves it here; the manager keeps the reason (its join status, 7.10) |
| `Loaded` | A join was accepted: the scripts are read, checked against their hashes and compiled; nothing runs, no output is driven, manual control and `set_value` are refused. It takes resume chunks and waits for `run` |
| `Running` | The scripts run; scripts can be switched on and off; manual control of the resources no active script owns |
| `Paused {reason}` | Running, but the device is Faulted or Absent or the HAL is unreachable. Active scripts start no new handler runs; their state and timers are kept. Deactivation still works. The phase reported to the manager stays `running` |

Every message but `join` carries the experiment (its folder name) and the
join's **generation**, a random number chosen by the manager per join.
One that does not match what the reactor holds is refused
(`InvalidState`), so a delayed message of an earlier join, or from a
manager before its restart, cannot act.

**Pause and resume within a process.** A failed poll of the HAL pauses the
run at once if the connection is refused (the HAL process is gone), and
after three failed polls in a row otherwise (a timeout does not mean the
HAL is gone). When the device is Ready again the run continues: due
handlers run once and see the gap in `info.dt` and `info.missed`.
Experiment time runs through a pause. The events `device_unavailable` and
`device_ready` mark it in the data.

**Re-applying outputs.** Every reactor has a `boot_epoch` at the HAL that
increases whenever its chips were re-initialised (power loss, replug,
fault recovery): all its outputs are then off. The reactor process
compares the epoch at every poll, lease grant and measurement. On a change
the adapters forget what they believe is applied and apply every desired
output again (`outputs_reapplied`). A restarted HAL is detected by its
start time (`hal_info`), because its epochs start over.

**After a restart of the reactor process** the new process is `idle` and
holds nothing. The supervisor tells the manager that it is present; the
manager asks its `lifecycle_state` and, for a member of the current
experiment, flushes the datalogger, reads the device's stored state and
sends `join`, the state as resume chunks and `run` (section 7.10). `run`
starts the scripts that were active (only their `lifecycle("started")`
runs, not `check` and `enabled`),
restores their memory, timers and variables, and sends `resume`. A resume
never waits for the clock; how the gap is accounted for is described in
"Time". If a script of the experiment's copy is missing or altered, the
join is refused and the reactor stays `idle`; the manager shows the error
in its join status and does not retry that join on its own.

### 6.3 Lifecycle of experiments and scripts

There is no "run start" and "run stop" for the user. A reactor is
**joined** to the experiment once (the manager does it, section 6.2), and
from then on its scripts are switched on and off one by one.

**Join** (`join(JoinRequest)`: experiment, generation, the scripts, and
the offset and segment of the experiment's current boot; a script is a name, a path in the experiment's copy of
the script library (7.1) and a SHA-256, never source text):

1. Preconditions: the reactor is `idle` (`InvalidState` otherwise). Any
   manual session is ended first (outputs off, leases released). There is
   no check of the clock here: an experiment is created with a trusted
   clock, and a resume never waits for it.
2. The reactor reads each script from the experiment's `scripts/` folder
   and checks its SHA-256 against the one in the request, which the
   manager took from the experiment's database at its creation. A missing
   or altered file refuses the join (`Script` error). The copy was made
   when the experiment was created, so later edits of the library do not
   affect it.
3. The scripts are checked as the manager's `validate_config` does: each
   must load, the scripts named in their `needs([...])` must be in the set,
   names must be valid. Two
   scripts that own the same resource give a warning only: they cannot be
   active at the same time, which is checked at activation. Then the set
   is compiled.
4. The reactor is `loaded`. Nothing of a script exists to send yet (its
   thread starts at `run`). A refusal leaves it `idle`; the manager keeps
   the error in its join status until a later start succeeds. Nothing is
   written to the database: the reactor never writes it.

**Run** (`run(experiment, generation, chunks, experiment_id)`), only in `loaded`:
refused, staying `loaded`, unless every resume chunk from 0 to
`chunks - 1` arrived exactly once.

* With `chunks = 0` it is a **first start**: experiment time is the
  experiment's, from the offset and segment of the `join` (8.1). Every
  script starts inactive (the join switches nothing on); the lifecycle
  lane sends a `joined` event (script names and hashes).
* Otherwise it is a **resume**: it restores the variables (with the
  user's `record` overrides), the scripts' fields, the `every` timers of
  the scripts that were active, the last runs, the active set and the
  time base from the chunks, and sends a `resume` event. The scripts that
  were active come back on with only their `lifecycle("started")`, taking
  their resources at once (with `ownership_changed` events). The state
  before the crash is what the datalogger last committed, so a script may
  repeat what it did after it (for example a dilution step).

Either way, first the reactor enters the experiment: from now on every
value and event it writes is tagged with `experiment_id`; at a first start
so is every variable it brings into the run, at a resume only what the
resume restores (6.10). Then every loaded script's thread starts and first
sends the script's whole state (restored, at a resume); at a first start the
adapters thread sends its keys again, now tagged. Handlers start once
the run is set up (and the device is Ready), each active script with its
`lifecycle("started")`.

`run` neither waits for nor depends on the datalogger; it makes no commit
of its own. **The join counts once the manager has confirmed it**
(docs/controlscripts.md, "Lifecycle events"): after `run` it calls the
datalogger's `flush` with sync, and only then records the join in its own
table (`members.joined_at`, 7.10). The datalogger stores what the device
sends from `run` on, because it is tagged with the open experiment's id
(7.3). A member whose join is not recorded (a failed flush, a
crash before it) starts afresh at its next join; one whose run is
running but not confirmed is confirmed by a flush alone, without
restarting it. While that flush keeps failing the manager raises
`manager/alert/join/<device>` (7.10); the reactor runs on and its scripts
can be switched on.

After the run starts every script is **inactive** unless it was active
before (resume). Scripts have these states
(`ScriptState`):

```mermaid
stateDiagram-v2
    [*] --> Loaded
    Loaded --> Inactive: run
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
| Thread | one, from `run` to `stop`: it runs no handlers, but owns and sends the script's keys | the same thread, running the handlers |
| Resources (`own([...])`) | not held | held: leases at the HAL |
| Handlers, timers, events | none; events for it are dropped | running |
| Inputs and bidirectional variables | writable through the API | writable through the API |
| `persist` memory, controller variables with `persist: true` | kept | kept |
| `state` memory, outputs with `persist: false` | at their defaults | live |

* **Activation** (`activate_script`; only while running and not paused):
  first the script's `lifecycle("check")` runs, if it declares one: a
  read-only handler that may refuse by throwing; the caller gets the
  script's message (`ControlError::Script`). Then the script takes its
  resources: `ResourceBusy` if another active script holds one; a manual
  session yields. Then its thread starts and runs `lifecycle("enabled")`,
  which the call waits for: an error refuses the activation (`Script`),
  the run's effects are discarded and the resources released. Then
  `lifecycle("started")` runs and the timers start, with every `every`
  handler due at once. Activation sets a flag and wakes the script's
  thread; no thread is spawned. The thread sends `run/active/<script> =
  true` only once `enabled` has run, so a crash before the datalogger
  commits it brings the script back off (docs/controlscripts.md, "Lifecycle
  events"). The check and `enabled` run without the host's lock, which
  the real-time threads read.
* **Deactivation** (`deactivate_script`, `deactivate_all`, or the script's
  own `deactivate()`): the stop flag ends a running handler at its next
  runtime call, pending one-shots and queued events are dropped, the
  resources are released (outputs go to their safe values), `state` is
  reset; the thread sends these resets and `run/active/<script> = false`
  and keeps running, without handlers. It is accepted while running, also while paused, where it changes
  the set of scripts that will resume. `deactivate_all` outside `running`
  is a no-op.
* **Failure** is not a deactivation: the run is discarded, the script
  stays active and is invoked again (section 6.6).
* The set of active scripts is part of the state (`run/active/...`)
  and is restored on resume. Activation and deactivation write
  `script_activated` / `script_deactivated {by: user | self | resume |
  experiment_end}` events.
* **Stop** (`stop(experiment, generation)`, sent by the manager when the
  experiment ends, or to a reactor that must not run): every script is
  deactivated (`experiment_end`) and its thread shut down (each sends its
  last values and events as it ends), manual sessions are ended and the
  leases released (outputs off), the `record` overrides of `hw.*` go back
  to the declarations, and the lifecycle lane clears the device's script
  keys from the live view (6.10); the reactor is `idle`. All of it is
  still the experiment's (tagged with its id when written: the released
  outputs too, though the adapters thread sends them later); then the
  reactor leaves the experiment, and what it writes from then on carries
  no experiment id. It does not wait for the datalogger: it answers what
  its adapters thread will still send (the stop report), and the manager
  waits for that in its live view, then follows with a `flush` with sync
  (7.10, "The end"). In `idle` it answers `Ok` (an empty report) without
  doing anything.

Why scripts are switched on and off one by one: the phases of an experiment need
different controllers at different times (thermostat first, then the OD
calibration, then the growth control), while
experiment time and recording should run through. Manual control stays
possible for every actuator that no active script owns, which is what
filling and cleaning need.

### 6.4 The variable store

One `Store` per reactor process (`chibio-control/src/store/`), shared by
script threads, API lanes and the adapters. Every write stores its
**stamp** with the value: boot time (`CLOCK_BOOTTIME`) in µs, the time of
the write (a handler run's writes all carry the time the run committed);
and the **experiment** the reactor runs at the time of the write (its id,
or none; under the same lock as the write). Entering an experiment at a
first start (`run` without a resume) tags every variable with its id; a
resume tags nothing (6.10). The variable's owner sends both with the value
(6.10).

**Variables.** A variable is named `<namespace>.<name>` (the device's: `hw.<group>.<name>`) and has metadata
(`VarMeta`) and a value (float, int, bool or string):

| Metadata | Meaning |
|---|---|
| `kind` | who may write it, see below |
| `type`, `min`, `max`, `choices` | enforced on every write |
| `default` | initial value, and the value a raw variable returns to when its owner changes |
| `writable` | a user may set it: through the API (inputs, bidirectional variables, events) or in a manual session (raw variables) |
| `record` | the datalogger derives history rows from it: one for every checkpoint of its owner at which its value changed (7.6). Every variable is streamed and shown live, whatever this flag says |
| `persist` | `false`: an output goes back to its default when its script is switched off. A resume restores every other variable, and the outputs of the scripts that were active |
| `role` | `temperature_setpoint` triggers the set-point cap |
| `controlled_by` | the script that owns this variable of another script, if any ([controlscripts.md](controlscripts.md), "Ownership") |
| `owner` | who may write it now: `runtime`, `none`, `script:<name>`, `manual:<session>` |
| `unit`, `label`, `group`, `description`, `advanced`, `step`, `precision`, `plot`, `range`, `overview` | presentation: the UI generates its controls, charts and overview from these |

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
configuration, which the reactor process reads from the HAL's `hal_info`.

**Change hooks.** A subscriber is called after every change of a value or
an owner, on the writing thread, after the store lock is released. Hooks
must be quick: they only wake the thread that owns the changed variable
(the adapters thread for `hw.*`, the declaring script's thread
otherwise), which sends it; an ownership change of a raw namespace is
queued as an `ownership_changed` event for the adapters thread (6.10).

### 6.5 Adapters

The adapters (`chibio-control/src/adapters/`) connect the store to the
HAL. One adapter thread loops: do what is due, then wait until the next
due time, until a store change wakes it, or until a HAL reply comes.

**The adapters thread never waits for the HAL.** Every HAL call of the
adapters (acquire, renew, release, `set_outputs` with the TTL refreshes,
the pump runs, the timed actions) is a split call on the thread's HAL
connection (6.1): sent, and its reply handled when it comes, with the
deadline of the blocking call ([hal.md](hal.md) 2.9; no reply by then is a
`Timeout`, an unknown outcome; a timed action's start is the exception,
below). What follows a reply (the outputs after an
acquire, the TTL refresh after a renewal, the retry after an unknown
outcome, the re-apply after a new boot epoch) happens when it is handled,
in the order the blocking calls had. At most one call of a kind is out for
the same thing (one `set_outputs` per output, one run per pump, one acquire
per resource, one renewal per lease); a value written meanwhile goes out
after the reply (only the newest: the store holds no other). Calls of
different kinds do overlap: a release or a `set_outputs` can go out while a
renewal of the same lease is out, and an acquire while the release of the
same resources' old lease is out. A reply about a lease the adapters no
longer hold changes nothing; one that a newer belief overtook (a TTL refresh, a re-apply, a timed action) does not
overwrite it. So a hung HAL delays neither the poll nor anything else on the
thread: the run pauses after three failed polls (6.2), however many calls
are out. **A hung HAL's connection is dropped.** At the third failed poll
in a row (not a refused connection: that one is gone already) the
adapters drop the thread's HAL connection: every call still out on it ends as on a
lost connection (`Unavailable`, outcome unknown) and is handled as such
(retried by the usual rules, a timed action's start answered to its
script), and nothing is read from the old connection any more, so its
late replies are never taken. The next calls connect anew. If the HAL
still does not answer, the polls on the new connection fail too, and
every third failed poll drops it again; no other timeout or escalation.
The calls the adapters (and the poll) give up are forgotten by the
client: a split call lives as long as its handle, so a poll replaced
after it got no answer, or a call whose connection was dropped, leaves
nothing behind, and its late reply is discarded.
The HAL ties nothing to a connection: leases and TTLs run on, and the
requests already sent on the dropped connection are still read and run
by the HAL when it answers again, by their deadlines (a start past its
deadline is refused, a switch-off runs, a switch-on older than one
applied since is refused by its `seq`, [hal.md](hal.md) 2.9, 2.10); their
answers go nowhere. An acquire among them is granted, and the adapters
never learn that lease (as after an acquire that timed out); see "Leases
follow ownership" below for how they get it back. The measurement threads and `script-completions` use
connections of their own: their calls are not dropped, they end by their
own deadlines. With an in-process HAL (tests, the simulation) the calls block and
their replies are there at once.

Script threads do not call the HAL through the adapters. A timed action
(`pump_run`, `pulse`) is a request to the adapters thread, which makes the
call (after the lease, if a just-activated script's lease is still being
taken) and hands the HAL's answer back. The start has an absolute
deadline, `ACTION_START_DEADLINE` (10 s) from the script's request (one
for all the actions of a run), and **only the HAL enforces it**: the
HAL call carries it, as the time left until it when the call is sent
(zero if it has passed), and the HAL does not start an action whose
deadline passed before its turn came; it answers `Timeout`
([hal.md](hal.md) 2.7). The adapters do not check the deadline
themselves: a request that waited for its lease is sent once the lease
is there, however late. Nor do they time the call out: it ends with the
HAL's answer, however late that comes, so an action the HAL started in
time is a success even if the answer comes after the deadline, and a
`Timeout` always means that the action did not run. With an in-process
HAL (tests, the simulation) the call carries the deadline in the same
way (the `deadline` argument of `Reactor::run_pump` / `pulse`), and the
HAL core checks it when the start's turn on the executor comes. The script waits for the
answer without a timeout of its own: the HAL's answer, a dropped
connection to the HAL (the call fails with `Unavailable`, whose outcome
is unknown: the HAL may have started the action) or the adapters'
shutdown ends every wait (the HAL answers in milliseconds; an OD
measurement of many samples can hold the bus for seconds). A HAL that
answers nothing at all (stopped, hung) is noticed by the HAL poll (the
run pauses, 6.2), and its connection is dropped (above): the waiting
start fails with `Unavailable` within about the detection time (10–15 s),
well inside the stall limit. **A start that ends with `Unavailable`
counts as failed for the script, but the action may still run:** the
HAL may have started it before the connection was lost, or start it
when it answers again (it reads the dropped connection's requests), as
long as its deadline has not passed. The script is not told: its `done`
fires at once, the run's later actions are skipped (as after any failed
start, [controlscripts.md](controlscripts.md) 5.3), and the action's end
brings no further `done`. A script whose adapters thread panicked is
left to the stall rule (6.6, `Limits::stall`): it is found wedged, and
the process restarts. A
measurement first asks the adapters thread to bring the outputs in line
and waits until no output-changing call (acquire, release, levels, pump
runs, actions) is out any more, at most 35 s (the HAL deadline of 30 s
and a margin).
The measurements themselves (6.5, below) and `read_temperatures` stay
blocking calls on the measuring thread.

**Leases follow ownership.** For every owner that holds raw resources the
adapters hold a lease at the HAL (holder `<device-id>@<tag>/<owner>`, 30 s,
renewed every 10 s; the tag is random per adapters instance, so per
reactor process). When ownership changes, the lease is released (the
HAL switches those outputs off) and the new owner's resources are leased
afresh. **A lease of ours we do not know is released.** An acquire whose
answer is lost (a `Timeout`, a dropped or lost connection: an unknown
outcome) may still be granted by the HAL; the adapters' next acquire for
those resources then conflicts with their own orphan. The HAL poll's
`info` lists every lease with its holder: one with our tag that the
adapters neither hold nor are releasing, while no acquire of that holder
is out (its grant may be on the way), is released at the next step, and
the re-acquire after it goes through: the outputs are back within a poll
or two of the HAL answering again, not when the orphan expires (up to
30 s later). Leases stay independent of connections ([hal.md](hal.md)
3.1); other processes' leases never carry our tag and are never touched.

**Outputs follow the desired values:**

| Variables | HAL calls |
|---|---|
| `hw.heater.duty` | `set_outputs(HEAT)` with a TTL of min(`max_heat_ttl`, 30 s), refreshed with the lease (every 10 s; a third of the TTL if that is shorter) |
| `hw.uv.level` | `set_outputs(UV)` with a TTL, refreshed likewise |
| `hw.stir.level`, `hw.laser.level`, `hw.led_a.level` … `hw.led_i.level` | `set_outputs` (the HAL does the stirrer's spin-up) |
| `hw.led_v.level`, `hw.led_v.scale` | mixed into LED B (`led_b + led_v × scale`) and LED I (`led_i + led_v`), each limited to 1, as in the legacy program |
| `hw.pump1.dir` … `hw.pump4.dir` (−1, 0, 1) | 1 or −1: `run_pump(direction, 60 s)`, repeated every 30 s; 0 stops the pump |

Scripts can also start a HAL-timed action directly (`pump_run`, `pulse`);
the adapters issue it under the script's lease (on the adapters thread,
above).

**Liveness.** The adapters renew leases and TTLs, repeat pump runs and
apply non-zero outputs **only for a healthy owner**. A script is healthy
while the runtime says so (section 6.6); a manual session is healthy until
its own deadline. For an unhealthy owner the adapters do nothing, and the
HAL's expiry switches the outputs off. Writing a zero is always applied,
and the zeros of a lease go in a `set_outputs` call of their own (all
levels 0: a `safety` request, never dropped or refused as stale), sent
before that lease's switch-ons.

**Errors** are never fatal. A failed call is noted in the adapter status
and retried after 2 s. A call whose outcome is unknown (`Timeout`,
`Unavailable`, a bus error) is treated as "state unknown" and sent again.
A lost lease is taken again and the outputs re-applied. A release that
failed with an unknown outcome is retried a few times, so a deactivated
script's outputs do not stay on until the lease expires.

**Sensors.** There is no periodic sampling. `hw.temp.*` change only when
they are measured: by a script (the thermostat every 30 s, as legacy;
`legacy_control` in its cycle) or by a manual measurement; a sensor that
failed keeps its last value. A sensor never measured has no value: it is
sent as null, not as its declared default (6.10), so a reactor without a
temperature-measuring script shows no temperature, and reading `hw.temp.*`
before the first measurement is a script error. The HAL's heater cut-off
reads the IR thermometer itself ([hal.md](hal.md)). `hw.slot`,
`hw.led_version` and `hw.boot_epoch` come from the HAL's `info`, polled
every 2 s by the adapters thread (6.1).

**Measurements are functions, not variables**, because each is one atomic
HAL operation: `measure_spectrum`, the raw laser reading for the optical
density, the fluorescence measurement. They run directly against the HAL,
on a thread of their own (a script's `measure`) or on the thread of a manual
`manual_measure` call (lane `measure`), need no lease, and never see another owner's light: the HAL
switches the requested illumination on, takes the reading and restores
the previous levels in one operation ([hal.md](hal.md), "Atomic
measurements"). A manual measurement returns its result to the caller and
records nothing.

### 6.6 The script runtime

The script author's view (the API, the rules, examples) is in
[controlscripts.md](controlscripts.md). This section describes the design.

* **Language.** Scripts are written in [Rhai](https://rhai.rs), an
  embedded scripting language without access to files, network or
  processes. Each script has its own engine.
* **Load phase.** The top level of a script only declares: controller variables,
  owned resources, event handlers, the defaults of its private
  memory. Hardware functions are not available there. Loading a script is
  therefore free of side effects, which is what makes `library()` and
  `validate_config` possible.
* **Device variables** are read and written as `hw.heater.duty`,
  `thermostat.target`: the engine resolves a namespace name to a handle
  whose property access goes to the store.
* **One thread per loaded script**, from `run` until `stop`, active or
  not. An inactive script's thread runs no handlers; it owns the script's
  keys and sends them when woken (an API write to an input reaches the
  datalogger that way). An active script's thread runs its handlers in
  the order they fall due. Handlers of one script never overlap, so a script's private
  memory needs no locking. Different scripts run in parallel and exchange
  data only through controller variables and events.
* **Events.** A handler runs because a timer fired (`every(period)`,
  `after(delay)`), because a named event of this reactor occurred (emitted
  by a script, or the completion of a HAL-timed action), because a
  measurement it started has ended, or as a lifecycle event of the script
  (`check`, `enabled`, `started`). An event or
  one-shot can carry arguments (plain data), which live with it in memory. A script can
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
  device variables, changes of private memory, new one-shots, emitted
  events, timed actions and measurements are collected. If the run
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
* **Publishing.** After every run, and whenever another thread's write
  wakes it, the script's thread sends the keys that changed (its
  variables, fields, `run/active`, its `every` timers while active, last
  runs, status) and a checkpoint stamped with the run's end (6.10); the
  datalogger turns the changed `record` variables into a history row. A
  run that takes longer than 100 ms also sends its status `in_handler`
  once, with a checkpoint of its own, from the engine's progress callback
  or a host call that waits (a measurement, starting timed actions), so a
  long run shows as running. The 100 ms are real time (`Instant`), not the
  reactor's `Clock`: on a virtual clock a run that is long only in virtual
  time never shows `in_handler`. The runtime writes no sample of its own, and scripts have no
  `record()`.
* **Private memory.** `persist.*` keeps its values for the whole
  experiment; `state.*` is reset at every deactivation. Both are declared
  by their defaults, type-checked, sent as keys (`script/<script>/<field>`)
  and restored on resume.
* **Pending items are memory only.** Pending one-shots (`after`) and
  queued events exist only in the process: they are not keys, so a
  restart of the reactor process, and so every resume, loses them. The
  timers of `every` handlers and the last runs are keys and are resumed.
  One-shots are scheduled only by handlers (a top-level `on(after(..))`
  is an error); a script restarts its chains in `lifecycle("started")`,
  which runs first at every resume.
  Their number is not limited: what bounds a runaway script is the
  memory limit of its reactor process (a memory cgroup limit the
  supervisor sets, 32 MiB by default): over it the process is killed and
  restarted, like any crash (a script that does it again loops; no
  culprit detection).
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
| a script thread without progress (also while it waits for the start of a run's timed actions: the HAL answers or refuses them by their 10 s deadline, and a hung HAL's connection is dropped after three failed polls, which fails the start with `Unavailable` (6.5); so past 30 s the adapters thread is stuck or a reply was lost) | 30 s (`Limits::stall`) | the script is wedged: the process restarts |

A failed run is only a diagnostic: it is logged (target `script_failure`,
no record), the status shows "last run failed"
(`status/script/<script>`, `last_error`) until the next successful run, and the
script stays active (ownership, outputs, memory and timers are untouched;
nothing is counted; nothing survives a restart). A **monitor thread**
enforces the stall rule from outside, so it holds even when the script's
thread is stuck in native code: it marks the owner unhealthy (the adapters
stop renewing; the HAL's lease and TTL make the outputs safe). The script
is then wedged, and a thread cannot be killed: the monitor sets
`status/stalled/<script>` (its own key: a stalled script cannot report
its own stall), then the reactor process releases its leases (bounded to
5 s) and exits with code 70; it makes no checkpoint of its own. The
supervisor respawns it, and the manager joins it and resumes the run from
what each owner last checkpointed. A script thread that runs 50 ms
at real-time priority without a pause is paused for 1 s at its next Rhai
operation (section 11.6); the script's status counts the pauses. Other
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
  `set_value` refuses raw variables and points to `manual_set`.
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

The adapters' step does not depend on the bookkeeping for this: the
session table is shared with it, and it stops renewing for a session the
moment its deadline has passed. The adapters thread also does the
bookkeeping of an expiry (the release in the store). Whichever thread
releases a session (the adapters thread at expiry, the API lane for
`release_manual`, a lifecycle call) puts the `manual_released` event, with
its reason (`by`), on a queue that the adapters thread drains into its own
data sink (`Inner.device_events`); the store records only the release.
The outputs a session sets and its release are sent like every other
write; on a reactor that runs no experiment they are shown, not stored
(6.10). Who creates and renews sessions:
`chibio-web` one per open page (section 9.3); `chibioctl reactor <dev> set
<raw variable> <value>` one per command, kept alive with `--hold` until
Ctrl-C.

### 6.8 Alerts

The adapters thread publishes the current alerts as the key
`status/alerts` for the user interface, computed from the state: one
while the heater is locked by the interlock, one while the run is paused
(with the reason). Each goes when its condition ends. A script's failed
run is not an alert: it shows in the script's status
(`status/script/<script>`, `last_error`), a wedged script in
`status/stalled/<script>`. Alerts are a convenience for display; the
authoritative trace of the same events is in the event records
(`device_unavailable`, `heater_locked`, …), and for a script's failed
runs in the process log (the journal).

### 6.9 Shutdown

On SIGTERM or SIGINT, or when the supervisor's pipe closes, the process
stops serving, then, on a separate thread: refuses further lifecycle
calls, stops the script threads without switching the scripts off (each
sends its last values as it ends, `run/active` included, so the active
scripts resume after the restart, with the outputs they had), and stops
the adapters thread, which releases the leases: the outputs go off. It
makes no checkpoint of its own: the end of each owner's connection
commits what it checkpointed. The reactor does not wait for the
datalogger. This is bounded to 25 s
(`SHUTDOWN_BOUND`, below the supervisor's 30 s grace). On a second signal or
when the bound is reached, the process releases the leases (bounded to 5 s)
and exits without the last sends; the datalogger then commits what
each connection last checkpointed, and the run resumes from that.

A panic of the adapters thread aborts the process: it would otherwise
keep serving requests while no longer expiring sessions, sending the
device's keys or driving outputs. The supervisor restarts it.

### 6.10 Key owners and the data stream

The reactor numbers and stores nothing. Everything it has to say is a
**key** with a value, or an event, sent to the datalogger by the one
thread that owns it:

| Key | What | Owner |
|---|---|---|
| `var/<script>.<name>` | a script's variable, with its metadata (type, owner, unit, `record` with the user's override, ...); `var/<script>.<name>/meta.record` once the user overrode it (7.14) | the script's thread |
| `var/hw.<...>` | the device's variables (raw, raw config, sensors, info), likewise | the adapters thread |
| `script/<script>/<field>` | one `persist` or `state` field of a script | the script's thread |
| `run/active/<script>`, `run/timer/<script>/<handler>`, `run/last_run/<script>/<handler>` | whether the script is on; its `every` timers (while it is active; null once it is switched off); its handlers' last runs | the script's thread |
| `run/slot` | the slot (the records' `slot` field) | the adapters thread |
| `status/script/<script>` | the script's status (`ScriptStatus`: state, handler, last error, ...) | the script's thread |
| `status/stalled/<script>` | null, or why the script is wedged | the script monitor |
| `status/device_id`, `status/slot`, `status/hal_state`, `status/led_version`, `status/boot_epoch`, `status/heater_lock`, `status/paused`, `status/alerts` | the reactor's status, one key per part | the adapters thread |

`status/` keys are shown, never resumed. Which experiment a reactor runs,
its scripts and its join error are the manager's (7.10), not keys of the
reactor.

| Events | Owner |
|---|---|
| a script's own events (`script_deactivated {by: self}`), `ownership_changed` of its variables | the script's thread |
| HAL events (`heater_locked`, `heater_unlocked`), `device_unavailable`, `device_ready`, `slot_changed`, `outputs_reapplied`, `ownership_changed` of a raw namespace, `manual_released` | the adapters thread |
| `joined`, `resume`, `script_added`, `script_activated`, `script_deactivated {by: user, resume, experiment_end}`, `state_field_dropped` | the lifecycle lane |
| `variable_set` and the other API events | the API lane (and the `measure` lane for its calls) |

**Values are nullable, keys are not removed.** Values are plain data
(scalar, array, map); a value that is not scalar has no history row. One
that doesn't fit a message (4 KiB with its key and metadata) is dropped
with a warning (and counted, below). An entry without a value is a
**null**: an ordinary value that says "no value" (the key stays; readers
show nothing, a history row gets a gap). A key whose absence means
something is set to null by its owner: `status/paused` when the run goes
on, `status/stalled/<script>` when the script is not wedged, a sensor
never measured and an output never written (not their declared
defaults, which would look like measurements), and a script's key that
leaves its key set (the `every` timers of a script switched off). The one
removal is a **clear** (below), and it acts on the live view only.

**Experiment ids.** Every entry and every event also carries the
**experiment** it belongs to: the random id of the experiment the reactor
ran when it was written (`ExperimentId`, 64 bits; none outside any
experiment). The reactor enters an experiment at `run` (the id comes with
it) and leaves it at the end of `stop`. Like the stamp, the id is taken at
write time: the store keeps it with each value (6.4), so a value written
during the run and sent later (the outputs `stop` releases, sent by the
adapters thread after the reactor went idle) still carries the run's id,
and one written after the reactor left the experiment (an idle reactor, a
manual session on it, a restarted process before its resume) carries
none. Entering an experiment at a **first start** (`run` without a
resume) tags every variable the reactor holds with its id, so the keys that
never change (`hw.id`, `hw.slot`, `hw.led_v.scale`, ...) are the
experiment's from its first join on. A **resume** (`run` with the stored
state) tags nothing of what the new process holds: what it restores (the
persisted values: raw outputs and raw config such as `hw.led_v.scale`) is
written with the id; an output nobody owns is at its default, as stored; a
sensor is written again at its next measurement; `hw.slot`,
`hw.led_version` and `hw.boot_epoch` are written again at the adapters'
next HAL poll (every poll writes them); `hw.id`, which never changes,
keeps the value stored at the first join. So a resume whose `run` fails
(and leaves the experiment again) leaves no idle value tagged that could
overwrite the stored state, and a first start that fails stores what a
successful one would. Keys that are not variables (`status/`, `run/`,
script fields) take the id at the time they are sent; events the id at the time they are made. The datalogger
stores what carries the open experiment's id and only relays the rest
(7.3); the id passes through to the manager's clients with every value,
record and history row.

**Stamps.** Every entry and every event carries the time it happened,
stamped by its owner: boot time (`CLOCK_BOOTTIME`, the `Clock`'s
`boot_ns`) in µs. A script's variables carry the time their run committed
(one stamp for the run's writes), every other write its own time; the
store keeps the stamp with the value (6.4), so a write by another thread
is sent with the time it was made. A checkpoint carries its own stamp
(for a script, the end of the run). The datalogger converts stamps to
experiment time (7.6); the time an item waited in a socket does not
matter.

**One writer per key.** A thread that writes a key it does not own (an
API `set_value`, a lifecycle reset, a measurement writing `hw.temp.*`, a
script writing another script's bidirectional variable) writes only the
store; the store's change hook wakes the owner, which sends the key after
its current handler run (at once if it waits; for a script that loops, up
to its throttle pause of 1 s; for a wedged one, until the restart). No API
call waits for it. Events about a variable go the same way, through the
thread that owns the variable: `ownership_changed` of a raw namespace is
sent by the adapters thread, of a script's variable (`own([...])` can take
another script's variables) by the declaring script's thread, with the
value the variable goes back to; `manual_released` by the adapters thread.
Changes such a thread sees together are coalesced (A→B→C is recorded as
A→C).

**Events** are marked *immediate* or *transactional* by their sender:
every call site states the kind (the runtime's `EventKind`); neither the
reactor nor the datalogger infers it. An event is transactional only if
it is part of a successful handler run's state change: only a script
switching itself off (`deactivate()`, `script_deactivated` with `by:
self`). The datalogger takes it at that run's checkpoint, with the run's
keys, and drops it if the connection ends without one (7.6). All others
are immediate. A script's log lines and its failed runs make no records:
they go to the process log only ("Logging" in section 11). (`emit` makes
no records either.)

**Each owner has its data sink** (`DataSink`, `chibio-cq`
`services/datalogger/sink.rs`): its own connection to the datalogger,
named `reactor-<device>/<owner>` (`script:<name>`, `adapters`, `monitor`,
`lifecycle`, `api`, `measure`), stable for the owner's life, so a
reconnect replaces its old connection in the datalogger (7.7). The sink
lives on its owner's thread: no lock on the send path, no shared view, no
central sweep, and it never waits.

* **A step, one report.** The owner reports a consistent step (a handler
  run; a wake by another thread's write; the adapters' changes of up to a
  second; a lane call) in one report: its changed keys, each with its
  full current value, metadata and stamp (a key the datalogger already has
  with that value and metadata is skipped; metadata goes out only when it
  changed), its events, and a **checkpoint**: "this connection's state so
  far is consistent". The sink coalesces per key (only the newest value
  is sent) and sends at once, non-blocking: on a connection first a clear
  if one is pending, then the entries, then the events, then the
  checkpoint, all under that one checkpoint. A key counts as sent only
  once its message was queued; `SOCK_SEQPACKET` sends a message whole or
  not at all.
* **The owners' rhythm.** A script's thread reports after every run and
  every wake; the adapters thread at every wake, with a checkpoint at most
  once every `CHECKPOINT_DELAY` (1 s), so its updates of a second (the
  temperatures a script measured, the `hw.*` values scripts wrote, the HAL
  status) go together; the lanes at the end of each call that made
  events; the monitor when a stall starts or ends.
* **A full socket** (`EAGAIN`, 32 KiB send buffer): the rest stays, and
  the sink's retry timer tries again after a back-off: 32 ms after a try
  that got something out before its `EAGAIN` (the first try, or a retry
  that got part of the rest out), doubled after a retry that sent nothing,
  at most 4 s. A sink whose reader keeps reading so drains a large backlog
  in 32 ms steps; one whose reader stalls waits up to 4 s between tries.
  Once a send got everything out, the next `EAGAIN` starts at 32 ms.
* **No connection** (the datalogger gone, a connect failed): the sink
  waits 1 s, then tries to connect once a second. After a connect it
  sends the hello, **every key it holds** (what it sent, overlaid with the
  changes not sent yet: the owner's current state, each value with the
  experiment id it was written with), the queued events and a
  checkpoint. A full state that does not fit the buffer (the adapters
  thread's `hw.*` with metadata, some 10–30 KiB) goes out over several
  retries.
* **Noticing a dead connection.** A sink that sends finds a dead
  connection by its failed send; a quiet owner (an idle reactor, an
  inactive script) would not. All sinks of a process talk to the same
  datalogger, so one watcher is enough: the adapters thread waits for a
  hang-up (`POLLRDHUP`) on its own datalogger connection in its one wait
  (it gets the socket from its sink's connection callback). Whichever sink
  finds its connection dead raises a process-wide **reconnect counter**
  (an atomic, raised only if it still has the value at which that sink
  connected, so the sinks that find their old connections dead one after
  another raise it once) and wakes every other owner; a sink older than
  the counter reconnects and sends its full state, even with nothing new.
  So a restarted datalogger has every owner's state within about a
  second.
* **Loss is counted.** Unsent events are kept up to
  `MAX_UNSENT_EVENT_BYTES` (32 KiB) per sink; the excess is dropped.
  Each sink counts its **dropped updates**: those events, and value
  updates overwritten before they could be sent (a coalesced value during
  a full buffer or a reconnect: a lost history step). Normal coalescing
  (several writes in one run, the adapters' one-second window) is not
  counted. Every checkpoint carries the count since the last checkpoint
  that went out; the datalogger adds them up in
  `datalogger/dropped_updates` (7.6).
* **Timers.** The sink's one required callback is `schedule(delay, f)`, a
  one-shot timer on its owner's thread (retries, reconnects). Script
  threads, the adapters thread and the monitor wait for them in their
  `Clock` wait (deterministic on the virtual clock); a `cq` lane's run
  loop waits for its thread's timers on real time.
* **Shutdown:** one last non-blocking try; what does not go is dropped.

**The reactor commits nothing and never waits for the datalogger.** A
checkpoint only says that a connection's state is consistent; there is no
commit at `run` or `stop`, at the shutdown or at the restart for a wedged
script. The end of a connection commits what that
connection last checkpointed; only the datalogger can say that values
were committed and synced, and the manager asks it (`flush` with sync,
7.3). A reactor that crashes loses only what each owner sent after its
last checkpoint (keys and transactional events).

**When an owner sends its full state.** The first thing a script's thread
sends at `run` is the script's whole state (restored, at a resume; a
script never active sends `run/active/<script> = false`). Every owner
sends all its keys whatever the reactor does: a reactor that runs no
experiment (`idle`, `loaded`, a member restarted and not yet resumed)
sends its outputs and `hw.led_v.scale` too, so the live view always shows
what it drives; they carry no experiment id, so they cannot overwrite a
member's stored state before the resume reads it. At a first start's
`run` the re-tagged variables go out again (the sink sends a value whose id
changed), now the experiment's; at a resume only what it restores and what
changes from then on.

**Clears.** A `clear(pattern, stamp)` removes from the datalogger's live
view, never from the stored state, the device's keys that match the
pattern and whose last value is stamped at or before the clear; the
datalogger applies it at the sender's next checkpoint, before that
checkpoint's values, so the live view is never half cleared. Two clears
of the script keys (`var/<script>.*` but not `var/hw.*`, `script/`,
`run/timer/`, `run/last_run/`, `run/active/`, `status/script/`,
`status/stalled/`) keep a reactor from showing scripts it no longer runs:
the adapters thread's at the process start (stamped 1 µs before it
starts, so nothing this process sends is hidden by it: a restarted
reactor no longer shows the dead process's scripts), and the lifecycle
lane's at `stop` (an idle reactor no longer shows the experiment's
scripts). A sink keeps a clear until a checkpoint after it went out and
sends it again first on a new connection.

What the datalogger does with all this is in 7.3 to 7.7, and the
transport in 3.2.

---

## 7. Experiments and data

All data of an experiment lives in one SQLite database with two writers:
the **datalogger** (every record, the history, the stored state of every
reactor that ran the experiment, the time base, the commits and the WAL
checkpoints)
and the **manager** (the experiment's metadata: creation, notes, names,
members with their scripts and joins, the "ending" mark and the end; and
`query`). SQLite serialises them. The reactors never open
the database, and the supervisor and the web service do not touch it. The
code is split by role: the write side is `chibio-datalogger::db`, the
read side a crate of its own, `chibio-store-read` (used by the manager),
and the file-level code (folders, the pointer, the CSV export) is the
manager's module `chibio-manager::storage`. What is stored is what the
reactors tagged with the experiment's id (6.10); how and when, the
datalogger decides (7.3, 7.6).

Units: wall times are milliseconds since the Unix epoch (`EpochMs`, SQL
`INTEGER`), experiment times are seconds (`f64`, SQL `REAL`). The data
(records, stored states) carries experiment time only; the time base
(`time_base`, 8.1) gives the real time of it.

### 7.1 Storage layout on disk

The data root is `/var/lib/chibiosq` by default (in the supervisor, the
manager, the datalogger and `chibioctl --offline` alike, and the systemd
unit's default); the supervisor takes `--data-dir`, the manager and the
datalogger `--data-root` (the supervisor passes its own), each else
`CHIBIO_DATA_DIR`, and `chibioctl --offline` hands its own to the
manager. The unit reads `CHIBIO_DATA_DIR`
and `CHIBIO_SYSTEM_SCRIPT_DIR` (the shipped scripts, default
`/usr/lib/chibiosq/scripts`) from the optional `/etc/default/chibiosq`
(user manual, section 8.4).

```
<root>/
  state/
    current_experiment.json      # pointer (the manager's); absent = no current experiment
    time_confirmation.json       # a user's time confirmation in this boot (the supervisor's, 8.3)
    defaults.json                # the system defaults of script settings (the manager's, 7.13)
  experiments/
    2026-12-08T15-30-00_glucose-pulse/   # <created UTC>_<sanitised name>[-n]
      experiment.sqlite          # the experiment database
      experiment.sqlite-wal      # SQLite write-ahead log (while in use)
      experiment.sqlite-shm      # SQLite shared memory (while in use)
      scripts/                   # the experiment's copy of the script library
  scripts/                       # the user's script library (docs/controlscripts.md)
```

* **The experiment's scripts.** `create_experiment` (the manager) copies
  the whole script library (system and user scripts, relative paths kept)
  into `scripts/`, syncs every file and directory, and builds the database
  with each copied file's path, SHA-256 and declarations (table `scripts`,
  7.2). Reactors run only these copies; scripts are never stored in the
  database nor sent over the command queue. Scripts added to or edited in
  the library later do not reach this experiment (not even through
  `add_script`, 7.4, which takes only scripts of the copy).
* **Folder name** (`experiment_folder_name`): the creation time as
  `YYYY-MM-DDTHH-MM-SS` (UTC), `_`, and the name with every run of
  characters outside `[A-Za-z0-9._-]` replaced by one `-`, leading and
  trailing `-`/`.` trimmed, at most 64 characters, `experiment` if nothing
  is left. On a collision `-2`, `-3`, ... is appended. The name as typed is
  kept in the database.
* **Creation is one rename.** The folder is built as `<folder>.tmp` (the
  copy of the scripts, the database with its metadata, members and
  declarations), synced, and renamed into place. A `.tmp` folder, or a
  folder without `experiment.sqlite`, is a half-created experiment: it is
  listed as such and deleted by the user (7.12), never used and never
  deleted automatically.
* Devices are identified by their device ID everywhere. Readable reactor
  names are used for display and for CSV file names only. The slot is not
  state; it appears only in records.

### 7.2 The experiment database

`experiment.sqlite` is created by the manager (`ManagerDb::create`) with
the schema in `chibio-datalogger/src/db/schema.rs`. `PRAGMA
application_id` is `0x43484942` ("CHIB") and `PRAGMA user_version` is
`chibio_store_read::SCHEMA_VERSION` (11). Every open checks both and
refuses any other version: there are no migrations, because the software
is only updated between experiments and old data need not stay readable.
All tables are `STRICT` (external tools need SQLite 3.37 or newer); the
page size is 4096 bytes, the unit in which the page cache, ext4 and the
eMMC write anyway.

```mermaid
erDiagram
    experiment
    members
    scripts
    time_base
    devices ||--o{ records : "dev"
    devices ||--o{ state : "dev"
    devices ||--o| state_commits : "dev"
    records ||--o{ sample_values : "dev, seq"
    variables ||--o{ sample_values : "var"
```

| Table | Columns | Written by |
|---|---|---|
| `experiment` | `id` (always 1), `experiment_id` (the experiment's random id, 16 hex digits: what its reactors tag their data with, 6.10), `folder`, `name` (as typed), `created`, `created_clock` (`synced` / `user_confirmed`), `ending` (the mark `end_experiment` writes first), `ended` (NULL while current), `notes` (free text), `default_config` (the scripts offered first when a reactor is added, as JSON; NULL: the standard set) | manager |
| `members` | `device_id` (unique), `scripts` (JSON: name, path and hash of each script of the first start and of every `add_script`: the scripts a resume joins with), `added_at`, `joined_at` (when its first start's join was confirmed, 7.10; NULL: not joined, the next join is a first start). A device stays a member until the experiment ends | manager |
| `scripts` | `path` (key; relative to the experiment's `scripts/`), `sha256` (of the copied file), `info` (its declarations, `ScriptInfo` as JSON) or `error` (why it does not load); exactly one of `info` and `error`. No source text | manager, at the creation |
| `devices` | `dev` (integer key), `device_id` (unique), `name` (readable name, may be NULL), `joined_at` (NULL: named but never joined) | datalogger (its row, at the device's first commit); manager (`name`) |
| `time_base` | `segment` (key; one row per boot of the controller), `exp`, `boot`, `real` (NULL: floating), `boot_id` (unique): the experiment's time base (8.1) | datalogger only (a boot's row when it opens the experiment in a boot without one, the first at the creation; `real` of the current boot's row, 8.4) |
| `records` | `dev`, `seq`, `kind` (0 history row, 1 event), `t_exp` (the sender's stamp in experiment time; need not grow with `seq`), `slot`, `source`, `event`, `data` (JSON text); key (`dev`, `seq`) | datalogger |
| `variables` | `var` (integer key), `name`, `type` (`bool`, `int`, `float`, `string`); unique (`name`, `type`) | datalogger, insert only |
| `sample_values` | `dev`, `seq`, `var`, `value`; key (`dev`, `seq`, `var`): the values of a history row, only the variables that changed (a NULL is a gap: the variable was null) | datalogger |
| `state` | `dev`, `key`, `value` (NULL: null), `meta`; key (`dev`, `key`): one row per key the device sent tagged with the experiment's id, each owner's part as of its last committed checkpoint; rows are only ever overwritten | datalogger |
| `state_commits` | `dev` (key), `seq`, `t_exp`: the highest `seq` before the last commit, and the highest experiment time of the device's checkpoints | datalogger |
| `clean_stop` | one row: the datalogger stopped after it had written every reactor's last messages | datalogger |

Indexes: `records_event (dev, event)` for event records (event filters),
`records_t_exp (dev, t_exp)` (history ranges, filling forward) and
`sample_values_var (dev, var, seq)`. `records`, `sample_values` and `state` are
`WITHOUT ROWID`.

The view `samples` is meant for analysis with external tools: one row per
history value with `device_id`, `reactor` (name or ID), `seq`, `t_exp`,
`t_real` (epoch ms, from the time base as in 8.4; NULL where it can't be),
`slot`, `source`, `variable` and `value`. As history rows
hold changes only, a variable has a row only where it changed; fill
forward in `t_exp` order, ties by `seq`, in the analysis (the CSV export
does).

* **Ownership is by table.** The datalogger writes the data tables, the
  manager the metadata and names. That there is one process per device is
  ensured by the reactor's lock file
  (`chibio_cq::services::reactor::lock_path`), not by the database.
* **Values keep their type.** A variable is keyed by name and type; bools
  are stored as 0/1. `sample_values.value` and `state.value` are `ANY`
  columns; arrays and maps in `state.value` are JSON text.

**Connections.** Read-write connections (`open_rw`) never create the file
and set:

| Setting | Value | Why |
|---|---|---|
| `journal_mode` | `WAL` | readers never block writers; a commit is one append |
| `synchronous` | `NORMAL` (`FULL` for a `sync` commit) | no fsync per commit (7.3) |
| `wal_autocheckpoint` | `0` | the WAL is checkpointed only on purpose (7.3) |
| `foreign_keys` | `ON` | |
| busy timeout | 5 s (`BUSY_TIMEOUT`) | a writer that cannot get the lock fails and retries (7.3) |

Read-only connections (`open_ro`) set the busy timeout and check the
header. The manager additionally runs `PRAGMA quick_check` when it opens a
database for writing (`DbError::Corrupt` if it fails; the file is left as
it is).

### 7.3 Writes and durability

```mermaid
flowchart TD
    S["reactors' key owners: keys, events, clears, checkpoints"] -->|"cq, one way, a connection per owner"| B["the datalogger's board (memory): each owner's consistent state, held items, numbered records, the open experiment"]
    B -->|"commit: every 60 s, at the end of a connection, at flush"| W["experiment.sqlite-wal (page cache, no fsync; a flush with sync fsyncs)"]
    W -->|"wal_checkpoint PASSIVE every 15 min: fsync"| D["experiment.sqlite (durable)"]
    B -->|"listen: the subscription"| M["manager: live state, window"]
    D -->|"read-only connections"| R["history, records, export, resume state"]
```

**What is stored: what carries the open experiment's id.** Every value
and event a reactor sends carries the id of the experiment it belongs to
(6.10: tagged by the reactor when it was written, from `run` to the end
of `stop`). The datalogger, which has the experiment open, stores a value
(in the `state` table, and in the history rows), an event or a history
row only if its id is the open experiment's; everything else (an idle
reactor's, a manual session's on it, a restarted process's before its
resume, the values of an ended or other experiment) goes to the live view
only, without experiment time, with the id it came with. The system
device (the supervisor's and the datalogger's own keys and events) is
stored while an experiment is open. There is no list of recorded devices
and no call to start or stop recording: what the experiment stores of a
reactor is what it sends from its first `run` on, which starts with every
owner's full state, tagged (6.10), so the keys that never change are in
it and the previous experiment's keys still in the live view are not.
At the end, a member that could not be stopped stores nothing once the
experiment is closed (nothing is open, or another experiment with another
id). A datalogger restarted during a run opens the experiment again at
its own start, before the reactors reconnect, and goes on storing what
they resend (each value with its original id) without the manager. If
that open fails (e.g. the database is busy), the datalogger tries again:
every 5 s (`OPEN_RETRY`) while none is open, it reads the supervisor's
pointer and opens the experiment it names, if that has not ended. After
such an open it reads the pointer again: if it no longer names the
experiment (a create whose own open failed meanwhile, 7.12), it closes
the experiment again. Meanwhile
`datalogger/alert/open` says why (`experiment <folder> not open: <error>`;
null once it is open). What the reactors resent meanwhile is kept in the
live view: the open marks every value that carries the experiment's id
for the next commit, so the stored state catches up without the owners
sending again. The events and history rows that arrived meanwhile and
would have been stored are lost: the datalogger counts them, and the
open's next commit writes a `records_lost` event per device with their
count and time range (they were never numbered: no `seq` range).
An item that carries an id which is not the open experiment's is relayed
only. It is a warning in the datalogger's log (once per connection and
id) only if it was written since the open experiment began (by its
stamp): that never happens. An older one is not: an idle reactor's
values keep the id of the experiment they were last written in until its
next first join, and its sinks resend them on a new connection, after a
restart of the datalogger. With none open, the items of the experiment
the datalogger closed last are a warning (a member's items that came
after the end), and while the current experiment could not be opened its
items are a warning of their own; any other id is not.

The datalogger writes nothing of a boot before that boot's `time_base`
row: when it opens an experiment (at its own start or its retry, or
`open_experiment`) in a boot that has no row, it writes the row first
(8.1), so every stored item has an experiment time.

**Transactions.** One commit is one `BEGIN IMMEDIATE` transaction for all
devices: per device the keys changed with the open experiment's id (each
owner's part as of its last checkpoint; a null as NULL; each with the value
and metadata that carried the id, even if a value without it, e.g. a
restarted process's idle one, replaced it in the live view since), the
events and history rows numbered so far, and its `state_commits` row. Rows
are only ever overwritten: a restarted reactor or a new run overwrites a key when its
owner sends it again, and nothing is replaced or started over. A process
killed inside a transaction leaves nothing of it.

**Only the datalogger can confirm durability.** The reactor never waits
for it and makes no commits of its own (6.10). The manager asks: `flush`
reads every connection to its current end (7.7), commits, and answers;
with `sync` the commit is forced to flash. A join counts once the
manager's `flush` with sync after `run` succeeded (7.10), and an end once
the `flush` with sync after the `stop`s did; before it the manager waits
for the values the stops released to reach the datalogger (7.10, "The
end").

**A failed commit is never tried again.** It is rolled back; its events
and history rows are dropped, and the device's next commit carries a
`records_lost` event (source `datalogger`) with their count, time range
and `seq` range, so the gap in the numbers is explained. The keyed state
stays marked as changed and accumulates, so the next commit, made by the
next ordinary trigger (the interval, the end of a connection, `flush`),
writes each owner's consistent state. The flushes waiting for
the failed commit get its error, and a device holding behind it goes on.

**Cadence.**

| What | When | Constant |
|---|---|---|
| Periodic commit of every device's stored state, events and history rows | every 60 s | datalogger `--commit-interval` (`CHIBIO_COMMIT_INTERVAL`) |
| Commit with the records received up to then | the end of a reactor's connection, `flush` | |
| The same, forced to flash (`synchronous=FULL`) | `flush` with sync (the manager's, after a `run` and at an end) | |
| WAL checkpoint (`PASSIVE`) | after the first periodic commit past each 15 min; at the end of the datalogger's stop | `DEFAULT_WAL_CHECKPOINT_INTERVAL` |
| WAL checkpoint (`TRUNCATE`): empties the WAL file | `close_experiment` (the end of an experiment; a reader in the way is logged, not an error) | |
| WAL alert (an error in the datalogger's log, once until it clears) | more than 64 MiB of WAL still in use after a checkpoint | `WAL_ALERT_BYTES` |
| A failed commit | never tried again: its events and history rows are lost (a `records_lost` event in the device's next commit; if that commit fails too, the event's losses go into the one after it, so every gap stays marked), its state goes with the next commit | |

A commit appends the transaction to the WAL without an fsync.
`wal_checkpoint(PASSIVE)` fsyncs the WAL, copies the committed pages into
the database file and fsyncs it; it never waits for readers or writers.
The size of the WAL *file* is no signal for unsynced data, because the file
does not shrink when the WAL is reset; the alert counts the frames in use.
The datalogger's memory is bounded, and it never stops reading its
senders: the state replaces values in place (one per key), and when
its held items, uncommitted rows and waiting transactional events reach
`MAX_HELD_BYTES` (4 MiB) it drops new events and history rows and counts
them (a `records_lost` event per device at its next commit), held values
of a connection replace its older held values, and
`datalogger/alert/queue_full` is set. A commit that cannot be made sets
`datalogger/alert/commit`.

**What can be lost.**

| Event | Lost | State afterwards |
|---|---|---|
| Clean shutdown or restart of the stack | nothing | the end of every connection is written (the datalogger waits up to 30 s for the reactors' connections to end) |
| Crash or kill of a reactor process | the updates each of its owners sent after its last checkpoint (normally at most about a second); the end of its connections commits the rest | the manager resumes it from the stored state |
| Crash of the datalogger | what was not committed: at most one commit interval; a `records_lost` event per device marks it | the datalogger restarts and opens the current experiment again; every owner reconnects within about a second and sends its full state; the stored state is the last commit. If the open fails, it is retried every 5 s (`datalogger/alert/open` meanwhile); the events and history rows of that time are lost, marked by a `records_lost` event with their count once it is open |
| A reactor's sink drops updates (a full buffer for long, the datalogger down) | the dropped events and overwritten values (lost history steps) | counted in `datalogger/dropped_updates` (7.6); the keys' newest values are sent |
| A commit fails (disk full, I/O error, a lock held for longer than the busy timeout) | that commit's events and history rows; a `records_lost` event with their `seq` range marks them | the next commit writes the state as it stands then |
| Crash of the supervisor, the manager or the HAL | nothing in the database | commits are in the WAL and in the page cache |
| Power cut or kernel crash | at most the commits since the last WAL checkpoint (15 min) or `sync` commit, for all reactors | the database is consistent: only whole transactions are replayed from the WAL |

In every case the history rows, events and stored state of each owner
agree as of the same checkpoint of it, because they are written in one
transaction; the parts of a device may be from different moments.
After a rollback, script state, timers and desired outputs are those of the
surviving commit, so a script may repeat what it did in the lost minutes
(for example a dilution step), and the `seq` numbers of the lost items are
given again (the stream starts with `reset`, 7.8). In practice less is
lost at a power cut than the table says, because the kernel writes the
WAL back on its own within seconds.

**Flash writes.** The device stores everything on a small eMMC. The write
volume is dominated by the number of commits and syncs and by page
granularity, not by the amount of data (a reactor produces a few KB per
minute); this is the reason for the cadence above: one commit per minute
for all reactors and one WAL checkpoint every 15 minutes. The
datalogger's cadence has not been measured on the device's eMMC (todos.md,
"Flash write volume is above the goal"). A further reduction is possible outside the software, by
raising the ext4 commit interval and the dirty page expiry
(docs/usermanual.md, "System setup notes").

A commit that keeps failing (disk full, lock timeout) is logged and shown
as the `datalogger/alert/commit` key, and every later commit is tried as
usual; the run is not paused. A
log line that cannot be written is dropped; it never stops the process.

### 7.4 Run configuration

The scripts of a device are the manager's own record: the **`members`**
table names, per device, its scripts (name, path in the experiment's
copy, SHA-256 taken from `scripts` when the member was added), and when
its first start's join was confirmed (`joined_at`). A device is added at
`create_experiment` or later with `add_device`, and stays a member until
the experiment ends. Every join of the device, the first start and every
resume, uses exactly these scripts. The reactor sends nothing of it: its
keys hold the scripts' state, not which scripts it runs.

**Adding a script during the experiment.** The manager's
`add_script(device, script)` adds a script of the experiment's copy to a
member's running reactor, without stopping the others (the user's
decision of 2026-12-18; there is no removal: a script, once added, stays
for the rest of the experiment and can only be switched off). The manager
refuses it unless the experiment is current and not ending, the device a
member whose reactor runs this experiment with a join the manager
confirmed (else `InvalidState`: add it once the reactor has joined), and
the path in the experiment's `scripts` table (else `NotFound`; only the
copy made at the creation, never a library file added later). It adds the
script to the member's scripts in `members` first, then sends the reactor
`add_script(experiment, generation, row)` with the hash from that table,
between two join sequences of the device; a definite refusal takes the
script out of `members` again, a `Timeout` or `Unavailable` leaves it (the
next resume joins with it). The reactor reads and checks the file as at a
join, analyses the running scripts plus the new one as at a join (a name
attached already, a missing `needs`, events the source does not declare,
`own()` and `on(updated(..))` of unknown variables: refused, nothing
changes), compiles it with the run's namespaces (from then on the other
scripts can read its variables, as after a resume), declares its
controller variables and adds it **switched off**, with its thread, which
sends its keys; the others go on undisturbed. The lifecycle lane sends a
`script_added` event. The script's entry in `members` and its state are
not committed together: a crash between the two at worst resumes with the
added script present and switched off.

The copies in `scripts/` are fixed when the experiment is created: for the
rest of the experiment the reactor runs them, and later edits of library
files have no effect. The reactor reads each file from the copy and
compares its SHA-256 with the one it was told: a missing or altered file
refuses the join, at a first start as at a resume (the reactor stays
`idle`; the manager keeps the error in its join status, 7.10, and does not
retry that join). Readers that hand out a script's text (the export, the
manager's `experiment_scripts`, `chibio-store-read`'s `script_text`) never
fail because of it: an altered file gets one warning comment line on top,
a missing one becomes a placeholder holding only such a comment. On the
command queue a script is always a name, a path and a hash, never text.

### 7.5 The stored state

The `state` table is what the manager needs to continue a run after a
restart: one row per key the device sent tagged with the experiment's id,
each owner's part as of its last commit (the `var/`, `script/`, `run/`
and `status/` keys of 6.10; `value` as an SQLite scalar or JSON text,
NULL for null, `meta` the key's metadata as JSON). What a reactor sends
outside a run carries no id (6.10), so an idle member never overwrites
its stored state before its resume reads it, nor does a manual session on
it in that window (seconds between a restart and its resume, or after a
refused join): it is shown, not stored. A resume
restores the `var/`, `script/` and `run/` keys, never `status/`, and skips
nulls.

`state_commits` holds, per device, the last commit's mark: the highest
`seq` given before it and the highest experiment time of the device's
checkpoints. A new boot's row of
the time base starts at the highest experiment time of the records and
these (8.1).

**What a consistent state is.** Each key owner sends its keys and then a
checkpoint: the keys sent up to it are a consistent state of what that
owner owns. The datalogger keeps per connection the updates since its last
checkpoint and applies them to the device's state at the checkpoint; per
key the last value received wins (each key has one sender, and one
connection's messages arrive in order). So a client, and a resume, see
only complete handler runs; consistency is per owner, and the parts of a
device may be from different moments (accepted). A run's transactional
events wait with the connection's keys and become records at the same
checkpoint. The end of a connection commits what it last checkpointed: its
keys and transactional events after that are dropped.

`ControlService::experiment_state` returns the stored state of a past or
current experiment: each device that joined, with its scripts (from
`members`; path in the
experiment's copy, hash and absolute file name, but not the text; when
they were switched on, controller variables, `state`) and its `hw.*`
variables. The manager reads it from the `state` table, so for a running
reactor it is up to a commit interval old; `chibioctl experiment state`
prints it.

### 7.6 Records

The record stream of a device is the experiment's event log and its
history. The API type is `chibio_api::data::Record`; the datalogger makes
every record from what it receives and stores it:

| Field | Content |
|---|---|
| `seq` | per device, from 1, given by the datalogger when it applies an item it stores (one with the open experiment's id, 7.3; items only relayed get none, on the stream `seq` is absent) (a transactional event at its connection's checkpoint); never goes back while the datalogger runs: at the opening of an experiment it continues from the higher of the device's current number and the highest stored in that experiment, so a new experiment's numbers may start above 1 (and the device's committed `seq` in the stream may name rows of the previous experiment). After a datalogger restart the numbers of items that were never committed are given again; the numbers of a failed commit's rows stay a gap, explained by a `records_lost` event. So the stored numbers have no gap but for loss |
| `kind` | `sample` (a history row) or `event`, with the payload below |
| `source` | a script name, `runtime`, `manual`, `hal`, `system`, `datalogger` |
| `slot` | the slot the reactor was plugged into (null if absent), from the device's `run/slot` |
| `t_exp` | experiment time of the sender's stamp (a transactional event's and a history row's: their checkpoint's), converted with the current boot's row of the time base (8.1); none for what is not stored (7.3). It need not grow with `seq` (owners stamp their own items, and a deferred send keeps its true time) |
| `t_real` | not stored: the real time of `t_exp`, which the manager (and the store's readers) add from the time base when they hand a record out (8.4) |

| Kind | Payload | Storage |
|---|---|---|
| `sample` (history row) | variable name to value (null: a gap), the `record` variables the owner changed since its previous checkpoint | one `sample_values` row per value |
| `event` | `event` (name), `data` (JSON) | columns `event`, `data` |

**Times at the source.** Every item carries its sender's stamp, boot time
in µs (6.10); the datalogger converts it to experiment time with the
current boot's `time_base` row, the same for every process of the boot
(`CLOCK_BOOTTIME`). How long an item waited in a socket buffer or for a
reconnect does not matter. A stamp of 0 (a sender that stamps nothing)
stands for the time the datalogger read the item. Per key the stamps are
mostly monotonic (one owner per key), but not always: a manual and a
script's measurement of `hw.temp.*` can overlap, and the later write may
carry the earlier measurement's time; the last received still wins. Every
reader that fills forward does so in `t_exp` order, ties by `seq` (the
database's history reader with the rows the manager holds, the CSV
export, the web's live rows), and the
live device time is the highest checkpoint time seen.

**History rows** are made at checkpoints, not by scripts: **one per
owner checkpoint**, at its stamp. At each checkpoint of a connection the
datalogger takes the `var/` keys that this connection sent since its
previous checkpoint and whose metadata says `record: true`, and writes
one row per experiment id among them: a stored row for those tagged with
the open experiment's id, a relayed-only row (without `seq` and
`t_exp`) for the others, with the next `seq` and the checkpoint's time
(for a script: the end of the handler run, shared by its values; for the
adapters thread: its checkpoint, at most one a second). A script's own
variables and the `hw.*` values it wrote land in different rows (up to a
second apart). A variable that changed several times within one
checkpoint keeps only its last value; `hw.*` history therefore has at most
one row a second. A checkpoint that changed no `record` variable makes no
row. An owner's first checkpoint on a new connection, the first of each
segment and the first after history rows were lost (a failed commit, a
full queue) write every `record` variable that owner sent on that
connection, so that readers always have a starting value without another
owner's stale one. A first start's `run` gives a full stored row too, by
the senders: each owner sends every variable re-tagged with the
experiment's id again (6.10), so its next checkpoint's row holds them all.
A resume re-tags nothing: the rows from before the restart give the
starting values. A `record` variable set
to null gets a NULL value: a gap, not a fill forward. Readers fill
forward: a variable keeps its value until its next row. A variable whose
value is not a scalar of the history's types, or is a non-finite float
(refused where values are set; only a faulty sender sends one), gets no
value in the row (an error is logged). Scripts cannot write rows of their
own.

**Events** are sent by their owner (6.10) with their stamp, without a
number:

| `event` | `source` | Meaning |
|---|---|---|
| `joined` | runtime | the first start; `data`: script names with hashes |
| `resume` | runtime | resumed after a restart; `data`: the segment |
| `script_added` | runtime | a script was added to the running reactor (`add_script`, 7.4); `data`: script, path, sha256 |
| `script_activated`, `script_deactivated` | runtime | `data`: script, by whom |
| `state_field_dropped` | runtime | a restored `state` field is no longer declared |
| `ownership_changed` | runtime | a raw resource changed owner |
| `variable_set` | manual | a variable was written through `set_value` |
| `manual_released` | manual | a manual session gave resources back or expired |
| `device_unavailable`, `device_ready` | runtime | the run paused or continued (8.2) |
| `slot_changed`, `outputs_reapplied` | runtime | the device moved, or its outputs were re-applied after a HAL or device restart |
| `heater_locked`, `heater_unlocked` | hal | the thermal interlock (docs/hal.md, "Thermal interlock") |
| `records_lost` | datalogger | records were lost in the datalogger; `data` (`RecordsLostData`): the count, the time range and the range of `seq` numbers given to them, each if known. The datalogger writes one into a device's next commit for a failed commit's events and history rows (with their `seq` range) and for what it dropped beyond its byte bound, and one per device when it opens the experiment after an unclean stop (`from`: the last commit, `to`: now), with the experiment time and segment of the device's newest stored record |

**Immediate and transactional events.** The sender marks every event.
An *immediate* event is numbered, relayed and (if stored) queued for the
next commit as soon as the datalogger reads it. A *transactional* event
(part of a successful handler run's state change: only a script's
`deactivate()`) waits in its connection's buffer with the keys
sent since the connection's last checkpoint; at the next checkpoint it is
numbered, relayed and stored together with them, at the checkpoint's
stamp; a connection that ends without a checkpoint drops it like its
keys. The datalogger never guesses from the source.

Events are stored only if they carry the open experiment's id (7.3); the
others are relayed to the subscriber and dropped.

**Loss at the senders** is not a record: each data sink counts the
updates it dropped (6.10), every checkpoint carries the count, and the
datalogger adds them up, for all senders together, in the system key
`datalogger/dropped_updates` (since its start, in memory; not recorded),
next to `datalogger/alert/*`. So regular loss shows in the system health;
work dropped at a shutdown and a datalogger crash are not counted (the
latter is marked by `records_lost`).

### 7.7 The board and the commit

The datalogger's `Board` is its memory: per device the state (per key the
last value received, applied at its connection's checkpoint, with its
stamp and whether a clear removed it from the live view), per connection
the updates since its checkpoint, the numbered but uncommitted events and
history rows, the rows committed within the last two commit intervals,
which it relays to its one subscriber, the manager (7.8), and the recorded
devices. Two locks, always taken in this order: the writer (the open
database, held for a whole commit) and the board (memory work only). The
**committer** thread copies what it commits out of the board, writes
without holding the board's lock, and takes it again to record the
result, so the senders' input and the subscription never wait for the
flash.

**Per key the last value received wins.** Each key has one sender, and one
connection's messages are read in order. When an owner reconnects, its new
connection has the same name: the datalogger reads the old connection to
its end and closes it before it reads the new one (a *drain* at the new
connection's hello), so an owner's old values never arrive after its new
ones. A drain of the command queue first accepts the connections still
waiting on the listener and reads those that haven't passed their hello
yet: a sender's `connect` returns before the datalogger has seen the
connection, and its messages follow at once. Nothing starts over when a
reactor restarts or rejoins: its old keys stay in the live view and in the
database until each owner's full state overwrites them, and the clears of
6.10 take the dead process's script keys out of the live view.

**Clears** are applied at their connection's checkpoint, before its
values: matching keys of the device whose last value is stamped at or
before the clear leave the live view (the stored state keeps them). The
device remembers the newest stamp per pattern, so a value stamped at or
before it that arrives later on another connection (read independently)
stays out of the live view too. The subscriber gets the removed keys
(`cleared`) just before the checkpoint's values.

**The system device** (the supervisor's keys and the datalogger's own,
`datalogger/…`) has no checkpoint consistency: its values are applied as
they arrive, its events are immediate, a clear it sends is ignored, and
its checkpoints only add their dropped count. The supervisor's sink
reports without checkpoints, so the only checkpoints on its connection
are those a sink sends after each connect: what it dropped reaches
`datalogger/dropped_updates` with the checkpoint after its next
(re)connect.

`flush` is a barrier: it reads every connection to its current end,
then asks for a commit (with `sync` forced to flash) and answers when
everything the datalogger had read before it is committed; a flush whose
commit fails, or whose barrier waits behind one that fails, gets the error
(`Unavailable`), as does a `flush` while the datalogger stops. It is the
only way to know that a state is stored; the manager uses it before it
reads a resume state, after a `run` (with sync: the join's confirmation)
and after the `stop`s of an experiment's end (with sync). A failed commit
releases the flushes behind it.

When it stops, the datalogger commits as much as it can: it waits up to
30 s for the reactors' connections to end, writes what they sent as it
arrives (everything read so far in one transaction every 50 ms), runs a
`PASSIVE` WAL checkpoint and writes the clean-stop mark. A second
`SIGTERM` or `SIGINT` during the stop exits at once (exit code 1),
without the mark.
Without that mark at its next open it marks each device with a
`records_lost` event: uncommitted items of the last run may be missing.

### 7.8 Variable history and live updates

Clients (the web, `chibioctl`) plot and show what is recorded without
knowing what is committed. The manager serves three calls and one live
stream; the reactors serve none of them.

| Call | Returns | Limits |
|---|---|---|
| `history(device, experiment, HistoryQuery, cursor)` | per variable, min, max, mean, count and mean time per bucket over a range of `t_exp`, one page at a time, with the cursor of the next page; `last_seq` | at most 64 names; 1 to 10 000 buckets (default 500); at most `HISTORY_PAGE_POINTS` (5000) points per page; range default: 0 to the newest row |
| `records(device, experiment, RecordQuery)` | event records, forward or backward, filtered by kind, event name and source | `limit` 1 to 1000 |
| `state(device, prefix)` | the device's keys under `prefix` with their metadata (each owner's part as of its last checkpoint; nulls included); with no device, the system state (`hal/`, `system/`, `datalogger/`, `manager/`) | |
| `watch_next(cursor, filter, max_wait)` | the next items, or `reload` | `max_wait` at most 10 s |
| `logs(LogQuery, max_wait)` | a page of the journal (the stack's units or all), filtered, with cursors back and forward; going forward a long poll | `limit` 1 to 1000; `max_wait` at most 10 s; docs/rpc-methods.md |

The manager's own keys in the system state: `manager/experiment` (the
current experiment, with its `id`; null without one), `manager/name/<device>` (a
reactor's readable name in it; null once the device has none),
`manager/join/<device>` (its join
status: runs, failures, back-off, last failure, last action, generation,
the experiment of its confirmed run, and the error of a refused `join`,
`resume` or `run`, 7.10) and `manager/alert/join/<device>` (a run whose
join is not confirmed yet, 7.10). They follow the rule of every key: one that is
unset becomes a null and stays.

**Alerts.** A system key `<owner>/alert/<…>` (`datalogger/alert/commit`,
`datalogger/alert/queue_full`, `datalogger/alert/open`,
`manager/alert/join/<device>`) is a
warning while it is not null: its value (a short text, or data) says
what is wrong. Clients show every such key the same way (the web UI turns
its system banner from OK to a warning), without knowing the keys.

**Experiment ids in the stream.** Every entry, record and history row the
manager relays carries the id of the experiment it was sent under
(`experiment`, 6.10; absent: none). Clients can tell an ended or other
experiment's values from the current one's (`manager/experiment`'s
`id`).

**`history`** reads the committed rows from the database and adds the rows
the manager holds in its window above the database's highest `seq` (a
range without an end ends at the newest of those rows). All
pages of one query share the first page's bucket grid and `last_seq`, so
they join without overlap. History rows hold changes only, so the read
fills forward: a bucket without a row carries the last value before it
(`n = 0`), and the first page starts from the last row before its range.
Only numeric values are returned (bools as 0/1); each bucket has its
experiment time and its real time (8.4). An unknown variable gives an
empty series.

**The live state is the manager's.** It is the datalogger's one
subscriber: on subscribing it gets the states the datalogger holds, then
every change, and keeps per device the state of each of its owners as of
that owner's last checkpoint, built only from that stream: a connection's
`cleared` keys and its values are held and applied at its checkpoint, in
that order. Nothing starts over when an owner reconnects; a null value is
kept as a key without a value; only `cleared` removes keys, and a
checkpoint that removed some is passed on as the device's full state. The
device's experiment time is the highest of its checkpoints'. Clients see
only consistent states: updates appear at their owners' checkpoints (the
adapters thread's at most `CHECKPOINT_DELAY` late). While
the datalogger is down `state` answers `Unavailable` and clients see no
current values.

**`watch_next`** is a long poll. The manager keeps a window of its last
items, at most 20 000 and 4 MiB (their MessagePack size; one item can
carry many records or rows): event records, history rows, committed
marks, `state` items with the entries a checkpoint changed, system
state, presence notices and whether its subscription is up. It keeps
nothing per client. When the current experiment changes, the window's
records and history rows go (as if dropped at its front): they are the
previous experiment's, and the datalogger numbers a device's rows on
across experiments.

* *The filter* is a set of (device, key prefix); empty means everything.
  `state` items are cut to the keys under a prefix of their device.
* *Nulls*: an entry without a value, in a `state` or a system item, is
  a key set to null, for every key (the manager's own included); it
  stays, with its metadata. Keys leave only with a `full` item (the
  whole state: a key not listed is gone) or with their device (a `gone`
  presence notice).
* *Numbers*: only stored records and history rows have a `seq` (7.6).
  Those only relayed (an idle reactor's, a reactor's of another
  experiment) have none: they update what a watching client shows, but
  the manager does not track them by `seq`: they never advance a
  cursor's `seqs`, `records` and `history` (the database and the window
  above it) leave them out, and a fresh cursor does not get them again
  (it gets the current state). So a gap in the numbers a client holds
  always means loss.
* *History order*: the rows of one `history` item are in `t_exp` order,
  ties by `seq` (rows without `t_exp` and `seq`, which are not stored,
  first). Across items they are not: a row can be earlier than one
  already sent (owners stamp their own rows, 7.6, and the manager holds
  nothing back for a late one), so a client that draws or fills forward
  orders by (`t_exp`, `seq`) itself. `history` pages are in `t_exp`
  order: their buckets are.
* *A fresh cursor* first gets the state under the filter, with
  metadata, then the items after it, so a client needs no separate `state`
  call to start.
* *The cursor* holds per device the last `seq` delivered (of stored
  items), a counter over
  the window and the manager's epoch (random per start and new at every
  `reset`). It continues where `history` or the last batch ended, so
  committed and live data join in one place: a client loads `history`
  pages, then calls `watch_next` with the `last_seq` of the first page.
* *`reload`*: a cursor older than the window or of another epoch gets the
  committed `seq` of each device; the client drops what it holds above it,
  reads `history` from there and starts again with a fresh cursor. This is
  the only handling of `seq` numbers given again after a datalogger
  restart or a database rollback.

The web service runs one `watch_next` loop per browser connection and
publishes the items as its stream's events (section 9).

### 7.9 CSV export

An experiment's data leaves the device as one reactor's CSV file, or as a
zip (the web service's `data.zip`, `chibioctl export`) with, under a folder
named like the experiment:

* one CSV file per device that joined, `<label>.csv`, where the label is
  the sanitised readable name or the device ID (`-<device id>` is appended
  if two labels collide);
* `settings.json`, the experiment's `experiment_state` (its notes among
  them);
* `scripts/`, the experiment's copy of the library as `experiment_scripts`
  hands it out (a changed file with a warning on top).

Nothing is written on the device: the CSV files are rendered by the
manager's `export_page(experiment, device, page)` in pages of at most 2000
rows. The first page (`page` `None`) holds the header and fixes the last
row (the newest committed one) and the columns; each page's cursor carries
the last row's `seq` (the next page goes on after it in time order,
keyset-paged on `records_t_exp`) and the values filled forward, as their
cell text. The client writes the pages
out as they come (`chibio_manager::download`, shared by the web service and
`chibioctl`), so a download starts at once, and neither the manager nor the
client holds a whole file. The export only reads the database, so it runs
while the datalogger writes; it contains what is committed (up to one
commit interval behind).

Rows are the history rows in `t_exp` order, ties by `seq` (7.6). Columns: `reactor`, `device_id`,
`seq`, `time_utc` (ISO 8601 with milliseconds), `t_real_ms`, `t_exp_s`,
`t_exp_h`, `slot`, `source`, then one column per variable found, sorted by
name; a cell that has no value yet, or whose variable was null, is empty,
every other cell carries the variable's last value (filled forward). Both times: `t_exp_s`/`t_exp_h` is
experiment time, `time_utc`/`t_real_ms` its real time from the time base
(8.4), empty where it can't be translated. Separator `,`, decimal point `.`, line end `\n`, RFC
4180 quoting. A device without data gives a header-only file.

`chibioctl --offline export` does the same without a running stack, on a
copy of the data for example (each call through `chibio-manager
--offline`).

### 7.10 Resume

A reactor process that starts, or restarts, is `idle`. The joins and
resumes are the manager's, run per device in a background task at every
presence notice of the supervisor and on its own start (6.2); no RPC
caller waits for them (`create_experiment` and `add_device` answer once
the experiment and the member are written). The task keeps the device's
**join status** (`manager/join/<device>`, 7.8): with the experiment of
the run it confirmed, and the error of a refused `join`, `resume` or
`run` until a later start succeeds.

1. The manager asks the reactor's `lifecycle_state`. For `idle` and a
   device that is a member of the current experiment (which has no
   "ending" mark) it goes on; `loaded` is first sent `stop`, and so is a
   reactor `running` another experiment (for example a member that was
   absent at that experiment's end), unless that one is half-ended (its
   reactors go on until the user ends it). A reactor `running` the current
   experiment is left alone once this manager has confirmed its run; one
   it has not confirmed (a failed flush after `run`, a restart of the
   manager) is confirmed by a `flush` with sync alone, retried with
   back-off, never restarted for it.
2. It sends the datalogger `flush`, which also commits what the crashed
   process's connections last checkpointed, and `open_experiment`, which
   answers the experiment's id and the current boot's row of the time
   base (the datalogger writes that row if the boot has none, 8.1); every
   `join` carries the row's offset and segment, every `run` the id.
3. A member without a confirmed join (`members.joined_at` NULL) gets a
   **first start**: `join` with the member's scripts, `run` with
   no chunks (every script inactive), the system defaults of script
   settings and the `record` overrides as writes (7.13, 7.14), then the
   confirmation: `flush` with sync, and only then `joined_at` is written.
   A failed confirmation is retried with back-off without restarting the
   reactor: once the datalogger is back, every owner reconnects with its
   full state and the join lands; if the reactor dies before that, nothing
   is stored as joined and the next sequence starts afresh. From the first
   failed attempt until the confirmation (or until the device leaves) the
   manager sets the system key `manager/alert/join/<device>` to a short
   text ("join not confirmed: the datalogger's flush keeps failing since
   <time>"), null otherwise: a warning in the UI (7.8, system keys). The
   reactor runs on, and scripts may be switched on meanwhile.
4. A member with a confirmed join is **resumed**: the manager reads the
   device's rows of the `state` table (without `status/` keys and nulls),
   sends `join` with the member's scripts from `members`, the entries as
   resume chunks (slices of at most one message, split between keys), and
   `run` with the number of chunks, and confirms it with a `flush` with
   sync.
5. `run` takes the time base of the `join` (8.1), restores the variables,
   script fields, the timers of the scripts that were active, last runs
   and active set, starts every script's thread (the active ones with
   only `lifecycle("started")`), and sends a `resume` event; every
   script's thread sends its full state. It re-tags nothing the new
   process held before (6.10): what is restored is written with the
   experiment's id, the rest keeps its stored value, so a `run` that fails
   (it leaves the experiment again; the manager retries) changes nothing
   stored. If the device is not Ready the run is paused at once and
   continues when it is (6.2); nothing waits for the clock.

**The end** (`end_experiment`): the manager writes the "ending" mark,
then for every member (and every present reactor running the experiment)
at once:

1. `stop` (a failing one gets `restart_reactor`; a member that is absent
   or cannot be reached is not waited for: once the experiment is closed
   nothing it sends is stored). `stop` answers its **stop report**: the
   `hw.*` variables the stop changed (the outputs it released), each with
   its value and full metadata as the release wrote them (owner none),
   tagged with the run's experiment id, which the reactor's adapters
   thread sends after `stop` returned, after its current HAL step and
   with its next checkpoint (at most once a second, 6.10). A released
   output is in it even when its value was at its default already (its
   owner changed); a variable the stop did not touch is not, so the
   report names only entries certain to come.
2. The manager watches its live view of the device until it shows each
   of them exactly (the same value, metadata and experiment id, as the
   sink compares them: applied by the datalogger at a checkpoint, so
   committed by the next flush), at most
   `STOP_REPORT_WAIT` (5 s); after that a warning in its log, and the end
   goes on: those values may then miss the experiment (shown, not
   stored). The reactor's stop itself waits for nothing.

Then `flush` with sync (retried while the datalogger is unavailable),
the end written in the database, `close_experiment`, and the pointer
cleared.

A failure of any message is retried with a back-off of 1 s doubling to
60 s, asking the reactor's state again each time; a script error (a
missing or altered file) waits for the next notice. A stored state that
cannot be applied leaves the reactor `idle`; the database is left for
inspection.

### 7.11 Readers

| Reader | Access |
|---|---|
| manager (`history`, `records`, `experiment_state`, the resume state, the export, the experiment list, `query`) | read-only connections (`query`: read-write, without safeguards) |
| `chibioctl --offline` (through `chibio-manager --offline`) | the same, without a stack |
| external tools (`sqlite3`, Python) | must open read-only (docs/DEVELOPMENT.md) |

The web service and the reactors do not open the database; they call the
manager or send to the datalogger.

`chibio-store-read` holds the read code (`DbReader`, the stored-state
reader, the bucketed and paged history read) and does
not depend on the control runtime.

**`query(experiment, sql, params)`** is an expert interface (`chibioctl db
query`, since the device's `sqlite3` is too old for these databases). It
runs the SQL as given, read-write, with its own connection per call, with
no limits and no safeguards. A long write makes the datalogger's commits
fail busy; a long read keeps the WAL from being reset, and it grows. The
web does not use it.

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
* The database is up to one commit interval behind the reactors. Whoever
  needs current data uses `state` and `watch_next` (7.8).

The datalogger's WAL alert (7.3) is the sign that some reader breaks these
rules.

### 7.12 Crash-injection `Io` layer, the pointer and half-finished experiments

Files outside the database (the pointer, the experiment folders) are written through `storage::Io`. `write_atomic` is the one
protocol: write `<name>.tmp`, fsync it, rename it over `<name>`, fsync the
directory.

Every mutating primitive of `Io` (create a directory, write, fsync, rename,
delete) counts as one step. A test runs a protocol once to count its
steps and then once per step with `Io::crash_after(k)`: step `k` and all
later ones fail, and files that were written but not yet fsynced are cut
to half their length, as a power loss would leave them. This finds
protocols that rename before they sync. In production the layer costs one
atomic increment per step.

The database cannot be tested this way. Its crash behaviour is exercised by
the datalogger's tests (a crashed sender, a restart, a failing commit) and
by the stack's fault tests (docs/FAULT-TEST-PLAN.md). The database file
is created atomically too: built in the experiment's `.tmp` folder, which
is synced and renamed into place.

**The pointer.** `state/current_experiment.json` is `{"schema": 1,
"folder": ..., "set_at": ...}`. It belongs to the manager, which writes it
after creating an experiment and deletes it as the last step of the end.
Nothing repairs it: the manager reads it as it is, and an experiment that
is not complete is shown for the user to decide.

| State found | Shown as |
|---|---|
| the pointer names an experiment with no end and no "ending" mark | current |
| an experiment with the "ending" mark and no end, or with an end that the pointer still names | half-ended: `end_experiment` again repeats the remaining steps of the end (all repeatable) |
| a `.tmp` folder, or an experiment with no end that the pointer does not name | half-created: `delete_experiment` deletes it |

A half-ended experiment holds data, so it can only be finished, then
deleted like any other. Reactors still running a half-ended experiment go
on until the user ends it. A create whose `open_experiment` fails at the
datalogger fails, and the manager clears the pointer again, then sends
`close_experiment` (idempotent: the datalogger may have opened it after
all, by its own retry or at the late end of the failed call; a retry's
open that ends after this close finds the pointer cleared and closes it
itself, 7.3): the folder is
left half-created, for the user to delete. The manager at its start re-opens the
current experiment at the datalogger (`open_experiment`, idempotent), and
the datalogger itself reads the pointer at its start (and every 5 s while
no experiment is open, opening the one it names, 7.3).

### 7.13 System defaults of script settings

Settings that hold for the whole installation (the pumps' flow
`chemostat.flow`, the idle stirring `chemostat.stir_idle`) need not be
set again in each experiment: the manager keeps **system defaults** of
script settings and sets them in each reactor when it starts in an
experiment, just as if the user had set them. They are system-wide; there
are none per device (the user's decision of 2026-12-18). Only the manager
and its clients (the web UI, `chibioctl`) know them: scripts, reactors
and the command queue are unchanged, and the scripts' own `default`s stay as they are.

* **What.** One value per variable name `<script>.<name>`, for every
  script attached under that name. Only `input` and `bidirectional`
  controller variables, the variables a user sets.
* **Where.** `<root>/state/defaults.json`, a JSON object from name
  to value (`{"chemostat.flow": 3.5}`), the manager's alone, written as a
  whole (temporary file, fsync, rename, fsync of the directory). A
  missing file: no defaults.
* **Editing** (the manager's `get_default(name)` and `set_default(name,
  value)`, docs/rpc-methods.md; the web UI's System → Default Settings
  uses them through `/defaults`, `chibioctl defaults` directly). A `set_default` with a value is checked
  against the script library as `scripts()` lists it: some library script
  of that name must declare the variable as `input` or `bidirectional`,
  and the value must fit every such declaration as a write would (type,
  `choices`, range, the set-point cap); else `InvalidArgument` and nothing
  changes. The value is stored as the variable's type (an int for a float
  becomes a float). `None` removes the default.
* **Applied at a first start.** In a first start (7.10, step 2) the
  manager sends the reactor, after its `run` and before the join is
  confirmed, one `set_value("var/<name>", value)` per default of a
  script among the member's scripts, as a user's write. A refused write
  (the experiment's copy of a script does not declare it, or the value no
  longer fits) is logged as a warning and skipped; the start goes on. So
  every reactor gets the defaults at the creation of the experiment, and
  a device added later gets them as they are then. A resume writes
  nothing (its values are restored), and nothing is written into a
  running reactor: changing the defaults never affects one.

Limits, accepted: scripts switched on at the first start itself
(`MemberSpec::activate`) run `lifecycle("check")` and `lifecycle("enabled")`
with the scripts' own defaults (the web UI starts every controller off);
the scripts' own defaults stay the values a variable with `persist:
false` returns to; a script added later with `add_script` gets no
defaults; and the writes are recorded like a user's (`variable_set` events,
history rows). The reactor commits the join itself at the `run`, so
should the manager or the reactor stop between the `run` and the last
write, the next sequence confirms or resumes that join and the missing
defaults are not written: the reactor keeps the scripts' own values for
them (a warning is logged for each write that failed), and the user
sets them on the Controllers tab.

### 7.14 Recording a variable the script did not declare

A variable's history comes from its declaration (`record: true`,
docs/controlscripts.md 2.1). That is fixed by whoever wrote the script, and
an experiment keeps its own frozen copy of the library, so without this
section a variable cannot be given a history once a culture is growing —
which has already cost diagnostic work (the raw optics of a reactor whose
OD behaved oddly overnight).

The user may therefore **override a variable's metadata** for the running
experiment. Only `record` can be overridden today.

* **Where it lives.** One key per overridden field, among the reactor's
  keys (6.10), qualifying the key it belongs to:
  `var/<variable>/meta.record`. The suffix is read as "a key ending in
  `/meta.<field>` qualifies the key before it", with no namespace of its
  own, so `script/<script>/<field>/meta.record` would work unchanged should
  script fields ever become recordable. The dot qualifies the name
  `record` as metadata, as the dot in `hw.heater.duty` qualifies `duty`; the
  slash stays the only structural separator.
* **Metadata keys carry no metadata.** Their `Entry.meta` is always `None`,
  and a key containing `/meta.` can never itself be qualified: one suffix,
  bounded depth, one parse. `keys::var_name` therefore answers `None` for
  any remainder containing a slash, and everything that asks "is this a
  variable key" asks it.
* **Per reactor.** Reactors of one experiment may run different versions of
  a script, so a variable need not exist on all of them, and its type or
  label may differ. The override is a set of keys per reactor; storage
  already copes, since `variables` is `UNIQUE (name, type)` and
  `sample_values` is keyed `(dev, seq, var)`.
* **No new message.** The override is set with `set_value` (6.10), which is
  how it reaches a reactor; the reactor is the authority and accepts or
  refuses. `set_value` stores the override with the variable in the store
  and wakes the variable's owner, which sends the key
  `var/<variable>/meta.record` and the variable's metadata (6.10). Because
  it is an ordinary key it is committed to `state`, travels in the normal
  resume chunks, and is covered by `run`'s chunk completeness check —
  unlike metadata, which never travels on the resume path at all (`Entry::set`
  leaves it `None`); a resume turns these keys back into overrides,
  applied after the declarations. At `stop` the overrides of `hw.*`
  variables, which outlive a run in the store, go back to the
  declarations; the scripts' go with their scripts.
* **What a reactor refuses.** `record: false` for a variable whose script
  declares `record: true`: `InvalidArgument`. A declaration is never taken
  away. A variable the reactor does not have: `NotFound`.
* **The effect.** The owner sends the variable's key with its metadata, the
  `record` override applied, so the key carries the new `record` at the
  owner's next checkpoint. The datalogger caches each key's metadata and
  tests its `record` when it makes the owner's history rows, so the variable
  then gets history rows like a declared one, from the owner's next change
  of it (or the owner's next full row, 7.6). Switching recording off simply
  stops the rows; readers carry the last value forward.
* **History never logs metadata.** `history()` takes a candidate only
  through `keys::var_name`, so no sub-namespace of `var/<variable>` can ever
  become a history row, whatever metadata it carries. The check is
  structural on purpose: it does not depend on the sender having left the
  metadata out, which is only the rule above.

**The API** (`set_variable_meta(variable, field, value)`, the manager's;
docs/rpc-methods.md). One field per call, at the same grain as one key per
message. The manager checks that the variable exists, sets the key on every
reactor that has it, and answers with the reactors it was applied on: a
partial application is a success, not an error, since a reactor that lacks
the variable is not a failure. The web UI's Variables tab and `chibioctl`
use it.

**Scripts and reactors added later.** When a script is added to a running
reactor (7.4), or a device is added to the experiment and starts, the
manager gives the new one `record: true` for every variable that is
recorded on **any** reactor of the experiment — declared or overridden
alike, since what matters is that the reactors agree. It reads the stored
metadata of its live view (7.8): if any reactor's copy of the variable has
`record: true`, it sets the override. It keeps no list of its own, and
nothing of this appears on the wire or in the web UI.

This is a rule for `record` alone, not a policy for metadata in general:
another field, should one ever appear, may want a different default.

Overrides exist only for a reactor's variables. The system device has no
history rows, so the datalogger's own keys (`datalogger/dropped_updates`)
cannot be recorded.

---

## 8. Time

Two time bases are used:

* **Experiment time** `t_exp` (seconds) is the only time that is stored,
  and the only one the manager and the reactors exchange; on the data
  stream the senders stamp with boot time, which the datalogger converts
  (below). It belongs to the *experiment*, not to a device: 0 at
  the creation, continuous, and without the downtime of the controller.
  A device that joins later starts at the experiment's current time.
* **Real time** (`EpochMs`, wall time) is derived from experiment time by
  the experiment's time base (8.1). The manager translates; everything it
  hands out to clients that carries a time carries both (8.4). Metadata
  of the experiment (its creation, end, members) keeps wall times.

Both come through the `Clock` trait of `chibio-clock` (`SystemClock` in
production, `VirtualClock` in tests and the simulator):

* **Boot time** (`CLOCK_BOOTTIME`) for everything that is scheduled or
  measured: deadlines, leases, timers, `dt`, and the progress of
  experiment time. It never jumps and, unlike `CLOCK_MONOTONIC`, it
  includes a suspend. `Clock::boot_ns()` reads it in nanoseconds, alike
  in every process of one boot (`Clock::now()` counts from the process's
  start); `Clock::boot_id()` is the kernel's boot ID (a `VirtualClock`
  has its own, and `VirtualClock::reboot` starts a new boot). The command
  queue's deadlines (`MonoNs`) are on it too.
* **Wall time** (`CLOCK_REALTIME`) only to anchor the time base and for
  metadata. It may jump (NTP, a user's setting), and after a power cut it
  may be wrong: the board has no battery-backed clock, so without a
  network it starts at an old time.

The principle that follows: **operations never wait for the clock.** After
a restart everything resumes at once. Only the translation into real time
waits until the clock is known to be right. The reactor has no wall clock
and no clock trust at all: its scripts get `now()` (experiment time) and
nothing else.

### 8.1 Experiment time and the time base

The experiment's database holds its **time base**, the table `time_base`
(7.5), one row per boot of the controller (a *segment*):

| Column | Meaning |
|---|---|
| `segment` | 0, 1, ... |
| `exp` | the experiment time at which the boot's row begins |
| `boot` | the boot time (s) of that instant in its boot |
| `real` | the real time (epoch ms) of that instant; `NULL`: not known yet ("floating") |
| `boot_id` | the kernel's boot ID, to find the current boot's row |

Only the datalogger writes the time base. When it opens an experiment (at
its own start for the current experiment, or at `open_experiment`) and
the experiment has no row for the current boot (`boot_id`), it writes one,
in one transaction, before it stores anything:

* **The first row**, when there is none (the manager's first
  `open_experiment` right after the creation): `exp` 0, `real` the
  creation's real time (`experiment.created`, written by the manager; it
  is trusted: creating an experiment needs a trusted clock, 8.5), `boot`
  that instant in this boot's time.
* **A new boot's row**: `boot` 0, `exp` the highest experiment time
  stored before the reboot (records and stored states, all devices), `real`
  `NULL`. The downtime is not counted: the experiment continues where its
  data ends. The datalogger opens the current experiment at its own start,
  so the row exists before any reactor of the boot is resumed (7.10).

`open_experiment` answers the current boot's row (its segment and offset
`exp - boot`) with the experiment's id; the manager takes them from there
and never computes or writes a row itself.
* **Within a boot** experiment time is

  ```
  t_exp = boot_now + (exp - boot)
  ```

  The manager sends each reactor the row's offset `exp - boot` and its
  segment with every `join` (first start and resume); the reactor computes
  `now()` from it. A restart of the reactor or the datalogger in the same
  boot gets the same offset, so experiment time continues exactly, the
  downtime of the process counts in it, and the first run of a handler
  sees it in `info.dt`. Script timers and `info.dt` are in experiment
  time (docs/controlscripts.md, "Events and handlers").
* **The datalogger converts** the senders' stamps (boot time in µs, 6.10)
  of every stored record and checkpoint to experiment time with the
  current boot's row. Items that are not stored (7.3) get none.

Experiment time never goes back. The times of a device's records need not
grow with their `seq` (each owner stamps its own items, 7.6).

### 8.2 Pause and resume

When the device becomes unavailable (faulted, absent, or the HAL does not
answer), the reactor's adapters thread pauses the run: no new handler runs start, a run
in progress finishes. State and timers are kept. Experiment time keeps
running. A `device_unavailable` event marks the pause and a `device_ready`
event its end, after which each due handler runs once and `info.missed`
counts the periods that passed.

### 8.3 Clock trust

The supervisor owns the trust state (`ClockTrust`, reported by
`time_status` and published as the key `system/time`):

```mermaid
stateDiagram-v2
    [*] --> Unconfirmed
    Unconfirmed --> Synced : NTP synchronised
    Unconfirmed --> UserConfirmed : confirm_time sets the system clock
    UserConfirmed --> Synced : NTP synchronised
```

| State | Meaning |
|---|---|
| `Synced` | systemd-timesyncd reports synchronisation |
| `UserConfirmed` | a user set the time in this boot; the supervisor set the system clock |
| `Unconfirmed` | neither; the current boot's row of the time base stays floating |

**How the supervisor establishes it** (`TrustTracker`, re-evaluated every
2 s by `sup-time`):

* **NTP.** `NtpProbe` reads systemd-timesyncd's flag file
  `/run/systemd/timesync/synchronized`; if it is absent it asks
  `timedatectl show -p NTPSynchronized` (at most every 30 s). Both are
  read-only. Nothing else is checked: the stored data holds no wall times
  to compare the clock with. systemd-timesyncd saves the last known time
  (`/var/lib/systemd/timesync/clock`), so a time the user confirmed also
  improves the clock at the next boot without network.
* **Sticky.** Once trusted, the state stays trusted for the life of the
  supervisor process. A later NTP correction is a clock step, not a loss
  of trust.
* **Across a supervisor restart.** A user confirmation is stored in
  `state/time_confirmation.json` with the kernel's boot ID; a supervisor
  restarted within the same boot starts `UserConfirmed` again, since the
  system clock it set is still valid. After a reboot the file is ignored.
* **Steps.** A wall-clock step of more than 2 s against the monotonic
  clock is logged; one after a user confirmation while NTP is
  synchronised as `clock_discrepancy`.

**Who learns it.** The supervisor sends the state as `system/time` to the
datalogger (changes within a second), which anchors the time base (8.4);
the manager asks `time_status` when it creates an experiment (8.5).
No reactor process needs it.

### 8.4 Anchoring the time base

The datalogger writes `real` of the **current boot's** row whenever the
clock is trusted:

* when it becomes trusted (`system/time`: NTP synchronised, or a user
  set the time), and when a row of this boot is read while it is (a new
  boot's row, a restart of the datalogger);
* whenever the real-time clock is set while it is trusted (an NTP step, a
  user's setting). The thread `ds-clock-watch` waits on a `timerfd` on
  `CLOCK_REALTIME` with `TFD_TIMER_CANCEL_ON_SET`, which the kernel
  cancels at every setting of the clock: no polling.

The real time is projected back to the row's instant:

```
real = real_now - (boot_now - row.boot)
```

and written with the next commit. The last anchor wins; rows of earlier
boots are never touched. No record is written for it, and experiment time
is never changed.

**Translation** (`TimeBase::real_of`, used by the manager, the export and
the `samples` view): the row of an experiment time `t` is the last row
whose `exp` is below `t` (the first row for `t` at or before 0);

```
real(t) = row.real + (t - row.exp)          (row anchored)
real(t) = prev.real + (t - prev.exp)        (row floating: chained from the
                                             last anchored row before it)
```

So the times of a boot that was never anchored (a reboot without network
and without a user) continue those of the boot before it, as if the
downtime had been 0; they become exact once the boot is anchored, even
much later in the same boot.

### 8.5 Setting the time and creating an experiment

The API offers (`ControlService`, forwarded by the manager to the
supervisor; HTTP: `GET /time`, `POST /time/confirm {"now": <epoch ms>}`;
`chibioctl time status`, `chibioctl time confirm <TIME>`):

* `time_status()` returns the `TimeStatus`: `trust`, `now`,
  `unconfirmed_since`, `ntp_synchronized` and `last_confirmation` (time
  and source). Clients show the state the backend publishes; the web UI
  holds no logic of its own about it.
* `confirm_time(now)`:
  1. If the clock is already trusted, nothing changes and the status is
     returned.
  2. A time before 2020-01-01 or after 2100-01-01 is refused
     (`InvalidArgument`).
  3. The supervisor sets the system clock with
     `clock_settime(CLOCK_REALTIME)` (the journal gets it too). It does
     not use `timedatectl set-time`, which refuses while time
     synchronisation is enabled; systemd-timesyncd stays active and takes
     over when it gets a sync. Boot time is not affected, so nothing that
     is scheduled jumps.
  4. The state becomes `UserConfirmed`, and the confirmation is stored for
     this boot (8.3). The datalogger anchors the current boot's row (8.4).
* `create_experiment {name, confirm_time, members, default_config}`:
  creating an experiment needs a trusted clock, since its first row is
  anchored at the creation. If the clock is not trusted and the request
  carries a time (the web UI sends the browser's), the manager has the
  supervisor set the clock to it and confirm it (as `confirm_time`), then
  creates. Without trust and without a time it fails with
  `ClockUnconfirmed`. A trusted clock is never set. The web UI's create
  dialog shows a warning while the clock is untrusted, that the browser's
  time will set the device's clock, with both times.

---

## 9. Web service and UI

### 9.1 Principle

**The web UI holds no business logic.** It shows controller variables
(current values, and their history for plotting) and acts only through the
same control API that scripts and `chibioctl` use. It does not read event
logs or records to derive state. Anything it wants to show must be
declared by a script or published by the backend; a feature that needs more is added to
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
| `GET /experiments/{folder}/history?device=&names=&from=&to=&points=` | `history`, every page of the query joined; `points` 1 to 10 000 (else 400) |
| `GET /experiments/{folder}/state` | `experiment_state` |
| `GET /logs?scope=&process=&device=&script=&max_priority=&text=&cursor=&since_us=&direction=&limit=&wait_ms=` | `logs` (the parameters are the `LogQuery`, `wait_ms` its `max_wait`; a long poll gets a connection of its own, as the live stream) |
| `GET /experiments/{folder}/data.zip` | `export_page` (every page of every reactor), `experiment_state` and `experiment_scripts`, streamed as one zip: the CSV files, `settings.json` and the experiment's `scripts/` |
| `GET /experiments/{folder}/scripts/{path}` | `experiment_scripts`: one script of the experiment's copy, as text |
| `PUT /reactors/{id}/variables/{name}` | `set_value` |
| `PUT /reactors/{id}/manual/{name}`, `POST /reactors/{id}/release/{resource}` | `manual_set`, `release_manual` |
| `GET /reactors/{id}/library`, `POST /reactors/{id}/validate`, `POST /reactors/{id}/join` | `scripts`, `validate_config`, `add_device` (an empty body means the standard set of scripts) |
| `GET /experiments/{folder}/scripts` | `experiment_scripts` without the text: the experiment's copy, listed as `/reactors/{id}/library` lists the library |
| `POST /reactors/{id}/scripts` (`ScriptSpec`) | `add_script` (7.4): a script of the experiment's copy added to the running reactor, switched off |
| `POST /reactors/{id}/scripts/{name}/activate`, `…/deactivate`, `POST /reactors/{id}/all_off` | `activate_script`, `deactivate_script`, `deactivate_all` |
| `PUT /reactors/{id}/name` | `set_name` |
| `POST /reactors/{id}/measure` | `manual_measure` |
| `POST /reactors/{id}/restart`, `…/reset_fault`, `…/reset_heater_lock` | `restart_reactor`, `reset_fault`, `reset_heater_lock` (forwarded) |
| `GET /stream`, `GET /state` | the live stream and its snapshot, see below |

`{folder}` may be `current`; `{id}` is a device ID. There is no route for
`query` (`chibioctl` has it). Errors are JSON,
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
| `items` | `{now, items}`: the manager's `WatchItem`s in order, `now` the device's clock (ms). The first ones carry the whole state: `State` (a device's keys at an owner's checkpoint, with metadata, nulls as `null`; `full`: the first one, and one after a clear removed keys), `System` (the `hal/…`, `system/…`, `datalogger/…` and `manager/…` keys; for each of them an entry without a value is a null that stays, 7.8), `History` (changed `record: true` variables; each item's rows in `t_exp` order, ties by `seq`, but a later item can hold an earlier row, 7.8), `Records` (events), `Committed`, `Connection`, `Presence`, `Datalogger` |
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
| `app/reactor/controllers.js` | the attached scripts: switch on and off, their controller variables as generated controls |
| `app/reactor/manual.js` | manual outputs and measurements |
| `app/reactor/setup.js` | choosing scripts from the library and joining the experiment |
| `app/pages/experiments.js` | create, end, delete, notes, download, past experiments |
| `app/pages/experiment.js` | one experiment: its reactors' scripts and saved variables |
| `app/pages/system.js` | the System page with its tabs on the left (`#/system/<tab>`): Health (HAL and process health, clock, faults, heater lock), Default Settings, Log |
| `app/pages/defaults.js` | System → Default Settings: the settings of the library's scripts with their system defaults (`/defaults`, 7.13) |
| `app/pages/logs.js` | System → Log and each reactor's Log tab: the journal through `/logs`, filters, load older, follow (a long poll) |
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
| 2 | HAL: watchdog gating | `chibio-hal` | The HAL stops toggling when it cannot do its job: an executor stuck in a bus call, or (for 3 s at a time) an unusable bus. A panic in a HAL thread aborts the process, and so does a `hal-safety` that has not run for 1.25 s (its heartbeat). Every HAL start power-cycles the reactors (watchdog low for 3 s), so a respawned HAL never inherits outputs |
| 3 | HAL: interlock and envelope | `chibio-hal` | Heater off and locked when the vial is too hot; hard caps on duty, levels and the length of pump runs and pulses; the legacy sequences (stirrer spin-up, PWM frequencies) |
| 4 | HAL: leases and TTLs | `chibio-hal` | Every output belongs to a lease that must be renewed (30 s); heater and UV additionally carry a TTL (at most 120 s); pump runs and pulses are timed by the HAL. An output whose client disappears switches off by itself |
| 5 | HAL: fault isolation | `chibio-hal` | A reactor that misbehaves on the bus becomes `Faulted` and is switched off; the others continue |
| 6 | Supervisor and the real-time limit | `chibio-supervisor` | Restarts dead and hung processes; force-releases the leases of a dead reactor process. Every real-time process (HAL, supervisor, reactor) is killed when a real-time thread runs 1 s without blocking; a reactor throttles a spinning script first (section 11.6) |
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
experiment time. Wall time appears only in the anchors of the
experiment's time base, written while the clock is trusted, and in the
experiment's metadata. The one operation that fixes a time origin for good,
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
| A script loops for ever or grows without bound | operation and size limits (8); the reactor process's memory limit (a memory cgroup limit, set by the supervisor, 6): over it the process is killed and restarted |
| A script fails halfway through a control step | effects apply only on success (8) |
| One faulty reactor stops the others | per-slot executors and `Faulted` state (5); one process per reactor (6) |
| Two programs drive the I2C bus | hardware lock file and the check for the legacy program in the HAL; `Conflicts=chibio-legacy.service` in the systemd units (where such a unit exists) |
| Two processes control one reactor | lock file per device; the supervisor never spawns while the old process may live |
| Wrong timestamps after a boot without network | clock trust (see "Time") |
| A thread spins at real-time priority (script stuck in a loop, bug, spinning lock) and starves the HAL's safety threads and the watchdog | `RLIMIT_RTTIME` in every real-time process: a script thread paused at 50 ms, the process killed at 1 s (11.6); one priority per process, the HAL's highest; mimalloc (the libc allocator spins) |
| Data lost or corrupted by a crash | transactions and the datalogger's commits and WAL checkpoints (see "Experiments and data") |

---

## 11. Concurrency and failure model

### 11.1 Threads

| Process | Threads |
|---|---|
| `chibio-hal` | `cq-dispatch` (the stack's listener) and `cq-dispatch-ext` (the manager's); `hal-exec-Mx` (one per slot: runs that slot's jobs in order); `hal-safety` (expiry of leases and TTLs, ends of pump runs and pulses, spin-up steps; never touches the bus); `hal-maint` (bus recovery, re-probes, re-initialisation); `hal-watchdog`; the pipe watcher. Details: [hal.md](hal.md), "Threads, executor and locking" |
| `chibio-reactor` | `cq-dispatch`, `cq-dispatch-ext`; the lanes `cq-lane-api`, `cq-lane-lifecycle`, `cq-lane-measure`; `adapters` (the adapters' step, the HAL poll, pause and resume, manual expiry, the device's keys); `script:<name>` (one per loaded script, from `run` to `stop`); `measure:<name>` (one per measurement in progress); `script-monitor`; `script-completions`; `shutdown` and `release` (the bounded exits); the pipe watcher. Each key owner among them has its own datalogger connection (6.10). No tokio, no SQLite |
| `chibio-supervisor` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-api`; `sup-hal`, `sup-datalogger`, `sup-manager` (spawn, poll and respawn that child); `sup-scan` (scans, device list, new reactor processes); `sup-r<n>-<id>` (one per reactor process: spawn, `force_release`, ping, respawn; `n` counts the devices seen, the id is cut from the front to fit Linux's 15 bytes); `sup-presence` (presence notices to the manager); `sup-publish` (the system state to the datalogger); `sup-time` (clock trust every 2 s, the newest commit time every 60 s from the database files' modification times); the pipe watcher. No tokio, no SQLite |
| `chibio-datalogger` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-store` (`open_experiment`, `close_experiment`); `ds-committer` (commits at the interval, at the end of a connection and for `flush`, the WAL checkpoints); `ds-clock-watch` (waits on a `timerfd` for settings of the real-time clock, 8.4); `ds-shutdown-writer`; the pipe watcher. No tokio |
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
life  <  everything below               (adapters thread: try_lock only)
host.op < host.inner < Slot.status < Slot.timers < { ctx.state, Timeline.base }
adapters.st (the step lock)  <  { Store, view, known_epoch }
status (RwLock), Store.inner, Store.hooks, device_events, manual table: leaves
```

| Lock | Protects | May be held across |
|---|---|---|
| `Inner.life` | lifecycle: experiment, generation, run, the resume chunks | compiling scripts, joining script threads |
| `Inner.status` | the run state and phase (`lifecycle_state`), the device's last `info`, HAL reachability | nothing |
| `ScriptHost.op`, `.inner` | start, stop, activate, deactivate; the loaded scripts | loading scripts, spawning threads. Script and monitor threads never take them |
| `Slot.status`, `Slot.timers` | a script's state, its timers and queued events | a handler's commit (state, timers, events) is one critical section under `timers`, so a checkpoint or a time shift sees it whole |
| `RawAdapters.st` | leases and applied outputs as the adapters believe them | the adapter thread's HAL calls. Only the adapter thread and shutdown take it; API and script paths use the leaf locks next to it |
| `Store.inner` | variables | nothing; hooks run after it is released |
| `Inner.device_events` | events other threads made for the adapters thread to send (`ownership_changed` of a raw namespace, `manual_released`) | nothing |

The data sinks need no lock: each lives on its owner's thread. The
reconnect counter is an atomic (its list of wakers a leaf mutex). The
reactor has no database lock: its threads never wait for the disk, nor
for the datalogger.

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
`add_device`, `add_script` and delete) < a device's join sequence lock <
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
   Every key of the data stream has one owner thread, and only the owner
   sends it.
2. **One live process per device.** A reactor process holds its lock file
   for life; the supervisor starts a new one only once the old one is
   gone.
3. **Time through the clock.** Waits go through `Clock::wait_until` with a
   `Signal`. Intervals, deadlines and experiment time use monotonic time;
   wall time is only for anchoring the time base and for metadata. A reactor and its
   scripts see experiment time (`now()`) only.
4. **No lost wake-up.** The setter sets its flag, then raises the signal;
   the waiter clears the signal, then checks the flag, then waits. Used by
   script threads (stop, writes of other threads), the monitor and the
   adapters thread.
5. **`Timeout` and `Unavailable` mean "unknown".** Never retry blindly;
   read the state again.
6. **On goes stale, off never does** (section 3.2).
7. **No API call waits for a script.** The longest wait is an activation
   that gives a just-deactivated script's thread up to 2 s to unwind, and
   otherwise asks the caller to try again.
8. **No reactor thread waits for the disk, nor for the datalogger.** Each
   key owner sends its updates one-way and non-blocking on its own
   connection, stamped with boot time; the datalogger numbers them and
   converts the stamps. A send that finds the socket full keeps the rest
   for a retry after a back-off; values overwritten meanwhile are counted
   as dropped; a reconnect sends the owner's full state again.
9. **A checkpoint is committed with the items it covers**, in one
   transaction, so the stored state never claims more or less than the
   data next to it. Only the datalogger confirms durability (`flush`,
   with sync); the reactor makes no commits of its own.
10. **Effects of a handler apply on success, together** (section 6.6).
11. **The status lock is a leaf**, so `lifecycle_state` and `ping`
    answer while other threads sit in HAL calls. The supervisor's
    liveness decision uses `ping`.
12. **Store hooks run without the store lock** and must not block.
13. **A poisoned mutex is not fatal**: guards are recovered. Panics are
    handled where they matter: caught in command-queue handlers and in
    native script functions; a panic of the adapters thread,
    or of any HAL thread, aborts the process so that it is restarted
    clean.
14. **Virtual clock**: a participant never blocks on something that only
    the passing of virtual time can release, except through the clock.
    The HAL core's request deadlines (`Deadline`) are on the core's
    clock: an in-process caller's (a timed action's start) is virtual
    time like the caller's own; a command-queue request's is converted
    when it arrives, as the time left from then (the HAL process runs on
    the system clock). Work handed over by a thread that is not a
    participant (a cq thread queueing a job) is not synchronised with
    virtual time unless the caller holds a `Hold`; tests must allow for
    that.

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
| `MAX_LOG_WAIT`, `MAX_LOG_ENTRIES` | 10 s, 1000 | `chibio-api/src/logs.rs` | longest `logs` long poll; most entries per page (also `REPLY_BUDGET` 128 KiB, `MAX_SCAN` 20 000 entries, `SCAN_TIME` 2 s in `chibio-manager/src/journal.rs`) |
| `MAX_MESSAGE` | 4 KiB | `chibio-api/src/limits.rs` | longest command-queue message, header included |
| connect timeout | 1 s | `chibio-cq/src/client.rs` | |
| `SLOW_HANDLER` | 50 ms | `chibio-cq/src/server.rs` | a handler on a dispatcher that takes longer is counted and logged |
| `MAX_IN_FLIGHT_PER_CHANNEL` | 32 | `chibio-manager/src/server.rs` | requests per tarpc connection of the manager |
| watchdog toggle | 50 ms high, 150 ms low | `chibio-api/src/safety.rs` | legacy timing |
| watchdog boot wait | 2 s | same | reactors need power before the first bus access |
| `safety_tick` | 250 ms | `chibio-api/src/hal.rs` `HalConfig` | backstop period of the HAL's safety thread |
| `executor_stuck_after` / `bus_fault_after` | 5 s / 10 s | same | when the HAL stops the watchdog |
| `default_lease` (`min` / `max`) | 30 s (1 / 120 s) | `SafetyConfig` | lease duration; the adapters renew at a third |
| `max_heat_ttl` | 120 s | `SafetyConfig` | the adapters use min(this, 30 s), refreshed every 10 s (a third of the TTL if that is shorter; the lease is renewed as often) |
| `max_uv_ttl` | 120 s | `SafetyConfig` | likewise |
| `max_pump_run` / `max_pulse` | 300 s / 3600 s | `SafetyConfig` | longest HAL-timed action |
| `interlock_read_interval` | 2 s | `SafetyConfig` | IR reads while heating |
| adapter `retry_interval` | 2 s | `chibio-control/src/adapters/mod.rs` `AdapterConfig` | retry after a failed HAL call |
| `poll_interval` | 2 s | `chibio-control/src/reactor/mod.rs` `ReactorConfig` | the adapters thread's HAL `info` and `hal_info` poll |
| `HAL_POLL_DEADLINE` (+ 0.5 s `POLL_RECHECK`) | 3 s | `chibio-control/src/reactor/poll.rs`, `device.rs` | a poll without a reply by then counts as failed |
| `HAL_POLL_FAILURES` | 3 | `reactor/mod.rs` | failed polls before a pause (a refused connection pauses at once) |
| `manual_session_ttl` | 10 s | `ReactorConfig` | dead-man switch |
| `CHECKPOINT_DELAY` | 1 s | `chibio-control/src/reactor/mod.rs` | the adapters thread checkpoints at most this often |
| `IN_HANDLER_AFTER` | 100 ms | `chibio-control/src/runtime/outlet.rs` | a run this long shows as `in_handler` |
| `RETRY_INTERVAL` / `BACKOFF_FIRST` / `BACKOFF_MAX` | 1 s / 32 ms / 4 s | `chibio-cq/src/services/datalogger/sink.rs` | a data sink's reconnect; its back-off after `EAGAIN` (32 ms after a try that got something out, doubled after one that sent nothing) |
| `DATA_SINK_BUFFER` | 32 KiB | `chibio-cq/src/sock.rs` | a data sink's socket send buffer |
| `MAX_UNSENT_EVENT_BYTES` / `MAX_HELD_BYTES` | 32 KiB / 4 MiB | `chibio-api/src/limits.rs` | events a data sink keeps while it cannot send / the datalogger's queue of items not yet committed |
| `MAX_EVENT_TEXT` | 1 KiB | same | every free text (event texts, error texts, health texts), cut where it is made |
| reactor memory limit | 32 MiB (measured peak about 6 MiB per reactor with the standard scripts) | `chibio-supervisor` `--reactor-memory-max` (`CHIBIO_REACTOR_MEMORY_MAX`, MiB; 0: none) | a memory cgroup of each reactor process: `memory.max` with cgroup v2, else (the BeagleBone's Debian 10, systemd's hybrid layout) the v1 memory hierarchy's `memory.limit_in_bytes` and, where the kernel has it, `memory.memsw.limit_in_bytes`; found from `/proc/self/cgroup` and the mount table. Over it the kernel kills the process and the supervisor restarts it. Needs `Delegate=memory` in `chibiosq.service` (with v1 too: without it systemd may move the processes back into the service's cgroup); where the supervisor's cgroup isn't delegated or holds other processes (tests, a dev PC, an ssh session) it logs `reactor memory limit: off (reason)` and runs without |
| `max_run` | 10 s | `chibio-script` `Limits` | |
| `stall` | 30 s | same | script thread without progress: wedged, the process restarts |
| `POLL_WAIT` | 2 s | `runtime/host.rs` | `max_wait` of the completion poller |
| `commit_interval` | 60 s | `chibio-datalogger/src/lib.rs` | the datalogger's commit of all devices |
| `wal_checkpoint_interval` | 900 s | same | `PASSIVE` WAL checkpoint after the first periodic commit past it |
| `START_LIMIT` | 10 s | same | the longest a subscription's start may take on the datalogger's `cq-dispatch-ext` (each item at most 5 s without progress); a subscriber that takes longer is dropped and listens again |
| `STOP_WAIT` | 30 s | same | the datalogger's wait for the reactors' last messages at its stop |
| `SHUTDOWN_LIFE_WAIT` / `SHUTDOWN_BOUND` / `RELEASE_BOUND` | 10 / 25 / 5 s | `reactor/mod.rs`, `chibio-control/src/main.rs` | bounded shutdown of a reactor process |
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
| real-time limit: script throttle / pause / kill | 50 ms / 1 s / 1 s | `chibio-cq/src/rt.rs` | 11.6 |
| `TimeoutStopSec` / `RestartSec` | 150 s / 2 s | `deploy/chibiosq.service` | systemd |
| `KEEPALIVE_INTERVAL` | 3 s | `chibio-web/src/manual.rs` | manual session renewal |
| `RETRY` | 1 s | `chibio-web/src/live.rs` | a stream's `watch_next` loop after a failure |
| `GUARDS` / `MAX_FAN_OUT` / `URGENT_GUARDS` / `ACQUIRE_TIMEOUT` | 10 / 3 / 1 / 5 s | `chibio-web/src/backend.rs` | in-flight limit per connection |

How they fit together:

* Renewal periods are a third of what they renew (lease 30 s / 10 s,
  manual session 10 s / 3 s), so two renewals may fail before anything
  expires.
* A reactor process notices a dead HAL at its next poll (≤ 2 s) and a hung
  one after three polls (about 15 s), and then drops its HAL connection,
  so nothing on its adapters thread waits for the hung HAL (6.5): the
  stall limit of the scripts (30 s) is not reached by a hung HAL. The supervisor decides that a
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
| A script throws, or exceeds a limit | none: the script stays active and keeps the outputs of its last good run | the run's effects are discarded; the script is invoked again at its next event; other scripts continue | a warning in the log (no record); "last run failed" on the script's status until the next good run |
| A script hangs | its outputs go off when the monitor finds it wedged (30 s stall, then the lease and TTL) | other scripts continue | the monitor sets `status/stalled/<script>`; the reactor process releases its leases and restarts itself; the manager joins and resumes it from what each owner last checkpointed |
| A reactor process crashes | its outputs go off: at the latest by lease (30 s) and heater TTL, in practice at the respawn about 1 s later (`force_release`); HAL-timed pump runs end on time | only each owner's updates after its last checkpoint are lost (about 1 s; the datalogger commits each owner's last checkpointed state when the connections end); other reactors are not affected; manual sessions end | the supervisor respawns it and sends a presence notice; the manager flushes, joins and resumes it from the stored state with a new time segment, and the reactor re-applies the outputs |
| A reactor process hangs | outputs stay as long as its adapter thread still renews them; otherwise off by lease and TTL | — | the supervisor's ping fails 6 times: SIGTERM, then SIGKILL, then as above |
| `chibio-hal` crashes or is killed | the watchdog stops: every reactor loses power | every reactor process pauses at its next poll; scripts keep their state | the supervisor respawns the HAL (back-off 1 s to 60 s); it power-cycles the reactors (watchdog low for 3 s), boots, scans and initialises the chips; the reactor processes see a new HAL instance, take new leases, re-apply all outputs and continue |
| `chibio-hal` hangs | the HAL stops its own watchdog when an executor is stuck for 5 s, and cuts the power for 3 s at a time while the bus is unusable for more than 10 s; a stalled `hal-safety` aborts the HAL (then as above); if the whole process is stuck the watchdog thread stops with it | reactor processes pause after three failed polls and drop their HAL connection (6.5): a script waiting for a timed action's start gets `Unavailable` and is not wedged; they reconnect, and drop again after every three more failed polls | the supervisor's `health` poll fails 6 times: SIGTERM, then SIGKILL, then as above |
| One reactor faults on the bus, or is unplugged | the HAL switches it off (`Faulted` / `Absent`); the others continue | that reactor's run pauses | resumes by itself when the device is Ready again, in any slot |
| `chibio-web` dies | none, except that manual outputs go off after 10 s | none | systemd restarts it; browsers reconnect by themselves and get a new manual session |
| A browser closes or loses the network | its manual outputs go off after 10 s | none | — |
| `chibio-supervisor` dies | every child shuts down through its parent pipe: the HAL switches off first and the reactors lose power (accepted) | every running reactor pauses with its stored state | systemd restarts the whole stack; the new supervisor starts every process afresh; the manager's ping brings the presence of the reactors and it resumes every member from its stored state |
| `chibio-manager` dies or hangs | none: running reactors go on | the outside is cut off; no experiment can be created, ended or resumed. The reactors and the datalogger are not affected | the supervisor restarts it (by its exit, or by the 60 s silence of its `ping`); its ping brings the presence; `running` reactors are left alone, a `loaded` one gets `stop` and a fresh join; half-created or half-ended experiments are marked (delete, or end again) |
| `chibio-datalogger` dies | none | its uncommitted items are lost (at most one commit interval), marked by a `records_lost` event per device; no live system state meanwhile; resumes, confirmations and ends wait; the reactors keep running, their sinks keep the newest value per key and unsent events up to their cap, and count what they drop | the supervisor restarts it; it opens the current experiment again and stores what carries its id; its stream starts with `reset` and the manager's clients reload; every owner of every reactor reconnects within about a second and sends its full state |
| The database cannot be written (full, I/O error, busy for long) | none | each failed commit's events and history rows are lost and `datalogger/alert/commit` is raised; the datalogger never stops reading its senders: the state stays current in memory, and beyond `MAX_HELD_BYTES` new events and history rows are dropped and counted; the stack keeps running and that time's records are lost, marked by `records_lost` events with their counts and `seq` ranges | the first commit that succeeds writes the current state and the `records_lost` events |
| Power loss, or the controller reboots | everything off | commits since the last WAL checkpoint can be lost (see "Experiments and data"); the wall clock is untrusted until NTP or a user confirms it | systemd starts the stack; the datalogger writes the new boot's row of the time base when it opens the experiment, and the manager resumes the members from their last durable state: experiment time continues from the highest stored time (the downtime is not counted); the boot's real time is anchored once the clock is trusted (see "Time") |
| The stack's real-time threads get no CPU (starved from above: an interrupt storm, a runaway kernel thread) | the HAL stops toggling the reactors' watchdog: every reactor loses power within about 2 s | everything stalls | the starvation watchdog (11.7): after 10–20 s it logs and starts the salvage (which may end an interrupt storm); after 15 s more it syncs and reboots the board; the hardware watchdog resets it at 60 s if even that can't run; then as for a reboot |
| A thread spins at real-time priority | a script thread is paused for 1 s after each 50 ms of CPU time without a wait (about 5 % of the CPU), so the HAL's safety threads and the watchdog keep running; any other real-time thread (our code) kills its process at 1 s | the script runs on throttled until its run's deadline; after a kill the process is restarted (a reactor: restart, join, resume) | see 11.6 |

No known path lets a timeout or a crash leave an output *on*:
every failure ends in the safe direction for the hardware. The cost of a
failure is paid by the experiment (a pause, a gap), which is why the
timeouts above are chosen not to fire on components that are merely slow.

### 11.6 Real-time priorities and the limit

The HAL, the supervisor and the reactors run real time (`SCHED_FIFO`),
the datalogger, the manager, the web and `chibioctl` do not. The board has
one CPU, so the rules keep a spinning thread from starving what
guards the hardware.

* **One priority per process**, from `chibio_cq::rt::prio`: the HAL 40,
  the supervisor 35, a reactor 30, all below the kernel's interrupt
  threads (50). Every real-time thread of a process runs at its
  process's priority, so the HAL's intake, `hal-safety` and the watchdog
  cannot be starved by a reactor, nor the supervisor's monitoring by a
  reactor. Within a process the threads share the priority; the limit
  below bounds how long one can keep the CPU. The HAL's `cq-dispatch`,
  `cq-dispatch-ext`, `hal-safety`, `hal-watchdog`, `hal-exec-*`,
  `hal-maint` and main thread (its shutdown: all-off), the supervisor's
  `cq-dispatch`, `cq-dispatch-ext` and monitoring threads (`sup-hal`,
  `sup-datalogger`, `sup-manager`, `sup-scan`, `sup-presence`,
  `sup-r*`) and all of a reactor's threads (both dispatchers, lanes
  but `lifecycle`, `adapters`, script, measurement and
  monitor threads) are real time. The outside dispatcher
  (`cq-dispatch-ext`, the manager's requests) runs at the process's
  priority like the stack's: its handlers take the locks the real-time
  threads take, and at normal priority a holder preempted by the
  reactors' real-time threads would make the HAL's watchdog or safety
  thread wait (an outside request may so be handled in front of a
  reactor's; the handlers are short and wait for nothing). The
  supervisor's `api` lane, a reactor's `lifecycle` lane, `sup-publish`,
  `sup-time` and the pipe watcher are
  `SCHED_OTHER`, nice 0; the datalogger and the manager are
  `SCHED_OTHER` in sessions (autogroups) of their own. Real-time threads
  use `SCHED_RESET_ON_FORK`, so nothing inherits a real-time priority.
* **User code runs in two places only:** a script thread (real time,
  throttled) or a reactor's `lifecycle` lane (normal priority: `join` and
  `load` compile the scripts and run their top levels, `activate_script`
  runs `lifecycle("check")`; also `resume`, `run`, `stop` and the
  deactivations; `lifecycle("enabled")` and every other handler run on the
  script's thread). The lane is the one exception to one priority per
  process: nothing in it is time-critical, safety rests on the HAL's
  leases and TTLs, and legacy ran everything at normal priority. Every
  other real-time thread runs our own code.
* **A real-time limit in every real-time process** (`rt::init_realtime`,
  early in `main`, before any thread goes real time): `RLIMIT_RTTIME`,
  the CPU time a thread may use at real-time priority without blocking
  (the kernel resets the counter when the thread wakes as a real-time
  thread).
  - The HAL and the supervisor: soft = hard = 1 s and no `SIGXCPU`
    handler, so a real-time thread that runs 1 s without blocking kills
    the process. A spin in our code is a bug, and the crash is the tested
    recovery: a killed HAL stops the watchdog and is restarted like any
    HAL crash; a killed supervisor takes the stack down.
  - A reactor: hard 1 s (the same kill, for its non-script threads; the
    supervisor restarts it, the manager joins and resumes it), soft
    50 ms with a `SIGXCPU` handler. The handler sets the soft limit back
    (the kernel raised it by 1 s) and, on a script thread, sets the
    thread's "over budget" flag (raw syscalls, atomics and a const
    thread-local only). The script's Rhai progress callback, between two
    operations and so outside every lock, sees the flag, sleeps 1 s,
    counts it in the script's status (`rt_throttles`) and logs it. The
    thread stays `SCHED_FIFO` and wakes with a fresh counter: a script
    stuck in a loop gets about 5 % of the CPU until its run's deadline
    (10 s) ends it. A script spinning inside a native call never reaches
    the callback and is killed at 1 s like our own code.
  - The supervisor's "… exited (…)" line names the real-time limit as a
    possible cause when a child dies by `SIGKILL` or `SIGXCPU`.
* **The allocator is mimalloc** in every binary that links `chibio-cq`
  (feature `mimalloc`, on by default). The libc of the device build
  (Zig's) allocates through a per-CPU slot lock that is a flag retried
  in a loop without sleeping: on one CPU a real-time thread that
  preempted a lower thread holding the slot spins on it for ever
  (`hal-safety` spins, the watchdog starves, the reactors lose power). mimalloc allocates from thread-local heaps and its few
  locks are futexes, so a waiter sleeps and the holder runs. Bounded
  allocation time is not needed (no hard real time). C code (SQLite in
  the datalogger and the manager) still calls the libc allocator; those
  processes are not real time.
* **No allocation in the steady state** of `hal-safety`, `hal-watchdog`
  and the supervisor's monitoring loops where that is straightforward
  (they allocate nothing while nothing is due); the reactors allocate
  freely. This is defence in depth: with mimalloc and the limit an
  allocation cannot livelock.
* **No priority inversion on the control path.** Real-time processes
  wait only on real-time processes there; they log without blocking
  (each thread sends its records to journald itself, see "Logging"
  below); and everything a reactor sends to the datalogger is one-way and
  non-blocking, each key owner on its own connection.
* `CHIBIO_RT=off` turns all of it off; without the permission (an
  unprivileged process) the refusal is logged once and the process runs
  at normal priority. The same if the limit cannot be installed: an error
  is logged and the process runs without real-time priorities (the safe
  direction). An existing hard limit lower than the one wanted is kept
  (an unprivileged process can't raise it). The kernel's real-time throttle
  (`sched_rt_runtime_us` 950000 per 1 s period) stays, so sshd and the
  way out stay alive.
* **What the device's kernel means for the units** (4.19.94-ti,
  `CONFIG_PREEMPT=y`, not `PREEMPT_RT`, `HZ=250`):
  - `CONFIG_RT_GROUP_SCHED=y`: a process in a cpu cgroup other than the
    root needs a `cpu.rt_runtime_us` budget, which systemd leaves at 0.
    So the units must not turn on the cpu controller (`CPUWeight=`,
    `CPUShares=`, `CPUQuota=`, `CPUAccounting=`, `Delegate=cpu`):
    `SCHED_FIFO` would then fail with `EPERM` and the stack run at normal
    priority. `CPUSchedulingPolicy=` is no substitute either: it makes
    every thread real time, user code included.
  - Autogroups are on (`kernel.sched_autogroup_enabled=1`): every
    session is a scheduling group of its own, and groups share the CPU
    equally, whatever their number of threads. Nice values (and `Nice=`
    in a unit) only weigh threads within one group; a group's own weight
    is set through `/proc/<pid>/autogroup`.
  - The flash uses the `mq-deadline` I/O scheduler, which ignores I/O
    priorities (`IOSchedulingClass=`, `ionice`).


### 11.7 The starvation watchdog

A thread that spins in our own code is caught by the limit (11.6) and
costs one process. Starvation from *above* the stack is not: on
2026-12-18 an interrupt storm on the I2C controller (docs/kernel.md §5) ran
its kernel thread (`SCHED_FIFO` 50) for over half an hour; the HAL, the
supervisor and the reactors never ran again, the normal processes shared
the 50 ms a second the kernel's real-time limit leaves them, and only a
manual reboot ended it. The supervisor therefore reboots the board when the
stack's real-time threads get no CPU (`chibio-supervisor/src/starvation.rs`):

* **The canary** (`sup-canary`, `SCHED_FIFO` 29, `rt::prio::CANARY`: just
  below the stack's lowest real-time priority, the reactors' 30) wakes every
  100 ms, counts and pets the board's hardware watchdog (`/dev/watchdog0`,
  the SoC's WDT1, timeout 60 s). It runs only when no real-time thread at
  30 or above wants the CPU. Our own threads block after short pieces of
  work, and one that doesn't is killed with its process after 1 s, so the
  canary stops for long only when something above the stack holds the CPU.
  A new real-time priority below 30 moves the canary below it.
* **The soft path** (`sup-starvation`, normal priority, nice -20) checks the
  count every 10 s. It runs even then: the kernel's real-time limit
  (`sched_rt_runtime_us` 950 000 per 1 s) leaves normal threads 50 ms a
  second. If the count hasn't moved since the previous check, it logs
  (the journal without blocking, and `/dev/kmsg`), starts the salvage and
  waits 15 s; if it still hasn't moved, it calls `sync()` and reboots
  (`reboot(RB_AUTOBOOT)`, no orderly shutdown: everything else is starved).
  That starts 25–35 s after the canary's last pet, leaving `sync()` and the
  reboot at least 25 s before the hardware watchdog. If the canary runs again
  within the 15 s, the reboot is cancelled (logged).
* **The salvage** (a separate process, `chibio-supervisor --salvage`,
  started by the soft path) gives the HAL room to fix the problem: it sets
  the thread of any interrupt firing more than 20 000 times a second just
  below the canary (FIFO 28) and exits. The HAL then runs and handles the
  broken bus as usual (docs/hal.md 7.6); if it can't, the reboot follows.
* **The hardware watchdog** resets the SoC if the soft path can't run either
  (a storm in a hard interrupt handler, a hung kernel). The reset doesn't
  cut power: a write the SD card has begun completes.
* **Arming:** the canary, the soft path and the salvage run in every
  supervisor, from its start. The hardware watchdog only with
  `--watchdog-device`, which only `chibiosq.service` passes
  (`/dev/watchdog0`): a supervisor that dies leaves an armed watchdog armed,
  and only systemd's restart (2 s) brings a supervisor that pets it again
  in time; a supervisor started by hand or by a test would reset the board
  60 s after a `kill -9`. A clean stop disarms it first thing on SIGTERM
  (the magic close, `V`), before the stop that systemd may end with
  SIGKILL. If the device can't be opened, the soft path runs alone
  (logged).
* **No boot-loop guard:** a starvation that comes back right after every
  boot reboots the board every few minutes. What happened is in the log of
  the earlier boots (`journalctl -b -1`, "starvation watchdog"); a reset by
  the hardware watchdog alone leaves only the warning from 10–20 s after
  the stall, if journald got it to disk.
* **Depends on:** the real-time limit staying at the kernel's default
  (950 000 µs per 1 s), and every process of the stack in the root cpu
  cgroup (the units turn on no cpu controller, 11.6), so that the limit is
  one global budget that leaves normal threads their share.

### Logging

The processes of the stack (HAL, supervisor, datalogger, reactors,
manager) log through `tracing` (`chibio_cq::logging`), also while they
hold locks and on the dispatcher thread, so a log call never blocks.
There is no log-writer thread: every thread sends its own records.

* **To the journal** (the services: stderr is the journal, systemd's
  `JOURNAL_STREAM`): each record is ONE datagram in journald's native
  protocol to `/run/systemd/journal/socket`, sent on the calling thread
  with `MSG_DONTWAIT` (a unix datagram goes whole or not at all). One
  socket per process, opened at start-up and shared by all threads without
  a lock. When journald's queue is full the record is dropped and
  counted; the next record that gets through is preceded by a line saying
  how many were dropped (field `DROPPED`). A record over 32 KiB has its
  message cut.
* **Fields:** `MESSAGE`, `PRIORITY` (from the level), `SYSLOG_IDENTIFIER`
  (the binary), `TARGET`, `CODE_FILE`, `CODE_LINE`, every field of the
  event and of its spans uppercased (`script` -> `SCRIPT`, `handler` ->
  `HANDLER`), and per-process fields: a reactor process adds
  `DEVICE=<id>` to every record. So `journalctl SCRIPT=thermostat
  DEVICE=<id>` shows one script of one reactor.
* **Without a journal** (dev runs, `cargo test`, the testkit's stacks):
  one text line per record, written synchronously to stderr, with the
  fields in braces (`… chibio_control::runtime::host{device=M0
  script=od handler=tick}: handler failed: …`).
* A script's `log`, `log_warn` and `log_error` lines (target `script`)
  and its failed runs (target `script_failure`, at warn, with `script`,
  `handler`, `error`, `line`, `column`) go to the log only; no
  records (docs/controlscripts.md).
* The HAL's panic hook logs a HAL thread's panic like any record (to the
  journal it cannot block) and aborts after 100 ms (docs/hal.md 1.4).
---

## 12. Testing

The design goal "testable without hardware" shapes the code: hardware
behind `Backend`/`SlotBackend`, the HAL behind `Controller`/`Reactor`, time
behind `Clock`, the clock trust behind a trait, storage behind a path.
How to run everything is in [DEVELOPMENT.md](DEVELOPMENT.md).

Results of runs on the device are kept in [measurements/](measurements/):
the heater regulation soak, the thermostat's convergence, the stuck
stirrer and the fault campaign. What is not tested yet is listed in [todos.md](todos.md),
"Tests and tooling" and "Before production use".

| Level | What is tested | With | Where |
|---|---|---|---|
| Unit | types and their JSON forms, the store, the adapters, timers, the database writer and readers (including crashes in the middle of commits), the time base (its rows, anchoring, translation), CSV export | plain `cargo test` | `#[cfg(test)]` modules and `tests/` of each crate |
| Golden traces | the chip drivers produce the same I2C register sequences and decoded values as the legacy program | a fake bus (`chibio-hal/src/fake.rs`) replaying traces recorded from the unmodified legacy `app.py` | `crates/chibio-hal/tests/golden.rs`, `tests/fixtures/golden/` |
| Characterisation | the control math of the standard scripts (thermostat, OD regulation, zigzag) gives the same outputs as the legacy functions | vectors exported from the legacy program | `chibio-control/src/runtime/tests/std_scripts.rs`, `tests/fixtures/vectors/` |
| HAL core | leases, TTLs, interlock, envelope, fault model, scan, power-cycle escalation, timing of pump stops, concurrency | a mock backend, and the simulator on a virtual clock; the real drivers on the fake bus | `crates/chibio-hal-core/tests/`, `crates/chibio-hal/tests/` |
| Reactor runtime | scripts → store → adapters → HAL core → simulator: lifecycle (join, resume, run, stop), activation, failures, resume after a crash, manual sessions, the data stream each owner sends (owners, clears, the stop race, a stalled datalogger) | in-process, virtual clock; a dropped `Reactor` behaves like a crash | `chibio-control/src/reactor/tests/`, `runtime/tests/` |
| Command queue | round trips, deadlines, error mapping, `EAGAIN` on each side, hello mismatches, reconnects, split calls (overlapping requests on one connection), message sizes (normal messages below 4 KiB, list splitting, `wait_events` filling), latency, a soak; the data sink (coalescing, the event cap and the dropped count, `EAGAIN` mid-batch and the back-off, reconnects with the full state, the reconnect counter, clears, re-entrant calls); the allocator livelock on one CPU (device only) | fake services over real sockets | `crates/chibio-cq/tests/` |
| Datalogger | the data stream (several owners per device, an owner's reconnect, a restart with owners back in any order, checkpoints, clears, stamps, history rows per owner checkpoint, only the open experiment's items stored, the time base rows, `dropped_updates`, `Reset`, `flush` with sync), commits and crashes in the middle of them, the subscription | the real datalogger over the command queue, with senders in the test | `crates/chibio-datalogger/src/tests.rs`, `tests/cq.rs` |
| Manager | the experiment lifecycle (create, end, half-created and half-ended experiments, delete), joins and resumes from presence notices (with their confirmation and its retries, an absent member at the end), the live state, `state`, `watch_next`, `history`, `records`, `query`, the offline mode | the real manager and datalogger in process, fake reactors and a fake supervisor served over the command queue | `crates/chibio-manager/tests/` |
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
| One supervisor binary starts and restarts every process of the stack (systemd runs only it and the web) | Few units to install; one place for restart policy, scanning, the presence notices, the system state and the clock trust. It has no database, no Rhai and no experiment state, so it is small enough not to fail. A supervisor crash restarts the whole stack |
| The experiment lifecycle and the outside clients' backend are the manager's, a process of its own | The supervisor must stay small and real time; the manager needs SQLite, Rhai and tokio and may be slow. The web and `chibioctl` reach the stack only through it, so there is one place for every rule and nothing outside can queue in front of the control path |
| The datalogger is the only writer of records, history and stored state | One writer batches the commits (fewer flash writes), numbers everything in one place, and keeps SQLite out of the real-time reactors. The reactors send keyed changes one-way and never wait for it |
| On a normal stop, everything is switched off | The watchdog cuts the power anyway when the HAL exits; an explicit all-off makes the state unambiguous |
| A reactor is identified by its device ID, not its slot | Data and control state follow the vessel when cables are replugged during a days-long experiment |
| Rust for the system | No garbage-collection pauses near the watchdog, small static binaries, strong typing where safety lives. Cross-compiling for the device is routine |
| Static musl binaries | Independent of the old glibc on the device |
| Rhai for the control loops | Embedded and sandboxed (no files, no network, cannot crash the host), with operation and size limits; scripts can be edited and tested without rebuilding. All control loops, including the standard ones, use the same mechanism users have |
| Scripts access device variables directly (`hw.heater.duty = u`) | Reads like the control law it implements; every write is still checked against ownership, type and range |
| Separate standard scripts for moving the liquid, measuring and regulating, coordinated by the condition `chemostat.settled` | Each is short and can be replaced alone; more measurements can be added without changing the others |
| Event-driven scripts without `sleep`; effects apply on return | A sleeping handler cannot be interrupted, checkpointed or deadline-checked cleanly, and it guesses when a pump has finished. Handlers as short transactions make failure and resume simple |
| Missed timer runs execute once | After downtime a loop should act on the current state once, knowing how much time passed, not replay every missed tick |
| The script library is copied into the experiment folder at its creation, with hashes in the database; scripts never travel over the command queue nor sit in the database | An experiment must not change behaviour because somebody edited the library; the data stays attributable to the code that produced it; messages stay small |
| Reactors join an experiment once; scripts are switched individually | Experiments have phases that need different controllers while time and recording run through; manual control must stay possible for unowned actuators |
| A manual command for an actuator that a script owns is refused, naming the owner | Two writers on one actuator produce behaviour nobody intended; the user gets a clear reason |
| Manual control lives only while a client is connected | A browser that crashes during a manual pump run must not leave the pump running |
| A command queue (`SOCK_SEQPACKET`, MessagePack, at most 4 KiB per message, an absolute deadline per request) inside the stack; tarpc over JSON only between the manager and the web and `chibioctl` | No tokio, JSON or blocking pool on the control path, no thread created per request, sends that never block. One method table per service serves both transports. The outside keeps readable JSON and typed clients |
| A send that finds a full buffer is an error, and closes the connection of a reply or a stream item; a data sink keeps only the newest value per key and retries after a back-off | A stalled peer must not build a queue that drains later (stale "on" commands) nor block a real-time sender; for state, only the newest value matters, and what was overwritten is counted |
| No automatic retries in the command-queue layer; generous deadlines | Operations are not idempotent. Deadlines that fire on a slow but working component would cause repeated doses and failed scripts; safety does not depend on deadlines |
| Reactors push their state to the datalogger as a one-way keyed stream; clients get it through one subscription and `watch_next` | The reactor never waits for a reader; a restart or a lost message is repaired by the next full state; nobody polls a reactor or the supervisor |
| Every key has one owner thread, which sends it on its own connection through its own data sink; no shared view, no central sending thread | No lock on the send path and no sweep that could stall; per key the last value received wins without versions, because one connection's messages arrive in order; a thread that writes another's key writes only the store and wakes the owner |
| Values are nullable; keys are never removed, except from the live view by a stamped clear | A removal must survive reconnects in any order, which needs versions and tombstones; a null is an ordinary last-wins value, and a clear that hides only older values is harmless to replay |
| Every item carries its sender's boot-time stamp | Its time is when it happened, not when it was read: a send deferred by a full buffer or a reconnect keeps its true time |
| Every value and event carries the id of the experiment it was written in; the datalogger stores only the open experiment's; the manager confirms joins and ends with `flush` with sync; the reactor makes no commits | What belongs to the experiment is decided where it is written, so no list of recorded devices can lag behind a reactor (an idle reactor, a restarted one before its resume, one absent at an end store nothing). Synchronisation and waiting belong in the non-real-time manager; the reactor never waits for the datalogger. A running experiment goes on being stored across a datalogger restart without the manager |
| One SQLite database per experiment, in WAL mode, with a WAL checkpoint by the datalogger every 15 min | Events, history and the stored state commit atomically in one transaction; few flash writes (one commit a minute, one WAL checkpoint every 15 min); data readable with standard tools during a run. A crash of any process loses nothing committed; only a power loss can cost the minutes since the last sync, which is acceptable for a controller that falls back to a slightly older state |
| The datalogger commits every 60 s, at the end of a connection and at `flush` | The time scale of the experiments is minutes; extra commits cost flash writes without changing what a resume can do |
| History rows are the changed `record: true` variables at each owner's checkpoint, filled forward by readers in experiment-time order | One mechanism for what is shown and what is stored; an unchanged variable costs nothing. Accepted: one value per variable and checkpoint, and `hw.*` at most one row a second |
| CSV only as an export | The stored form keeps types, events and experiment time with its time base; CSV is derived on demand |
| Only experiment time is stored, continuous across reboots (downtime excluded); real time comes from a per-boot time base anchored when the clock is trusted | A culture must not wait for a network time server. Control uses boot time; only the translation into real time needs the wall clock, and a boot's anchor can be written whenever the clock becomes known |
| A confirmed time sets the system clock | One notion of wall time on the device, for logs and data alike |
| One real-time priority per process (HAL above supervisor above reactors; a reactor's `lifecycle` lane at normal priority), `RLIMIT_RTTIME` in every real-time process: a spinning script is throttled, any other spinning real-time thread kills its process at 1 s; mimalloc as the allocator | The HAL's safety threads and the watchdog must not be starved by a script or a spinning lock on the one CPU; a spin in our code is a bug and a crash the tested recovery, while user code is throttled outside locks; user code outside script threads (compiling, `lifecycle("check")`) runs at normal priority, where its size can't run into the limit; the libc allocator's spinning lock can livelock the one CPU |
| The hardware watchdog timing is the legacy one | Its trip time is a property of the hardware; the legacy values are known to work |
| A thermal interlock and an actuator envelope in the HAL | Protection of the hardware and the cultures must not depend on any script being right. |
| Control loops and device handling stay close to the legacy program, including its quirks | The quirks very often fix a real hardware issue. Suspected improvements are collected ([todos.md](todos.md)) rather than applied silently |
| The UI holds no business logic | One place for every rule (the backend), usable alike from the browser, `chibioctl` and scripts; the UI cannot disagree with the controller about the state |
| The browser app has no build step | The device and its users have no JavaScript toolchain; a file can be edited and reloaded |
| No compatibility, for now | The software has no installed base: database schemas, checkpoints, RPC and HTTP interfaces and scripts may change freely between versions. This will change once it is in production use |
| No software upgrades during an experiment | In-flight state (checkpoints, timers, script memory) never has to survive a version change |
| No authentication | The device is operated on a trusted laboratory network |
