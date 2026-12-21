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
    mgr -- "flush, listen" --> dl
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
| `chibio-reactor --device <id>` | supervisor | one per connected reactor | One reactor's control: the variable store, the adapters that keep the hardware at the desired values, the script runtime. Sends its keyed state and its events to the datalogger. No SQLite. Serves `ReactorControl` |
| `chibio-datalogger` | supervisor | 1 | The data stream: numbers and stamps the events, keeps each reactor's consistent state, derives the history rows, writes everything to the experiment database in batches, and relays it to its one subscriber, the manager. Not real time |
| `chibio-manager` | supervisor | 1 | The experiment lifecycle (create, end, names, notes, clean-up, export), the joins and resumes of the reactors, all other database work, the live data for clients (`state`, `watch_next`, `history`, `records`, `query`), the journal (`logs`). The one door for the web and `chibioctl`; forwards their calls to the HAL, the reactors and the supervisor. Not real time |
| `chibio-web` | systemd (`chibiosq-web.service`) | 1 | HTTP API and static files of the web app. Forwards requests to the manager and relays its live data to the browsers. No business logic, no data |
| `chibioctl` | the user | on demand | Command-line client of the manager; runs scripts on the built-in simulator (`script test`, through `chibio-script-test`); offline reads and export (through `chibio-manager --offline`) |
| browser | the user | any number | The web app: displays the controller variables the backend publishes, sends commands |

### 2.2 Crates

| Crate | Kind | Content | Uses |
|---|---|---|---|
| `chibio-clock` | lib | `Clock` trait (`now`, `wall`, `boot_ns`: `CLOCK_BOOTTIME`, which all processes of a boot read alike, `boot_id`), `SystemClock`, `VirtualClock`, `Signal`, `MonoTime`, `EpochMs` | — |
| `chibio-api` | lib | The contracts: identifiers, HAL types and traits (`Controller`, `Reactor`, `HalAdmin`), `Backend`/`SlotBackend`, `SafetyConfig`, variable types, `ReactorControl`, `ControlService`, the data-stream types (keys, entries, batches, records, `watch`), the message bounds (`limits`), `ClockTrust`. No implementations | clock |
| `chibio-cq` | lib | The command queue: the `SOCK_SEQPACKET` transport, the codec, the server (dispatcher, lanes) and client, the service tables of the HAL, reactor, supervisor, datalogger and manager (`services/`), keyed-state helpers of the data stream, the real-time setup (`rt`), the logging (to journald, without blocking; `logging`), the parent pipe, pid locks; also mimalloc, the global allocator of every binary | api |
| `chibio-manager` | lib + bin | The manager: the outside clients' tarpc services (`control.json.sock`, `hal.json.sock`, `reactors.json.sock`), generated from the command queue's tables and forwarded over `CqMux`; the experiment lifecycle; the datalogger subscription and its window; `state`, `watch_next`, `history`, `records`, `query`; `logs` (the journal through `journalctl`); offline mode; the generated async and blocking tarpc clients; `storage` (experiment folders and metadata, the pointer, CSV export pages); `download` (the data zip or one CSV file, streamed) | api, cq, datalogger (the database's write side, for the experiment metadata), script, store-read |
| `chibio-hal-core` | lib | The HAL logic, generic over a backend: routing by device, executors, leases and TTLs, interlock, envelope, fault model, scan, watchdog gating | api, clock |
| `chibio-sim` | lib | Simulator backend: physics (growth, dilution, optics, heat) and fault injection | api, clock |
| `chibio-hal` | bin `chibio-hal` (+ `chibio-hal-client`) | Real backend: Linux I2C and GPIO, chip drivers, bus with retries, hardware lock; the HAL server (command queue); a fake bus for tests | hal-core, sim, cq |
| `chibio-store-read` | lib | Read-only access to experiment databases: records, sample values, stored state, the scripts' copies, downsampled history | api, clock |
| `chibio-script` | lib | The Rhai engine and the loader of a script's top level: the script API, declarations, `inspect`, the configuration checks (`check_config`), the script library (roots, system scripts; reading a script of an experiment's copy against its SHA-256), the standard variables' metadata. No runtime, no tokio, no SQLite | api, clock |
| `chibio-datalogger` | lib + bin | The datalogger: the board (per-device consistent state, held items), the committer, the subscription, the write side of the experiment database (`db`) | api, clock, cq, store-read |
| `chibio-control` | lib + bin `chibio-reactor` | `store` (variables), `adapters`, `runtime` (running scripts: handlers, timers, threads), `coordinator` (lifecycle, the keyed state sent to the datalogger, `ReactorControl`). No SQLite | api, clock, cq, script |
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
| What a reactor sends (its keyed state, its events) | that reactor's process | the datalogger receives it |
| Numbers, times, history rows and the stored state of a reactor; commits to the experiment database; the WAL checkpoint | the datalogger | readers open the database read-only |
| The experiment's scripts (copy of the library in `scripts/`, with their hashes in the database) | manager, at the creation; never changed afterwards | reactors read the files and check the hashes |
| The experiment (name, creation, end, notes, reactor names), the pointer to the current experiment | manager | the datalogger opens the pointer's experiment at its start; the manager tells it of changes |
| Joining, resuming and stopping the reactors | manager | it acts on the supervisor's presence notices |
| What a client sees (current values, history, records) | manager | web and `chibioctl` ask only it |
| Clock trust; setting the system clock | supervisor | the datalogger reads it from the system state and anchors the experiment's time base while it is trusted (8.4); reactors keep no trust state and stamp nothing |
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
| reactor | datalogger | `value`, `event`, `checkpoint`, one-way, one connection per sending thread |
| supervisor | HAL | `hal_info` and `health` (liveness and the `hal/…` keys), `scan`, `devices`, `force_release`, `reset_fault`, `reset_heater_lock` |
| supervisor | reactors, datalogger, manager | `ping` or `health` (liveness) |
| supervisor | datalogger | `value` for the system state, one-way (no events) |
| supervisor | manager | presence notices, one-way |
| manager | supervisor | `presence_ping` (one-way); `time_status`, `confirm_time`, `rescan`, `restart_reactor`, `reset_*`: its own and forwarded |
| manager | reactors | `join`, `resume`, `run`, `stop`, `lifecycle_state`; forwarded: `set_value`, manual control, script activation, `manual_measure` |
| manager | HAL | forwarded calls (`chibioctl hal …`, `sim …`) |
| manager | datalogger | `open_experiment`, `close_experiment`, `flush`; `listen` (its one subscription) |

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
  4 KiB are split (a reactor's state to the datalogger, resume chunks,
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
  connection; a data-stream thread loses that live send and closes its
  connection. Send buffers are 256 KiB on call connections and 1 MiB on
  multiplexed connections, subscriptions and data streams, set with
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
  matters, the design does not rely on the transport (the versions of
  6.10, the run keys sent before any script starts, 6.3, and the drains
  of 7.7).
* Messages are the serde forms of the `chibio-api` types in MessagePack
  with named fields. The same service tables also generate the tarpc
  services of the manager.

**Outside** (web, `chibioctl`) the manager serves
[tarpc](https://crates.io/crates/tarpc) (version pinned) over Unix domain
sockets, length-delimited frames, **JSON** codec, generated from the same
tables. Durations inside data types are seconds as floats. JSON cannot
carry NaN or infinity: the manager refuses a reply holding one
(`Internal`) and its clients a request holding one (`InvalidArgument`),
instead of sending `null` (which in an entry would remove its key). Every method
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
  device (back-off from 1 s doubling to 60 s, no cap on attempts) and its
  `flush` at an end; a data-stream thread's reconnect, with its full state
  re-sent (at most about once a second).

### 3.6 Versioning

All binaries are built from one commit and deployed together. There is no
version negotiation on the wire: the hello carries the build version and a
server refuses a client of another one. `HalInfo` and `PingInfo` carry the build version; the supervisor logs a
warning when a child reports a different one.

### 3.7 Events

Nothing inside the stack is polled for data. Data flow as streams:

* every reactor thread sends changed keys, events and checkpoints to the
  datalogger (one-way, section 7);
* the datalogger relays them to the manager over one subscription (`listen`,
  then a one-way stream); the manager keeps a window of recent items;
* the manager's clients read with **`watch_next(cursor, filter,
  max_wait)`**, a long poll over that window: it answers as soon as there
  are items after the cursor (changed entries of a consistent state,
  events, committed numbers, connection changes, system state, presence),
  or after `max_wait` (at most 10 s) with none. A fresh cursor first gets
  the consistent state under the filter; a cursor older than the window
  or from before a `Reset` gets `Reload`. **`state(device, prefix)`**
  answers a consistent snapshot of a device's keys, or, without a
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
    R->>D: value: the changed key (one-way)
    Note over S: next run of the control handler
    S->>R: reads thermostat.target and hw.temp.ir
    S->>R: on return: writes hw.heater.duty
    R->>A: change hook wakes the adapter thread
    A->>H: set_outputs(lease, HEAT, TTL)
    loop every 10 s while the script is healthy
        A->>H: renew the lease, refresh the heater TTL
    end
    D-->>M: the consistent state at the next checkpoint (subscription)
    loop long polls
        W->>M: watch_next(cursor, filter)
        M-->>W: the changed entries
        W-->>B: SSE: values, updates
    end
```

The write returns as soon as the store has the value. Nothing in this chain
waits for a script: the script sees the new value when it next reads it,
and the hardware follows through the adapter thread. The browser sees the
new value when the datalogger has relayed the checkpoint that contains it
(about a second later at most); a variable flagged `record: true` also
gets a history row at that checkpoint.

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

* **The system state.** The supervisor publishes to the datalogger,
  one-way and non-blocking, as keyed entries without a device and
  without checkpoints: `hal/…` (from its poll of the HAL's `health`:
  `hal/healthy`, `hal/bus`, `hal/watchdog`, `hal/slot/<slot>`, and the
  counters `hal/counters` at most every 10 s) and `system/…`
  (`system/process/<hal|datalogger|manager>`, `system/reactor/<device>`
  with the process state and the HAL's view of the device,
  `system/time`). It looks at the state every second and sends what
  changed, and everything after a new connection. The datalogger keeps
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
reactor processes in parallel and wait up to 45 s for each (they send
their final values and a commit checkpoint, then SIGKILL); stop the
datalogger (up to 40 s: it writes what still arrives, commits and
checkpoints the log); then stop the HAL (up to 30 s: it switches every
output off and stops the watchdog, so the reactors lose power); then stop
serving. systemd allows 150 s for all of it.

---

## 6. Reactor process

A reactor process controls one reactor. It is built around a **variable
store**: scripts and users state what they want by writing variables;
adapters make the hardware follow; sensors and scripts publish what they
measured and computed as variables. The process keeps no database: it
streams its keyed state and its events to the datalogger (section 6.10),
which stores them, and it is joined and resumed by the manager (section
6.2). It serves the command queue on its own sockets and links neither
tokio nor SQLite.

```mermaid
flowchart LR
    subgraph api["command queue side"]
        disp["cq-dispatch: ping, lifecycle_state"]
        lanes["lanes: api, lifecycle, measure"]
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
    dl["chibio-datalogger"]
    hal["chibio-hal"]

    lanes --> store
    lanes --> hal
    s1 -- "read, write on return" --> store
    s2 -- "read, write on return" --> store
    s1 -- "measurements" --> hal
    s2 -- "measurements" --> hal
    s1 -- "changed keys, events, checkpoint" --> dl
    s2 -- "changed keys, events, checkpoint" --> dl
    store -- "change hook: wake" --> adapt
    adapt -- "leases, outputs, pumps, temperatures" --> hal
    adapt -- "sensor values" --> store
    compl -- "wait_events" --> hal
    mon -. "fails overdue scripts" .-> s1
    coord -- "info, hal_info" --> hal
    coord -- "the whole view's changes, checkpoint" --> dl
    lanes -- "after a write" --> dl
```

### 6.1 The coordinator

`Coordinator` (`chibio-control/src/coordinator/`) owns the pieces of one
reactor (store, adapters, script host, data sink) and implements
`ReactorControl`. Its **maintenance thread** (`coordinator`) does
everything periodic:

* polls the HAL's `info` and `hal_info` every 2 s and drives the pause
  and resume of a running reactor from the result (section 6.2);
* expires manual sessions;
* every `CHECKPOINT_DELAY` (1 s) sends what changed anywhere in the keyed
  view, with a checkpoint (section 6.10); when the datalogger has closed
  its connection, `cq-dispatch` wakes it and it reconnects and sends the
  whole view.

API calls arrive on three lanes (`api`, `lifecycle`, `measure`; the
classes and the phases in which each call is allowed are in
[rpc-methods.md](rpc-methods.md)); `ping` and `lifecycle_state` are
answered by the dispatcher itself:

* The reactor serves **no read of its state**: current values and the
  status are the manager's `state` call, from the data stream (section
  6.10). `lifecycle_state` is the exception, a snapshot under a leaf lock
  that the manager needs for its join decisions.
* **Writes** to variables (`set_value`, `manual_set`) go straight to the
  store and return.
* **Lifecycle calls** (`join`, `resume`, `run`, `stop`, `activate_script`,
  `deactivate_script`, `deactivate_all`) are serialised by one lifecycle
  lock. The maintenance thread only *tries* that lock and comes back 50 ms
  later if it is busy, so it never stalls behind a long lifecycle call. A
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
| `Idle` | No experiment. Manual control and manual measurements only; nothing is recorded as history. A refused `join` leaves it here, with the reason in `status/join_error` |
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
join is refused and the reactor stays `idle` with the error in its status;
the manager does not retry that join on its own.

### 6.3 Lifecycle of experiments and scripts

There is no "run start" and "run stop" for the user. A reactor is
**joined** to the experiment once (the manager does it, section 6.2), and
from then on its scripts are switched on and off one by one.

**Join** (`join(JoinRequest)`: experiment, generation, scripts, and which
of them to activate; a script is a name, a path in the experiment's copy of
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
   names must be valid, the scripts to activate must be in the set. Two
   scripts that own the same resource give a warning only: they cannot be
   active at the same time, which is checked at activation. Then the set
   is compiled.
4. The reactor is `loaded`. A refusal leaves it `idle` and is published as
   `status/join_error` until the next join. Nothing is written to the
   database: the reactor never writes it.

**Run** (`run(experiment, generation, chunks)`), only in `loaded`:
refused, staying `loaded`, unless every resume chunk from 0 to
`chunks - 1` arrived exactly once.

* With `chunks = 0` it is a **first start**: experiment time is the
  experiment's, from the offset and segment of the `join` (8.1). The
  reactor sends its keyed view with the run context
  (`run/experiment`, `run/generation`, `run/config/<script>`, ...), then switches on the scripts the join named
  (each `lifecycle("check")` and `lifecycle("enabled")`, while handlers are
  still held back), then sends a `joined` event (script names and hashes)
  and a commit checkpoint with `sync` whose view carries `run/joined`.
  Only then do handlers start (`lifecycle("started")` first). A refusal of
  one of the scripts (its check throws, its `enabled` fails, its
  resources are taken) fails the `run` (`Script`): everything stops as at
  `stop`, nothing is committed as joined, and the reactor is `idle` with
  the error in `status/join_error`. **The join counts once it is
  committed** (docs/controlscripts.md, "Lifecycle events"): the reactor
  cannot see the commit, so the manager confirms it with a `flush` after
  `run` and checks `run/joined` in the stored state; a failed flush fails
  the join (the manager restarts the reactor, 7.10). A stored state
  without `run/joined` (periodic commits during the switch-ons, a crash
  before the join's commit) is no join: the next join is a first start
  again, and `check` and `enabled` run again. So exactly-once holds for
  recorded effects; a hardware action in `enabled` may repeat when a join
  is retried.
* Otherwise it is a **resume**: it sends the run keys first (the
  datalogger stores a device's records only while its state names the
  open experiment, and the restored scripts take their resources at once,
  with `ownership_changed` events); then it restores the variables, the
  scripts' fields, the timers and last runs, the active set and the time
  base from the chunks, starts the scripts that were active, and sends its
  view, a `resume` event and a commit checkpoint. Handlers start after it,
  each script with its `lifecycle("started")`.
  The state before the crash is the datalogger's last commit, so a script
  may repeat what it did after it (for example a dilution step).

`run` neither waits for nor depends on the datalogger.

After the run starts every script is **inactive** unless it was active
(resume) or named by the join (first start). Scripts have these states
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
| Thread | none | one |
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
  handler due at once. The keyed view shows the script active
  (`run/active/<script>`) only once `enabled` has run, so a crash before
  the next commit brings it back off (docs/controlscripts.md, "Lifecycle
  events"). The check and `enabled` run without the host's lock, which
  the real-time threads read.
* **Deactivation** (`deactivate_script`, `deactivate_all`, or the script's
  own `deactivate()`): the stop flag ends a running handler at its next
  runtime call, pending one-shots and queued events are dropped, the
  resources are released (outputs go to their safe values), `state` is
  reset. It is accepted while running, also while paused, where it changes
  the set of scripts that will resume. `deactivate_all` outside `running`
  is a no-op.
* **Failure** is not a deactivation: the run is discarded, the script
  stays active and is invoked again (section 6.6).
* The set of active scripts is part of the keyed state (`run/active/...`)
  and is restored on resume. Activation and deactivation write
  `script_activated` / `script_deactivated {by: user | self | resume |
  experiment_end}` events.
* **Stop** (`stop(experiment, generation)`, sent by the manager when the
  experiment ends, or to a reactor that must not run): every script is
  deactivated (`experiment_end`) and its thread shut down, manual sessions
  are ended and the leases released (outputs off); the last values and
  events are sent, then a commit checkpoint with `sync`; only then the
  run context is removed from the stream and the reactor is `idle`. In
  `idle` it answers `Ok` without doing anything.

Why scripts are switched on and off one by one: the phases of an experiment need
different controllers at different times (thermostat first, then the OD
calibration, then the growth control), while
experiment time and recording should run through. Manual control stays
possible for every actuator that no active script owns, which is what
filling and cleaning need.

### 6.4 The variable store

One `Store` per reactor process (`chibio-control/src/store/`), shared by
script threads, API lanes and the adapters. Every write gets the next number
of one counter per process (its **version**), removals included; the keyed
view of 6.10 carries it.

**Variables.** A variable is named `<namespace>.<name>` (the device's: `hw.<group>.<name>`) and has metadata
(`VarMeta`) and a value (float, int, bool or string):

| Metadata | Meaning |
|---|---|
| `kind` | who may write it, see below |
| `type`, `min`, `max`, `choices` | enforced on every write |
| `default` | initial value, and the value a raw variable returns to when its owner changes |
| `writable` | a user may set it: through the API (inputs, bidirectional variables, events) or in a manual session (raw variables) |
| `record` | the datalogger derives history rows from it: one for every checkpoint at which its value changed (7.6). Every variable is streamed and shown live, whatever this flag says |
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
must be quick: the adapters only raise a wake-up signal; the data sink
queues an `ownership_changed` event.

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
| `hw.heater.duty` | `set_outputs(HEAT)` with a TTL of min(`max_heat_ttl`, 30 s), refreshed with the lease (every 10 s; a third of the TTL if that is shorter) |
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

**Sensors.** Every 10 s the adapter thread reads the three thermometers
into `hw.temp.*` (a sensor that failed keeps its last value) and refreshes `hw.id`, `hw.slot`, … from the HAL's
`info`.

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
* **One thread per active script** runs its handlers in the order they
  fall due. Handlers of one script never overlap, so a script's private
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
* **Publishing.** After every run the script's thread sends the keys that
  changed (its variables, fields, timers and last runs) and a checkpoint
  (6.10); the datalogger turns the changed `record` variables into a
  history row. The runtime writes no sample of its own, and scripts have no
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
| a script thread without progress (waiting for the HAL to start a run's timed actions does not count) | 30 s (`Limits::stall`) | the script is wedged: the process saves and restarts |

A failed run is only a diagnostic: it is logged (target `script_failure`,
no record) and an alert is raised,
the status shows "last run failed" until the next successful run, and the
script stays active (ownership, outputs, memory and timers are untouched;
nothing is counted; nothing survives a restart). A **monitor thread**
enforces the stall rule from outside, so it holds even when the script's
thread is stuck in native code: it marks the owner unhealthy (the adapters
stop renewing; the HAL's lease and TTL make the outputs safe). The script
is then wedged, and a thread cannot be killed: the reactor process
saves (a commit checkpoint with the scripts' last committed state, without
waiting for the wedged thread, with bounded waits), releases its leases and
exits with code 70; the supervisor respawns it, and the manager joins it and
resumes the run from the stored state. A script thread that runs 50 ms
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

The adapters do not depend on the maintenance thread for this: the session
table is shared with them, and they stop renewing for a session the moment
its deadline has passed. The maintenance thread only does the bookkeeping
(the release in the store, the `manual_released` event). Who creates and renews sessions:
`chibio-web` one per open page (section 9.3); `chibioctl reactor <dev> set
<raw variable> <value>` one per command, kept alive with `--hold` until
Ctrl-C.

### 6.8 Alerts

The reactor keeps its last 20 alerts in memory and publishes them as a
`status/` key for the user interface. An alert is raised when the heater
becomes locked by the interlock, when the run is paused, when a script run
fails and when the run is refused because a script named by the first
start cannot be activated. The
heater-lock alert disappears when the heater unlocks; the others stay until
newer ones push them out. Alerts are a convenience for display; the
authoritative trace of the same events is in the event records
(`device_unavailable`, `heater_locked`, …), and for a script's failed
runs in the process log (the journal).

### 6.9 Shutdown

On SIGTERM or SIGINT, or when the supervisor's pipe closes, the process
stops serving, then, on a separate thread: refuses further lifecycle
calls, stops the scripts (each thread sends its last values as it ends),
sends a commit checkpoint that still lists the active scripts (so they
resume after the restart, with the outputs they had), and stops its
threads, which releases the leases: the outputs go off. The reactor does
not wait for the datalogger to commit it. This is bounded to 25 s
(`SHUTDOWN_BOUND`, below the supervisor's 30 s grace). On a second signal or
when the bound is reached, the process releases the leases (bounded to 5 s)
and exits without the final checkpoint; the datalogger then commits what
each connection last checkpointed, and the run resumes from that.

A panic of the maintenance or the adapter thread aborts the process: it
would otherwise keep serving requests while no longer expiring sessions,
sending data or driving outputs. The supervisor restarts it.

### 6.10 The keyed view and the data stream

The reactor numbers, stamps and stores nothing. Everything it has to say
is a **key** with a value, sent to the datalogger as it changes:

| Key | What |
|---|---|
| `var/<name>` | a declared variable, with its metadata (type, owner, unit, `record`, ...) |
| `script/<script>/<field>` | one `persist` or `state` field of a script |
| `run/...` | the run context and the timers: `run/experiment`, `run/generation`, `run/slot`, `run/joined` (the join is complete: set in the commit of a first start), `run/active/<script>`, `run/timer/<script>/<id>`, `run/last_run/<script>/<handler>`, `run/config/<script>` (path and hash, set at a first start and by `add_script`) |
| `status/...` | the reactor's status, one key per part (HAL state, boot epoch, alerts, the join error, one key per script); shown, never resumed |

Values are plain data (scalar, array, map); a value that is not scalar
has no history row. One that doesn't fit a message (4 KiB with its key
and metadata) is dropped from the stream with a warning. An entry without a
value removes the key (a timer that fired, a script that left). Each entry
carries the store's version of its write; the datalogger keeps the newest
per key, so the order in which different threads' entries arrive does not
matter. Events (`resume`, `script_deactivated`, ...) travel separately, without
number or time, each marked *immediate* or *transactional* by its sender:
every call site states the kind (the runtime's `EventKind`); neither the
reactor nor the datalogger infers it. An event is transactional only if
it is part of a successful handler run's state change: only a script
switching itself off (`deactivate()`, `script_deactivated` with `by:
self`). The datalogger takes it at that run's checkpoint, which the run's
end always makes (7.6). All others are immediate: the coordinator's,
manual, lifecycle, the runtime monitor's and HAL events. A script's log
lines and its failed runs make no records: they go to the process log
only ("Logging" in section 11). (`emit` makes no records either.)

**Every thread sends for itself**, on its own connection to the datalogger
(client name `reactor-<device>/<thread>`), one way and non-blocking, with
no lock: a script thread after each handler run, an API lane after a
write, the coordinator every `CHECKPOINT_DELAY` for whatever changed
elsewhere (the adapters' writes, the status). A **checkpoint** after a
batch says that the connection's messages so far are a consistent state
that the datalogger may commit; at a `run`, a `stop`, a shutdown or the
restart for a wedged script the checkpoint is a **commit checkpoint**
(with `sync` at a first start and at `stop`), carrying the whole view. The
reactor never waits for the datalogger. A send that finds the socket full
is lost and closes that connection; the thread's next send reconnects and
sends its full state, the one blocking send, in which only that thread
waits. Every thread's full state is the whole keyed view as last seen (not
only the keys it writes): the versions make the overlap harmless, and a
change that another thread has read but not sent yet is in it too. A
view shows no removals, so each thread also keeps the removals it made
since its connection's last checkpoint, or while it was not connected,
and sends them with its next full state; the datalogger keeps a removed
key's version until every connection the device had then has
checkpointed or ended, so a late older value can't bring the key back. A
thread's connection is named `reactor-<device>/<thread>-<n>` (the
coordinator's `reactor-<device>/coordinator`), so "the same name
reconnects" holds for one OS thread. A handler run that sent a
transactional event always ends with a checkpoint, even if it changed no
key. Events a thread could not send are kept up to
`MAX_UNSENT_EVENT_BYTES` per thread; the rest is dropped and reported as a
`records_lost` event. The coordinator's connection is watched by
`cq-dispatch`, which wakes it when the datalogger closes it, so that an
idle reactor's state reaches a restarted datalogger.

A reactor that crashes loses only what each thread sent after its last
checkpoint (keys and transactional events): the end of a connection counts
as a commit checkpoint for what that connection last checkpointed. What the datalogger does with all this
is in 7.3 to 7.6, and the transport in 3.2.

---

## 7. Experiments and data

All data of an experiment lives in one SQLite database with two writers:
the **datalogger** (every record, the history, the stored state of every
reactor, the commits and the WAL checkpoints) and the **manager** (the
experiment's metadata: creation, notes, names, members, the "ending" mark
and the end; and `query`). SQLite serialises them. The reactors never open
the database, and the supervisor and the web service do not touch it. The
code is split by role: the write side is `chibio-datalogger::db`, the
read side a crate of its own, `chibio-store-read` (used by the manager),
and the file-level code (folders, the pointer, the CSV export) is the
manager's module `chibio-manager::storage`. What is stored and
when is decided by the datalogger (7.3, 7.6); what the reactors send is in
6.10.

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
`chibio_store_read::SCHEMA_VERSION` (8). Every open checks both and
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
| `experiment` | `id` (always 1), `folder`, `name` (as typed), `created`, `created_clock` (`synced` / `user_confirmed`), `ending` (the mark `end_experiment` writes first), `ended` (NULL while current), `notes` (free text), `default_config` (the scripts offered first when a reactor is added, as JSON; NULL: the standard set) | manager |
| `members` | `device_id` (unique), `scripts` (JSON: name, path and hash of each script of the first start), `activate` (JSON: which to switch on), `added_at`. A device stays a member until the experiment ends | manager |
| `scripts` | `path` (key; relative to the experiment's `scripts/`), `sha256` (of the copied file), `info` (its declarations, `ScriptInfo` as JSON) or `error` (why it does not load); exactly one of `info` and `error`. No source text | manager, at the creation |
| `devices` | `dev` (integer key), `device_id` (unique), `name` (readable name, may be NULL), `joined_at` (NULL: named but never joined) | datalogger (its row, at the device's first commit); manager (`name`) |
| `time_base` | `segment` (key; one row per boot of the controller), `exp`, `boot`, `real` (NULL: floating), `boot_id` (unique): the experiment's time base (8.1) | manager (the first row at the creation, a new boot's row at its first resume); datalogger (`real` of the current boot's row, 8.4) |
| `records` | `dev`, `seq`, `kind` (0 history row, 1 event), `t_exp` (NULL for an idle device's), `slot`, `source`, `event`, `data` (JSON text); key (`dev`, `seq`) | datalogger |
| `variables` | `var` (integer key), `name`, `type` (`bool`, `int`, `float`, `string`); unique (`name`, `type`) | datalogger, insert only |
| `sample_values` | `dev`, `seq`, `var`, `value`; key (`dev`, `seq`, `var`): the values of a history row, only the variables that changed (a NULL ends a variable) | datalogger |
| `state` | `dev`, `key`, `value`, `meta`; key (`dev`, `key`): one row per key of the device's last committed consistent state | datalogger |
| `state_commits` | `dev` (key), `seq`, `t_exp`: the checkpoint the stored state is from | datalogger |
| `clean_stop` | one row: the datalogger stopped after it had written every reactor's last messages | datalogger |

Indexes: `records_event (dev, event)` for event records (event filters),
`records_t_exp (dev, t_exp)` (history ranges) and `sample_values_var (dev,
var, seq)` (filling forward). `records`, `sample_values` and `state` are
`WITHOUT ROWID`.

The view `samples` is meant for analysis with external tools: one row per
history value with `device_id`, `reactor` (name or ID), `seq`, `t_exp`,
`t_real` (epoch ms, from the time base as in 8.4; NULL where it can't be),
`slot`, `source`, `variable` and `value`. As history rows
hold changes only, a variable has a row only where it changed; fill
forward in the analysis (the CSV export does).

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
    S["reactors' threads: keys, events, checkpoints"] -->|"cq, one way"| B["the datalogger's board (memory): consistent states, held items, numbered records"]
    B -->|"commit: every 60 s, at a commit checkpoint, at the end of a connection, at flush"| W["experiment.sqlite-wal (page cache, no fsync; sync commits fsync)"]
    W -->|"wal_checkpoint PASSIVE every 15 min: fsync"| D["experiment.sqlite (durable)"]
    B -->|"listen: the subscription"| M["manager: live state, window"]
    D -->|"read-only connections"| R["history, records, export, resume state"]
```

**Transactions.** One commit is one `BEGIN IMMEDIATE` transaction for all
devices: per device the changed keys of its consistent state (`state`) and
the removed ones, the events and history rows numbered so far (all of
them, also those after its last checkpoint), and its `state_commits` row.
A device's rows are written only while its state names the open
experiment (`run/experiment`); at the first write after its
`run/generation` changed all its `state` rows are replaced. After a
device's state starts over (the datalogger's start, a restarted reactor)
nothing of it is written before the coordinator's first checkpoint, which
carries the whole keyed view, so a partial state is never stored. A process
killed inside a transaction leaves nothing of it.

**A failed commit is never tried again.** It is rolled back; its events
and history rows are dropped, and the device's next commit carries a
`records_lost` event (source `datalogger`) with their count, time range
and `seq` range, so the gap in the numbers is explained. The keyed state
stays marked as changed and accumulates, so the next commit, made by the
next ordinary trigger (the interval, a commit checkpoint, the end of a
connection, `flush`), writes a consistent state. The flushes waiting for
the failed commit get its error, and a device holding behind it goes on.

**Cadence.**

| What | When | Constant |
|---|---|---|
| Periodic commit of every device's consistent state, events and history rows | every 60 s | datalogger `--commit-interval` (`CHIBIO_COMMIT_INTERVAL`) |
| Commit of one device, with the records received up to then | a commit checkpoint of the reactor (`run`, `stop`, shutdown, restart for a wedged script), the end of a reactor's connection, `flush` | |
| The same, forced to flash (`synchronous=FULL`) | the commit checkpoints with `sync` (a first start's `run`, `stop`) | |
| WAL checkpoint (`PASSIVE`) | after the first periodic commit past each 15 min; at the end of the datalogger's stop | `DEFAULT_WAL_CHECKPOINT_INTERVAL` |
| WAL checkpoint (`TRUNCATE`): empties the WAL file | `close_experiment` (the end of an experiment; a reader in the way is logged, not an error) | |
| WAL alert (an error in the datalogger's log, once until it clears) | more than 64 MiB of WAL still in use after a checkpoint | `WAL_ALERT_BYTES` |
| A failed commit | never tried again: its events and history rows are lost (a `records_lost` event in the device's next commit), its state goes with the next commit | |

A commit appends the transaction to the WAL without an fsync.
`wal_checkpoint(PASSIVE)` fsyncs the WAL, copies the committed pages into
the database file and fsyncs it; it never waits for readers or writers.
The size of the WAL *file* is no signal for unsynced data, because the file
does not shrink when the WAL is reset; the alert counts the frames in use.
The datalogger's memory is bounded, and it never stops reading its
senders: the keyed state replaces values in place (one per key), and when
its held items, uncommitted rows and waiting transactional events reach
`MAX_HELD_BYTES` (4 MiB) it drops new events and history rows and counts
them (a `records_lost` event per device at its next commit), held values
of a connection replace its older held values, and
`datalogger/alert/queue_full` is set. A commit that cannot be made sets
`datalogger/alert/commit`.

**What can be lost.**

| Event | Lost | State afterwards |
|---|---|---|
| Clean shutdown or restart of the stack | nothing | the commit checkpoints and the end of every connection are written (the datalogger waits up to 30 s for the reactors' connections to end) |
| Crash or kill of a reactor process | the updates each of its threads sent after its last checkpoint (normally at most about a second); the end of its connections commits the rest | the manager resumes it from the stored state |
| Crash of the datalogger | what was not committed: at most one commit interval; a `records_lost` event per device marks it | the datalogger restarts, the reactors reconnect and send their whole keyed view; the stored state is the last commit |
| A commit fails (disk full, I/O error, a lock held for longer than the busy timeout) | that commit's events and history rows; a `records_lost` event with their `seq` range marks them | the next commit writes the state as it stands then |
| Crash of the supervisor, the manager or the HAL | nothing in the database | commits are in the WAL and in the page cache |
| Power cut or kernel crash | at most the commits since the last WAL checkpoint (15 min) or `sync` commit, for all reactors | the database is consistent: only whole transactions are replayed from the WAL |

In every case the history rows, events and stored state of a device agree
as of the same checkpoint, because they are written in one transaction.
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

The scripts of a device are kept in two places. Before its first start
the **`members`** table names them: per device the scripts (name, path in
the experiment's copy, SHA-256 taken from `scripts` when the member was
added) and which to switch on at the start. A device is added at
`create_experiment` or later with `add_device`, and stays a member until
the experiment ends. At its first start the reactor publishes them as the
keys **`run/config/<script>`** (path and hash); from then on these keys,
stored with the rest of the state, are the device's run configuration, and
a resume joins the device with exactly those scripts.

**Adding a script during the experiment.** The manager's
`add_script(device, script)` adds a script of the experiment's copy to a
member's running reactor, without stopping the others (the user's
decision of 2026-12-18; there is no removal: a script, once added, stays
for the rest of the experiment and can only be switched off). The manager
refuses it unless the experiment is current and not ending, the device a
member whose reactor runs this experiment with a join the manager
confirmed (else `InvalidState`: add it once the reactor has joined), and
the path in the experiment's `scripts` table (else `NotFound`; only the
copy made at the creation, never a library file added later). It sends
the reactor `add_script(experiment, generation, row)` with the hash from
that table, between two join sequences of the device. The reactor reads
and checks the file as at a join, analyses the running scripts plus the
new one as at a join (a name attached already, a missing `needs`, events
the source does not declare, `own()` and `on(updated(..))` of unknown
variables: refused, nothing changes), compiles it with the run's
namespaces (from then on the other scripts can read its variables, as
after a resume), declares its controller variables and adds it **switched off**; the
others go on undisturbed. Then it publishes `run/config/<name>` (so every
later resume includes it), a `script_added` event, and a commit
checkpoint with `sync`. `members` is not changed: after the first start
the `run/config` keys are the device's scripts.

The copies in `scripts/` are fixed when the experiment is created: for the
rest of the experiment the reactor runs them, and later edits of library
files have no effect. The reactor reads each file from the copy and
compares its SHA-256 with the one it was told: a missing or altered file
refuses the join, at a first start as at a resume (the reactor stays
`idle` with the error in `status/join_error`, and the manager does not
retry that join). Readers that hand out a script's text (the export, the
manager's `experiment_scripts`, `chibio-store-read`'s `script_text`) never
fail because of it: an altered file gets one warning comment line on top,
a missing one becomes a placeholder holding only such a comment. On the
command queue a script is always a name, a path and a hash, never text.

### 7.5 The stored state

The `state` table is what the manager needs to continue a run after a
restart: one row per key of the device's consistent state as of its last
commit (the `var/`, `script/`, `run/` and `status/` keys of 6.10; `value`
as an SQLite scalar or JSON text, `meta` the key's metadata as JSON). Only
the device that the open experiment names is written, so an idle reactor
(manual control) never overwrites a stored state. A resume restores the
`var/`, `script/` and `run/` keys and never `status/`.

`state_commits` holds, per device, the checkpoint the rows are from: the
highest `seq` given before it and its experiment time. A new boot's row of
the time base starts at the highest experiment time of the records and
these (8.1).

**What a consistent state is.** Each thread of a reactor sends its keys and
then a checkpoint: the keys sent up to it are a consistent state of what
that thread writes. The datalogger keeps per connection the updates since
its last checkpoint and merges them into the device's state at the
checkpoint, the newest version per key. So a client, and a resume, see
only complete handler runs; consistency across scripts is per script
(accepted). A run's transactional events wait with the connection's keys
and become records at the same checkpoint. The end of a connection counts
as a commit checkpoint for what it last checkpointed: its keys and
transactional events after that are dropped.

`ControlService::experiment_state` returns the stored state of a past or
current experiment: each device that joined, with its scripts (path in the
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
| `seq` | per device, from 1, given by the datalogger when it applies the item (a transactional event at its connection's checkpoint); never goes back while the datalogger runs: at the opening of an experiment it continues from the higher of the device's current number and the highest stored in that experiment, so a new experiment's numbers may start above 1 (and the device's committed `seq` in the stream may name rows of the previous experiment). After a datalogger restart the numbers of items that were never committed are given again; the numbers of a failed commit's rows stay a gap, explained by a `records_lost` event |
| `kind` | `sample` (a history row) or `event`, with the payload below |
| `source` | a script name, `runtime`, `manual`, `hal`, `system`, `datalogger` |
| `slot` | the slot the reactor was plugged into (null if absent), from the device's `run/slot` |
| `t_exp` | experiment time when the datalogger read the item, from its boot time and the current boot's row of the time base (8.1); none for a device with no run context (stored as NULL, read as 0) |
| `t_real` | not stored: the real time of `t_exp`, which the manager (and the store's readers) add from the time base when they hand a record out (8.4) |

| Kind | Payload | Storage |
|---|---|---|
| `sample` (history row) | variable name to value, only the `record` variables that changed at the checkpoint | one `sample_values` row per value |
| `event` | `event` (name), `data` (JSON) | columns `event`, `data` |

The sender stamps nothing: a timestamp is late by the time the item waited
in the socket buffer (normally milliseconds), which is accepted.

**History rows** are made at checkpoints, not by scripts: at each
checkpoint whose consistent state names an experiment, the datalogger
takes the `var/` keys whose metadata says `record: true` that changed since
the previous checkpoint and writes one row for them, with the next `seq`
and the checkpoint's times. A variable that changed several times within
one checkpoint keeps only its last value. A checkpoint that changed no
`record` variable makes no row. The first checkpoint after a device's
state starts over (the datalogger's start, a restarted reactor), the
first of each segment, the first of a new run (`run/experiment` or
`run/generation` changed, also within the same reactor process and
datalogger) and the first after history rows were lost (a failed commit,
a full queue) write every `record` variable, so that readers always have
a starting value. A `record` variable whose key was removed gets a row
with a NULL value. Readers fill forward: a variable keeps its value until
its next row. A variable whose value is not a scalar of the history's
types, or is a non-finite float (refused where values are set; only a
faulty sender sends one), gets no value in the row (an error is logged).
Scripts cannot write rows of their own.

**Events** are sent by the reactor without number or time:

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
| `records_lost` | reactor, datalogger | records were lost; `data` (`RecordsLostData`): the count, the time range and the range of `seq` numbers given to them, each if known. A reactor thread sends one at its reconnect when it dropped events beyond its cap (after its full state, so that a restarted datalogger knows the device's run when it numbers it). The datalogger writes one into a device's next commit for a failed commit's events and history rows (with their `seq` range) and for what it dropped beyond its byte bound, and one per device when it opens the experiment after an unclean stop (`from`: the last commit, `to`: now), with the experiment time and segment of the device's newest stored record |

**Immediate and transactional events.** The sender marks every event.
An *immediate* event is numbered, relayed and (if stored) queued for the
next commit as soon as the datalogger reads it. A *transactional* event
(part of a successful handler run's state change: only a script's
`deactivate()`) waits in its connection's buffer with the keys
sent since the connection's last checkpoint; at the next checkpoint it is
numbered, relayed and stored together with them, in the run context of
the consistent state that checkpoint makes and with the checkpoint's
times (not those of its reading: an immediate event read in between may
already have a later number, and a device's times grow with `seq`); a
connection that ends
without a checkpoint drops it like its keys. The datalogger never guesses
from the source.

Events are kept only while the device's state names the open experiment;
those of an idle reactor are relayed to the subscriber and dropped. For
an immediate event the test is made when the datalogger reads it, against
the device's state as it stands then (the run keys read so far on any of
its connections); for a transactional one at its checkpoint, against the
consistent state. As there is no order between connections (3.2), an
immediate event read before the coordinator's run keys is dropped the
same way, although it belongs to the experiment. This is why the reactor
sends the run keys before it starts any script, at a first start and at
a resume (6.3). After a datalogger restart, immediate events read before
the coordinator has sent its whole view again are dropped too, without a
mark.

### 7.7 The board and the commit

The datalogger's `Board` is its memory: per device the consistent state
(merged at checkpoints), per connection the updates since its checkpoint,
the numbered but uncommitted events and history rows, and the rows
committed within the last two commit intervals, which it relays to its one
subscriber, the manager (7.8). Two locks, always taken in this order:
the writer (the open database, held for a whole commit) and the board
(memory work only). The **committer** thread copies what it commits out of
the board, writes without holding the board's lock, and takes it again to
record the result, so the senders' input and the subscription never wait
for the flash.

At a **commit checkpoint** the datalogger first reads the device's other
connections to their current end, so that the last values of the threads
that were shut down before it are in. Such a read (a *drain* of the
command queue, also done for `flush` and a reconnecting sender) first
accepts the connections still waiting on the listener and reads those
that haven't passed their hello yet: a sender's `connect` returns before
the datalogger has seen the connection, and its messages follow at once.
Then it commits that device's consistent
state at once; until the transaction is done it reads, but holds back and
does not apply, whatever the device sends after it, so a commit holds
exactly that state and never a later update. Such a read never reads a
connection past the message being handled: a connection already being
read (the one whose commit checkpoint started the read, or one further
out) is skipped and reaches its own checkpoint first. When a reconnecting
or restarted sender's hello finds its old connection being read that
way, the old connection is closed once that read is done, and only then
does the device's state start over and the new connection get read. A
failed commit releases the devices holding behind it. `flush` is a
barrier: it answers when everything the datalogger had read before it is
committed; a flush whose commit fails, or whose barrier waits behind one
that fails, gets the error (`Unavailable`), as does a `flush` while the
datalogger stops. It is the only way to know that a state is stored; the
manager uses it before it reads a resume state and after the `stop`s of an
experiment's end.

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
| `state(device, prefix)` | a consistent snapshot of the device's keys under `prefix` with their metadata; with no device, the system state (`hal/`, `system/`, `datalogger/`, `manager/`) | |
| `watch_next(cursor, filter, max_wait)` | the next items, or `reload` | `max_wait` at most 10 s |
| `logs(LogQuery, max_wait)` | a page of the journal (the stack's units or all), filtered, with cursors back and forward; going forward a long poll | `limit` 1 to 1000; `max_wait` at most 10 s; docs/rpc-methods.md |

The manager's own keys in the system state: `manager/experiment` (the
current experiment; absent without one), `manager/name/<device>` (a
reactor's readable name in it) and `manager/join/<device>` (its join
status: runs, failures, back-off, last failure, last action, generation).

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
subscriber: on subscribing it gets the consistent states the datalogger
holds, then every change, and keeps per device a consistent state of its
own, built only from that stream. Clients see only consistent states:
updates appear at the checkpoints, at most `CHECKPOINT_DELAY` late. While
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
* *A fresh cursor* first gets the consistent state under the filter, with
  metadata, then the items after it, so a client needs no separate `state`
  call to start.
* *The cursor* holds per device the last `seq` delivered, a counter over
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

Rows are the history rows in `seq` order. Columns: `reactor`, `device_id`,
`seq`, `time_utc` (ISO 8601 with milliseconds), `t_real_ms`, `t_exp_s`,
`t_exp_h`, `slot`, `source`, then one column per variable found, sorted by
name; a cell that has no value yet is empty, every other cell carries the
variable's last value (filled forward). Both times: `t_exp_s`/`t_exp_h` is
experiment time, `time_utc`/`t_real_ms` its real time from the time base
(8.4), empty where it can't be translated. Separator `,`, decimal point `.`, line end `\n`, RFC
4180 quoting. A device without data gives a header-only file.

`chibioctl --offline export` does the same without a running stack, on a
copy of the data for example (each call through `chibio-manager
--offline`).

### 7.10 Resume

A reactor process that starts, or restarts, is `idle`. The resume is the
manager's, run at every presence notice of the supervisor and on its own
start (6.2):

1. The manager asks the reactor's `lifecycle_state`. For `idle` and a
   device that is a member of the current experiment (which has no
   "ending" mark) it goes on; `loaded` is first sent `stop`, and so is a
   reactor `running` another experiment, unless that one is half-ended
   (its reactors go on until the user ends it); a reactor
   `running` the current experiment is left alone once this manager has
   confirmed its join (after a restart of the manager it confirms it
   first: `flush`, then `run/joined` in the stored state; a flush that
   fails is retried; no `run/joined` after a good flush: the join was lost,
   the reactor is restarted through the supervisor).
2. It sends the datalogger `flush`, which also commits what the crashed
   process's connections last checkpointed, and reads the device's rows of
   the `state` table. The first resume of a boot writes the boot's row of
   the time base (8.1) and opens the experiment in the datalogger again;
   every `join` carries the row's offset and segment. Without `run/joined` in
   the stored state it is a first start (`join` with the member's scripts
   and the ones to switch on, `run` with no chunks, the system defaults
   of script settings as writes, 7.13), then the join is
   confirmed: a `flush`, and `run/joined` in the stored state. A failed
   confirmation fails the join: the manager restarts the reactor through
   the supervisor (it comes back `idle`, nothing more is sent) and
   retries; the next sequence starts afresh unless the join was committed
   after all. A `flush` that fails before the join (datalogger down or
   busy) is retried with back-off; the reactor stays `idle` meanwhile.
3. It sends `join` with the scripts of the stored `run/config/...` keys,
   the entries as resume chunks (slices of at most one message, split
   between keys), and `run` with the number of chunks.
4. `run` takes the time base of the `join` (8.1) and sends the run keys, restores the
   variables, script fields, timers, last runs and active set, starts the
   scripts that were active (only `lifecycle("started")` runs), and sends the
   state, a `resume` event and a commit checkpoint. If the device is not Ready the run is paused at
   once and continues when it is (6.2); nothing waits for the clock.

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
datalogger fails, and the manager clears the pointer again: the folder is
left half-created, for the user to delete. The manager at its start re-opens the
current experiment at the datalogger (`open_experiment`, idempotent), and
the datalogger itself reads the pointer at its start.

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

* **Where it lives.** One key per overridden field, in the keyed view
  (6.10), qualifying the key it belongs to:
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
  refuses. Because it is ordinary keyed state it is committed to `state`,
  travels in the normal resume chunks, and is covered by `run`'s chunk
  completeness check — unlike metadata, which never travels on the resume
  path at all (`Entry::set` leaves it `None`). `stop` drops the overrides
  with the run.
* **What a reactor refuses.** `record: false` for a variable whose script
  declares `record: true`: `InvalidArgument`. A declaration is never taken
  away. A variable the reactor does not have: `NotFound`.
* **The effect.** The coordinator applies the overrides where it builds the
  keyed view, so the variable's own key carries the new `record` in the next
  set of values. The datalogger caches each key's metadata and tests it in
  `is_record`, so the variable then gets history rows like a declared one;
  because the key was re-sent while nothing of it was given yet, its current
  value is written as a full first row at that checkpoint. Switching
  recording off simply stops the rows; readers carry the last value forward.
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
metadata of its live view (6.6): if any reactor's copy of the variable has
`record: true`, it sets the override. It keeps no list of its own, and
nothing of this appears on the wire or in the web UI.

This is a rule for `record` alone, not a policy for metadata in general:
another field, should one ever appear, may want a different default.

---

## 8. Time

Two time bases are used:

* **Experiment time** `t_exp` (seconds) is the only time that is stored
  and the only time that travels between the stack's processes (on the
  command queue). It belongs to the *experiment*, not to a device: 0 at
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

* **The first row** is written at the creation: `exp` 0, the boot time
  and the real time of the creation. It always has `real`: creating an
  experiment needs a trusted clock (8.5).
* **A new boot's row** is written by the manager at the first resume of a
  boot, before any reactor of the boot starts (7.10): `boot` 0, `exp` the
  highest experiment time stored before the reboot (records and stored
  states, all devices), `real` `NULL`. The downtime is not counted: the
  experiment continues where its data ends. The manager then opens the
  experiment in the datalogger again, which reads the row.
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
* **The datalogger stamps** every record and checkpoint of a device in
  the open experiment with experiment time, from its boot time when it
  reads the item and the current boot's row. Items of an idle device (no
  run context) get none.

Experiment time never goes back.

### 8.2 Pause and resume

When the device becomes unavailable (faulted, absent, or the HAL does not
answer), the coordinator pauses the run: no new handler runs start, a run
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
| Two programs drive the I2C bus | hardware lock file and the check for the legacy program in the HAL |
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
| `chibio-reactor` | `cq-dispatch`, `cq-dispatch-ext`; the lanes `cq-lane-api`, `cq-lane-lifecycle`, `cq-lane-measure`; `coordinator` (maintenance and the data stream's full state); `adapters`; `script:<name>` (one per active script); `measure:<name>` (one per measurement in progress); `script-monitor`; `script-completions`; `shutdown`, `release` and `wedge-save` (the bounded exits); the pipe watcher. No tokio, no SQLite |
| `chibio-supervisor` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-api`; `sup-hal`, `sup-datalogger`, `sup-manager` (spawn, poll and respawn that child); `sup-scan` (scans, device list, new reactor processes); `sup-r<n>-<id>` (one per reactor process: spawn, `force_release`, ping, respawn; `n` counts the devices seen, the id is cut from the front to fit Linux's 15 bytes); `sup-presence` (presence notices to the manager); `sup-publish` (the system state to the datalogger); `sup-time` (clock trust every 2 s, the newest commit time every 60 s from the database files' modification times); the pipe watcher. No tokio, no SQLite |
| `chibio-datalogger` | `cq-dispatch`, `cq-dispatch-ext`, lane `cq-lane-store` (`flush`, `open_experiment`, `close_experiment`); `ds-committer` (commits at the interval and at commit checkpoints, the WAL checkpoints); `ds-clock-watch` (waits on a `timerfd` for settings of the real-time clock, 8.4); `ds-shutdown-writer`; the pipe watcher. No tokio |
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
2. **One live process per device.** A reactor process holds its lock file
   for life; the supervisor starts a new one only once the old one is
   gone.
3. **Time through the clock.** Waits go through `Clock::wait_until` with a
   `Signal`. Intervals, deadlines and experiment time use monotonic time;
   wall time is only for anchoring the time base and for metadata. A reactor and its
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
    Request deadlines (`Deadline`) are real `Instant`s, not virtual time,
    and work handed over by a thread that is not a participant (a cq
    thread queueing a job) is not synchronised with virtual time unless
    the caller holds a `Hold`; tests must allow for both.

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
| adapter `sample_interval` / `retry_interval` | 10 s / 2 s | `chibio-control/src/adapters/mod.rs` `AdapterConfig` | temperatures; retry after a failed HAL call |
| `poll_interval` | 2 s | `coordinator/mod.rs` `CoordinatorConfig` | HAL `info` poll of a reactor process |
| `HAL_POLL_DEADLINE` | 3 s | `chibio-control/src/main.rs` | deadline of those HAL polls |
| `HAL_POLL_FAILURES` | 3 | `coordinator/mod.rs` | failed polls before a pause (a refused connection pauses at once) |
| `manual_session_ttl` | 10 s | `CoordinatorConfig` | dead-man switch |
| `CHECKPOINT_DELAY` | 1 s | `chibio-api/src/limits.rs` | a thread's checkpoint at most this long after its first change |
| `MAX_UNSENT_EVENT_BYTES` / `MAX_HELD_BYTES` | 256 KiB / 4 MiB | same | events a sending thread keeps while the datalogger is away / the datalogger's queue of items not yet committed |
| `MAX_EVENT_TEXT` | 1 KiB | same | every free text (event texts, error texts, health texts), cut where it is made |
| reactor memory limit | 32 MiB (measured peak about 6 MiB per reactor with the standard scripts) | `chibio-supervisor` `--reactor-memory-max` (`CHIBIO_REACTOR_MEMORY_MAX`, MiB; 0: none) | a memory cgroup of each reactor process: `memory.max` with cgroup v2, else (the BeagleBone's Debian 10, systemd's hybrid layout) the v1 memory hierarchy's `memory.limit_in_bytes` and, where the kernel has it, `memory.memsw.limit_in_bytes`; found from `/proc/self/cgroup` and the mount table. Over it the kernel kills the process and the supervisor restarts it. Needs `Delegate=memory` in `chibiosq.service` (with v1 too: without it systemd may move the processes back into the service's cgroup); where the supervisor's cgroup isn't delegated or holds other processes (tests, a dev PC, an ssh session) it logs `reactor memory limit: off (reason)` and runs without |
| `max_run` | 10 s | `chibio-script` `Limits` | |
| `stall` | 30 s | same | script thread without progress: wedged, the process restarts |
| `POLL_WAIT` | 2 s | `runtime/host.rs` | `max_wait` of the completion poller |
| `commit_interval` | 60 s | `chibio-datalogger/src/lib.rs` | the datalogger's commit of all devices |
| `wal_checkpoint_interval` | 900 s | same | `PASSIVE` WAL checkpoint after the first periodic commit past it |
| `START_LIMIT` | 10 s | same | the longest a subscription's start may take on the datalogger's `cq-dispatch-ext` (each item at most 5 s without progress); a subscriber that takes longer is dropped and listens again |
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
| A script throws, or exceeds a limit | none: the script stays active and keeps the outputs of its last good run | the run's effects are discarded; the script is invoked again at its next event; other scripts continue | a warning in the log (no record) and an alert; "last run failed" on the status until the next good run |
| A script hangs | its outputs go off when the monitor finds it wedged (30 s stall, then the lease and TTL) | other scripts continue | the reactor process sends a commit checkpoint and restarts itself; the manager joins and resumes it from the stored state |
| A reactor process crashes | its outputs go off: at the latest by lease (30 s) and heater TTL, in practice at the respawn about 1 s later (`force_release`); HAL-timed pump runs end on time | only each thread's updates after its last checkpoint are lost (about 1 s; the datalogger commits the last consistent state when the connections end); other reactors are not affected; manual sessions end | the supervisor respawns it and sends a presence notice; the manager flushes, joins and resumes it from the stored state with a new time segment, and the reactor re-applies the outputs |
| A reactor process hangs | outputs stay as long as its adapter thread still renews them; otherwise off by lease and TTL | — | the supervisor's ping fails 6 times: SIGTERM, then SIGKILL, then as above |
| `chibio-hal` crashes or is killed | the watchdog stops: every reactor loses power | every reactor process pauses at its next poll; scripts keep their state | the supervisor respawns the HAL (back-off 1 s to 60 s); it power-cycles the reactors (watchdog low for 3 s), boots, scans and initialises the chips; the reactor processes see a new HAL instance, take new leases, re-apply all outputs and continue |
| `chibio-hal` hangs | the HAL stops its own watchdog when an executor is stuck for 5 s, and cuts the power for 3 s at a time while the bus is unusable for more than 10 s; a stalled `hal-safety` aborts the HAL (then as above); if the whole process is stuck the watchdog thread stops with it | reactor processes pause after three failed polls | the supervisor's `health` poll fails 6 times: SIGTERM, then SIGKILL, then as above |
| One reactor faults on the bus, or is unplugged | the HAL switches it off (`Faulted` / `Absent`); the others continue | that reactor's run pauses | resumes by itself when the device is Ready again, in any slot |
| `chibio-web` dies | none, except that manual outputs go off after 10 s | none | systemd restarts it; browsers reconnect by themselves and get a new manual session |
| A browser closes or loses the network | its manual outputs go off after 10 s | none | — |
| `chibio-supervisor` dies | every child shuts down through its parent pipe: the HAL switches off first and the reactors lose power (accepted) | every running reactor pauses with its stored state | systemd restarts the whole stack; the new supervisor starts every process afresh; the manager's ping brings the presence of the reactors and it resumes every member from its stored state |
| `chibio-manager` dies or hangs | none: running reactors go on | the outside is cut off; no experiment can be created, ended or resumed. The reactors and the datalogger are not affected | the supervisor restarts it (by its exit, or by the 60 s silence of its `ping`); its ping brings the presence; `running` reactors are left alone, a `loaded` one gets `stop` and a fresh join; half-created or half-ended experiments are marked (delete, or end again) |
| `chibio-datalogger` dies | none | its uncommitted items are lost (at most one commit interval), marked by a `records_lost` event per device; no live system state meanwhile; resumes and ends wait; the reactors keep running and keep unsent events up to their cap | the supervisor restarts it; its stream starts with `reset` and the manager's clients reload; the reactors' coordinators reconnect and send their whole keyed view again |
| The database cannot be written (full, I/O error, busy for long) | none | each failed commit's events and history rows are lost and `datalogger/alert/commit` is raised; the datalogger never stops reading its senders: the keyed state stays current in memory, and beyond `MAX_HELD_BYTES` new events and history rows are dropped and counted; the stack keeps running and that time's records are lost, marked by `records_lost` events with their counts and `seq` ranges | the first commit that succeeds writes the current state and the `records_lost` events |
| Power loss, or the controller reboots | everything off | commits since the last WAL checkpoint can be lost (see "Experiments and data"); the wall clock is untrusted until NTP or a user confirms it | systemd starts the stack; the manager resumes the members from their last durable state, after writing the new boot's row of the time base: experiment time continues from the highest stored time (the downtime is not counted); the boot's real time is anchored once the clock is trusted (see "Time") |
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
  but `lifecycle`, `adapters`, `coordinator`, script, measurement and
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
  non-blocking, each thread on its own connection.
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
| Reactor runtime | scripts → store → adapters → HAL core → simulator: lifecycle (join, resume, run, stop), activation, failures, resume after a crash, manual sessions, the data stream the reactor sends | in-process, virtual clock; a dropped `Coordinator` behaves like a crash | `chibio-control/src/coordinator/tests/`, `runtime/tests/` |
| Command queue | round trips, deadlines, error mapping, `EAGAIN` on each side, hello mismatches, reconnects, message sizes (normal messages below 4 KiB, list splitting, `wait_events` filling), latency, a soak; the allocator livelock on one CPU (device only) | fake services over real sockets | `crates/chibio-cq/tests/` |
| Datalogger | the data stream (versions, checkpoints, `Reset`, `flush`), commits and crashes in the middle of them, the subscription | the real datalogger over the command queue, with senders in the test | `crates/chibio-datalogger/src/tests.rs`, `tests/cq.rs` |
| Manager | the experiment lifecycle (create, end, half-created and half-ended experiments, delete), joins and resumes from presence notices, the live state, `state`, `watch_next`, `history`, `records`, `query`, the offline mode | the real manager and datalogger in process, fake reactors and a fake supervisor served over the command queue | `crates/chibio-manager/tests/` |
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
| The script library is copied into the experiment folder at its creation, with hashes in the database; scripts never travel over the command queue nor sit in the database | An experiment must not change behaviour because somebody edited the library; the data stays attributable to the code that produced it; messages stay small |
| Reactors join an experiment once; scripts are switched individually | Experiments have phases that need different controllers while time and recording run through; manual control must stay possible for unowned actuators |
| A manual command for an actuator that a script owns is refused, naming the owner | Two writers on one actuator produce behaviour nobody intended; the user gets a clear reason |
| Manual control lives only while a client is connected | A browser that crashes during a manual pump run must not leave the pump running |
| A command queue (`SOCK_SEQPACKET`, MessagePack, at most 4 KiB per message, an absolute deadline per request) inside the stack; tarpc over JSON only between the manager and the web and `chibioctl` | No tokio, JSON or blocking pool on the control path, no thread created per request, sends that never block. One method table per service serves both transports. The outside keeps readable JSON and typed clients |
| A send that finds a full buffer is an error, and closes the connection of a reply or a stream item | A stalled peer must not build a queue that drains later (stale "on" commands) nor block a real-time sender |
| No automatic retries in the command-queue layer; generous deadlines | Operations are not idempotent. Deadlines that fire on a slow but working component would cause repeated doses and failed scripts; safety does not depend on deadlines |
| Reactors push their state to the datalogger as a one-way keyed stream; clients get it through one subscription and `watch_next` | The reactor never waits for a reader; a restart or a lost message is repaired by the next full state; nobody polls a reactor or the supervisor |
| One SQLite database per experiment, in WAL mode, with a WAL checkpoint by the datalogger every 15 min | Events, history and the stored state commit atomically in one transaction; few flash writes (one commit a minute, one WAL checkpoint every 15 min); data readable with standard tools during a run. A crash of any process loses nothing committed; only a power loss can cost the minutes since the last sync, which is acceptable for a controller that falls back to a slightly older state |
| The datalogger commits every 60 s and at commit checkpoints (`run`, `stop`, the end of a connection) | The time scale of the experiments is minutes; extra commits cost flash writes without changing what a resume can do |
| History rows are the changed `record: true` variables at each checkpoint, filled forward by readers | One mechanism for what is shown and what is stored; an unchanged variable costs nothing. Accepted: one value per variable and checkpoint |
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
